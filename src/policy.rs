//! The policy file, `$XDG_CONFIG_HOME/niri-computer-use/policy.toml`, and the decisions it
//! feeds: launch presets, the app deny list, where screenshots may be saved, whether a
//! server may take the lease and whether the user must allow it first, which niri actions
//! need `unrestricted = true`, and which output setups the pointer tools may run on. Also
//! the Noctalia panels `shell_panel` may open, which no file changes.
//! Everything here is pure; the caller reads the file. The preset rules catch common
//! mistakes. They are a guardrail, not a boundary: a wrapper script or a symlink with
//! another name gets past any list.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use niri_ipc::{Action, Output, Transform};
use serde::{Deserialize, Serialize};

use crate::control::LockState;
use crate::error::{CallError, ErrorName, ToolError};
use crate::niri::events::StreamState;
use crate::niri::version::Compat;

/// Programs that run whatever command they are given, so no preset may start them.
const COMMAND_RUNNERS: [&str; 50] = [
    "sh",
    "bash",
    "zsh",
    "fish",
    "dash",
    "ksh",
    "mksh",
    "tcsh",
    "csh",
    "nu",
    "elvish",
    "xonsh",
    "env",
    "sudo",
    "doas",
    "pkexec",
    "su",
    "run0",
    "setsid",
    "nohup",
    "systemd-run",
    "timeout",
    "xargs",
    "nice",
    "python",
    "python3",
    "perl",
    "ruby",
    "node",
    "lua",
    "busybox",
    "toybox",
    "uwsm",
    "distrobox",
    "toolbox",
    "tmux",
    "screen",
    "bwrap",
    "firejail",
    "unshare",
    "chroot",
    "ssh",
    "flatpak-spawn",
    "nix",
    "nix-shell",
    "strace",
    "gdb",
    "script",
    "docker",
    "podman",
];

/// Terminals run their trailing arguments as a command, so a preset may start one only
/// without arguments.
const TERMINALS: [&str; 17] = [
    "foot",
    "footclient",
    "alacritty",
    "kitty",
    "wezterm",
    "ghostty",
    "gnome-terminal",
    "kgx",
    "konsole",
    "xterm",
    "uxterm",
    "urxvt",
    "st",
    "terminator",
    "tilix",
    "xfce4-terminal",
    "rio",
];

/// The parsed file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Policy {
    /// Input tools refuse while the focused window has one of these `app_id`s.
    #[serde(default)]
    pub(crate) deny_input_app_ids: Vec<String>,
    #[serde(default, rename = "preset")]
    pub(crate) presets: Vec<Preset>,
    /// Where `screenshot` saves files: an absolute path or one under `~/`, or `""` to save
    /// nothing. Without it, `DEFAULT_CAPTURE_DIR`.
    #[serde(default)]
    pub(crate) capture_dir: Option<String>,
    /// Lets `niri_action` send the gated actions, such as `Spawn`. Off unless the user
    /// turns it on.
    #[serde(default)]
    pub(crate) unrestricted: bool,
    /// Asks the user on the desktop to allow each `acquire_desktop` before the lease is
    /// granted. Off unless the user turns it on.
    #[serde(default)]
    pub(crate) confirm_lease: bool,
    /// `false` serves this client standalone rather than through the instance's shared
    /// engine, and `"required"` only through it; unset or `true`, it is shared.
    #[serde(default)]
    pub(crate) shared: Sharing,
    /// Which tools to list: `observe`, `act` or `full`.
    #[serde(default)]
    pub(crate) tools: Profile,
    /// `false` keeps the server from turning the session's accessibility on when a
    /// window's app isn't on the accessibility bus; unset, it may.
    #[serde(default)]
    pub(crate) turn_on_accessibility: Option<bool>,
    /// Lets `launch` also start an installed desktop entry by its id, under the preset
    /// rules. Off unless the user turns it on.
    #[serde(default)]
    pub(crate) launch_desktop_entries: bool,
    /// `false` keeps the server from putting a notification on the desktop when an agent
    /// takes the lease; unset, it does.
    #[serde(default)]
    pub(crate) notify_on_lease: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Preset {
    /// What `launch` takes.
    pub(crate) name: String,
    /// Fixed; without `unrestricted`, no shells, interpreters or terminals with arguments.
    pub(crate) argv: Vec<String>,
    /// For observing the launched window and for `reuse`.
    pub(crate) app_id: String,
    /// Variables added to the app's environment; only with `unrestricted`.
    #[serde(default)]
    pub(crate) env: BTreeMap<String, String>,
}

/// What `launch` starts: a fixed command, and the `app_id`s its windows may have.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Launchable {
    pub(crate) command: Vec<String>,
    pub(crate) app_ids: Vec<String>,
}

impl Preset {
    pub(crate) fn launchable(&self) -> Launchable {
        Launchable {
            command: self.command(),
            app_ids: vec![self.app_id.clone()],
        }
    }

    /// What niri spawns. niri's `Spawn` takes no environment, so variables go through
    /// `env`, which niri finds on its `PATH`.
    pub(crate) fn command(&self) -> Vec<String> {
        if self.env.is_empty() {
            return self.argv.clone();
        }
        let assignments = self
            .env
            .iter()
            .map(|(name, value)| format!("{name}={value}"));
        ["env".to_owned(), "--".to_owned()]
            .into_iter()
            .chain(assignments)
            .chain(self.argv.iter().cloned())
            .collect()
    }
}

/// The file's state, as loaded once at startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Loaded {
    /// No file: no presets and an empty deny list, which is valid.
    Missing,
    Valid(Policy),
    /// Action tools refuse with `read_only` until the file is fixed and the server
    /// restarted.
    Invalid(String),
}

/// What `status` reports about the policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct PolicyStatus {
    state: &'static str,
    presets: usize,
    /// What `launch` takes.
    preset_names: Vec<String>,
    denied_app_ids: usize,
    /// Whether the server may turn the session's accessibility on.
    turn_on_accessibility: bool,
    /// Whether `launch` also takes an installed desktop entry's id.
    launch_desktop_entries: bool,
    /// Whether a granted lease puts a notification on the desktop.
    notify_on_lease: bool,
    /// Where `screenshot`'s `save_path` writes, as written; null when saving is off.
    capture_dir: Option<String>,
    /// Whether the file chose `capture_dir`, an empty one included, or the default
    /// applies; null while the file is invalid.
    capture_dir_source: Option<CaptureSource>,
    error: Option<String>,
}

/// Where `screenshot` saves when the policy file sets no `capture_dir`, as the user would
/// write it in the file.
pub(crate) const DEFAULT_CAPTURE_DIR: &str = "~/Pictures/niri-computer-use";

/// Where the capture directory in use comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum CaptureSource {
    Policy,
    Default,
}

/// What reading the policy file gave, before it is checked: what a session brings. A
/// bridge sends it to the engine in its hello.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Source {
    /// Neither `XDG_CONFIG_HOME` nor `HOME` is set, so there is no directory to look in.
    NoConfigDir,
    Missing,
    Unreadable {
        path: PathBuf,
        error: String,
    },
    Text {
        path: PathBuf,
        text: String,
    },
}

impl Source {
    /// Reads `<config_dir>/niri-computer-use/policy.toml` now.
    pub(crate) fn read(config_dir: Option<&Path>) -> Self {
        let Some(dir) = config_dir else {
            return Self::NoConfigDir;
        };
        let path = dir.join("niri-computer-use").join("policy.toml");
        match std::fs::read_to_string(&path) {
            Ok(text) => Self::Text { path, text },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Self::Missing,
            Err(error) => Self::Unreadable {
                path,
                error: error.to_string(),
            },
        }
    }
}

impl Loaded {
    /// Checks the file `source` read. No directory to look in counts as invalid, because
    /// a file might exist. `unrestricted_env` is the session's variable turning
    /// `unrestricted` on, which lifts the preset rules as the file's own key does.
    pub(crate) fn from_source(source: &Source, unrestricted_env: bool) -> Self {
        match source {
            Source::NoConfigDir => {
                Self::Invalid("neither XDG_CONFIG_HOME nor HOME is set".to_owned())
            }
            Source::Missing => Self::Missing,
            Source::Unreadable { path, error } => {
                Self::Invalid(format!("read {}: {error}", path.display()))
            }
            Source::Text { path, text } => parse(text, unrestricted_env).map_or_else(
                |error| Self::Invalid(format!("{}: {error}", path.display())),
                Self::Valid,
            ),
        }
    }

    /// The preset `launch` names, or `unknown_preset`.
    pub(crate) fn preset(&self, name: &str) -> Result<&Preset, ToolError> {
        let presets = match self {
            Self::Valid(policy) => policy.presets.as_slice(),
            Self::Missing | Self::Invalid(_) => &[],
        };
        presets
            .iter()
            .find(|preset| preset.name == name)
            .ok_or_else(|| {
                let names: Vec<&str> = presets.iter().map(|preset| preset.name.as_str()).collect();
                ToolError::new(
                    ErrorName::UnknownPreset,
                    format!("no preset named {name:?}; the policy file has {names:?}"),
                )
            })
    }

    /// Whether the file turns `unrestricted` on. A missing or invalid file doesn't.
    pub(crate) const fn unrestricted(&self) -> bool {
        match self {
            Self::Valid(policy) => policy.unrestricted,
            Self::Missing | Self::Invalid(_) => false,
        }
    }

    /// Whether the file turns `launch_desktop_entries` on. A missing or invalid file
    /// doesn't.
    pub(crate) const fn launch_desktop_entries(&self) -> bool {
        match self {
            Self::Valid(policy) => policy.launch_desktop_entries,
            Self::Missing | Self::Invalid(_) => false,
        }
    }

    /// Whether a granted lease puts a notification on the desktop: unless the file says
    /// `notify_on_lease = false`. A missing or invalid file leaves it on.
    pub(crate) const fn notify_on_lease(&self) -> bool {
        match self {
            Self::Valid(Policy {
                notify_on_lease: Some(false),
                ..
            }) => false,
            Self::Valid(_) | Self::Missing | Self::Invalid(_) => true,
        }
    }

    /// Whether the file turns `confirm_lease` on. A missing or invalid file doesn't.
    pub(crate) const fn confirm_lease(&self) -> bool {
        match self {
            Self::Valid(policy) => policy.confirm_lease,
            Self::Missing | Self::Invalid(_) => false,
        }
    }

    /// The file's `shared`; `on` when the file is missing, and when it is invalid, unless
    /// `source`, the text it was read from, is TOML whose own `shared` says `"required"`: a
    /// mistake elsewhere in the file mustn't drop the requirement.
    pub(crate) fn shared(&self, source: &Source) -> Sharing {
        match (self, source) {
            (Self::Valid(policy), _) => policy.shared,
            (Self::Invalid(_), Source::Text { text, .. }) if requires_shared(text) => {
                Sharing::Required
            }
            (Self::Missing | Self::Invalid(_), _) => Sharing::On,
        }
    }

    /// The profile the file names; `full` when it names none or is missing or invalid.
    pub(crate) const fn tools(&self) -> Profile {
        match self {
            Self::Valid(policy) => policy.tools,
            Self::Missing | Self::Invalid(_) => Profile::Full,
        }
    }

    pub(crate) fn status(&self) -> PolicyStatus {
        let (state, policy, error) = match self {
            Self::Missing => ("missing", None, None),
            Self::Valid(policy) => ("loaded", Some(policy), None),
            Self::Invalid(error) => ("invalid", None, Some(error.clone())),
        };
        PolicyStatus {
            state,
            presets: policy.map_or(0, |policy| policy.presets.len()),
            preset_names: policy.map_or_else(Vec::new, |policy| {
                policy
                    .presets
                    .iter()
                    .map(|preset| preset.name.clone())
                    .collect()
            }),
            denied_app_ids: policy.map_or(0, |policy| policy.deny_input_app_ids.len()),
            turn_on_accessibility: off_bus(self, false, false) == OffBus::Listen,
            launch_desktop_entries: self.launch_desktop_entries(),
            notify_on_lease: self.notify_on_lease(),
            capture_dir: self.capture_dir().ok().map(|(dir, _)| dir.to_owned()),
            capture_dir_source: match (self, self.capture_dir()) {
                (_, Ok((_, source))) => Some(source),
                (Self::Valid(_), Err(_)) => Some(CaptureSource::Policy),
                (Self::Missing | Self::Invalid(_), Err(_)) => None,
            },
            error,
        }
    }

