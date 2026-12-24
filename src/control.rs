//! The control plane: the per-instance runtime directory with its stop flag, the lease
//! and its watcher, the input-dirty marker and `recover`, and the lock state, for `status`
//! now and for the action tools' lock gate later. The lock state's sources are logind's
//! `LockedHint` for `XDG_SESSION_ID`, then Noctalia's `locked`, then DMS's lock status,
//! and locked wins.
//!
//! niri sets logind's locked hint on lock and unlock when it runs as the session instance
//! (`src/niri.rs` at v26.04), whichever `ext_session_lock` client locks the screen.

pub(crate) mod cleanup;
pub(crate) mod desk;
pub(crate) mod guard;
pub(crate) mod lease;
pub(crate) mod marker;
pub(crate) mod procs;
pub(crate) mod recover;
pub(crate) mod runtime;
pub(crate) mod stop;

use std::path::Path;
use std::pin::pin;
use std::time::Duration;

use serde::Serialize;
use serde_json::{Map, Value};
use tokio::time::Instant;

use crate::desks::record;
use crate::niri::Socket;
use crate::runner::{self, Desktop, Search};
use crate::{Env, dms, niri, noctalia};

const LOGINCTL_DEADLINE: Duration = Duration::from_secs(2);
/// How long from its start a lock read waits for DMS once logind has answered, whose hint
/// covers DMS's lock screen too. A stuck DMS shell takes all of it, twice in an element
/// action's last gate, which has `LAST_GATE` for that and the app's own answers. A healthy
/// shell took at most 1 ms (see docs/decisions.md).
const DMS_GRACE: Duration = Duration::from_millis(20);
const _: () = assert!(2 * DMS_GRACE.as_millis() < desk::LAST_GATE.as_millis() / 2);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LockState {
    Locked,
    Unlocked,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LockSource {
    Logind,
    Noctalia,
    Dms,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Lock {
    state: LockState,
    source: LockSource,
    /// The logind session asked: the one niri runs in.
    session: Option<String>,
    /// Why logind couldn't answer, when it couldn't.
    logind_error: Option<String>,
    /// For a desk: why the host's recorded Noctalia couldn't answer, when it couldn't.
    #[serde(skip_serializing_if = "Option::is_none")]
    noctalia_error: Option<String>,
    /// Why DMS couldn't answer, when it is installed; for a desk, the host's recorded DMS.
    #[serde(skip_serializing_if = "Option::is_none")]
    dms_error: Option<String>,
}

impl Lock {
    pub(crate) const fn state(&self) -> LockState {
        self.state
    }
}

/// Where the lock state is read: logind's hint for niri's session, Noctalia's status when
/// Noctalia is installed, and DMS's lock status when DMS is.
#[derive(Debug, Clone, Copy)]
pub(crate) struct LockSources<'a> {
    pub(crate) env: &'a Env,
    pub(crate) noctalia: bool,
}

impl LockSources<'_> {
    /// The lock state from reads started now, side by side: Noctalia's status, logind's
    /// hint and DMS's lock status. A desk's is the host session's, from the sources its
    /// `host.json` records.
    pub(crate) async fn read(self) -> Lock {
        let status = async {
            if self.noctalia && self.env.desk().is_none() {
                noctalia::status(self.env).await.ok()
            } else {
                None
            }
        };
        let (status, reading) = tokio::join!(status, Reading::of(self.env));
        reading.lock(status.as_ref())
    }
}

/// What the lock state is made of, but the host's own Noctalia status, which its callers
/// read anyway: logind's and DMS's answers on the host; the whole state for a desk.
#[derive(Debug)]
pub(crate) enum Reading {
    Host {
        logind: Logind,
        /// None when DMS isn't installed.
        dms: Option<Result<bool, String>>,
    },
    Desk(Lock),
}

impl Reading {
    pub(crate) async fn of(env: &Env) -> Self {
        match env.desk() {
            Some(desk) => Self::Desk(desk_lock(&desk.host.lock, &env.desktop).await),
            None => Self::host(env).await,
        }
    }

    /// logind's and DMS's answers on the host.
    async fn host(env: &Env) -> Self {
        let logind = pin!(logind(&env.host_niri, &env.desktop));
        let answered = |answer: &Logind| answer.hint.is_ok();
        let (logind, dms) = beside_dms(logind, answered, pin!(dms_locked(env))).await;
        Self::Host { logind, dms }
    }

