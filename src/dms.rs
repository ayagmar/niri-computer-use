//! The only module that talks to DMS, the Dank Material Shell, for its lock screen's state.
//!
//! `dms run` starts the shell as a Quickshell child and writes, in `$XDG_RUNTIME_DIR`,
//! `dms-<pid>.session` with the `WAYLAND_DISPLAY` it serves, `dms-<pid>.pid` with the
//! child's PID, and `dms-<pid>.start` with both processes' start times
//! (`shellapp/pidfile.go` in dux-go 699311e, which DMS 2.1.2 builds with). DMS before 2.1
//! writes no `.start`, so it is never found; its status also lacks `customLocker`, which
//! an unlocked answer needs. The child serves Quickshell's IPC at
//! `quickshell/by-pid/<pid>/ipc.sock`, which `dms ipc call` speaks itself
//! (`core/internal/qsipc/client.go`). DMS's own backend socket, `dms-<pid>.sock`, reports
//! logind's view of the session (`loginctl.getState`), not the shell's lock screen, so it
//! isn't asked.
//!
//! The server sends one fixed call, `lock status`, framed as Quickshell 0.3.2 frames it
//! (`src/ipc/ipccommand.hpp`, `src/io/ipccomm.hpp`, `src/io/ipccomm.cpp`): a big-endian
//! `QDataStream` of the command's variant index as a `u8`, 3 for `StringCallCommand`, the
//! target and function as `QString`s (a `u32` byte length, then UTF-16BE), and the
//! arguments as a `u32` count, here 0. The reply starts with a `u8` variant index of
//! `StringCallResponse`: 5, `Completed`, is followed by a `bool` and the return value as a
//! `QString`; 1 to 4 say the shell isn't ready or has no such target, function or
//! arguments.

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rustix::fs::{FileType, Mode, OFlags};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::UnixStream;

use crate::Env;
use crate::control::procs;

/// For finding the shell and its whole answer, as long as logind and Noctalia have. A
/// healthy shell answers in well under a millisecond; one whose QML thread is stuck still
/// has its connection accepted by the kernel and never answers. Once logind has answered,
/// `control` waits only `DMS_GRACE`.
const DEADLINE: Duration = Duration::from_secs(2);
/// `lock status` returns about 500 bytes of UTF-16.
const MAX_REPLY: u32 = 64 * 1024;
/// An instance file holds a display name, a PID or two start times.
const MAX_INSTANCE_FILE: u64 = 256;
const STRING_CALL: u8 = 3;
const COMPLETED: u8 = 5;
/// `lock status`'s fields that mean the lock screen is up or on its way. Any of them true
/// is locked: `pendingLock` waits for the session to be active again, `shouldLock` is set
/// before the compositor confirms the lock, `sessionLockSecure` once it has.
/// `customLockerSpawned` isn't one: DMS clears it only on logind's unlock, so it can stay
/// set on an unlocked screen.
const LOCK_FIELDS: [&str; 4] = [
    "shouldLock",
    "pendingLock",
    "sessionLockLocked",
    "sessionLockSecure",
];

/// Where DMS's lock state is read: the runtime directory with its instance files, and
/// the display whose instance counts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Session {
    pub(crate) runtime_dir: PathBuf,
    pub(crate) wayland_display: String,
}

impl Session {
    /// This session's, or why the environment names none.
    pub(crate) fn of(env: &Env) -> Result<Self, String> {
        let named = || {
            Some(Self {
                runtime_dir: env.runtime_dir.clone()?,
                wayland_display: env.wayland_display.as_deref()?.to_str()?.to_owned(),
            })
        };
        named().ok_or_else(|| {
            "WAYLAND_DISPLAY or XDG_RUNTIME_DIR doesn't name DMS's session".to_owned()
        })
    }
}