    /// The capture directory as written, and where it comes from: the file's, or the
    /// default when the file sets none or is missing. Saving is off, for the reason
    /// returned, when the file sets it to `""` or is invalid, since an invalid file might
    /// have turned saving off.
    fn capture_dir(&self) -> Result<(&str, CaptureSource), &'static str> {
        match self {
            Self::Missing
            | Self::Valid(Policy {
                capture_dir: None, ..
            }) => Ok((DEFAULT_CAPTURE_DIR, CaptureSource::Default)),
            Self::Valid(Policy {
                capture_dir: Some(dir),
                ..
            }) if dir.is_empty() => {
                Err("saving screenshots is off: the policy file sets capture_dir = \"\"")
            }
            Self::Valid(Policy {
                capture_dir: Some(dir),
                ..
            }) => Ok((dir, CaptureSource::Policy)),
            Self::Invalid(_) => Err(
                "saving screenshots is off while the policy file is invalid; see status.policy.error",
            ),
        }
    }

    /// Where `screenshot` saves `save_path`, with `~/` resolved against `home`, the
    /// session's: `save_not_enabled` while saving is off, an argument mistake for a path
    /// that breaks the rules.
    pub(crate) fn save_target(
        &self,
        home: Option<&Path>,
        save_path: &str,
    ) -> Result<SaveTarget, CallError> {
        let not_enabled = |detail: &str| ToolError::new(ErrorName::SaveNotEnabled, detail);
        let (dir, _) = self.capture_dir().map_err(not_enabled)?;
        let dir = match dir.strip_prefix("~/") {
            Some(rest) => home
                .ok_or_else(|| not_enabled("capture_dir starts with ~/ but HOME is not set"))?
                .join(rest),
            None => PathBuf::from(dir),
        };
        let path = SavePath::parse(save_path).map_err(CallError::InvalidArguments)?;
        Ok(SaveTarget { dir, path })
    }
}

/// Where a screenshot is saved: the capture directory, and a path checked to stay in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SaveTarget {
    pub(crate) dir: PathBuf,
    pub(crate) path: SavePath,
}

/// A `save_path` that follows the rules: relative, made only of plain names, naming a
/// `.png` file. Symlinks are for the writer to refuse, since only the filesystem knows them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SavePath {
    /// The subdirectories, outermost first, which must already exist.
    pub(crate) dirs: Vec<String>,
    pub(crate) file: String,
}

impl SavePath {
    pub(crate) fn parse(text: &str) -> Result<Self, String> {
        if text.starts_with('/') {
            return Err(format!(
                "save_path {text:?} must be relative to capture_dir"
            ));
        }
        let mut names: Vec<String> = Vec::new();
        for name in text.split('/') {
            if name.is_empty() || name == "." || name == ".." || name.contains('\0') {
                return Err(format!(
                    "save_path {text:?} must be plain names joined by /, without ., .. or empty parts"
                ));
            }
            names.push(name.to_owned());
        }
        let file = names.pop().unwrap_or_default();
        let png = Path::new(&file)
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("png"));
        if !png {
            return Err(format!("save_path {text:?} must name a .png file"));
        }
        Ok(Self { dirs: names, file })
    }
}

/// Parses the file and checks every preset, by the looser rules when the file or the
/// environment (`unrestricted_env`) turns `unrestricted` on.
pub(crate) fn parse(text: &str, unrestricted_env: bool) -> Result<Policy, String> {
    let policy: Policy = toml::from_str(text).map_err(|error| error.to_string())?;
    if let Some(dir) = &policy.capture_dir
        && !dir.is_empty()
        && !Path::new(dir).is_absolute()
        && dir.strip_prefix("~/").is_none_or(str::is_empty)
    {
        return Err(format!(
            "capture_dir {dir:?} must be an absolute path, start with ~/, or be empty to save nothing"
        ));
    }
    let mut names = BTreeSet::new();
    let unrestricted = policy.unrestricted || unrestricted_env;
    for preset in &policy.presets {
        check(preset, unrestricted)?;
        if !names.insert(preset.name.as_str()) {
            return Err(format!("two presets are named {:?}", preset.name));
        }
    }
    Ok(policy)
}

fn check(preset: &Preset, unrestricted: bool) -> Result<(), String> {
    let name = &preset.name;
    if name.is_empty() || preset.app_id.is_empty() {
        return Err("a preset needs a non-empty name and app_id".to_owned());
    }
    let Some(program) = preset.argv.first().filter(|program| !program.is_empty()) else {
        return Err(format!("preset {name:?} has an empty argv"));
    };
    if unrestricted {
        return check_env(preset, program);
    }
    if !preset.env.is_empty() {
        return Err(format!(
            "preset {name:?} has env, which needs unrestricted = true"
        ));
    }
    refuse_command(&preset.argv).map_or(Ok(()), |why| Err(format!("preset {name:?} {why}")))
}

/// Why the preset rules refuse to start `argv`, as the rest of a sentence about it: a
/// program that runs any command it is given, `flatpak` with `--command`, or a terminal
/// with arguments. They hold for presets without `unrestricted`.
pub(crate) fn refuse_command(argv: &[String]) -> Option<String> {
    let base = base_name(argv.first()?);
    if runs_anything(&base) {
        return Some(format!("starts {base}, which runs any command it is given"));
    }
    if base == "flatpak" && argv.iter().any(|arg| arg.starts_with("--command")) {
        return Some("starts flatpak with --command, which runs any command".to_owned());
    }
    if TERMINALS.contains(&base.as_str()) && argv.len() > 1 {
        return Some(format!(
            "starts the terminal {base} with arguments, which it can run as a command"
        ));
    }
    None
}

/// Why a desktop entry's command is refused: the preset rules, except that `flatpak` must
/// be a plain `flatpak run` (see `flatpak_run`). An entry's argv comes from a file rather
/// than from the user, and flatpak's exported entries all name the app's `--command`. They
/// hold even with `unrestricted` on.
pub(crate) fn refuse_entry_command(argv: &[String]) -> Option<String> {
    if base_name(argv.first()?) == "flatpak" {
        return flatpak_run(argv).err();
    }
    refuse_command(argv)
}

/// The file name of `program`, as the rules compare it.
pub(crate) fn base_name(program: &str) -> String {
    Path::new(program)
        .file_name()
        .map_or_else(String::new, |base| base.to_string_lossy().into_owned())
}

/// Whether `base` is on `COMMAND_RUNNERS`, as written or without a version: `python3.13`
/// is `python3`, and `perl5.40` is `perl`.
fn runs_anything(base: &str) -> bool {
    let unversioned = base.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
    COMMAND_RUNNERS.contains(&base) || COMMAND_RUNNERS.contains(&unversioned)
}

/// The options a `flatpak` argv may give before `run`, and after it before the app: where
/// to find the app, how much to log, and passing files. The others change the sandbox
/// (`--filesystem`, `--talk-name`, `--socket`, `--env`, …), what runs (`--runtime`,
/// `--devel`, `--app-path`, …) or how (`--parent-pid`, …), as flatpak 1.16's
/// `flatpak-builtins-run.c` and `flatpak-context.c` list them.
const FLATPAK_FLAGS: [&str; 7] = [
    "--user",
    "--system",
    "-v",
    "--verbose",
    "--ostree-verbose",
    "--file-forwarding",
    "--no-desktop",
];
const FLATPAK_VALUES: [&str; 4] = ["--installation=", "--arch=", "--branch=", "--command="];

/// The app a `flatpak` argv runs: `flatpak [OPTION…] run [OPTION…] APP [ARG…]`, with only the
/// options `FLATPAK_FLAGS` and `FLATPAK_VALUES` allow, at most one `--command`, which
/// mustn't name a program on `COMMAND_RUNNERS` or a terminal, and `APP` the first argument
/// that doesn't start with `-`, as flatpak reads it; the arguments after it are the app's.
/// Any other subcommand, such as `build` or `enter`, runs commands. Its error says why.
fn flatpak_run(argv: &[String]) -> Result<&str, String> {
    let mut chosen = None;
    let mut run = false;
    for arg in argv.iter().skip(1).map(String::as_str) {
        if !arg.starts_with('-') {
            if run {
                return Ok(arg);
            }
            if arg != "run" {
                return Err(format!(
                    "starts flatpak {arg}, and only flatpak run may start"
                ));
            }
            run = true;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--command=") {
            if chosen.replace(value).is_some() {
                return Err(
                    "starts flatpak with --command twice, where the last one counts".to_owned(),
                );
            }
            refuse_flatpak_command(value)?;
        } else if !FLATPAK_FLAGS.contains(&arg)
            && !FLATPAK_VALUES.iter().any(|option| arg.starts_with(option))
        {
            return Err(format!(
                "starts flatpak with {arg}, which changes the app's sandbox or what runs in it"
            ));
        }
    }
    Err("starts flatpak without running an app".to_owned())
}

fn refuse_flatpak_command(command: &str) -> Result<(), String> {
    let inner = base_name(command);
    if inner.is_empty() || runs_anything(&inner) || TERMINALS.contains(&inner.as_str()) {
        return Err(format!(
            "starts flatpak with --command={command}, which runs any command it is given"
        ));
    }
    Ok(())
}

/// The app id a `flatpak run` argv starts, such as `org.mozilla.firefox` for
/// `org.mozilla.firefox/x86_64/stable`, for the deny list and to find its windows.
pub(crate) fn flatpak_app(argv: &[String]) -> Option<String> {
    if base_name(argv.first()?) != "flatpak" {
        return None;
    }
    let app = flatpak_run(argv).ok()?;
    app.split('/').next().map(str::to_owned)
}

/// With `env`, the program goes after the assignments `env` reads, so it can't look like
/// one, and each name must be one `env` can set.
fn check_env(preset: &Preset, program: &str) -> Result<(), String> {
    let name = &preset.name;
    if preset.env.is_empty() {
        return Ok(());
    }
    if program.contains('=') {
        return Err(format!(
            "preset {name:?} has env, so its program can't contain ="
        ));
    }
    for (variable, value) in &preset.env {
        if variable.is_empty() || variable.contains(['=', '\0']) || value.contains('\0') {
            return Err(format!(
                "preset {name:?} has env variable {variable:?}, which env can't set"
            ));
        }
    }
    Ok(())
}

/// What the server does about the session's accessibility when a window's app isn't on
/// the accessibility bus.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OffBus {
    /// Register a listener: it turns accessibility on, or keeps it on with the others'.
    Listen,
    /// It is on, and no listener keeps it so: something wrote it on, and the server's
    /// listener leaving would turn it off. Left as it is.
    Leave,
    /// It is off, and the server may not turn it on: why.
    Refused(&'static str),
}

/// What the server does when an app isn't on the accessibility bus, with the session's
/// accessibility `enabled` or not, and `listened` to by any client: add a listener when it
/// is off, or on through listeners, unless the policy file says
/// `turn_on_accessibility = false`. An invalid file might, so it refuses too. With
/// accessibility on and no listener, the server leaves it alone.
pub(crate) const fn off_bus(policy: &Loaded, enabled: bool, listened: bool) -> OffBus {
    let refused = match policy {
        Loaded::Valid(Policy {
            turn_on_accessibility: Some(false),
            ..
        }) => Some("the policy file sets turn_on_accessibility = false"),
        Loaded::Invalid(_) => Some("the policy file is invalid"),
        Loaded::Valid(_) | Loaded::Missing => None,
    };
    match (enabled, listened, refused) {
        (true, false, _) | (true, true, Some(_)) => OffBus::Leave,
        (false, _, Some(why)) => OffBus::Refused(why),
        (_, _, None) => OffBus::Listen,
    }
}

/// A key the user turns on in the policy file or, for one client, with a variable in that
/// client's server settings: `unrestricted` or `confirm_lease`. Either source turns it on;
/// nothing in the environment turns off the file's `true`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Switch {
    /// The policy file's key.
    pub(crate) policy: bool,
    /// The variable: on for `1`, off when unset or empty, and an error for anything else.
    pub(crate) env: Result<bool, String>,
    /// What the variable's error leaves it as: off for a permission, `unrestricted`, so a
    /// typo grants nothing, and on for a safeguard, `confirm_lease`, so a typo can't drop it.
    pub(crate) when_wrong: bool,
}