    /// The lock state, with the host's Noctalia `status` on the host; a desk never reads
    /// its own.
    pub(crate) fn lock(self, status: Option<&Map<String, Value>>) -> Lock {
        match self {
            Self::Host { logind, dms } => lock(logind, status, dms),
            Self::Desk(lock) => lock,
        }
    }
}

/// DMS's answer on the host, none when DMS isn't installed.
async fn dms_locked(env: &Env) -> Option<Result<bool, String>> {
    env.desktop.dms.as_ref()?;
    Some(async { dms::locked(&dms::Session::of(env)?).await }.await)
}

/// `logind`'s answer and `dms`'s, read side by side. Once logind has `answered`, a DMS still
/// silent `DMS_GRACE` after the read began is no answer; until then, and when logind can't
/// answer, DMS has its own deadline. Both come pinned, since moving them in here would
/// store each twice.
async fn beside_dms<L>(
    mut logind: impl Future<Output = L> + Unpin,
    answered: impl Fn(&L) -> bool,
    mut dms: impl Future<Output = Option<Result<bool, String>>> + Unpin,
) -> (L, Option<Result<bool, String>>) {
    let grace = Instant::now() + DMS_GRACE;
    let logind = tokio::select! {
        answer = &mut logind => answer,
        answer = &mut dms => return (logind.await, answer),
    };
    if !answered(&logind) {
        return (logind, dms.await);
    }
    let dms = tokio::time::timeout_at(grace, dms).await;
    let late = |_| {
        Some(Err(format!(
            "DMS's shell didn't answer within {DMS_GRACE:?}, and logind did"
        )))
    };
    (logind, dms.unwrap_or_else(late))
}

/// Where a desk's `host.json` says the host's lock state is read: the logind session the
/// host's niri sets its hint on, the host's Noctalia's socket when the host has Noctalia,
/// and the host's DMS session when its shell answers now. Refused when none exists, since
/// a desk's server could never act.
pub(crate) async fn host_lock_sources(env: &Env) -> Result<record::LockSources, String> {
    let (session, dms) = tokio::join!(niri_session(&env.host_niri), answering_dms(env));
    let noctalia = env
        .desktop
        .noctalia
        .is_some()
        .then(|| noctalia::socket(env))
        .flatten();
    match (session, noctalia, dms) {
        (Err(error), None, Err(dms)) => Err(format!(
            "a desk's server follows the host's lock state, and the host has no source of it: logind: {error}; Noctalia: not installed; DMS: {dms}"
        )),
        (session, noctalia, dms) => Ok(record::LockSources {
            logind_session: session.ok(),
            noctalia,
            dms: dms.ok(),
        }),
    }
}

/// The host's DMS session for `host.json`, when DMS is installed and its shell answers;
/// otherwise why not. Without logind's answer a desk needs every recorded source's, so a
/// DMS installed but not running would leave it refusing every action.
async fn answering_dms(env: &Env) -> Result<dms::Session, String> {
    if env.desktop.dms.is_none() {
        return Err("not installed".to_owned());
    }
    let session = dms::Session::of(env)?;
    dms::locked(&session).await?;
    Ok(session)
}

/// A desk's lock state, from exactly the host's recorded `sources` (`decide_desk`).
async fn desk_lock(sources: &record::LockSources, desktop: &Desktop) -> Lock {
    let logind = pin!(async {
        match &sources.logind_session {
            Some(id) => Some(locked_hint(desktop, id).await),
            None => None,
        }
    });
    let noctalia = async {
        match &sources.noctalia {
            Some(socket) => Some(noctalia_locked(socket).await),
            None => None,
        }
    };
    let dms = pin!(async {
        match &sources.dms {
            Some(session) => Some(dms::locked(session).await),
            None => None,
        }
    });
    let answered = |answer: &Option<Result<bool, String>>| matches!(answer, Some(Ok(_)));
    let ((logind, dms), noctalia) = tokio::join!(beside_dms(logind, answered, dms), noctalia);
    Lock {
        session: sources.logind_session.clone(),
        ..decide_desk(logind.as_ref(), noctalia.as_ref(), dms.as_ref())
    }
}

/// Noctalia's `locked` at `socket`.
async fn noctalia_locked(socket: &Path) -> Result<bool, String> {
    let status = noctalia::status_at(socket)
        .await
        .map_err(|error| error.detail)?;
    status
        .get("locked")
        .and_then(Value::as_bool)
        .ok_or_else(|| {
            format!(
                "Noctalia's status at {} says nothing of locked",
                socket.display()
            )
        })
}