/// Whether DMS's lock screen is up or on its way, or why that can't be known: no shell of
/// `session`'s display runs, or it didn't answer within the deadline.
pub(crate) async fn locked(session: &Session) -> Result<bool, String> {
    let read = async {
        let found = session.clone();
        let socket = tokio::task::spawn_blocking(move || socket(&found, Path::new("/proc")))
            .await
            .map_err(|error| format!("look for DMS's shell: {error}"))??;
        let status = call(&socket)
            .await
            .map_err(|error| format!("{}: {error}", socket.display()))?;
        interpret(&status)
    };
    tokio::time::timeout(DEADLINE, read)
        .await
        .unwrap_or_else(|_| Err(format!("DMS's shell didn't answer within {DEADLINE:?}")))
}

/// The IPC socket of the one DMS shell serving `session`'s display that still runs. Two
/// are never chosen between. A display is compared as the socket it names, as Wayland
/// clients resolve `WAYLAND_DISPLAY`: a path as it is, a name under the runtime
/// directory, so `wayland-1` and `$XDG_RUNTIME_DIR/wayland-1` are one display.
fn socket(session: &Session, proc_root: &Path) -> Result<PathBuf, String> {
    let dir = &session.runtime_dir;
    let display = dir.join(&session.wayland_display);
    let entries =
        std::fs::read_dir(dir).map_err(|error| format!("read {}: {error}", dir.display()))?;
    let mut shells: Vec<u32> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name();
            let parent = name
                .to_str()?
                .strip_prefix("dms-")?
                .strip_suffix(".session")?;
            let digits = !parent.is_empty() && parent.bytes().all(|byte| byte.is_ascii_digit());
            digits
                .then(|| running_shell(dir, parent, &display, proc_root))
                .flatten()
        })
        .collect();
    shells.sort_unstable();
    match shells.as_slice() {
        [shell] => Ok(dir
            .join("quickshell/by-pid")
            .join(shell.to_string())
            .join("ipc.sock")),
        [] => Err(format!(
            "no running DMS shell of version 2.1 or later in {} serves {}",
            dir.display(),
            session.wayland_display
        )),
        several => Err(format!(
            "DMS shells {several:?} in {} all serve {}",
            dir.display(),
            session.wayland_display
        )),
    }
}

/// The PID of the shell `dms-<parent>` started, when its `.session` names `display` and
/// that process still runs: the one its `.start` names. A PID without a start time to match
/// may have been reused, by the shell of another display too, so it doesn't count.
fn running_shell(dir: &Path, parent: &str, display: &Path, proc_root: &Path) -> Option<u32> {
    let instance = |extension| instance_file(&dir.join(format!("dms-{parent}.{extension}")));
    let session = instance("session")?;
    let session = session.trim();
    if session.is_empty() || dir.join(session) != display {
        return None;
    }
    let shell: u32 = instance("pid")?.trim().parse().ok()?;
    let started: u64 = instance("start")?.split_whitespace().nth(1)?.parse().ok()?;
    procs::stat(proc_root, shell)
        .is_some_and(|stat| !stat.exited() && stat.start_time == started)
        .then_some(shell)
}

/// The text of the instance file at `path`, opened without following a symlink and
/// without waiting for a writer, and read only when it is a small regular file.
fn instance_file(path: &Path) -> Option<String> {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let fd = rustix::fs::open(path, flags, Mode::empty()).ok()?;
    let stat = rustix::fs::fstat(&fd).ok()?;
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
        return None;
    }
    let mut text = String::new();
    std::fs::File::from(fd)
        .take(MAX_INSTANCE_FILE + 1)
        .read_to_string(&mut text)
        .ok()?;
    u64::try_from(text.len())
        .is_ok_and(|length| length <= MAX_INSTANCE_FILE)
        .then_some(text)
}

/// Calls `lock status` on the shell listening on `socket` and returns what it returned.
async fn call(socket: &Path) -> Result<String, String> {
    let mut stream = UnixStream::connect(socket)
        .await
        .map_err(|error| format!("connect: {error}"))?;
    stream
        .write_all(&string_call("lock", "status"))
        .await
        .map_err(|error| format!("send `lock status`: {error}"))?;
    reply(&mut stream).await
}