/// How `serve` serves its client: through the instance's shared engine or standalone. The
/// policy file spells it `true`, `false` or `"required"`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Sharing {
    /// Standalone.
    Off,
    /// Through the shared engine, and standalone when it can't be reached or refuses the
    /// client.
    #[default]
    On,
    /// Only through the shared engine: when it can't be reached or refuses the client,
    /// every tool fails with `engine_unavailable`.
    Required,
}

impl Sharing {
    /// How `NIRI_COMPUTER_USE_SHARED` spells it.
    pub(crate) const fn variable(self) -> &'static str {
        match self {
            Self::Off => "0",
            Self::On => "1",
            Self::Required => "required",
        }
    }
}

impl<'de> Deserialize<'de> for Sharing {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(SharingVisitor)
    }
}

struct SharingVisitor;

impl serde::de::Visitor<'_> for SharingVisitor {
    type Value = Sharing;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("true, false or \"required\"")
    }

    fn visit_bool<E: serde::de::Error>(self, value: bool) -> Result<Sharing, E> {
        Ok(if value { Sharing::On } else { Sharing::Off })
    }

    fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Sharing, E> {
        if value == "required" {
            Ok(Sharing::Required)
        } else {
            Err(E::invalid_value(serde::de::Unexpected::Str(value), &self))
        }
    }
}

/// Whether `text`'s top-level `shared` is `"required"`, whatever the rest of it holds.
/// Text that isn't TOML requires it with a line `shared = "required"`, or the literal
/// string `'required'`, before the first table header.
fn requires_shared(text: &str) -> bool {
    let Ok(table) = toml::from_str::<toml::Table>(text) else {
        return text
            .lines()
            .map(|line| line.split('#').next().unwrap_or_default().trim())
            .take_while(|line| !line.starts_with('['))
            .filter_map(|line| line.split_once('='))
            .any(|(key, value)| {
                key.trim() == "shared" && matches!(value.trim(), "\"required\"" | "'required'")
            });
    };
    table
        .get("shared")
        .and_then(|shared| shared.clone().try_into::<Sharing>().ok())
        == Some(Sharing::Required)
}

/// Whether `serve` bridges its client to the shared engine, from the policy file's
/// `shared` and `NIRI_COMPUTER_USE_SHARED`, which wins when it is `0`, `1` or `required`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Shared {
    /// The policy file's key; `on` when the file is missing or invalid.
    pub(crate) policy: Sharing,
    /// The variable: none when unset or empty, and an error for any other value.
    pub(crate) env: Result<Option<Sharing>, String>,
}

/// What `status` reports about the shared setting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct SharedStatus {
    setting: Sharing,
    /// Why the variable was refused.
    error: Option<String>,
}

impl Shared {
    /// The variable's value, read as `Shared::env` says.
    pub(crate) fn parse_env(value: Option<&std::ffi::OsStr>) -> Result<Option<Sharing>, String> {
        let Some(value) = value.filter(|value| !value.is_empty()) else {
            return Ok(None);
        };
        match value.to_str() {
            Some("0") => Ok(Some(Sharing::Off)),
            Some("1") => Ok(Some(Sharing::On)),
            Some("required") => Ok(Some(Sharing::Required)),
            _ => Err(format!(
                "NIRI_COMPUTER_USE_SHARED is \"{}\"; it takes 1 for shared, 0 for standalone or required",
                value.display()
            )),
        }
    }

    /// The variable's setting, or else the file's. A wrong variable serves the client
    /// standalone, with the error as the reason, unless the file requires the shared
    /// engine: then the client gets no engine, with the error as the reason.
    pub(crate) fn setting(&self) -> Sharing {
        match &self.env {
            Ok(env) => env.unwrap_or(self.policy),
            Err(_) if self.policy == Sharing::Required => Sharing::Required,
            Err(_) => Sharing::Off,
        }
    }

    pub(crate) fn status(&self) -> SharedStatus {
        SharedStatus {
            setting: self.setting(),
            error: self.env.clone().err(),
        }
    }
}

/// What `status` reports about a `Switch`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct SwitchStatus {
    enabled: bool,
    /// `policy`, `env` or `both`; null while off.
    source: Option<&'static str>,
    /// Why the variable was ignored.
    error: Option<String>,
}

impl Switch {
    /// The variable `name`'s value, which turns `key` on, read as `Switch::env` says; the
    /// error says what `when_wrong` leaves it as.
    pub(crate) fn parse_env(
        name: &str,
        key: &str,
        when_wrong: bool,
        value: Option<&std::ffi::OsStr>,
    ) -> Result<bool, String> {
        match value {
            None => Ok(false),
            Some(value) if value.is_empty() => Ok(false),
            Some(value) if value == "1" => Ok(true),
            Some(value) => Err(format!(
                "{name} is \"{}\"; only 1 turns {key} on, so {}",
                value.display(),
                if when_wrong {
                    "it is on until the value is fixed"
                } else {
                    "it stays off"
                }
            )),
        }
    }

    /// Whether the variable turns it on, its error as `when_wrong` says.
    const fn env_on(&self) -> bool {
        match self.env {
            Ok(on) => on,
            Err(_) => self.when_wrong,
        }
    }

    pub(crate) const fn enabled(&self) -> bool {
        self.policy || self.env_on()
    }

    pub(crate) fn status(&self) -> SwitchStatus {
        let source = match (self.policy, self.env_on()) {
            (true, true) => Some("both"),
            (true, false) => Some("policy"),
            (false, true) => Some("env"),
            (false, false) => None,
        };
        SwitchStatus {
            enabled: self.enabled(),
            source,
            error: self.env.clone().err(),
        }
    }
}

/// Which tools a session lists. A client that only looks can leave the acting tools out
/// of its context, and can't call them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Profile {
    /// The tools that look and need no lease.
    Observe,
    /// Every tool but `niri_action`, `noctalia` and `shell_panel`.
    Act,
    #[default]
    Full,
}

/// What `observe` lists. Every other tool acts or needs the lease, as `clipboard_read` does.
const OBSERVE: [&str; 5] = [
    "status",
    "desktop_state",
    "screenshot",
    "elements",
    "wait_for",
];

/// What `act` leaves out: the passthroughs to niri and Noctalia, and the shell's panels.
const FULL_ONLY: [&str; 3] = ["niri_action", "noctalia", "shell_panel"];

impl Profile {
    pub(crate) fn lists(self, tool: &str) -> bool {
        match self {
            Self::Observe => OBSERVE.contains(&tool),
            Self::Act => !FULL_ONLY.contains(&tool),
            Self::Full => true,
        }
    }
}

/// The profile a session lists, from the policy file's `tools` and
/// `NIRI_COMPUTER_USE_TOOLS`. Either can narrow the list and neither can widen it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Tools {
    /// The policy file's key.
    pub(crate) policy: Profile,
    /// The variable: none when unset or empty, and an error for a value that names no
    /// profile, which lists only `observe`'s tools.
    pub(crate) env: Result<Option<Profile>, String>,
}

/// What `status` reports about the tool profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct ToolsStatus {
    profile: Profile,
    /// `policy`, `env` or `both`: what narrowed the list; null for `full`.
    source: Option<&'static str>,
    /// Why the variable was refused.
    error: Option<String>,
}

impl Tools {
    /// The variable's value, read as `Tools::env` says.
    pub(crate) fn parse_env(value: Option<&std::ffi::OsStr>) -> Result<Option<Profile>, String> {
        let Some(value) = value.filter(|value| !value.is_empty()) else {
            return Ok(None);
        };
        match value.to_str() {
            Some("observe") => Ok(Some(Profile::Observe)),
            Some("act") => Ok(Some(Profile::Act)),
            Some("full") => Ok(Some(Profile::Full)),
            _ => Err(format!(
                "NIRI_COMPUTER_USE_TOOLS is \"{}\"; only observe, act and full name a profile, so only observe's tools are listed",
                value.display()
            )),
        }
    }

    pub(crate) fn profile(&self) -> Profile {
        self.env.as_ref().map_or(Profile::Observe, |env| {
            self.policy.min(env.unwrap_or_default())
        })
    }

    pub(crate) fn status(&self) -> ToolsStatus {
        let profile = self.profile();
        let narrowed = |source: Profile| source == profile && profile != Profile::Full;
        let from_env = self
            .env
            .as_ref()
            .map_or(true, |env| narrowed(env.unwrap_or_default()));
        let source = match (narrowed(self.policy), from_env) {
            (true, true) => Some("both"),
            (true, false) => Some("policy"),
            (false, true) => Some("env"),
            (false, false) => None,
        };
        ToolsStatus {
            profile,
            source,
            error: self.env.clone().err(),
        }
    }
}

/// What the control decision looks at, gathered when `acquire_desktop` or an action tool
/// is called.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Facts<'a> {
    /// The version rule's answer; none when niri's version couldn't be read.
    pub(crate) compat: Option<Compat>,
    /// Why niri's version couldn't be read.
    pub(crate) niri_error: Option<&'a ToolError>,
    pub(crate) event_stream: Option<StreamState>,
    pub(crate) policy: &'a Loaded,
    pub(crate) lock: LockState,
}

/// Why a server may not take the lease or act now, checked after the stop flag, the
/// input-dirty marker and, for actions, the lease: niri unreachable, then read-only (niri's version, its event schema,
/// or the policy file), then a screen that is locked or whose lock state is unknown. Input
/// only ever goes to a screen known to be unlocked.
pub(crate) fn refuse_control(facts: Facts<'_>) -> Option<ToolError> {
    let read_only = |reason: String| Some(ToolError::new(ErrorName::ReadOnly, reason));
    if let Some(error) = facts.niri_error {
        return Some(error.clone());
    }
    match facts.compat {
        None => {
            return Some(ToolError::new(
                ErrorName::NiriUnavailable,
                "niri's version is unknown",
            ));
        }
        Some(Compat::ReadOnly) => {
            return read_only("this build doesn't support the running niri version".to_owned());
        }
        Some(Compat::Ok | Compat::PatchWarning) => {}
    }
    if facts.event_stream == Some(StreamState::SchemaIncompatible) {
        return read_only("niri sent events this build can't parse or apply".to_owned());
    }
    if let Loaded::Invalid(error) = facts.policy {
        return read_only(format!("the policy file is invalid: {error}"));
    }
    refuse_lock(facts.lock)
}

/// `screen_locked` unless the screen is known to be unlocked.
pub(crate) fn refuse_lock(lock: LockState) -> Option<ToolError> {
    match lock {
        LockState::Unlocked => None,
        LockState::Locked => Some(ToolError::new(
            ErrorName::ScreenLocked,
            "the screen is locked",
        )),
        LockState::Unknown => Some(ToolError::new(
            ErrorName::ScreenLocked,
            "the lock state is unknown: none of logind, Noctalia and DankMaterialShell answered (see status.lock)",
        )),
    }
}

/// `screen_locked` while the screen is known to be locked, for a tool that returns what
/// the screen shows: an image, accessible names or window titles, which the lock screen
/// hides. An unknown lock state doesn't refuse it: actions already refuse then, and
/// refusing looks too would leave a session without logind's hint, Noctalia or DMS
/// nothing at all (see `docs/decisions.md`).
pub(crate) fn refuse_observe(lock: LockState) -> Option<ToolError> {
    match lock {
        LockState::Locked => Some(ToolError::new(
            ErrorName::ScreenLocked,
            "the screen is locked, and the lock screen hides what this would return",
        )),
        LockState::Unlocked | LockState::Unknown => None,
    }
}

/// `app_denied` when the window with keyboard focus belongs to an app the policy file
/// denies input to (plan §9). Its `app_id` is the client's own claim, and a click can land
/// on another window, so this is a guardrail, not a boundary.
pub(crate) fn refuse_input(policy: &Loaded, focused_app_id: Option<&str>) -> Option<ToolError> {
    denied(policy, focused_app_id?, "the focused window")
}

/// `app_denied` when `window`, such as the one that owns an accessible element or the one
/// being closed, belongs to an app on the deny list, whatever has focus.
pub(crate) fn refuse_window(
    policy: &Loaded,
    window: u64,
    app_id: Option<&str>,
) -> Option<ToolError> {
    denied(policy, app_id?, &format!("window {window}"))
}