/// A desk's lock state from its recorded sources' answers, `None` for one not recorded:
/// locked if any says so; else unknown if any couldn't answer, or none was recorded; else
/// unlocked. With logind recorded, a DMS that can't answer doesn't count: logind's hint
/// covers DMS's lock screen too.
fn decide_desk(
    logind: Option<&Result<bool, String>>,
    noctalia: Option<&Result<bool, String>>,
    dms: Option<&Result<bool, String>>,
) -> Lock {
    let error = |read: Option<&Result<bool, String>>| read.and_then(|read| read.clone().err());
    let lock = |state, source| Lock {
        state,
        source,
        session: None,
        logind_error: error(logind),
        noctalia_error: error(noctalia),
        dms_error: error(dms),
    };
    let reads = [
        (LockSource::Logind, logind),
        (LockSource::Noctalia, noctalia),
        (LockSource::Dms, dms),
    ];
    let says = |answer: bool| {
        reads
            .iter()
            .find(|(_, read)| matches!(read, Some(Ok(said)) if *said == answer))
            .map(|(source, _)| *source)
    };
    if let Some(source) = says(true) {
        return lock(LockState::Locked, source);
    }
    let failed = |read: Option<&Result<bool, String>>| matches!(read, Some(Err(_)));
    if failed(logind) || failed(noctalia) || (logind.is_none() && failed(dms)) {
        return lock(LockState::Unknown, LockSource::None);
    }
    says(false).map_or_else(
        || Lock {
            logind_error: Some("the desk's host.json records no lock source".to_owned()),
            ..lock(LockState::Unknown, LockSource::None)
        },
        |source| lock(LockState::Unlocked, source),
    )
}

/// What logind says about niri's session.
#[derive(Debug)]
pub(crate) struct Logind {
    session: Result<String, String>,
    hint: Result<bool, String>,
}

/// Asks logind for the locked hint of niri's session, through the desktop's `loginctl`.
pub(crate) async fn logind(niri_socket: &Socket, desktop: &Desktop) -> Logind {
    let session = niri_session(niri_socket).await;
    let hint = match &session {
        Ok(id) => locked_hint(desktop, id).await,
        Err(error) => Err(error.clone()),
    };
    Logind { session, hint }
}

/// The lock state from `logind`'s answer, `noctalia`'s status reply and `dms`'s answer;
/// locked wins.
pub(crate) fn lock(
    logind: Logind,
    noctalia: Option<&Map<String, Value>>,
    dms: Option<Result<bool, String>>,
) -> Lock {
    Lock {
        session: logind.session.ok(),
        ..decide(logind.hint, noctalia, dms)
    }
}

/// The logind session niri sets its locked hint on: the `XDG_SESSION_ID` niri started
/// with (`update_locked_hint` in niri v26.04 `src/niri.rs`). Asking about any other session,
/// such as this server's own when it runs from SSH or a TTY, would read a hint niri never
/// sets. niri sets it only when started with `--session`; a plain `niri` inherits the
/// variable but leaves the hint at `no` while locked.
async fn niri_session(niri_socket: &Socket) -> Result<String, String> {
    let pid = niri::pid(niri_socket)
        .await
        .map_err(|error| format!("find niri's process: {}", error.detail))?;
    let proc_root = Path::new("/proc");
    let session_instance = procs::has_arg(proc_root, pid, "--session")
        .map_err(|error| format!("read niri's command line (PID {pid}): {error}"))?;
    if !session_instance {
        return Err("niri runs without --session, so it sets no logind locked hint".to_owned());
    }
    procs::environ_var(proc_root, pid, "XDG_SESSION_ID")
        .map_err(|error| format!("read niri's environment (PID {pid}): {error}"))?
        .ok_or_else(|| "niri has no XDG_SESSION_ID, so it sets no logind locked hint".to_owned())
}