/// A `StringCallCommand` of `function` on `target`, without arguments.
fn string_call(target: &str, function: &str) -> Vec<u8> {
    let mut message = vec![STRING_CALL];
    for text in [target, function] {
        let units: Vec<u16> = text.encode_utf16().collect();
        let bytes = u32::try_from(units.len() * 2).unwrap_or(u32::MAX);
        message.extend(bytes.to_be_bytes());
        message.extend(units.iter().flat_map(|unit| unit.to_be_bytes()));
    }
    message.extend(0_u32.to_be_bytes());
    message
}

/// The return value of a `Completed` reply, or what the shell said instead.
async fn reply(stream: &mut (impl AsyncRead + Unpin)) -> Result<String, String> {
    let failed = |error: std::io::Error| format!("read the reply: {error}");
    let variant = stream.read_u8().await.map_err(failed)?;
    if variant != COMPLETED {
        return Err(refusal(variant));
    }
    if stream.read_u8().await.map_err(failed)? != 0 {
        return Err("`lock status` returned nothing".to_owned());
    }
    let length = stream.read_u32().await.map_err(failed)?;
    if length == u32::MAX {
        return Err("`lock status` returned nothing".to_owned());
    }
    if length > MAX_REPLY || length % 2 != 0 {
        return Err(format!("the reply's string is {length} bytes long"));
    }
    let mut bytes = vec![0; usize::try_from(length).map_err(|error| error.to_string())?];
    stream.read_exact(&mut bytes).await.map_err(failed)?;
    let (pairs, _) = bytes.as_chunks::<2>();
    let units: Vec<u16> = pairs.iter().map(|pair| u16::from_be_bytes(*pair)).collect();
    String::from_utf16(&units).map_err(|error| format!("the reply isn't UTF-16: {error}"))
}

/// What a reply other than `Completed` says, as `qs ipc call` words it.
fn refusal(variant: u8) -> String {
    match variant {
        1 => "the shell isn't ready to accept queries yet".to_owned(),
        2 => "the shell has no IPC target `lock`".to_owned(),
        3 => "the shell's `lock` target has no function `status`".to_owned(),
        4 => "the shell's `lock status` takes arguments".to_owned(),
        other => format!("the reply's variant {other} isn't one Quickshell 0.3.2 sends"),
    }
}

/// Whether a `lock status` reply says the lock screen is up or on its way. Any lock field
/// that is true is locked, whatever else the reply holds; unlocked needs all of them
/// false. With a custom lock command set (`customLocker`), DMS starts that command instead
/// of its own lock screen and never learns whether it locked, so all false is no answer.
fn interpret(status: &str) -> Result<bool, String> {
    let fields: Map<String, Value> = serde_json::from_str(status)
        .map_err(|error| format!("DMS's lock status isn't a JSON object ({error}): {status}"))?;
    let flag = |field: &str| match fields.get(field) {
        Some(Value::Bool(value)) => Ok(*value),
        _ => Err(format!(
            "DMS's lock status has no boolean {field}: {status}"
        )),
    };
    if LOCK_FIELDS.iter().any(|field| flag(field) == Ok(true)) {
        return Ok(true);
    }
    for field in LOCK_FIELDS {
        flag(field)?;
    }
    if flag("customLocker")? {
        return Err(
            "DMS locks the screen with a custom lock command, whose lock screen it doesn't watch"
                .to_owned(),
        );
    }
    Ok(false)
}

/// A DMS shell for tests: `session`'s instance files naming this test's process, and its
/// socket, answering each `lock status` with `status`, or never with `None`.
#[cfg(test)]
pub(crate) mod fake {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

    use super::{COMPLETED, Session};

    /// What DMS 2.1.2 answered on an unlocked screen.
    pub(crate) const UNLOCKED: &str = r#"{"shouldLock":false,"sessionLockLocked":false,"sessionLockSecure":false,"lockRetryAttempts":0,"lockInitiatedLocally":false,"pendingLock":false,"customLocker":false,"customLockerSpawned":false,"loginctlLocked":false,"loginctlActive":true}"#;
    /// The same with DMS's lock screen up.
    pub(crate) const LOCKED: &str = r#"{"shouldLock":true,"sessionLockLocked":true,"sessionLockSecure":true,"lockRetryAttempts":0,"lockInitiatedLocally":true,"pendingLock":false,"customLocker":false,"customLockerSpawned":false,"loginctlLocked":true,"loginctlActive":true}"#;