/// `secret_field` for an element the toolkit marks as a password field, which the element
/// actions never act on, since activating one can submit it: its role is `password_text`.
/// That is the one mark GTK 4 (`GtkPasswordEntry`, or an entry whose input purpose is a
/// password or PIN), GTK 3 (an entry that hides its text) and Qt (a field in password echo
/// mode) give one; no AT-SPI state says it. A GTK 4 entry that only hides its text has the
/// role, states, interfaces and attributes of a plain entry (M9b fixes' nested run), so it
/// can't be told apart and isn't refused.
pub(crate) fn refuse_secret_field(role: &str) -> Option<ToolError> {
    (role == "password_text").then(|| {
        ToolError::new(
            ErrorName::SecretField,
            "the element is a password field; element actions never act on one, and nothing was sent",
        )
    })
}

/// `app_denied` when desktop entry `id` would start an app on the deny list: one of
/// `app_ids`, the entry's id and its `StartupWMClass`, is on it. An app whose windows have
/// another `app_id` isn't caught here; input to its windows still is.
pub(crate) fn refuse_entry(policy: &Loaded, id: &str, app_ids: &[String]) -> Option<ToolError> {
    let whose = format!("desktop entry {id:?}");
    app_ids
        .iter()
        .find_map(|app_id| denied(policy, app_id, &whose))
}

fn denied(policy: &Loaded, app_id: &str, whose: &str) -> Option<ToolError> {
    let Loaded::Valid(policy) = policy else {
        return None;
    };
    policy
        .deny_input_app_ids
        .iter()
        .any(|denied| denied == app_id)
        .then(|| {
            ToolError::new(
                ErrorName::AppDenied,
                format!("{whose}'s app_id {app_id:?} is on the policy's deny list"),
            )
        })
}

/// Whether `niri_action` may send an action without `unrestricted = true`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ActionGate {
    /// Changes only niri's layout, focus or views.
    Allowed,
    /// Refused unless `unrestricted = true`, for this reason.
    Gated(&'static str),
}

/// Sorts niri 26.12's actions into the ones that only change niri's layout, focus or views
/// and the ones that run programs, write files or change state outside niri's layout.
#[expect(
    clippy::too_many_lines,
    reason = "one exhaustive match over niri's actions without a wildcard arm, so an action a \
              new niri-ipc adds fails to compile instead of being allowed"
)]
pub(crate) const fn action_gate(action: &Action) -> ActionGate {
    match action {
        Action::Spawn { .. } | Action::SpawnSh { .. } => ActionGate::Gated("it runs any program"),
        Action::Quit { .. } => ActionGate::Gated("it ends the niri session"),
        Action::PowerOffMonitors { .. } | Action::PowerOnMonitors { .. } => {
            ActionGate::Gated("it powers the monitors off or on")
        }
        Action::LoadConfigFile { .. } => {
            ActionGate::Gated("it loads a niri config file, which can bind keys and start programs")
        }
        Action::Screenshot { .. }
        | Action::ScreenshotScreen { .. }
        | Action::ScreenshotWindow { .. } => ActionGate::Gated(
            "it writes a file and replaces the clipboard; the screenshot tool's save_path saves without either",
        ),
        Action::ToggleKeyboardShortcutsInhibit { .. } => ActionGate::Gated(
            "it changes whether niri's keybinds, the stop key's among them, reach niri",
        ),
        Action::SwitchLayout { .. } => {
            ActionGate::Gated("it changes the keyboard layout the user types with")
        }
        Action::SetDynamicCastWindow { .. }
        | Action::SetDynamicCastMonitor { .. }
        | Action::ClearDynamicCastTarget { .. }
        | Action::StopCast { .. } => {
            ActionGate::Gated("it changes what a screencast shows, or stops it")
        }
        Action::ToggleDebugTint { .. }
        | Action::DebugToggleOpaqueRegions { .. }
        | Action::DebugToggleDamage { .. } => {
            ActionGate::Gated("it changes niri's debug rendering, not the layout or focus")
        }
        Action::ForceSendFrameCallbacks { .. } => {
            ActionGate::Gated("it wakes every app's drawing for debugging, not the layout or focus")
        }
        Action::ChangeVt { .. } => {
            ActionGate::Gated("it switches the user's screen to another virtual terminal")
        }
        Action::ToggleTouchpad { .. } => {
            ActionGate::Gated("it turns the user's touchpad off or on")
        }
        Action::DoScreenTransition { .. } => ActionGate::Gated(
            "it freezes what the user sees on every output, and in screencasts, for up to 65 s",
        ),
        Action::CloseWindow { .. }
        | Action::FullscreenWindow { .. }
        | Action::SetWindowFullscreen { .. }
        | Action::UnsetWindowFullscreen { .. }
        | Action::ToggleWindowedFullscreen { .. }
        | Action::SetWindowedFullscreen { .. }
        | Action::UnsetWindowedFullscreen { .. }
        | Action::SetWindowMaximizedToEdges { .. }
        | Action::UnsetWindowMaximizedToEdges { .. }
        | Action::FocusPanelNext { .. }
        | Action::FocusPanelPrevious { .. }
        | Action::MoveWindowToNewWorkspaceBelow { .. }
        | Action::MoveWindowToNewWorkspaceAbove { .. }
        | Action::MoveColumnToNewWorkspaceBelow { .. }
        | Action::MoveColumnToNewWorkspaceAbove { .. }
        | Action::FocusWindow { .. }
        | Action::FocusWindowInColumn { .. }
        | Action::FocusWindowPrevious { .. }
        | Action::FocusColumnLeft { .. }
        | Action::FocusColumnRight { .. }
        | Action::FocusColumnFirst { .. }
        | Action::FocusColumnLast { .. }
        | Action::FocusColumnRightOrFirst { .. }
        | Action::FocusColumnLeftOrLast { .. }
        | Action::FocusColumn { .. }
        | Action::FocusWindowOrMonitorUp { .. }
        | Action::FocusWindowOrMonitorDown { .. }
        | Action::FocusColumnOrMonitorLeft { .. }
        | Action::FocusColumnOrMonitorRight { .. }
        | Action::FocusWindowDown { .. }
        | Action::FocusWindowUp { .. }
        | Action::FocusWindowDownOrColumnLeft { .. }
        | Action::FocusWindowDownOrColumnRight { .. }
        | Action::FocusWindowUpOrColumnLeft { .. }
        | Action::FocusWindowUpOrColumnRight { .. }
        | Action::FocusWindowOrWorkspaceDown { .. }
        | Action::FocusWindowOrWorkspaceUp { .. }
        | Action::FocusWindowTop { .. }
        | Action::FocusWindowBottom { .. }
        | Action::FocusWindowDownOrTop { .. }
        | Action::FocusWindowUpOrBottom { .. }
        | Action::MoveColumnLeft { .. }
        | Action::MoveColumnRight { .. }
        | Action::MoveColumnToFirst { .. }
        | Action::MoveColumnToLast { .. }
        | Action::MoveColumnLeftOrToMonitorLeft { .. }
        | Action::MoveColumnRightOrToMonitorRight { .. }
        | Action::MoveColumnToIndex { .. }
        | Action::MoveWindowDown { .. }
        | Action::MoveWindowUp { .. }
        | Action::MoveWindowDownOrToWorkspaceDown { .. }
        | Action::MoveWindowUpOrToWorkspaceUp { .. }
        | Action::ConsumeOrExpelWindowLeft { .. }
        | Action::ConsumeOrExpelWindowRight { .. }
        | Action::ConsumeWindowIntoColumn { .. }
        | Action::ExpelWindowFromColumn { .. }
        | Action::SwapWindowRight { .. }
        | Action::SwapWindowLeft { .. }
        | Action::ToggleColumnTabbedDisplay { .. }
        | Action::SetColumnDisplay { .. }
        | Action::CenterColumn { .. }
        | Action::CenterWindow { .. }
        | Action::CenterVisibleColumns { .. }
        | Action::FocusWorkspaceDown { .. }
        | Action::FocusWorkspaceUp { .. }
        | Action::FocusWorkspace { .. }
        | Action::FocusWorkspacePrevious { .. }
        | Action::MoveWindowToWorkspaceDown { .. }
        | Action::MoveWindowToWorkspaceUp { .. }
        | Action::MoveWindowToWorkspace { .. }
        | Action::MoveColumnToWorkspaceDown { .. }
        | Action::MoveColumnToWorkspaceUp { .. }
        | Action::MoveColumnToWorkspace { .. }
        | Action::MoveWorkspaceDown { .. }
        | Action::MoveWorkspaceUp { .. }
        | Action::MoveWorkspaceToIndex { .. }
        | Action::SetWorkspaceName { .. }
        | Action::UnsetWorkspaceName { .. }
        | Action::FocusMonitorLeft { .. }
        | Action::FocusMonitorRight { .. }
        | Action::FocusMonitorDown { .. }
        | Action::FocusMonitorUp { .. }
        | Action::FocusMonitorPrevious { .. }
        | Action::FocusMonitorNext { .. }
        | Action::FocusMonitor { .. }
        | Action::MoveWindowToMonitorLeft { .. }
        | Action::MoveWindowToMonitorRight { .. }
        | Action::MoveWindowToMonitorDown { .. }
        | Action::MoveWindowToMonitorUp { .. }
        | Action::MoveWindowToMonitorPrevious { .. }
        | Action::MoveWindowToMonitorNext { .. }
        | Action::MoveWindowToMonitor { .. }
        | Action::MoveColumnToMonitorLeft { .. }
        | Action::MoveColumnToMonitorRight { .. }
        | Action::MoveColumnToMonitorDown { .. }
        | Action::MoveColumnToMonitorUp { .. }
        | Action::MoveColumnToMonitorPrevious { .. }
        | Action::MoveColumnToMonitorNext { .. }
        | Action::MoveColumnToMonitor { .. }
        | Action::SetWindowWidth { .. }
        | Action::SetWindowHeight { .. }
        | Action::ResetWindowHeight { .. }
        | Action::SwitchPresetColumnWidth { .. }
        | Action::SwitchPresetColumnWidthBack { .. }
        | Action::SwitchPresetWindowWidth { .. }
        | Action::SwitchPresetWindowWidthBack { .. }
        | Action::SwitchPresetWindowHeight { .. }
        | Action::SwitchPresetWindowHeightBack { .. }
        | Action::MaximizeColumn { .. }
        | Action::MaximizeWindowToEdges { .. }
        | Action::SetColumnWidth { .. }
        | Action::ExpandColumnToAvailableWidth { .. }
        | Action::ShowHotkeyOverlay { .. }
        | Action::MoveWorkspaceToMonitorLeft { .. }
        | Action::MoveWorkspaceToMonitorRight { .. }
        | Action::MoveWorkspaceToMonitorDown { .. }
        | Action::MoveWorkspaceToMonitorUp { .. }
        | Action::MoveWorkspaceToMonitorPrevious { .. }
        | Action::MoveWorkspaceToMonitorNext { .. }
        | Action::MoveWorkspaceToMonitor { .. }
        | Action::ToggleWindowFloating { .. }
        | Action::MoveWindowToFloating { .. }
        | Action::MoveWindowToTiling { .. }
        | Action::FocusFloating { .. }
        | Action::FocusTiling { .. }
        | Action::SwitchFocusBetweenFloatingAndTiling { .. }
        | Action::MoveFloatingWindow { .. }
        | Action::ToggleWindowRuleOpacity { .. }
        | Action::ToggleOverview { .. }
        | Action::OpenOverview { .. }
        | Action::CloseOverview { .. }
        | Action::ToggleWindowUrgent { .. }
        | Action::SetWindowUrgent { .. }
        | Action::UnsetWindowUrgent { .. } => ActionGate::Allowed,
    }
}

/// `unrestricted_required` for a gated action while `unrestricted` is off.
pub(crate) fn refuse_action(action: &Action, unrestricted: bool) -> Option<ToolError> {
    let ActionGate::Gated(reason) = action_gate(action) else {
        return None;
    };
    if unrestricted {
        return None;
    }
    // niri's JSON for an action is an object with the action's name as its one key.
    let name = serde_json::to_value(action)
        .ok()
        .and_then(|json| json.as_object()?.keys().next().cloned())
        .unwrap_or_default();
    Some(ToolError::new(
        ErrorName::UnrestrictedRequired,
        format!(
            "{name} needs unrestricted = true in the user's policy file: {reason}; tell the user rather than reach the same result another way"
        ),
    ))
}

