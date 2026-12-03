//! The only module that talks to Noctalia, through its IPC socket.
//!
//! Noctalia 5.2.1's client writes `<cwd>\x1e<command>`, shuts down its write half and
//! reads the reply until EOF (`src/ipc/ipc_client.cpp`). The service erases everything up
//! to the first `\x1e` before parsing (`src/ipc/ipc_service.cpp`). The server sends fixed
//! payloads, `status`, and `panel-open` or `panel-close` with an allowlisted panel, except
//! for the `noctalia` tool under `unrestricted`, which sends its arguments joined with
//! spaces as `noctalia msg` does (`src/ipc/cli.cpp`). Before each such call it reads
//! `--help` and, for `plugin`, `plugins list`, only to name the call in the audit log.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Serialize;
use serde_json::{Map, Value};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::net::UnixStream;

use crate::Env;
use crate::error::{ErrorName, ToolError, Unanswered};
use crate::policy::Panel;

const DEADLINE: Duration = Duration::from_secs(2);
/// How long a `noctalia` call waits for Noctalia's lists, which only name it in the audit
/// log, before it goes ahead without them.
const NAMING_DEADLINE: Duration = Duration::from_millis(300);
/// `/` as the caller's directory and the separator, before the command.
const CWD_PREFIX: &[u8] = b"/\x1e";
/// A `status` reply is a few hundred bytes; the `noctalia` tool's replies are cut here.
const MAX_REPLY: u64 = 64 * 1024;

/// Every command the server sends. Each is built from fixed words, so none can carry a
/// separator or a newline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Command {
    Status,
    PanelOpen(Panel),
    PanelClose(Panel),
    /// Noctalia's usage, with one line per command.
    Help,
    /// One line per plugin Noctalia knows, enabled or not.
    Plugins,
}

impl Command {
    fn payload(self) -> Vec<u8> {
        let command = match self {
            Self::Status => "status".to_owned(),
            Self::PanelOpen(panel) => format!("panel-open {}", panel.id()),
            Self::PanelClose(panel) => format!("panel-close {}", panel.id()),
            Self::Help => "--help".to_owned(),
            Self::Plugins => "plugins list".to_owned(),
        };
        [CWD_PREFIX, command.as_bytes()].concat()
    }
}

/// Noctalia's answer to a command from the `noctalia` tool: what `noctalia msg` prints.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Reply {
    pub(crate) reply: String,
    /// Whether the reply was longer than 64 KiB and cut there.
    pub(crate) truncated: bool,
}

/// What the audit log may say of a `noctalia` call beyond its argument sizes, all of it
/// from Noctalia's own lists: `args[0]` when Noctalia lists it as a command, with the
/// list's description of it, and for `plugin`, the plugin id `args[1]` names when
/// `plugins list` has it.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Named {
    pub(crate) command: Option<String>,
    pub(crate) description: Option<String>,
    pub(crate) plugin: Option<String>,
}

/// Whether Noctalia is installed and answering, for `status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Presence {
    Running,
    NotRunning,
    NotInstalled,
}

/// `$XDG_RUNTIME_DIR/noctalia-$WAYLAND_DISPLAY.sock`, where Noctalia listens.
pub(crate) fn socket(env: &Env) -> Option<PathBuf> {
    let display = env.wayland_display.as_deref()?.to_str()?;
    if display.contains('/') {
        return None;
    }
    Some(
        env.runtime_dir
            .as_deref()?
            .join(format!("noctalia-{display}.sock")),
    )
}

/// Noctalia's `status` reply, a JSON object with `barVisible`, `panelOpen`,
/// `activePanelId` and `locked`. Anything else, including no answer, means Noctalia
/// isn't usable: `noctalia_unavailable`, except an explicit `error:` reply, which keeps
/// Noctalia's text as an `upstream_error`.
pub(crate) async fn status(env: &Env) -> Result<Map<String, Value>, ToolError> {
    let socket = socket(env).ok_or_else(|| {
        unavailable("WAYLAND_DISPLAY or XDG_RUNTIME_DIR doesn't name a Noctalia socket")
    })?;
    status_at(&socket).await
}