/// `loginctl show-session <id> -p LockedHint --value`, which prints `yes` or `no`.
async fn locked_hint(desktop: &Desktop, id: &str) -> Result<bool, String> {
    // logind session IDs are short alphanumeric names such as `3` or `c2`. Anything else
    // could be read as an option, and `self` and `auto` name the caller's session, not
    // niri's.
    if id.is_empty()
        || id == "self"
        || id == "auto"
        || !id.chars().all(|c| c.is_ascii_alphanumeric())
    {
        return Err(format!("XDG_SESSION_ID {id:?} isn't a logind session ID"));
    }
    let Some(loginctl) = &desktop.loginctl else {
        return Err(format!("no loginctl in {}", desktop.search));
    };
    let args = ["show-session", id, "-p", "LockedHint", "--value"].map(str::to_owned);
    let done = runner::run(loginctl, Search::Own, &args, LOGINCTL_DEADLINE, 1024)
        .await
        .map_err(|error| error.detail)?;
    if !done.status.success() {
        return Err(done.failure("loginctl").detail);
    }
    match String::from_utf8_lossy(&done.stdout).trim() {
        "yes" => Ok(true),
        "no" => Ok(false),
        other => Err(format!("loginctl printed {other:?} for LockedHint")),
    }
}

/// Locked if any source says so; else unlocked as logind, then Noctalia, then DMS says;
/// else unknown. niri sets logind's hint only while it runs, and only from a session;
/// Noctalia's `locked` and DMS's lock status also cover their own lock screens.
fn decide(
    logind: Result<bool, String>,
    noctalia: Option<&Map<String, Value>>,
    dms: Option<Result<bool, String>>,
) -> Lock {
    let answers = [
        (LockSource::Logind, logind.as_ref().ok().copied()),
        (
            LockSource::Noctalia,
            noctalia
                .and_then(|status| status.get("locked"))
                .and_then(Value::as_bool),
        ),
        (
            LockSource::Dms,
            dms.as_ref().and_then(|read| read.as_ref().ok().copied()),
        ),
    ];
    let says = |answer: bool| {
        answers
            .iter()
            .find(|(_, said)| *said == Some(answer))
            .map(|(source, _)| *source)
    };
    let (state, source) = says(true)
        .map(|source| (LockState::Locked, source))
        .or_else(|| says(false).map(|source| (LockState::Unlocked, source)))
        .unwrap_or((LockState::Unknown, LockSource::None));
    Lock {
        state,
        source,
        session: None,
        logind_error: logind.err(),
        noctalia_error: None,
        dms_error: dms.and_then(Result::err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noctalia(locked: Value) -> Map<String, Value> {
        let mut status = Map::new();
        status.insert("locked".to_owned(), locked);
        status
    }

    #[test]
    fn either_source_saying_locked_wins() {
        let locked = noctalia(Value::Bool(true));
        let other_session = decide(Ok(false), Some(&locked), None);
        assert_eq!(
            (other_session.state, other_session.source),
            (LockState::Locked, LockSource::Noctalia)
        );
        let unlocked = noctalia(Value::Bool(false));
        let logind = decide(Ok(true), Some(&unlocked), None);
        assert_eq!(
            (logind.state, logind.source),
            (LockState::Locked, LockSource::Logind)
        );
    }

    #[test]
    fn logind_comes_first_then_noctalia_then_unknown() {
        let locked = noctalia(Value::Bool(true));
        let logind = decide(Ok(false), Some(&noctalia(Value::Bool(false))), None);
        assert_eq!(
            (logind.state, logind.source),
            (LockState::Unlocked, LockSource::Logind)
        );
        let fallback = decide(Err("no session".to_owned()), Some(&locked), None);
        assert_eq!(
            (fallback.state, fallback.source),
            (LockState::Locked, LockSource::Noctalia)
        );
        assert_eq!(fallback.logind_error.as_deref(), Some("no session"));
        let noctalia_unlocked = decide(
            Err("no session".to_owned()),
            Some(&noctalia(Value::Bool(false))),
            None,
        );
        assert_eq!(
            (noctalia_unlocked.state, noctalia_unlocked.source),
            (LockState::Unlocked, LockSource::Noctalia)
        );
        for status in [None, Some(&noctalia(Value::Null))] {
            let unknown = decide(Err("no session".to_owned()), status, None);
            assert_eq!(
                (unknown.state, unknown.source),
                (LockState::Unknown, LockSource::None)
            );
        }
    }

    /// Catches a server that still refuses every action under DMS on a niri without
    /// `--session`, one that misses DMS's lock while logind says unlocked, and one that
    /// takes a DMS that didn't answer for unlocked.
    #[test]
    fn dms_answers_when_logind_cant_and_its_lock_wins() {
        let no_session = || Err("niri runs without --session".to_owned());
        let unlocked = decide(no_session(), None, Some(Ok(false)));
        assert_eq!(
            (unlocked.state, unlocked.source),
            (LockState::Unlocked, LockSource::Dms)
        );
        assert!(unlocked.logind_error.is_some(), "{unlocked:?}");
        let not_noctalia = noctalia(Value::Bool(false));
        for logind in [Ok(false), no_session()] {
            let locked = decide(logind, Some(&not_noctalia), Some(Ok(true)));
            assert_eq!(
                (locked.state, locked.source),
                (LockState::Locked, LockSource::Dms)
            );
        }
        let silent = || Some(Err("no running DMS shell".to_owned()));
        let unknown = decide(no_session(), None, silent());
        assert_eq!(
            (unknown.state, unknown.source),
            (LockState::Unknown, LockSource::None)
        );
        assert_eq!(unknown.dms_error.as_deref(), Some("no running DMS shell"));
        let logind = decide(Ok(false), None, silent());
        assert_eq!(
            (logind.state, logind.source),
            (LockState::Unlocked, LockSource::Logind)
        );
        assert!(logind.dms_error.is_some(), "{logind:?}");
    }

    /// `answer`, `ms` from now.
    async fn after<T>(ms: u64, answer: T) -> T {
        tokio::time::sleep(Duration::from_millis(ms)).await;
        answer
    }

    /// Catches a stuck DMS waited for as long as if logind hadn't answered, which leaves an
    /// element action's last checks no time for the app, DMS's lock missed because logind
    /// answered first, and a slow DMS given up on when nothing else can answer, which makes
    /// a slow desktop look like a locked screen.
    #[tokio::test(start_paused = true)]
    async fn dms_is_waited_for_only_briefly_once_logind_answered() {
        let read = async |logind_ms, hint: Result<bool, String>, dms_ms| {
            let began = Instant::now();
            let logind = pin!(after(logind_ms, hint));
            let locked = pin!(after(dms_ms, Some(Ok(true))));
            let (_, dms) = beside_dms(logind, Result::is_ok, locked).await;
            (dms.unwrap(), began.elapsed())
        };
        let locked_at = |ms| (Ok(true), Duration::from_millis(ms));
        let (stuck, took) = read(1, Ok(false), 1000).await;
        assert!(stuck.unwrap_err().contains("didn't answer"));
        assert_eq!(took, DMS_GRACE);
        assert_eq!(read(1, Ok(false), 10).await, locked_at(10));
        // While logind is awaited anyway, waiting for DMS costs nothing.
        assert_eq!(read(100, Ok(false), 90).await, locked_at(100));
        let no_hint = Err("niri runs without --session".to_owned());
        assert_eq!(read(1, no_hint, 1000).await, locked_at(1000));
    }

    #[tokio::test]
    async fn a_session_id_that_could_be_an_option_is_refused() {
        for id in ["", "--help", "3 4", "c2;x", "self", "auto"] {
            let error = locked_hint(&Desktop::default(), id).await.unwrap_err();
            assert!(
                error.contains("isn't a logind session ID"),
                "{id:?}: {error}"
            );
        }
    }

    /// Serves Noctalia's `status` at `socket`, saying `locked`.
    fn noctalia_at(socket: &Path, locked: bool) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::UnixListener::bind(socket).unwrap();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = Vec::new();
                stream.read_to_end(&mut request).await.ok();
                let status = format!(r#"{{"locked": {locked}}}"#);
                stream.write_all(status.as_bytes()).await.ok();
            }
        });
    }

    /// Catches a desk whose server reads its own session's lock state, which no lock screen
    /// ever locks, so an agent would act on the desk while the owner's screen is locked; one
    /// that drops the host's recorded Noctalia because the joining server's own search
    /// doesn't find Noctalia; and one that acts when a recorded source can't be read.
    #[tokio::test]
    async fn a_desks_lock_state_is_the_recorded_hosts_and_unknown_refuses() {
        let dir = crate::test_support::short_dir("lock");
        let host_noctalia = dir.join("noctalia-wayland-0.sock");
        let recorded = record::LockSources {
            logind_session: None,
            noctalia: Some(host_noctalia.clone()),
            dms: None,
        };
        let env = crate::test_support::desk_env(&dir, dir.join("host-niri.sock"), recorded);
        // The joining server finds no Noctalia of its own.
        assert_eq!(env.desktop.noctalia, None);
        // The desk's own display names a Noctalia that says unlocked; it must not count.
        noctalia_at(&noctalia::socket(&env).unwrap(), false);
        let sources = LockSources {
            env: &env,
            noctalia: false,
        };
        let unread = sources.read().await;
        assert_eq!(unread.state(), LockState::Unknown, "{unread:?}");
        assert!(unread.noctalia_error.is_some(), "{unread:?}");
        assert!(crate::policy::refuse_lock(unread.state()).is_some());

        noctalia_at(&host_noctalia, true);
        let locked = sources.read().await;
        assert_eq!(
            (locked.state(), locked.source),
            (LockState::Locked, LockSource::Noctalia)
        );
        assert_eq!(
            crate::policy::refuse_lock(locked.state()).unwrap().name,
            crate::error::ErrorName::ScreenLocked
        );

        // A recorded logind session this server can't ask about, with Noctalia unlocked.
        let unlocked = dir.join("noctalia-wayland-1.sock");
        noctalia_at(&unlocked, false);
        let half_recorded = record::LockSources {
            logind_session: Some("4".to_owned()),
            noctalia: Some(unlocked),
            dms: None,
        };
        let half_env =
            crate::test_support::desk_env(&dir, dir.join("host-niri.sock"), half_recorded);
        let half = LockSources {
            env: &half_env,
            noctalia: false,
        }
        .read()
        .await;
        assert_eq!(half.state(), LockState::Unknown, "{half:?}");
        assert!(half.logind_error.is_some(), "{half:?}");

        // The host's recorded DMS, whose shell no longer runs.
        let host_run = dir.join("host-run");
        std::fs::create_dir(&host_run).unwrap();
        let gone = record::LockSources {
            logind_session: None,
            noctalia: None,
            dms: Some(dms::Session {
                runtime_dir: host_run,
                wayland_display: "wayland-0".to_owned(),
            }),
        };
        let gone_env = crate::test_support::desk_env(&dir, dir.join("host-niri.sock"), gone);
        let gone_read = LockSources {
            env: &gone_env,
            noctalia: false,
        }
        .read()
        .await;
        assert_eq!(gone_read.state(), LockState::Unknown, "{gone_read:?}");
        assert!(gone_read.dms_error.is_some(), "{gone_read:?}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Catches a desk whose server reads a DMS shell of the desk's own display, which no
    /// lock screen of the owner's ever locks, instead of the host's recorded one.
    #[tokio::test]
    async fn a_desk_reads_the_hosts_recorded_dms_and_not_its_own() {
        let dir = crate::test_support::short_dir("lock-desk-dms");
        let host_session = |name: &str| {
            let runtime_dir = dir.join(name);
            std::fs::create_dir(&runtime_dir).unwrap();
            dms::Session {
                runtime_dir,
                wayland_display: "wayland-0".to_owned(),
            }
        };
        let read = async |session: dms::Session| {
            let recorded = record::LockSources {
                logind_session: None,
                noctalia: None,
                dms: Some(session),
            };
            let env = crate::test_support::desk_env(&dir, dir.join("host-niri.sock"), recorded);
            LockSources {
                env: &env,
                noctalia: false,
            }
            .read()
            .await
        };
        // The desk's own display has a DMS shell saying unlocked; it must not count.
        let desk = crate::test_support::desk_env(
            &dir,
            dir.join("host-niri.sock"),
            record::LockSources::default(),
        );
        let desk_session = dms::Session::of(&desk).unwrap();
        dms::fake::shell(&desk_session, Some(dms::fake::UNLOCKED));

        let locked_host = host_session("host-locked");
        dms::fake::shell(&locked_host, Some(dms::fake::LOCKED));
        let locked = read(locked_host).await;
        assert_eq!(
            (locked.state(), locked.source),
            (LockState::Locked, LockSource::Dms)
        );
        let unlocked_host = host_session("host-unlocked");
        dms::fake::shell(&unlocked_host, Some(dms::fake::UNLOCKED));
        let unlocked = read(unlocked_host).await;
        assert_eq!(
            (unlocked.state(), unlocked.source),
            (LockState::Unlocked, LockSource::Dms)
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_desk_needs_every_recorded_source_but_dms_beside_logind() {
        let state = |logind: Option<Result<bool, String>>,
                     noctalia: Option<Result<bool, String>>,
                     dms: Option<Result<bool, String>>| {
            decide_desk(logind.as_ref(), noctalia.as_ref(), dms.as_ref()).state
        };
        let failed = || Some(Err("unreadable".to_owned()));
        assert_eq!(state(Some(Ok(true)), failed(), None), LockState::Locked);
        assert_eq!(state(failed(), Some(Ok(true)), None), LockState::Locked);
        assert_eq!(state(failed(), None, Some(Ok(true))), LockState::Locked);
        assert_eq!(state(Some(Ok(false)), failed(), None), LockState::Unknown);
        assert_eq!(state(Some(Ok(false)), None, failed()), LockState::Unlocked);
        assert_eq!(state(None, Some(Ok(false)), failed()), LockState::Unknown);
        assert_eq!(state(None, None, failed()), LockState::Unknown);
        assert_eq!(state(failed(), None, Some(Ok(false))), LockState::Unknown);
        assert_eq!(state(failed(), None, None), LockState::Unknown);
        assert_eq!(state(None, None, None), LockState::Unknown);
        let unlocked = || Some(Ok(false));
        assert_eq!(
            state(unlocked(), unlocked(), unlocked()),
            LockState::Unlocked
        );
        assert_eq!(state(None, unlocked(), None), LockState::Unlocked);
        assert_eq!(state(unlocked(), None, None), LockState::Unlocked);
        let dms = decide_desk(None, None, unlocked().as_ref());
        assert_eq!(
            (dms.state, dms.source),
            (LockState::Unlocked, LockSource::Dms)
        );
    }

    /// Catches a desk that refuses every action once the host's DMS went away or hangs,
    /// though logind, whose hint covers DMS's lock screen too, says unlocked, and one that
    /// waits for a hung DMS as if logind hadn't answered.
    #[tokio::test]
    async fn a_desk_whose_dms_went_away_follows_logind() {
        let dir = crate::test_support::short_dir("lock-desk-gone");
        let session = dms::Session {
            runtime_dir: dir.clone(),
            wayland_display: "wayland-0".to_owned(),
        };
        let recorded = record::LockSources {
            logind_session: Some("4".to_owned()),
            noctalia: None,
            dms: Some(session.clone()),
        };
        let mut env = crate::test_support::desk_env(&dir, dir.join("host-niri.sock"), recorded);
        let loginctl = dir.join("loginctl");
        crate::test_support::script(&loginctl, "echo no");
        env.desktop.loginctl = Some(loginctl);
        let sources = LockSources {
            env: &env,
            noctalia: false,
        };
        let gone = sources.read().await;
        dms::fake::shell(&session, None);
        let began = Instant::now();
        let hung = sources.read().await;
        assert!(began.elapsed() < Duration::from_secs(1), "{hung:?}");
        for (lock, why) in [(gone, "no running DMS shell"), (hung, "didn't answer")] {
            assert_eq!(
                (lock.state(), lock.source),
                (LockState::Unlocked, LockSource::Logind),
                "{lock:?}"
            );
            assert!(lock.dms_error.unwrap().contains(why));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Catches a desk started while DMS is installed but not running, whose recorded DMS
    /// would leave every action on the desk refused for as long as it runs, even with
    /// another source answering.
    #[tokio::test]
    async fn a_desk_records_dms_only_when_its_shell_answers() {
        let dir = crate::test_support::short_dir("lock-host-dms");
        let niri = crate::test_support::niri_env(&dir);
        let env = Env {
            desktop: Desktop {
                dms: Some(dir.join("bin/dms")),
                ..Desktop::default()
            },
            wayland_display: Some("wayland-0".into()),
            ..niri
        };
        // Neither niri's logind session nor a DMS shell: no source at all.
        let refused = host_lock_sources(&env).await.unwrap_err();
        assert!(refused.contains("DMS: no running DMS shell"), "{refused}");
        let with_noctalia = Env {
            desktop: Desktop {
                noctalia: Some(dir.join("bin/noctalia")),
                ..env.desktop.clone()
            },
            ..env.clone()
        };
        let without_dms = host_lock_sources(&with_noctalia).await.unwrap();
        assert_eq!(without_dms.dms, None);
        assert!(without_dms.noctalia.is_some(), "{without_dms:?}");

        let session = dms::Session::of(&env).unwrap();
        dms::fake::shell(&session, Some(dms::fake::UNLOCKED));
        let recorded = host_lock_sources(&env).await.unwrap();
        assert_eq!(recorded.dms, Some(session));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