    /// A `Completed` reply returning `text`.
    pub(crate) fn completed(text: &str) -> Vec<u8> {
        let units: Vec<u16> = text.encode_utf16().collect();
        let mut bytes = vec![COMPLETED, 0];
        bytes.extend(u32::try_from(units.len() * 2).unwrap().to_be_bytes());
        bytes.extend(units.iter().flat_map(|unit| unit.to_be_bytes()));
        bytes
    }

    pub(crate) fn shell(session: &Session, status: Option<&str>) {
        let me = std::process::id();
        let dir = &session.runtime_dir;
        let start = super::procs::stat(std::path::Path::new("/proc"), me)
            .unwrap()
            .start_time;
        std::fs::write(dir.join("dms-1.session"), &session.wayland_display).unwrap();
        std::fs::write(dir.join("dms-1.pid"), me.to_string()).unwrap();
        std::fs::write(dir.join("dms-1.start"), format!("1 {start}")).unwrap();
        let socket = dir.join(format!("quickshell/by-pid/{me}/ipc.sock"));
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let listener = tokio::net::UnixListener::bind(socket).unwrap();
        let reply = status.map(completed);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(answer(stream, reply.clone()));
            }
        });
    }

    /// Reads one call and answers it with `reply`, or holds the connection forever.
    async fn answer(mut stream: tokio::net::UnixStream, reply: Option<Vec<u8>>) {
        let mut request = [0; 33];
        if stream.read_exact(&mut request).await.is_err() {
            return;
        }
        match reply {
            Some(reply) => drop(stream.write_all(&reply).await),
            None => std::future::pending().await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::{UNLOCKED, completed};
    use super::*;

    /// What DMS 2.1.2's `dms ipc call lock status` wrote to Quickshell 0.3.2, read with
    /// `strace`.
    const DMS_REQUEST: [u8; 33] = [
        0x03, 0x00, 0x00, 0x00, 0x08, 0x00, 0x6c, 0x00, 0x6f, 0x00, 0x63, 0x00, 0x6b, 0x00, 0x00,
        0x00, 0x0c, 0x00, 0x73, 0x00, 0x74, 0x00, 0x61, 0x00, 0x74, 0x00, 0x75, 0x00, 0x73, 0x00,
        0x00, 0x00, 0x00,
    ];

    fn with(status: &str, field: &str, value: Value) -> String {
        let mut fields: Map<String, Value> = serde_json::from_str(status).unwrap();
        fields.insert(field.to_owned(), value);
        Value::Object(fields).to_string()
    }

    #[test]
    fn the_call_is_framed_as_dms_frames_it() {
        assert_eq!(string_call("lock", "status"), DMS_REQUEST);
    }

    #[tokio::test]
    async fn a_completed_reply_returns_its_string_and_others_say_why_not() {
        let mut reader = completed(UNLOCKED);
        assert_eq!(reply(&mut reader.as_slice()).await.unwrap(), UNLOCKED);
        for (variant, says) in [
            (1, "isn't ready"),
            (2, "no IPC target `lock`"),
            (3, "no function `status`"),
            (4, "takes arguments"),
            (9, "variant 9"),
        ] {
            let error = reply(&mut [variant].as_slice()).await.unwrap_err();
            assert!(error.contains(says), "{variant}: {error}");
        }
        let null = [COMPLETED, 0, 0xff, 0xff, 0xff, 0xff];
        assert!(reply(&mut null.as_slice()).await.is_err());
        let void = reply(&mut [COMPLETED, 1].as_slice()).await.unwrap_err();
        assert!(void.contains("returned nothing"), "{void}");
        for odd in [3_u32, MAX_REPLY + 2] {
            let mut long = vec![COMPLETED, 0];
            long.extend(odd.to_be_bytes());
            let error = reply(&mut long.as_slice()).await.unwrap_err();
            assert!(error.contains("bytes long"), "{error}");
        }
        reader.truncate(reader.len() - 1);
        assert!(reply(&mut reader.as_slice()).await.is_err());
    }

    /// Catches a lock screen that is on its way, or up before the compositor confirms
    /// it, read as unlocked, a reply without one of the fields read as unlocked, and a
    /// true field read as no answer because an earlier one is missing.
    #[test]
    fn any_lock_field_set_is_locked_and_a_missing_one_is_unknown() {
        assert_eq!(interpret(UNLOCKED), Ok(false));
        for field in LOCK_FIELDS {
            assert_eq!(
                interpret(&with(UNLOCKED, field, Value::Bool(true))),
                Ok(true)
            );
            let alone = serde_json::json!({ field: true }).to_string();
            assert_eq!(interpret(&alone), Ok(true), "{alone}");
            let mut fields: Map<String, Value> = serde_json::from_str(UNLOCKED).unwrap();
            fields.remove(field);
            let error = interpret(&Value::Object(fields).to_string()).unwrap_err();
            assert!(error.contains(field), "{error}");
            assert!(interpret(&with(UNLOCKED, field, Value::Null)).is_err());
        }
        let stuck = with(UNLOCKED, "customLockerSpawned", Value::Bool(true));
        assert_eq!(interpret(&stuck), Ok(false));
        assert!(interpret("Function not found.").is_err());
    }

    /// Catches a screen locked by a custom lock command, which DMS reports as all false,
    /// read as unlocked.
    #[test]
    fn a_custom_lock_command_leaves_only_locked_as_an_answer() {
        let custom = with(UNLOCKED, "customLocker", Value::Bool(true));
        let error = interpret(&custom).unwrap_err();
        assert!(error.contains("custom lock command"), "{error}");
        let locking = with(&custom, "pendingLock", Value::Bool(true));
        assert_eq!(interpret(&locking), Ok(true));
        let mut fields: Map<String, Value> = serde_json::from_str(UNLOCKED).unwrap();
        fields.remove("customLocker");
        assert!(interpret(&Value::Object(fields).to_string()).is_err());
    }

    /// One DMS instance's files in `dir`: its `.session` naming `display`, `.pid` naming
    /// `shell`, and `.start` when `start` is given.
    fn instance(dir: &Path, parent: u32, display: &str, shell: u32, start: Option<u64>) {
        let file = |extension: &str, text: String| {
            std::fs::write(dir.join(format!("dms-{parent}.{extension}")), text).unwrap();
        };
        file("session", display.to_owned());
        file("pid", shell.to_string());
        if let Some(start) = start {
            file("start", format!("1 {start}"));
        }
    }

    /// `/proc/<pid>/stat` under `proc`, for a process in `state` started at `start`.
    fn process(proc: &Path, pid: u32, state: char, start: u64) {
        let dir = proc.join(pid.to_string());
        std::fs::create_dir_all(&dir).unwrap();
        let fields = format!("{pid} (qs) {state} {}{start} 0", "1 ".repeat(18));
        std::fs::write(dir.join("stat"), fields).unwrap();
    }

    /// Catches a stale instance file, one of another display, a PID taken by a later
    /// process, one that can't be told from that since its `.start` is missing or
    /// unusable, and a guess between two shells of one display.
    #[test]
    fn the_shell_is_the_one_running_instance_of_the_display() {
        let dir = crate::test_support::short_dir("dms-find");
        let proc = dir.join("proc");
        let session = Session {
            runtime_dir: dir.clone(),
            wayland_display: "wayland-1".to_owned(),
        };
        process(&proc, 20, 'S', 500);
        process(&proc, 30, 'S', 700);
        process(&proc, 40, 'Z', 900);
        // Gone, of another display, a PID started after the shell, and exited.
        instance(&dir, 1, "wayland-1", 10, Some(100));
        instance(&dir, 2, "wayland-2", 20, Some(500));
        instance(&dir, 3, "wayland-1", 30, Some(600));
        instance(&dir, 4, "wayland-1", 40, Some(900));
        // A live PID whose `.start` is missing, malformed or too long to read.
        for parent in 7..=9 {
            instance(&dir, parent, "wayland-1", 20, None);
        }
        std::fs::write(dir.join("dms-8.start"), "500").unwrap();
        std::fs::write(dir.join("dms-9.start"), "1 500 ".repeat(50)).unwrap();
        let none = socket(&session, &proc).unwrap_err();
        assert!(none.contains("no running DMS shell"), "{none}");
        instance(&dir, 5, "wayland-1\n", 20, Some(500));
        assert_eq!(
            socket(&session, &proc).unwrap(),
            dir.join("quickshell/by-pid/20/ipc.sock")
        );
        instance(&dir, 6, "wayland-1", 30, Some(700));
        let two = socket(&session, &proc).unwrap_err();
        assert!(two.contains("[20, 30]"), "{two}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Catches a shell missed because one side names the display by its path and the
    /// other by its name under the runtime directory.
    #[test]
    fn a_display_named_by_its_path_is_the_same_display() {
        let dir = crate::test_support::short_dir("dms-path");
        let proc = dir.join("proc");
        process(&proc, 20, 'S', 500);
        let socket_of = |display: &str| {
            let session = Session {
                runtime_dir: dir.clone(),
                wayland_display: display.to_owned(),
            };
            socket(&session, &proc)
        };
        let shell = Ok(dir.join("quickshell/by-pid/20/ipc.sock"));
        let path = dir.join("wayland-1");
        let path = path.to_str().unwrap();
        instance(&dir, 1, "wayland-1", 20, Some(500));
        assert_eq!(socket_of(path), shell);
        instance(&dir, 1, path, 20, Some(500));
        assert_eq!(socket_of("wayland-1"), shell);
        instance(&dir, 1, "/elsewhere/wayland-1", 20, Some(500));
        assert!(socket_of("wayland-1").is_err());
        instance(&dir, 1, "", 20, Some(500));
        assert!(socket_of("").is_err());
        assert!(socket_of(dir.to_str().unwrap()).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Catches a FIFO or a link in place of an instance file holding up or misleading the
    /// search.
    #[test]
    fn an_instance_file_is_read_only_when_it_is_a_small_regular_file() {
        let dir = crate::test_support::short_dir("dms-file");
        let fifo = dir.join("dms-7.session");
        rustix::fs::mknodat(
            rustix::fs::CWD,
            &fifo,
            FileType::Fifo,
            Mode::RUSR | Mode::WUSR,
            0,
        )
        .unwrap();
        assert_eq!(instance_file(&fifo), None);
        let real = dir.join("real");
        std::fs::write(&real, "wayland-1").unwrap();
        let link = dir.join("dms-8.session");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(instance_file(&link), None);
        assert_eq!(instance_file(&real).as_deref(), Some("wayland-1"));
        std::fs::write(&real, "x".repeat(300)).unwrap();
        assert_eq!(instance_file(&real), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn the_running_shell_says_whether_it_is_locked() {
        let dir = crate::test_support::short_dir("dms-call");
        let session = Session {
            runtime_dir: dir.clone(),
            wayland_display: "wayland-1".to_owned(),
        };
        let none = locked(&session).await.unwrap_err();
        assert!(none.contains("no running DMS shell"), "{none}");
        let me = std::process::id();
        let start = procs::stat(Path::new("/proc"), me).unwrap().start_time;
        instance(&dir, 1, "wayland-1", me, Some(start));
        let refused = locked(&session).await.unwrap_err();
        assert!(refused.contains("connect"), "{refused}");
        let locking = with(UNLOCKED, "shouldLock", Value::Bool(true));
        fake::shell(&session, Some(&locking));
        assert_eq!(locked(&session).await, Ok(true));
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Catches a read that never gives up on a shell whose connection the kernel accepted
    /// but whose QML thread never answers.
    #[tokio::test(start_paused = true)]
    async fn a_shell_that_never_answers_is_no_answer_within_the_deadline() {
        let dir = crate::test_support::short_dir("dms-silent");
        let session = Session {
            runtime_dir: dir.clone(),
            wayland_display: "wayland-1".to_owned(),
        };
        fake::shell(&session, None);
        let began = tokio::time::Instant::now();
        let error = locked(&session).await.unwrap_err();
        assert!(error.contains("didn't answer"), "{error}");
        assert_eq!(began.elapsed(), DEADLINE);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