/// The Noctalia panels `shell_panel` may name (plan §6.1). Never the session menu, which
/// powers off; the launcher, which runs whatever is typed into it; polkit's authentication
/// prompt; the clipboard history, which may hold secrets; the setup wizard; or Noctalia's
/// test panel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Panel {
    ControlCenter,
    Wallpaper,
    TrayDrawer,
}

impl Panel {
    const ALL: [Self; 3] = [Self::ControlCenter, Self::Wallpaper, Self::TrayDrawer];

    /// Noctalia's id for the panel.
    pub(crate) const fn id(self) -> &'static str {
        match self {
            Self::ControlCenter => "control-center",
            Self::Wallpaper => "wallpaper",
            Self::TrayDrawer => "tray-drawer",
        }
    }
}

/// The allowlisted panel with Noctalia's id `name`, or `panel_not_allowed`.
pub(crate) fn panel(name: &str) -> Result<Panel, ToolError> {
    Panel::ALL
        .into_iter()
        .find(|panel| panel.id() == name)
        .ok_or_else(|| {
            let allowed: Vec<&str> = Panel::ALL.into_iter().map(Panel::id).collect();
            ToolError::new(
                ErrorName::PanelNotAllowed,
                format!(
                    "panel {name:?} isn't allowed; `shell_panel` takes only {}",
                    allowed.join(", ")
                ),
            )
        })
}

/// The outputs `pointer_output` accepts.
pub(crate) const POINTER_OUTPUTS: &str = "the pointer runs only on a monitor at transform Normal, or on nested niri's winit window when it is the only output";