/// The `status` reply of the Noctalia listening on `socket`, as `status` reads it.
pub(crate) async fn status_at(socket: &Path) -> Result<Map<String, Value>, ToolError> {
    let reply = tokio::time::timeout(DEADLINE, request(socket, Command::Status))
        .await
        .unwrap_or_else(|_| Err(format!("no reply within {DEADLINE:?}")))
        .map_err(|error| unavailable(format!("{}: {error}", socket.display())))?;
    if u64::try_from(reply.len()).unwrap_or(u64::MAX) > MAX_REPLY {
        return Err(unavailable(format!(
            "{}: the reply is longer than {MAX_REPLY} bytes",
            socket.display()
        )));
    }
    interpret(&reply)
}

/// `activePanelId` from a `status` reply: the open panel's id, or `None`. A reply without
/// it isn't the status this server knows.
pub(crate) fn active_panel(status: &Map<String, Value>) -> Result<Option<String>, ToolError> {
    match status.get("activePanelId") {
        Some(Value::Null) => Ok(None),
        Some(Value::String(panel)) => Ok(Some(panel.clone())),
        _ => Err(unavailable(format!(
            "Noctalia's status has no activePanelId string or null: {}",
            Value::Object(status.clone())
        ))),
    }
}

/// Sends `panel-open` or `panel-close` and requires Noctalia's `ok`. Noctalia carries the
/// command out before it replies (`PanelManager::registerIpc`), so a lost reply leaves the
/// panel's state unknown. `sending` is called as for `deliver`.
pub(crate) async fn change_panel(
    env: &Env,
    command: Command,
    sending: impl FnOnce() -> Result<(), ToolError>,
) -> Result<(), Unanswered> {
    acknowledged(&deliver(env, &command.payload(), sending).await?)
}

/// Sends `args` joined with spaces, as `noctalia msg` does, and returns Noctalia's reply.
/// A reply starting `error:`, which makes `noctalia msg` exit 1, is a refusal with
/// Noctalia's text. Noctalia carries a command out before it replies, so a lost reply
/// leaves its effect unknown. `sending` is called as for `deliver`.
pub(crate) async fn message(
    env: &Env,
    args: &[String],
    sending: impl FnOnce() -> Result<(), ToolError>,
) -> Result<Reply, Unanswered> {
    let mut reply = deliver(env, &payload(args), sending).await?;
    if reply.starts_with(b"error:") {
        let text = String::from_utf8_lossy(&reply);
        return Err(Unanswered::Refused(ToolError::new(
            ErrorName::UpstreamError,
            format!("Noctalia replied: {}", text.trim_end()),
        )));
    }
    let limit = usize::try_from(MAX_REPLY).unwrap_or(usize::MAX);
    let truncated = reply.len() > limit;
    reply.truncate(limit);
    Ok(Reply {
        reply: String::from_utf8_lossy(&reply).into_owned(),
        truncated,
    })
}

/// Names `args` from Noctalia's command list and, for `plugin`, its plugin list, both read
/// within `NAMING_DEADLINE`. Nothing is named from a list that isn't read in time.
pub(crate) async fn named(env: &Env, args: &[String]) -> Named {
    let Some(socket) = socket(env) else {
        return Named::default();
    };
    let plugin = args.first().is_some_and(|first| first == "plugin");
    let (help, plugins) = tokio::join!(listing(&socket, Command::Help), async {
        if plugin {
            listing(&socket, Command::Plugins).await
        } else {
            None
        }
    });
    help.map_or_else(Named::default, |help| name(&help, plugins.as_deref(), args))
}

/// One of Noctalia's lists, or `None` when it doesn't answer within `NAMING_DEADLINE` or
/// answers with an error, a reply cut at `MAX_REPLY` or text that isn't UTF-8.
async fn listing(socket: &Path, command: Command) -> Option<String> {
    let reply = tokio::time::timeout(NAMING_DEADLINE, request(socket, command))
        .await
        .ok()?
        .ok()?;
    if u64::try_from(reply.len()).unwrap_or(u64::MAX) > MAX_REPLY || reply.starts_with(b"error:") {
        return None;
    }
    String::from_utf8(reply).ok()
}