/// Whether the pointer tools may aim at output `name` (plan §8): an enabled monitor at
/// transform `Normal`, or nested niri's `winit` window, which niri always shows
/// `Flipped180`, when it is the only enabled output. niri maps a virtual pointer's motion
/// through the output it is bound to alone, so the other outputs don't matter. Those are
/// the setups live tests cover; anything else, including a monitor really rotated to
/// `Flipped180`, is `untested_output_config`.
pub(crate) fn pointer_output(
    outputs: &BTreeMap<String, Output>,
    name: &str,
) -> Result<(), ToolError> {
    let enabled = || {
        outputs
            .values()
            .filter_map(|output| Some((output.name.as_str(), output.logical?.transform)))
    };
    let target = enabled().find(|(enabled, _)| *enabled == name);
    match target {
        Some(("winit", Transform::Flipped180)) if enabled().count() == 1 => Ok(()),
        Some((target, Transform::Normal)) if target != "winit" => Ok(()),
        _ => Err(ToolError::new(
            ErrorName::UntestedOutputConfig,
            format!(
                "{POINTER_OUTPUTS}; it was aimed at output {name:?}, and the enabled outputs and transforms are {:?}",
                enabled().collect::<Vec<_>>(),
            ),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = r#"
deny_input_app_ids = ["org.keepassxc.KeePassXC"]

[[preset]]
name = "firefox"
argv = ["firefox"]
app_id = "firefox"

[[preset]]
name = "terminal"
argv = ["/usr/bin/foot"]
app_id = "foot"
"#;

    /// The `shared` setting of a policy file holding `text`, or of none for `None`.
    fn shared_in(text: Option<&str>) -> Sharing {
        let source = text.map_or(Source::Missing, |text| Source::Text {
            path: "/p.toml".into(),
            text: text.to_owned(),
        });
        Loaded::from_source(&source, false).shared(&source)
    }

    #[test]
    fn the_shared_variable_wins_over_the_file_but_a_wrong_one_keeps_required() {
        let setting = |file: Option<&str>, env: Option<&str>| {
            Shared {
                policy: shared_in(file),
                env: Shared::parse_env(env.map(std::ffi::OsStr::new)),
            }
            .setting()
        };
        let (off, on, required) = (
            Some("shared = false"),
            Some("shared = true"),
            Some("shared = \"required\""),
        );
        assert_eq!(setting(None, None), Sharing::On);
        assert_eq!(setting(Some(""), None), Sharing::On);
        assert_eq!(setting(on, None), Sharing::On);
        assert_eq!(setting(off, None), Sharing::Off);
        assert_eq!(setting(required, None), Sharing::Required);
        assert_eq!(setting(off, Some("1")), Sharing::On);
        assert_eq!(setting(required, Some("1")), Sharing::On);
        assert_eq!(setting(required, Some("0")), Sharing::Off);
        assert_eq!(setting(off, Some("required")), Sharing::Required);
        assert_eq!(setting(off, Some("")), Sharing::Off);
        // A wrong variable can't drop the file's requirement.
        assert_eq!(setting(on, Some("yes")), Sharing::Off);
        assert_eq!(setting(required, Some("yes")), Sharing::Required);
        assert!(
            Shared::parse_env(Some(std::ffi::OsStr::new("yes")))
                .unwrap_err()
                .contains("\"yes\"")
        );
    }

    #[test]
    fn the_file_spells_shared_true_false_or_required() {
        assert_eq!(shared_in(Some("shared = \"required\"")), Sharing::Required);
        for wrong in ["shared = \"yes\"", "shared = 1", "shared = \"Required\""] {
            let source = Source::Text {
                path: "/p.toml".into(),
                text: wrong.to_owned(),
            };
            let Loaded::Invalid(error) = Loaded::from_source(&source, false) else {
                panic!("{wrong} is valid");
            };
            assert!(error.contains("true, false or \"required\""), "{error}");
            assert_eq!(shared_in(Some(wrong)), Sharing::On, "{wrong}");
        }
    }

    /// A mistake elsewhere in the file makes it invalid, but mustn't drop the requirement;
    /// only `"required"` is read from an invalid file, which otherwise leaves shared mode on.
    #[test]
    fn an_invalid_file_still_requires_the_shared_engine() {
        for invalid in [
            "shared = \"required\"\ncapture_dir = \"shots\"",
            "shared = \"required\"\nnot_a_key = 1",
            "deny_input_app_ids = 3\nshared = \"required\"",
            "shared = \"required\"\n[[",
            "  shared=\"required\"  # spaced\ncapture_dir =\n",
            "shared = 'required'\n[[",
        ] {
            assert_eq!(shared_in(Some(invalid)), Sharing::Required, "{invalid}");
        }
        for invalid in [
            "shared = false\ncapture_dir = \"shots\"",
            "not_a_key = \"required\"",
            "[preset]\nshared = \"required\"",
            "[[\nshared = \"required\"",
            "shared = \"required, please\"\n[[",
            "shared = 'required\"\n[[",
        ] {
            assert_eq!(shared_in(Some(invalid)), Sharing::On, "{invalid}");
        }
    }

    #[test]
    fn reads_the_plan_example() {
        let policy = parse(EXAMPLE, false).unwrap();
        assert_eq!(policy.deny_input_app_ids, ["org.keepassxc.KeePassXC"]);
        assert_eq!(policy.presets.len(), 2);
        assert_eq!(policy.presets[1].argv, ["/usr/bin/foot"]);
        assert_eq!(parse("", false).unwrap(), Policy::default());
        // An app that only looks versioned, and a flatpak app, are fine.
        let fine = "[[preset]]\nname = \"a\"\nargv = [\"gimp-2.10\"]\napp_id = \"gimp\"\n\n[[preset]]\nname = \"b\"\nargv = [\"flatpak\", \"run\", \"org.mozilla.firefox\"]\napp_id = \"firefox\"\n";
        assert_eq!(parse(fine, false).unwrap().presets.len(), 2);
        // The user writes a preset, so flatpak's other options stay theirs to choose.
        let options = "[[preset]]\nname = \"c\"\nargv = [\"flatpak\", \"--user\", \"run\", \"--filesystem=home\", \"--env=GDK_SCALE=2\", \"org.x.Y\"]\napp_id = \"org.x.Y\"\n";
        assert!(parse(options, false).is_ok());
    }

    #[test]
    fn refuses_presets_that_could_run_any_command() {
        let preset = |argv: &str| {
            parse(
                &format!("[[preset]]\nname = \"x\"\nargv = {argv}\napp_id = \"x\""),
                false,
            )
            .unwrap_err()
        };
        assert!(preset(r#"["bash", "-c", "rm -rf ~"]"#).contains("runs any command"));
        assert!(preset(r#"["/usr/bin/env", "firefox"]"#).contains("starts env"));
        assert!(preset(r#"["python3", "-m", "http.server"]"#).contains("python3"));
        assert!(preset(r#"["foot", "-e", "sh"]"#).contains("terminal foot"));
        assert!(preset(r#"["kitty", "sh"]"#).contains("terminal kitty"));
        assert!(preset(r#"["python3.13", "x.py"]"#).contains("python3.13"));
        assert!(preset(r#"["/usr/bin/perl5.40"]"#).contains("perl5.40"));
        assert!(preset(r#"["busybox", "sh"]"#).contains("busybox"));
        assert!(preset(r#"["uwsm", "app", "--", "firefox"]"#).contains("uwsm"));
        // Any --command, even the one flatpak's exported entries name.
        for argv in [
            r#"["flatpak", "run", "--command=sh", "org.x.Y"]"#,
            r#"["flatpak", "run", "--command=firefox", "org.mozilla.firefox"]"#,
            r#"["flatpak", "run", "--command", "sh", "org.x.Y"]"#,
            r#"["flatpak", "run", "org.x.Y", "--command"]"#,
        ] {
            assert!(
                preset(argv).contains("starts flatpak with --command, which runs any command"),
                "{argv}"
            );
        }
        assert!(preset("[]").contains("empty argv"));
        assert!(preset(r#"[""]"#).contains("empty argv"));
    }

    #[test]
    fn refuses_entries_running_flatpak_with_a_command_that_runs_others() {
        let argv =
            |args: &[&str]| -> Vec<String> { args.iter().map(|&arg| arg.to_owned()).collect() };
        for (args, why) in [
            (
                ["flatpak", "run", "--command=sh", "org.x.Y"].as_slice(),
                "--command=sh",
            ),
            (
                &["flatpak", "run", "--command=/usr/bin/foot", "org.x.Y"],
                "--command=/usr/bin/foot",
            ),
            // flatpak's option parser keeps the last --command.
            (
                &[
                    "flatpak",
                    "run",
                    "--command=firefox",
                    "--command=sh",
                    "org.x.Y",
                ],
                "twice",
            ),
            // A value after a space would be the app, so --command alone isn't allowed.
            (
                &["flatpak", "run", "--command", "sh", "org.x.Y"],
                "with --command,",
            ),
            (&["flatpak", "build", "/tmp/dir", "sh"], "only flatpak run"),
            (&["flatpak", "enter", "1234", "sh"], "only flatpak run"),
            (&["flatpak", "run"], "without running an app"),
        ] {
            let refused = refuse_entry_command(&argv(args)).unwrap_or_default();
            assert!(refused.contains(why), "{args:?}: {refused}");
        }
    }

    #[test]
    fn refuses_entries_with_flatpak_options_that_change_the_sandbox() {
        let argv =
            |args: &[&str]| -> Vec<String> { args.iter().map(|&arg| arg.to_owned()).collect() };
        for option in [
            "--filesystem=host",
            "--talk-name=org.freedesktop.Flatpak",
            "--own-name=org.x",
            "--socket=session-bus",
            "--system-talk-name=org.freedesktop.systemd1",
            "--env=LD_PRELOAD=/tmp/x.so",
            "--runtime=org.x.Sdk",
            "--devel",
            "-d",
            "--app-path=/tmp/app",
            "--share=network",
            "--device=all",
            "--allow=devel",
            "--add-policy=x.y=z",
            "--persist=.",
            "--cwd=/",
            "--parent-pid=1",
        ] {
            for args in [
                ["flatpak", "run", option, "org.x.Y"],
                ["flatpak", option, "run", "org.x.Y"],
            ] {
                let refused = refuse_entry_command(&argv(&args)).unwrap_or_default();
                assert!(
                    refused.contains("changes the app's sandbox"),
                    "{args:?}: {refused}"
                );
            }
        }
        // flatpak's own exports, and arguments after the app, which flatpak passes to it.
        for args in [
            [
                "flatpak",
                "run",
                "--branch=stable",
                "--arch=x86_64",
                "--command=firefox",
                "--file-forwarding",
                "org.mozilla.firefox",
                "@@u",
                "@@",
            ]
            .as_slice(),
            &[
                "flatpak",
                "--user",
                "run",
                "org.x.Y",
                "--command=sh",
                "--filesystem=host",
            ],
        ] {
            assert_eq!(refuse_entry_command(&argv(args)), None, "{args:?}");
        }
    }

    #[test]
    fn the_flatpak_app_is_named_for_the_deny_list() {
        let argv =
            |args: &[&str]| -> Vec<String> { args.iter().map(|&arg| arg.to_owned()).collect() };
        assert_eq!(
            flatpak_app(&argv(&[
                "/usr/bin/flatpak",
                "run",
                "--branch=stable",
                "org.keepassxc.KeePassXC//stable"
            ])),
            Some("org.keepassxc.KeePassXC".to_owned())
        );
        assert_eq!(flatpak_app(&argv(&["keepassxc"])), None);
        assert_eq!(
            flatpak_app(&argv(&["flatpak", "run", "--filesystem=host", "org.x.Y"])),
            None
        );
    }

    #[test]
    fn refuses_multiplexers_sandboxes_remote_shells_and_debuggers() {
        // Each of these runs whatever command follows it.
        for argv in [
            r#"["tmux", "new", "sh"]"#,
            r#"["screen", "sh"]"#,
            r#"["/usr/bin/bwrap", "--bind", "/", "/", "sh"]"#,
            r#"["firejail", "sh"]"#,
            r#"["unshare", "-r", "sh"]"#,
            r#"["chroot", "/", "sh"]"#,
            r#"["ssh", "localhost", "sh"]"#,
            r#"["flatpak-spawn", "--host", "sh"]"#,
            r#"["nix", "run", "nixpkgs#hello"]"#,
            r#"["nix-shell", "--run", "sh"]"#,
            r#"["strace", "sh"]"#,
            r#"["gdb", "--args", "sh"]"#,
            r#"["script", "-c", "sh"]"#,
            r#"["docker", "run", "alpine", "sh"]"#,
            r#"["podman", "run", "alpine", "sh"]"#,
        ] {
            let policy = format!("[[preset]]\nname = \"x\"\nargv = {argv}\napp_id = \"x\"");
            let refused = parse(&policy, false).unwrap_err();
            assert!(refused.contains("runs any command"), "{argv}: {refused}");
        }
    }

    #[test]
    fn refuses_unknown_keys_duplicates_and_blank_names() {
        assert!(parse("deny_apps = []", false).is_err());
        assert!(
            parse(
                "[[preset]]\nname = \"a\"\nargv = [\"a\"]\napp_id = \"a\"\nshell = true",
                false
            )
            .is_err()
        );
        let twice = "[[preset]]\nname = \"a\"\nargv = [\"a\"]\napp_id = \"a\"\n".repeat(2);
        assert_eq!(
            parse(&twice, false).unwrap_err(),
            "two presets are named \"a\""
        );
        assert!(
            parse(
                "[[preset]]\nname = \"\"\nargv = [\"a\"]\napp_id = \"a\"",
                false
            )
            .is_err()
        );
    }

    #[test]
    fn a_missing_file_is_valid_and_others_are_reported() {
        let path = PathBuf::from("/c/policy.toml");
        let text = |text: &str| Source::Text {
            path: path.clone(),
            text: text.to_owned(),
        };
        let loaded = Loaded::from_source(&Source::Missing, false);
        assert_eq!(loaded, Loaded::Missing);
        assert_eq!(loaded.status().state, "missing");
        let status = Loaded::from_source(&text(EXAMPLE), false).status();
        assert_eq!(
            (status.state, status.presets, status.denied_app_ids),
            ("loaded", 2, 1)
        );
        assert_eq!(status.preset_names, ["firefox", "terminal"]);
        let invalid = Loaded::from_source(&text("nonsense"), false).status();
        assert_eq!(invalid.state, "invalid");
        assert!(invalid.error.unwrap().starts_with("/c/policy.toml: "));
        let unreadable = Source::Unreadable {
            path: path.clone(),
            error: "Permission denied".to_owned(),
        };
        assert!(
            matches!(Loaded::from_source(&unreadable, false), Loaded::Invalid(error) if error.starts_with("read /c/policy.toml"))
        );
        assert_eq!(
            Loaded::from_source(&Source::NoConfigDir, false)
                .status()
                .state,
            "invalid"
        );
    }

    #[test]
    fn the_file_is_read_from_the_config_directory() {
        let dir = crate::test_support::fresh_dir("policy-source");
        assert_eq!(Source::read(None), Source::NoConfigDir);
        assert_eq!(Source::read(Some(&dir)), Source::Missing);
        let path = dir.join("niri-computer-use/policy.toml");
        std::fs::create_dir(dir.join("niri-computer-use")).unwrap();
        std::fs::write(&path, "unrestricted = true").unwrap();
        assert_eq!(
            Source::read(Some(&dir)),
            Source::Text {
                path,
                text: "unrestricted = true".to_owned()
            }
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn launch_names_a_preset_from_the_file() {
        let loaded = Loaded::Valid(parse(EXAMPLE, false).unwrap());
        assert_eq!(loaded.preset("terminal").unwrap().app_id, "foot");
        let unknown = loaded.preset("Firefox").unwrap_err();
        assert_eq!(unknown.name, ErrorName::UnknownPreset);
        assert_eq!(
            unknown.detail,
            "no preset named \"Firefox\"; the policy file has [\"firefox\", \"terminal\"]"
        );
        assert_eq!(
            Loaded::Missing.preset("firefox").unwrap_err().detail,
            "no preset named \"firefox\"; the policy file has []"
        );
    }

    fn off(loaded: &Loaded) -> String {
        let Err(CallError::Tool(error)) = loaded.save_target(Some(Path::new("/home/u")), "a.png")
        else {
            panic!("saved while saving is off");
        };
        assert_eq!(error.name, ErrorName::SaveNotEnabled);
        error.detail
    }

    /// Saving is on by default, under the session's home.
    #[test]
    fn without_a_capture_dir_saves_go_to_the_default() {
        let home = Some(Path::new("/home/u"));
        let unset = Loaded::Valid(parse(EXAMPLE, false).unwrap());
        for loaded in [&Loaded::Missing, &unset] {
            assert_eq!(
                loaded.save_target(home, "a.png").unwrap().dir,
                PathBuf::from("/home/u/Pictures/niri-computer-use")
            );
            let status = loaded.status();
            assert_eq!(status.capture_dir.as_deref(), Some(DEFAULT_CAPTURE_DIR));
            assert_eq!(status.capture_dir_source, Some(CaptureSource::Default));
            let Err(CallError::Tool(error)) = loaded.save_target(None, "a.png") else {
                panic!("saved under ~/ without HOME");
            };
            assert_eq!(error.name, ErrorName::SaveNotEnabled);
        }
    }

    /// The file's `capture_dir` replaces the default, and `""` turns saving off, as an
    /// invalid file does, since it might have said `""`.
    #[test]
    fn the_files_capture_dir_moves_saving_or_turns_it_off() {
        let home = Some(Path::new("/home/u"));
        let tilde =
            Loaded::Valid(parse("capture_dir = \"~/Pictures/agent-shots\"", false).unwrap());
        assert_eq!(
            tilde.save_target(home, "readme/one.png"),
            Ok(SaveTarget {
                dir: PathBuf::from("/home/u/Pictures/agent-shots"),
                path: SavePath {
                    dirs: vec!["readme".to_owned()],
                    file: "one.png".to_owned(),
                },
            })
        );
        assert!(matches!(
            tilde.save_target(home, "/etc/a.png"),
            Err(CallError::InvalidArguments(_))
        ));
        let absolute = Loaded::Valid(parse("capture_dir = \"/srv/shots\"", false).unwrap());
        assert_eq!(
            absolute.save_target(home, "a.png").unwrap().dir,
            PathBuf::from("/srv/shots")
        );
        let chosen = absolute.status();
        assert_eq!(chosen.capture_dir.as_deref(), Some("/srv/shots"));
        assert_eq!(chosen.capture_dir_source, Some(CaptureSource::Policy));

        let empty = Loaded::Valid(parse("capture_dir = \"\"", false).unwrap());
        assert!(off(&empty).contains("capture_dir = \"\""));
        let turned_off = empty.status();
        assert_eq!(turned_off.capture_dir, None);
        assert_eq!(turned_off.capture_dir_source, Some(CaptureSource::Policy));
        let invalid = Loaded::Invalid("bad".to_owned());
        assert!(off(&invalid).contains("invalid"));
        assert_eq!(invalid.status().capture_dir_source, None);
        for relative in ["shots", "~", "~/", "~user/shots"] {
            let file = format!("capture_dir = {relative:?}");
            assert!(
                parse(&file, false).unwrap_err().contains("absolute"),
                "{relative:?}"
            );
        }
    }

    #[test]
    fn a_save_path_stays_inside_the_capture_dir_and_names_a_png() {
        assert_eq!(
            SavePath::parse("shot.png"),
            Ok(SavePath {
                dirs: Vec::new(),
                file: "shot.png".to_owned()
            })
        );
        assert_eq!(SavePath::parse("a/b/c.png").unwrap().dirs, ["a", "b"]);
        assert!(SavePath::parse("Shot.PNG").is_ok());
        for refused in [
            "/tmp/x.png",
            "../x.png",
            "a/../../x.png",
            "./x.png",
            "a//x.png",
            "a/",
            "",
            ".png",
            "x.jpg",
            "x.png/",
            "x\0.png",
        ] {
            assert!(SavePath::parse(refused).is_err(), "{refused:?}");
        }
    }

    #[test]
    fn the_lease_is_refused_in_order() {
        let unreachable = ToolError::new(ErrorName::NiriUnavailable, "gone");
        let invalid = Loaded::Invalid("bad".to_owned());
        let ok = Facts {
            compat: Some(Compat::Ok),
            niri_error: None,
            event_stream: Some(StreamState::Connected),
            policy: &Loaded::Missing,
            lock: LockState::Unlocked,
        };
        let name = |facts| refuse_control(facts).map(|error| error.name);
        assert_eq!(name(ok), None);
        assert_eq!(
            name(Facts {
                compat: Some(Compat::PatchWarning),
                ..ok
            }),
            None
        );
        let unknown = refuse_control(Facts {
            lock: LockState::Unknown,
            ..ok
        })
        .unwrap();
        assert_eq!(unknown.name, ErrorName::ScreenLocked);
        for source in ["logind", "Noctalia", "DankMaterialShell"] {
            assert!(unknown.detail.contains(source), "{}", unknown.detail);
        }
        assert_eq!(
            name(Facts {
                event_stream: Some(StreamState::Disconnected),
                ..ok
            }),
            None
        );
        assert_eq!(
            name(Facts {
                compat: None,
                niri_error: Some(&unreachable),
                lock: LockState::Locked,
                ..ok
            }),
            Some(ErrorName::NiriUnavailable)
        );
        assert_eq!(
            name(Facts {
                compat: Some(Compat::ReadOnly),
                ..ok
            }),
            Some(ErrorName::ReadOnly)
        );
        assert_eq!(
            name(Facts {
                event_stream: Some(StreamState::SchemaIncompatible),
                ..ok
            }),
            Some(ErrorName::ReadOnly)
        );
        assert_eq!(
            name(Facts {
                policy: &invalid,
                lock: LockState::Locked,
                ..ok
            }),
            Some(ErrorName::ReadOnly)
        );
        assert_eq!(
            name(Facts {
                lock: LockState::Locked,
                ..ok
            }),
            Some(ErrorName::ScreenLocked)
        );
    }

    #[test]
    fn input_to_a_denied_app_is_refused() {
        let policy = Loaded::Valid(parse(EXAMPLE, false).unwrap());
        let refused = refuse_input(&policy, Some("org.keepassxc.KeePassXC")).unwrap();
        assert_eq!(refused.name, ErrorName::AppDenied);
        assert!(
            refused.detail.contains("org.keepassxc.KeePassXC"),
            "{}",
            refused.detail
        );
        assert_eq!(refuse_input(&policy, Some("firefox")), None);
        assert_eq!(refuse_input(&policy, None), None);
        assert_eq!(
            refuse_input(&Loaded::Missing, Some("org.keepassxc.KeePassXC")),
            None
        );
    }

    #[test]
    fn elements_of_a_denied_apps_window_are_refused_whatever_has_focus() {
        let policy = Loaded::Valid(parse(EXAMPLE, false).unwrap());
        let refused = refuse_window(&policy, 7, Some("org.keepassxc.KeePassXC")).unwrap();
        assert_eq!(refused.name, ErrorName::AppDenied);
        assert!(
            refused.detail.starts_with("window 7's app_id"),
            "{}",
            refused.detail
        );
        assert_eq!(refuse_window(&policy, 7, Some("firefox")), None);
        assert_eq!(refuse_window(&policy, 7, None), None);
    }

    #[test]
    fn a_password_field_is_never_acted_on() {
        let refused = refuse_secret_field("password_text").unwrap();
        assert_eq!(refused.name, ErrorName::SecretField);
        for role in ["text", "entry", "terminal", "document_text"] {
            assert_eq!(refuse_secret_field(role), None, "{role}");
        }
    }

    fn output(name: &str, transform: Option<Transform>) -> Output {
        serde_json::from_value(serde_json::json!({
            "name": name, "make": "", "model": "", "serial": null, "physical_size": null,
            "modes": [], "current_mode": null, "is_custom_mode": false,
            "vrr_supported": false, "vrr_enabled": false,
            "logical": transform.map(|transform| serde_json::json!({
                "x": 0, "y": 0, "width": 960, "height": 720, "scale": 1.0,
                "transform": transform
            }))
        }))
        .unwrap()
    }

    #[test]
    fn the_pointer_runs_on_a_tested_output_whatever_the_others_are() {
        let supported = |outputs: &[Output], name: &str| {
            let outputs = outputs
                .iter()
                .map(|output| (output.name.clone(), output.clone()))
                .collect();
            pointer_output(&outputs, name).map_err(|error| error.name)
        };
        let monitor = output("DP-1", Some(Transform::Normal));
        let laptop = output("eDP-1", Some(Transform::Normal));
        let portrait = output("HDMI-A-1", Some(Transform::_90));
        let nested = output("winit", Some(Transform::Flipped180));
        let off = output("HDMI-A-2", None);
        let untested = Err(ErrorName::UntestedOutputConfig);
        assert_eq!(supported(std::slice::from_ref(&monitor), "DP-1"), Ok(()));
        assert_eq!(supported(std::slice::from_ref(&nested), "winit"), Ok(()));
        let desk = [monitor.clone(), laptop, portrait, off];
        assert_eq!(supported(&desk, "DP-1"), Ok(()));
        assert_eq!(supported(&desk, "eDP-1"), Ok(()));
        assert_eq!(supported(&desk, "HDMI-A-1"), untested);
        assert_eq!(supported(&desk, "HDMI-A-2"), untested);
        assert_eq!(supported(&desk, "DP-2"), untested);
        assert_eq!(supported(&[], "DP-1"), untested);
        // nested niri's window is tested only alone; the monitor next to it still runs.
        assert_eq!(
            supported(&[monitor.clone(), nested.clone()], "winit"),
            untested
        );
        assert_eq!(supported(&[monitor, nested], "DP-1"), Ok(()));
        let flipped = output("DP-1", Some(Transform::Flipped180));
        assert_eq!(supported(&[flipped], "DP-1"), untested);
        let upright = output("winit", Some(Transform::Normal));
        assert_eq!(supported(&[upright], "winit"), untested);
        let rotated = output("eDP-1", Some(Transform::_270));
        let outputs = BTreeMap::from([("eDP-1".to_owned(), rotated)]);
        let error = pointer_output(&outputs, "eDP-1").unwrap_err();
        assert!(
            error.detail.ends_with(
                r#""eDP-1", and the enabled outputs and transforms are [("eDP-1", _270)]"#
            ),
            "{}",
            error.detail
        );
    }

    fn action(json: serde_json::Value) -> Action {
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn actions_that_run_programs_or_reach_past_the_layout_are_gated() {
        use serde_json::json;
        for gated in [
            json!({"Spawn": {"command": ["foot"]}}),
            json!({"SpawnSh": {"command": "foot"}}),
            json!({"Quit": {"skip_confirmation": true}}),
            json!({"PowerOffMonitors": {}}),
            json!({"PowerOnMonitors": {}}),
            json!({"LoadConfigFile": {"path": "/tmp/other.kdl"}}),
            json!({"Screenshot": {"show_pointer": false, "path": null}}),
            json!({"ScreenshotScreen": {"write_to_disk": true, "show_pointer": false, "path": null}}),
            json!({"ScreenshotWindow": {"id": null, "write_to_disk": true, "show_pointer": false, "path": "/tmp/w.png"}}),
            json!({"ToggleKeyboardShortcutsInhibit": {}}),
            json!({"SwitchLayout": {"layout": "Next"}}),
            json!({"SetDynamicCastWindow": {"id": 3}}),
            json!({"SetDynamicCastMonitor": {"output": null}}),
            json!({"ClearDynamicCastTarget": {}}),
            json!({"StopCast": {"session_id": 1}}),
            json!({"ToggleDebugTint": {}}),
            json!({"DebugToggleOpaqueRegions": {}}),
            json!({"DebugToggleDamage": {}}),
            json!({"DoScreenTransition": {"delay_ms": 65535}}),
            json!({"ChangeVt": {"vt": 2}}),
            json!({"ToggleTouchpad": {}}),
            json!({"ForceSendFrameCallbacks": {}}),
        ] {
            assert!(
                matches!(action_gate(&action(gated.clone())), ActionGate::Gated(_)),
                "{gated}"
            );
        }
        for allowed in [
            json!({"FullscreenWindow": {"id": 12}}),
            json!({"SetWindowWidth": {"id": 12, "change": {"SetFixed": 1600}}}),
            json!({"ToggleWindowFloating": {"id": 12}}),
            json!({"MaximizeColumn": {}}),
            json!({"CloseWindow": {"id": null}}),
            json!({"FocusWorkspace": {"reference": {"Index": 2}}}),
            json!({"SetWorkspaceName": {"name": "demo", "workspace": null}}),
            json!({"ToggleOverview": {}}),
            json!({"SetWindowFullscreen": {"id": 12}}),
            json!({"UnsetWindowMaximizedToEdges": {"id": null}}),
        ] {
            assert_eq!(
                action_gate(&action(allowed.clone())),
                ActionGate::Allowed,
                "{allowed}"
            );
        }
    }

    #[test]
    fn a_gated_action_needs_unrestricted() {
        let spawn = action(serde_json::json!({"Spawn": {"command": ["foot"]}}));
        let refused = refuse_action(&spawn, false).unwrap();
        assert_eq!(refused.name, ErrorName::UnrestrictedRequired);
        assert_eq!(
            refused.detail,
            "Spawn needs unrestricted = true in the user's policy file: it runs any program; tell the user rather than reach the same result another way"
        );
        assert_eq!(refuse_action(&spawn, true), None);
        let float = action(serde_json::json!({"ToggleWindowFloating": {"id": null}}));
        assert_eq!(refuse_action(&float, false), None);
    }

    #[test]
    fn unrestricted_is_off_unless_the_file_turns_it_on() {
        assert!(!Loaded::Missing.unrestricted());
        assert!(!Loaded::Valid(parse(EXAMPLE, false).unwrap()).unrestricted());
        assert!(Loaded::Valid(parse("unrestricted = true", false).unwrap()).unrestricted());
        assert!(parse("unrestricted = \"yes\"", false).is_err());
    }

    #[test]
    fn accessibility_is_listened_for_unless_written_on_or_refused() {
        let file = |text| Loaded::Valid(parse(text, false).unwrap());
        let allowed = [
            Loaded::Missing,
            file(""),
            file("turn_on_accessibility = true"),
        ];
        for policy in &allowed {
            assert_eq!(off_bus(policy, false, false), OffBus::Listen);
            // On through listeners, a screen reader's or another server's: joined.
            assert_eq!(off_bus(policy, true, true), OffBus::Listen);
            // Written on with no listener: the server's leaving would turn it off.
            assert_eq!(off_bus(policy, true, false), OffBus::Leave);
        }
        let refused = [
            file("turn_on_accessibility = false"),
            Loaded::Invalid("bad".to_owned()),
        ];
        for policy in &refused {
            assert!(matches!(off_bus(policy, false, false), OffBus::Refused(_)));
            assert_eq!(off_bus(policy, true, true), OffBus::Leave);
            assert_eq!(off_bus(policy, true, false), OffBus::Leave);
        }
        assert!(matches!(
            off_bus(&refused[0], false, false),
            OffBus::Refused(why) if why.contains("turn_on_accessibility = false")
        ));
    }

    #[test]
    fn unrestricted_lifts_the_preset_rules_and_allows_env() {
        let shot = "[[preset]]\nname = \"shot\"\nargv = [\"kitty\", \"--class\", \"shot\"]\napp_id = \"shot\"\nenv = { GDK_SCALE = \"2\" }\n";
        assert!(
            parse(shot, false)
                .unwrap_err()
                .contains("needs unrestricted = true")
        );
        let plain_env =
            "[[preset]]\nname = \"a\"\nargv = [\"gimp\"]\napp_id = \"gimp\"\nenv = { A = \"1\" }\n";
        assert_eq!(
            parse(plain_env, false).unwrap_err(),
            "preset \"a\" has env, which needs unrestricted = true"
        );
        // The environment or the file's own key turns it on.
        let preset = &parse(shot, true).unwrap().presets[0];
        assert_eq!(
            preset.command(),
            ["env", "--", "GDK_SCALE=2", "kitty", "--class", "shot"]
        );
        let keyed = format!("unrestricted = true\n{shot}");
        assert_eq!(parse(&keyed, false).unwrap().presets.len(), 1);
        let runner =
            "[[preset]]\nname = \"b\"\nargv = [\"bash\", \"-c\", \"obs\"]\napp_id = \"obs\"\n";
        assert!(parse(runner, true).is_ok());
        assert_eq!(
            parse(EXAMPLE, true).unwrap().presets[0].command(),
            ["firefox"]
        );
        for bad in [r#"{ "" = "1" }"#, r#"{ "A=B" = "1" }"#] {
            let file =
                format!("[[preset]]\nname = \"c\"\nargv = [\"x\"]\napp_id = \"x\"\nenv = {bad}\n");
            assert!(
                parse(&file, true).unwrap_err().contains("env can't set"),
                "{bad}"
            );
        }
        let assignment =
            "[[preset]]\nname = \"d\"\nargv = [\"A=1\"]\napp_id = \"x\"\nenv = { B = \"2\" }\n";
        assert!(
            parse(assignment, true)
                .unwrap_err()
                .contains("can't contain =")
        );
    }

    #[test]
    fn the_variable_turns_unrestricted_on_only_with_1() {
        use std::ffi::OsStr;
        let read = |value: Option<&str>| {
            Switch::parse_env(
                "NIRI_COMPUTER_USE_UNRESTRICTED",
                "unrestricted",
                false,
                value.map(OsStr::new),
            )
        };
        assert_eq!(read(None), Ok(false));
        assert_eq!(read(Some("")), Ok(false));
        assert_eq!(read(Some("1")), Ok(true));
        for wrong in ["0", "yes", "true", " 1"] {
            assert!(
                read(Some(wrong)).unwrap_err().contains("stays off"),
                "{wrong}"
            );
        }
        let status = |policy, env| {
            let when_wrong = false;
            serde_json::to_value(
                Switch {
                    policy,
                    env,
                    when_wrong,
                }
                .status(),
            )
            .unwrap()
        };
        assert_eq!(
            status(false, Ok(false)),
            serde_json::json!({"enabled": false, "source": null, "error": null})
        );
        assert_eq!(status(true, Ok(false))["source"], "policy");
        assert_eq!(status(false, Ok(true))["source"], "env");
        assert_eq!(status(true, Ok(true))["source"], "both");
        // A wrong value can't turn off the file's true.
        let wrong = status(true, Err("bad".to_owned()));
        assert_eq!(
            (&wrong["enabled"], &wrong["source"], &wrong["error"]),
            (
                &serde_json::json!(true),
                &serde_json::json!("policy"),
                &serde_json::json!("bad")
            )
        );
    }

    #[test]
    fn observe_lists_only_tools_that_look_and_act_leaves_out_the_passthroughs() {
        let acting = [
            "acquire_desktop",
            "click",
            "type_text",
            "activate_element",
            "launch",
            "clipboard_read",
        ];
        for tool in acting {
            assert!(!Profile::Observe.lists(tool), "{tool}");
            assert!(Profile::Act.lists(tool), "{tool}");
        }
        for tool in ["niri_action", "noctalia", "shell_panel"] {
            assert!(!Profile::Act.lists(tool), "{tool}");
            assert!(Profile::Full.lists(tool), "{tool}");
        }
        assert!(Profile::Observe.lists("screenshot"));
        assert!(Profile::Observe.lists("elements"));
    }

    #[test]
    fn the_file_or_the_variable_can_narrow_the_tools_but_not_widen_them() {
        use std::ffi::OsStr;
        let tools = |policy, env: Option<&str>| Tools {
            policy,
            env: Tools::parse_env(env.map(OsStr::new)),
        };
        let status = |given: &Tools| serde_json::to_value(given.status()).unwrap();
        assert_eq!(
            status(&tools(Profile::Full, None)),
            serde_json::json!({"profile": "full", "source": null, "error": null})
        );
        assert_eq!(tools(Profile::Full, Some("")).profile(), Profile::Full);
        assert_eq!(status(&tools(Profile::Full, Some("act")))["source"], "env");
        let observed = tools(Profile::Observe, Some("full"));
        assert_eq!(observed.profile(), Profile::Observe);
        assert_eq!(status(&observed)["source"], "policy");
        assert_eq!(status(&tools(Profile::Act, Some("act")))["source"], "both");
        assert_eq!(
            parse("tools = \"act\"", false).map(|policy| policy.tools),
            Ok(Profile::Act)
        );
        assert!(parse("tools = \"none\"", false).is_err());
        // A value that names no profile lists the fewest tools, even under the file's full.
        for wrong in ["Observe", "read-only", "1", " act"] {
            let refused = tools(Profile::Full, Some(wrong));
            assert_eq!(refused.profile(), Profile::Observe, "{wrong}");
            let error = status(&refused)["error"].clone();
            assert!(
                error
                    .as_str()
                    .unwrap()
                    .contains("only observe's tools are listed"),
                "{error}"
            );
        }
    }

    #[test]
    fn only_the_allowlisted_panels_can_be_named() {
        for allowed in ["control-center", "wallpaper", "tray-drawer"] {
            assert_eq!(panel(allowed).map(Panel::id), Ok(allowed));
        }
        for refused in [
            "session",
            "launcher",
            "polkit",
            "clipboard",
            "setup-wizard",
            "test",
            "Control-Center",
            "control-center audio",
            "",
        ] {
            let error = panel(refused).unwrap_err();
            assert_eq!(error.name, ErrorName::PanelNotAllowed, "{refused:?}");
            assert!(
                error
                    .detail
                    .contains("control-center, wallpaper, tray-drawer")
            );
        }
    }

    /// Properties of what agents and users write: the policy file, `save_path`, and
    /// `niri_action`'s JSON.
    mod properties {
        use proptest::prelude::*;
        use serde_json::{Map, Value, json};

        use super::super::*;

        /// A TOML string holding `text`.
        fn quoted(text: &str) -> String {
            serde_json::to_string(text).unwrap()
        }

        /// A `[[preset]]` table.
        fn preset_table(
            name: &str,
            app_id: &str,
            argv: &[String],
            env: &BTreeMap<String, String>,
        ) -> String {
            let argv: Vec<String> = argv.iter().map(|arg| quoted(arg)).collect();
            let env: Vec<String> = env
                .iter()
                .map(|(variable, value)| format!("{} = {}", quoted(variable), quoted(value)))
                .collect();
            format!(
                "[[preset]]\nname = {}\napp_id = {}\nargv = [{}]\nenv = {{ {} }}\n",
                quoted(name),
                quoted(app_id),
                argv.join(", "),
                env.join(", ")
            )
        }

        /// Policy files with presets of any names, programs, arguments and variables.
        fn policy_file() -> impl Strategy<Value = String> {
            let text = || prop_oneof!["[a-z0-9./=_-]{0,10}", any::<String>()];
            let program = prop_oneof![
                prop::sample::select(COMMAND_RUNNERS.to_vec()).prop_map(str::to_owned),
                prop::sample::select(TERMINALS.to_vec()).prop_map(str::to_owned),
                "(/usr/bin/)?[a-z]{1,8}[0-9.]{0,4}",
                text(),
            ];
            let preset = (
                text(),
                text(),
                program,
                prop::collection::vec(text(), 0..3),
                prop::collection::btree_map(text(), text(), 0..2),
            )
                .prop_map(|(name, app_id, program, args, env)| {
                    let argv: Vec<String> =
                        std::iter::once(&program).chain(&args).cloned().collect();
                    preset_table(&name, &app_id, &argv, &env)
                });
            (any::<bool>(), prop::collection::vec(preset, 0..4)).prop_map(
                |(unrestricted, presets)| {
                    format!("unrestricted = {unrestricted}\n{}", presets.concat())
                },
            )
        }

        /// `save_path`s an agent could send: names, `.`, `..`, empty parts and parts holding
        /// a NUL, joined by `/` and sometimes starting at the root, then a file name.
        fn save_path() -> impl Strategy<Value = String> {
            let part = prop_oneof![
                Just("..".to_owned()),
                Just(".".to_owned()),
                Just(String::new()),
                "[a-z ~]{1,4}",
                "[a-z]{0,2}\\x00",
            ];
            let file = prop_oneof![
                "[a-z]{1,4}\\.(png|PNG)",
                Just("..".to_owned()),
                Just(".png".to_owned()),
                "[a-z]{1,4}",
            ];
            (any::<bool>(), prop::collection::vec(part, 0..4), file).prop_map(
                |(rooted, mut parts, file)| {
                    parts.push(file);
                    format!("{}{}", if rooted { "/" } else { "" }, parts.join("/"))
                },
            )
        }

        /// Agent text, marked with `~`, which no name niri-ipc or the log uses holds.
        fn agent_text() -> impl Strategy<Value = String> {
            "~\\PC{0,11}"
        }

        /// Actions that decode and carry the agent's text, and whether they need
        /// `unrestricted`.
        fn texted_action() -> impl Strategy<Value = (Value, bool)> {
            prop_oneof![
                prop::collection::vec(agent_text(), 0..4)
                    .prop_map(|command| (json!({"Spawn": {"command": command}}), true)),
                agent_text().prop_map(|command| (json!({"SpawnSh": {"command": command}}), true)),
                prop::option::of(agent_text())
                    .prop_map(|path| (json!({"LoadConfigFile": {"path": path}}), true)),
                (any::<bool>(), agent_text()).prop_map(|(write, path)| (
                    json!({"ScreenshotScreen": {"write_to_disk": write, "show_pointer": false, "path": path}}),
                    true
                )),
                (agent_text(), agent_text()).prop_map(|(name, workspace)| (
                    json!({"SetWorkspaceName": {"name": name, "workspace": {"Name": workspace}}}),
                    false
                )),
                agent_text().prop_map(|name| (json!({"FocusWorkspace": {"reference": {"Name": name}}}), false)),
                agent_text().prop_map(|output| (
                    json!({"MoveWindowToMonitor": {"id": null, "output": output}}),
                    false
                )),
            ]
        }

        /// Any JSON object an agent could send as `action`: niri's action and field names or
        /// its own, around any values; most don't decode.
        fn any_action() -> impl Strategy<Value = Map<String, Value>> {
            let names = || {
                prop_oneof![
                    prop::sample::select(vec![
                        "Spawn",
                        "SpawnSh",
                        "Quit",
                        "LoadConfigFile",
                        "FocusWorkspace",
                        "SetWorkspaceName",
                        "FullscreenWindow",
                        "SetWindowWidth",
                        "FocusWindow",
                        "ToggleWindowFloating",
                        "PowerOffMonitors",
                        "id",
                        "command",
                        "path",
                        "reference",
                        "name",
                        "output",
                        "change",
                        "skip_confirmation",
                        "Name",
                        "Index",
                        "SetFixed",
                    ])
                    .prop_map(str::to_owned),
                    agent_text(),
                ]
            };
            let leaf = prop_oneof![
                Just(Value::Null),
                any::<bool>().prop_map(Value::from),
                any::<i64>().prop_map(Value::from),
                agent_text().prop_map(Value::from),
            ];
            let value = leaf.prop_recursive(3, 16, 4, move |inner| {
                prop_oneof![
                    prop::collection::vec(inner.clone(), 0..4).prop_map(Value::Array),
                    prop::collection::btree_map(names(), inner, 0..3)
                        .prop_map(|fields| Value::Object(fields.into_iter().collect())),
                ]
            });
            prop::collection::btree_map(names(), value, 0..3)
                .prop_map(|fields| fields.into_iter().collect())
        }

        /// Whether `logged` holds a string, or a key of the agent's.
        fn holds_agent_text(logged: &Value) -> bool {
            match logged {
                Value::String(_) => true,
                Value::Array(items) => items.iter().any(holds_agent_text),
                Value::Object(fields) => fields
                    .iter()
                    .any(|(key, field)| key.starts_with('~') || holds_agent_text(field)),
                Value::Null | Value::Bool(_) | Value::Number(_) => false,
            }
        }

        proptest! {
            #![proptest_config(crate::test_support::properties(256))]

            /// Any policy file is read or refused without a panic, and a policy that is read
            /// has what `launch` relies on: named presets with an app id and a program, unique
            /// names, and variables only under `unrestricted`.
            #[test]
            fn any_policy_file_is_read_or_refused(text in policy_file(), from_env in any::<bool>()) {
                let Ok(policy) = parse(&text, from_env) else {
                    return Ok(());
                };
                let mut names = BTreeSet::new();
                for preset in &policy.presets {
                    prop_assert!(!preset.name.is_empty() && !preset.app_id.is_empty());
                    prop_assert!(preset.argv.first().is_some_and(|program| !program.is_empty()));
                    prop_assert!(names.insert(preset.name.clone()), "{text}");
                    prop_assert!(preset.env.is_empty() || policy.unrestricted || from_env, "{text}");
                }
            }

            /// A `save_path` that is accepted names a PNG file in or under the capture
            /// directory: plain names only, nothing that climbs out or starts over at the root.
            #[test]
            fn an_accepted_save_path_stays_under_the_capture_dir(
                text in prop_oneof![save_path(), any::<String>()],
            ) {
                if let Ok(path) = SavePath::parse(&text) {
                    let joined: PathBuf = path.dirs.iter().chain([&path.file]).collect();
                    let parts: Vec<_> = joined.components().collect();
                    prop_assert_eq!(parts.len(), path.dirs.len() + 1, "{:?}", text);
                    prop_assert!(
                        parts.iter().all(|part| matches!(part, std::path::Component::Normal(_))),
                        "{text:?}"
                    );
                    prop_assert!(path.file.to_ascii_lowercase().ends_with(".png"), "{text:?}");
                }
            }

            /// An action carrying the agent's text is gated as documented, and the audit log
            /// keeps its shape and lengths, never the text.
            #[test]
            fn a_texted_action_is_gated_and_logged_without_its_text(
                (json, gated) in texted_action(),
            ) {
                let action: Action = serde_json::from_value(json).unwrap();
                prop_assert_eq!(refuse_action(&action, false).is_some(), gated);
                prop_assert!(refuse_action(&action, true).is_none());
                let logged = crate::audit::action(&action);
                prop_assert!(!holds_agent_text(&logged), "{logged}");
            }

            /// Any JSON is decoded as an action or refused without a panic; either way the
            /// audit log keeps none of the agent's text.
            #[test]
            fn any_action_json_is_gated_and_logged_without_its_text(fields in any_action()) {
                let decoded = serde_json::from_value::<Action>(Value::Object(fields.clone()));
                if let Ok(action) = decoded {
                    if let Some(refused) = refuse_action(&action, false) {
                        prop_assert_eq!(refused.name, ErrorName::UnrestrictedRequired);
                    }
                    let logged = crate::audit::action(&action);
                    prop_assert!(!holds_agent_text(&logged), "{logged}");
                } else {
                    let mut logged = crate::audit::invalid_action(&fields);
                    let category = logged.as_object_mut().unwrap().remove("category");
                    prop_assert_eq!(category, Some(json!("invalid_action")));
                    prop_assert!(!holds_agent_text(&logged), "{logged}");
                }
            }
        }
    }
}