/// Whether Noctalia lists this project's plugin as enabled, read within
/// `NAMING_DEADLINE`; not when Noctalia doesn't answer in time.
pub(crate) async fn plugin_enabled(env: &Env) -> bool {
    let Some(socket) = socket(env) else {
        return false;
    };
    listing(&socket, Command::Plugins)
        .await
        .is_some_and(|list| lists_enabled(&list, PLUGIN))
}

/// The Noctalia plugin this project ships.
const PLUGIN: &str = "ayagmar/niri-computer-use";

/// Whether a `plugins list` reply lists `plugin` as enabled.
fn lists_enabled(list: &str, plugin: &str) -> bool {
    list.lines().any(|line| {
        let mut words = line.split(' ');
        words.next() == Some(plugin) && words.any(|word| word == "enabled")
    })
}

/// Names `args` from a `--help` reply and, for `plugin`, a `plugins list` reply. Only
/// exact matches with the lists' entries are named, so nothing else from `args` is.
fn name(help: &str, plugins: Option<&str>, args: &[String]) -> Named {
    let Some((command, description)) = args
        .first()
        .and_then(|first| commands(help).find(|(name, _)| name == first))
    else {
        return Named::default();
    };
    let plugin = args
        .get(1)
        .filter(|_| command == "plugin")
        .map(|target| target.split_once(':').map_or(target.as_str(), |(id, _)| id))
        .filter(|id| plugins.is_some_and(|list| plugin_ids(list).any(|listed| listed == *id)));
    Named {
        command: Some(command.to_owned()),
        description: (!description.is_empty()).then(|| description.to_owned()),
        plugin: plugin.map(str::to_owned),
    }
}

/// The commands a `--help` reply lists, each with its description: the lines after
/// `Commands:` up to a blank one, each `  <name> <usage…>` and, past the first two spaces
/// or more, the description. The longest signature is padded with exactly two.
fn commands(help: &str) -> impl Iterator<Item = (&str, &str)> {
    help.lines()
        .skip_while(|line| *line != "Commands:")
        .skip(1)
        .take_while(|line| !line.is_empty())
        .filter_map(|line| {
            let entry = line.strip_prefix("  ")?;
            let (signature, description) = entry.split_once("  ").unwrap_or((entry, ""));
            let name = signature.split(' ').next().unwrap_or_default();
            (!name.is_empty()).then_some((name, description.trim()))
        })
}

/// The plugin ids a `plugins list` reply lists, each line's first word, such as
/// `ayagmar/obs-control`.
fn plugin_ids(list: &str) -> impl Iterator<Item = &str> {
    list.lines()
        .filter_map(|line| line.split(' ').next())
        .filter(|id| id.contains('/'))
}

/// Refuses the `noctalia` tool's `args` unless there are 1 to 64 of them and none holds
/// `\x1e`, after which Noctalia would read the rest as the whole command, or a line break.
pub(crate) fn check_args(args: &[String]) -> Result<(), String> {
    if !(1..=64).contains(&args.len()) {
        return Err("`args` must have 1 to 64 items".to_owned());
    }
    if let Some(index) = args
        .iter()
        .position(|arg| arg.contains(['\x1e', '\n', '\r']))
    {
        return Err(format!(
            "`args[{index}]` holds a record separator (U+001E) or a line break, which Noctalia would read as part of its message's framing; nothing was sent"
        ));
    }
    Ok(())
}

fn payload(args: &[String]) -> Vec<u8> {
    [CWD_PREFIX, args.join(" ").as_bytes()].concat()
}

/// Sends `payload` to Noctalia within the deadline and returns up to one byte more than
/// `MAX_REPLY` of its reply. `sending` is called once connected, right before the payload
/// is written, and its error refuses the command with nothing written.
async fn deliver(
    env: &Env,
    payload: &[u8],
    sending: impl FnOnce() -> Result<(), ToolError>,
) -> Result<Vec<u8>, Unanswered> {
    let socket = socket(env).ok_or_else(|| {
        Unanswered::Refused(unavailable(
            "WAYLAND_DISPLAY or XDG_RUNTIME_DIR doesn't name a Noctalia socket",
        ))
    })?;
    let lost = |error: String| ToolError::new(ErrorName::UpstreamError, error);
    let reply = tokio::time::timeout(DEADLINE, async {
        let stream = UnixStream::connect(&socket).await.map_err(|error| {
            Unanswered::Refused(unavailable(format!(
                "{}: connect: {error}",
                socket.display()
            )))
        })?;
        sending().map_err(Unanswered::Refused)?;
        exchange(stream, payload)
            .await
            .map_err(|error| Unanswered::Lost(lost(format!("{}: {error}", socket.display()))))
    })
    .await
    .map_err(|_| Unanswered::Lost(lost(format!("no reply from Noctalia within {DEADLINE:?}"))))??;
    Ok(reply)
}

fn acknowledged(reply: &[u8]) -> Result<(), Unanswered> {
    let text = String::from_utf8_lossy(reply);
    if text == "ok\n" {
        return Ok(());
    }
    let detail = if text.is_empty() {
        "Noctalia closed the connection without a reply".to_owned()
    } else {
        format!("Noctalia replied: {}", text.trim_end())
    };
    let error = ToolError::new(ErrorName::UpstreamError, detail);
    if text.starts_with("error:") {
        return Err(Unanswered::Refused(error));
    }
    Err(Unanswered::Lost(error))
}

async fn request(socket: &Path, command: Command) -> Result<Vec<u8>, String> {
    let stream = UnixStream::connect(socket)
        .await
        .map_err(|error| format!("connect: {error}"))?;
    exchange(stream, &command.payload()).await
}

/// Writes the whole payload, shuts down the write half, and reads until EOF or one byte
/// more than `MAX_REPLY`, so the caller can tell a reply that is too long.
async fn exchange(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    payload: &[u8],
) -> Result<Vec<u8>, String> {
    stream
        .write_all(payload)
        .await
        .map_err(|error| format!("write: {error}"))?;
    stream
        .shutdown()
        .await
        .map_err(|error| format!("shut down the write half: {error}"))?;
    let mut reply = Vec::new();
    (&mut stream)
        .take(MAX_REPLY + 1)
        .read_to_end(&mut reply)
        .await
        .map_err(|error| format!("read: {error}"))?;
    Ok(reply)
}

fn interpret(reply: &[u8]) -> Result<Map<String, Value>, ToolError> {
    let text = String::from_utf8_lossy(reply);
    if let Some(message) = text.strip_prefix("error:") {
        return Err(ToolError::new(
            ErrorName::UpstreamError,
            format!("Noctalia replied: error:{}", message.trim_end()),
        ));
    }
    if text.trim().is_empty() {
        return Err(unavailable(
            "Noctalia closed the connection without a reply",
        ));
    }
    if let Ok(Value::Object(status)) = serde_json::from_str(&text) {
        return Ok(status);
    }
    Err(unavailable(format!(
        "Noctalia's status reply isn't a JSON object: {}",
        text.trim_end()
    )))
}

fn unavailable(detail: impl Into<String>) -> ToolError {
    ToolError::new(ErrorName::NoctaliaUnavailable, detail)
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use tokio::io::duplex;

    use super::*;

    #[test]
    fn the_socket_follows_noctalias_naming() {
        let env = |display: &str| Env {
            runtime_dir: Some(PathBuf::from("/run/user/1000")),
            wayland_display: Some(OsString::from(display)),
            ..Env::default()
        };
        assert_eq!(
            socket(&env("wayland-1")),
            Some(PathBuf::from("/run/user/1000/noctalia-wayland-1.sock"))
        );
        assert_eq!(socket(&env("/run/user/1000/wayland-1")), None);
        assert_eq!(socket(&Env::default()), None);
    }

    #[tokio::test]
    async fn sends_the_fixed_status_payload_then_reads_to_eof() {
        let (client, mut noctalia) = duplex(4096);
        let fake = tokio::spawn(async move {
            let mut request = Vec::new();
            // Reading to EOF proves the client shut down its write half.
            noctalia.read_to_end(&mut request).await.unwrap();
            noctalia.write_all(b"{\"locked\":false}").await.unwrap();
            request
        });
        assert_eq!(
            exchange(client, &Command::Status.payload()).await.unwrap(),
            b"{\"locked\":false}"
        );
        assert_eq!(fake.await.unwrap(), b"/\x1estatus");
    }

    #[test]
    fn every_payload_is_one_fixed_command_after_the_separator() {
        assert_eq!(
            Command::PanelOpen(Panel::ControlCenter).payload(),
            b"/\x1epanel-open control-center"
        );
        assert_eq!(
            Command::PanelClose(Panel::TrayDrawer).payload(),
            b"/\x1epanel-close tray-drawer"
        );
        let panels = [Panel::ControlCenter, Panel::Wallpaper, Panel::TrayDrawer];
        let commands = panels
            .into_iter()
            .flat_map(|panel| [Command::PanelOpen(panel), Command::PanelClose(panel)])
            .chain([Command::Status, Command::Help, Command::Plugins]);
        for command in commands {
            let payload = command.payload();
            let rest = payload.strip_prefix(b"/\x1e").unwrap();
            assert!(
                !rest
                    .iter()
                    .any(|byte| matches!(byte, b'\x1e' | b'\n' | b'\r')),
                "{command:?}"
            );
        }
    }

    #[test]
    fn a_message_is_its_arguments_joined_as_noctalia_msg_joins_them() {
        let args = [
            "plugin",
            "ayagmar/obs-control:controller",
            "all",
            "toggle-record",
        ]
        .map(str::to_owned);
        assert_eq!(
            payload(&args),
            b"/\x1eplugin ayagmar/obs-control:controller all toggle-record"
        );
    }

    #[tokio::test]
    async fn a_message_returns_the_reply_cut_at_the_limit_or_noctalias_error() {
        let (env, listener) = fake_socket("message");
        let answers = vec![
            b"ok\n".to_vec(),
            vec![b'x'; 70_000],
            b"error: unknown command \"x\"\n".to_vec(),
        ];
        tokio::spawn(answer_each(listener, answers));
        let args = ["x".to_owned()];
        assert_eq!(
            message(&env, &args, || Ok(())).await.unwrap(),
            Reply {
                reply: "ok\n".to_owned(),
                truncated: false
            }
        );
        let long = message(&env, &args, || Ok(())).await.unwrap();
        assert_eq!((long.reply.len(), long.truncated), (64 * 1024, true));
        let Err(Unanswered::Refused(error)) = message(&env, &args, || Ok(())).await else {
            panic!("an error: reply is a refusal");
        };
        assert_eq!(
            error.detail,
            "Noctalia replied: error: unknown command \"x\""
        );
        std::fs::remove_dir_all(env.runtime_dir.unwrap()).unwrap();
    }

    /// Answers one connection with each answer in turn.
    async fn answer_each(listener: tokio::net::UnixListener, answers: Vec<Vec<u8>>) {
        for answer in answers {
            let (mut connection, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            connection.read_to_end(&mut request).await.unwrap();
            connection.write_all(&answer).await.unwrap();
        }
    }

    /// An environment whose Noctalia socket is a listener of the test's own.
    fn fake_socket(name: &str) -> (Env, tokio::net::UnixListener) {
        let env = Env {
            runtime_dir: Some(crate::test_support::fresh_dir(name)),
            wayland_display: Some(OsString::from("wayland-1")),
            ..Env::default()
        };
        let path = socket(&env).unwrap();
        (env, tokio::net::UnixListener::bind(path).unwrap())
    }

    /// The start, some lines and the end of Noctalia 5.3.0's `--help` reply.
    const HELP: &str = "Usage: noctalia msg <command> [args]

Commands:
  annotate [path]                                                     Draw on the screen over running apps, or annotate an image file; press F or the Freeze button to capture the background
  caffeine-toggle                                                     Toggle caffeine (idle inhibitor)
  clipboard-copy <text>                                               Copy text to the clipboard
  plugin <author/plugin:entry> <target[:bar-name]> <event> [payload]  Dispatch an event to a plugin entry
  workspace-alert-status                                              Print workspace alerts
";

    /// Lines of Noctalia 5.3.0's `plugins list` reply.
    const PLUGINS: &str =
        "ayagmar/niri-computer-use [local] 0.1.0 enabled requires niri-computer-use
ayagmar/obs-control [community] 1.0.0 enabled
noctalia/timer [official] 1.5.0 disabled
";

    fn args(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| (*arg).to_owned()).collect()
    }

    #[test]
    fn reads_each_command_and_its_description_from_noctalias_help() {
        let listed: Vec<_> = commands(HELP).collect();
        assert_eq!(listed.len(), 5);
        assert_eq!(
            listed[1],
            ("caffeine-toggle", "Toggle caffeine (idle inhibitor)")
        );
        assert_eq!(listed[2], ("clipboard-copy", "Copy text to the clipboard"));
        // Two spaces part the longest usage from its description.
        assert_eq!(listed[3], ("plugin", "Dispatch an event to a plugin entry"));
        assert_eq!(commands("Usage: noctalia msg\n").count(), 0);
        // A longest signature without arguments, and a description with two spaces in it.
        let bare =
            "Commands:\n  bluetooth-status  Print  Bluetooth state\n  bar-show [bar]    Show\n";
        assert_eq!(
            commands(bare).collect::<Vec<_>>(),
            [
                ("bluetooth-status", "Print  Bluetooth state"),
                ("bar-show", "Show")
            ]
        );
        assert!(lists_enabled(PLUGINS, PLUGIN));
        assert!(!lists_enabled(PLUGINS, "noctalia/timer"));
        assert!(!lists_enabled(PLUGINS, "ayagmar/niri"));
        assert_eq!(
            plugin_ids(PLUGINS).collect::<Vec<_>>(),
            [
                "ayagmar/niri-computer-use",
                "ayagmar/obs-control",
                "noctalia/timer"
            ]
        );
    }

    #[test]
    fn names_only_a_listed_command_and_a_listed_plugin() {
        assert_eq!(
            name(HELP, None, &args(&["caffeine-toggle"])),
            Named {
                command: Some("caffeine-toggle".to_owned()),
                description: Some("Toggle caffeine (idle inhibitor)".to_owned()),
                plugin: None,
            }
        );
        let plugin = args(&[
            "plugin",
            "ayagmar/obs-control:controller",
            "all",
            "toggle-record",
        ]);
        let named = name(HELP, Some(PLUGINS), &plugin);
        assert_eq!(named.command.as_deref(), Some("plugin"));
        assert_eq!(named.plugin.as_deref(), Some("ayagmar/obs-control"));
        // An unlisted plugin, or no plugin list, names the command alone.
        for (list, target) in [
            (Some(PLUGINS), "someone/secret:entry"),
            (Some(PLUGINS), "ayagmar/obs:entry"),
            (None, "ayagmar/obs-control:controller"),
        ] {
            let unlisted = name(HELP, list, &args(&["plugin", target, "all", "go"]));
            assert_eq!(
                (unlisted.command.as_deref(), unlisted.plugin),
                (Some("plugin"), None)
            );
        }
        // Not a command, a word of one, a command in another case, or a plugin id
        // outside `plugin`.
        for unknown in [
            args(&["secret"]),
            args(&["caffeine"]),
            args(&["Caffeine-Toggle"]),
            args(&["clipboard-copy secret"]),
            args(&["Commands:"]),
            args(&[]),
        ] {
            assert_eq!(
                name(HELP, Some(PLUGINS), &unknown),
                Named::default(),
                "{unknown:?}"
            );
        }
        let elsewhere = name(
            HELP,
            Some(PLUGINS),
            &args(&["clipboard-copy", "ayagmar/obs-control"]),
        );
        assert_eq!(elsewhere.plugin, None);
    }

    #[tokio::test]
    async fn names_a_call_from_the_lists_noctalia_sends_and_nothing_without_them() {
        let (env, listener) = fake_socket("named");
        let fake = tokio::spawn(answer_lists(listener));
        assert_eq!(
            named(&env, &args(&["caffeine-toggle"]))
                .await
                .command
                .as_deref(),
            Some("caffeine-toggle")
        );
        let plugin = args(&["plugin", "noctalia/timer:main", "all", "go"]);
        assert_eq!(
            named(&env, &plugin).await.plugin.as_deref(),
            Some("noctalia/timer")
        );
        assert_eq!(
            named(&env, &args(&["caffeine-toggle"])).await,
            Named::default()
        );
        fake.await.unwrap();
        // Nothing listens now.
        assert_eq!(
            named(&env, &args(&["caffeine-toggle"])).await,
            Named::default()
        );
        std::fs::remove_dir_all(env.runtime_dir.unwrap()).unwrap();
    }

    /// Answers `--help` and `plugins list` for two calls, then an error for the third.
    async fn answer_lists(listener: tokio::net::UnixListener) {
        for answered in 0..4 {
            let (mut connection, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            connection.read_to_end(&mut request).await.unwrap();
            let answer = match (answered, &request[..]) {
                (3, _) => "error: unknown command\n",
                (_, b"/\x1e--help") => HELP,
                (_, b"/\x1eplugins list") => PLUGINS,
                (_, other) => panic!("{other:?}"),
            };
            connection.write_all(answer.as_bytes()).await.unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_noctalia_that_doesnt_answer_names_nothing_within_the_deadline() {
        let (env, listener) = fake_socket("named-silent");
        let silent = tokio::spawn(async move {
            let (connection, _) = listener.accept().await.unwrap();
            std::future::pending::<()>().await;
            drop(connection);
        });
        let started = tokio::time::Instant::now();
        assert_eq!(
            named(&env, &args(&["caffeine-toggle"])).await,
            Named::default()
        );
        assert_eq!(started.elapsed(), NAMING_DEADLINE);
        silent.abort();
        std::fs::remove_dir_all(env.runtime_dir.unwrap()).unwrap();
    }

    #[test]
    fn a_panel_change_needs_noctalias_ok() {
        assert_eq!(acknowledged(b"ok\n"), Ok(()));
        // Noctalia names the panels it has when it doesn't know one.
        let Err(Unanswered::Refused(error)) =
            acknowledged(b"error: unknown panel \"x\" (available: a, b)\n")
        else {
            panic!("an error reply is a refusal");
        };
        assert_eq!(
            error.detail,
            "Noctalia replied: error: unknown panel \"x\" (available: a, b)"
        );
        // Something that is neither may have followed the change.
        for odd in [&b""[..], b"ok", b"{}"] {
            assert!(
                matches!(acknowledged(odd), Err(Unanswered::Lost(_))),
                "{odd:?}"
            );
        }
    }

    #[test]
    fn the_active_panel_is_an_id_or_null() {
        let status = |active: Value| {
            let mut status = Map::new();
            status.insert("activePanelId".to_owned(), active);
            status
        };
        assert_eq!(
            active_panel(&status(Value::from("wallpaper"))),
            Ok(Some("wallpaper".to_owned()))
        );
        assert_eq!(active_panel(&status(Value::Null)), Ok(None));
        for bad in [status(Value::Bool(false)), Map::new()] {
            assert_eq!(
                active_panel(&bad).unwrap_err().name,
                ErrorName::NoctaliaUnavailable
            );
        }
    }

    #[test]
    fn replies_are_a_status_object_an_error_or_unavailable() {
        let status = interpret(b"{\"barVisible\":true,\"locked\":false}").unwrap();
        assert_eq!(status.get("locked"), Some(&Value::Bool(false)));
        assert_eq!(
            interpret(b"error: unknown command\n").unwrap_err(),
            ToolError::new(
                ErrorName::UpstreamError,
                "Noctalia replied: error: unknown command"
            )
        );
        for bad in [&b""[..], b"[]", b"ok\n", b"{"] {
            assert_eq!(
                interpret(bad).unwrap_err().name,
                ErrorName::NoctaliaUnavailable
            );
        }
    }

    #[tokio::test]
    async fn a_missing_socket_is_unavailable() {
        // In `/tmp` whatever `TMPDIR` says, so the path fits the limit on Unix socket paths
        // and connecting fails because nothing is there.
        let env = Env {
            runtime_dir: Some(Path::new("/tmp").join(format!(
                "niri-computer-use-no-noctalia-{}",
                std::process::id()
            ))),
            wayland_display: Some(OsString::from("wayland-1")),
            ..Env::default()
        };
        let error = status(&env).await.unwrap_err();
        assert_eq!(error.name, ErrorName::NoctaliaUnavailable);
        assert!(error.detail.contains("connect:"), "{error:?}");
        assert!(error.detail.contains("No such file"), "{error:?}");
    }
}
