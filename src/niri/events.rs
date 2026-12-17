//! niri's event stream: one long-lived connection whose events feed niri-ipc's
//! `EventStreamState`, read by its own task.
//!
//! An ordinary disconnect drops the state and reconnects after a second. An event that
//! doesn't parse also drops the state and reconnects at once; a second one stops the
//! stream for good (`schema_incompatible`), because this build doesn't understand the
//! running niri. Events of the kinds in `IGNORED`, which nothing here reads, are dropped
//! unread, so one that doesn't parse never ends the stream. An event that panics
//! niri-ipc's reducer stops the stream for good at once, also as `schema_incompatible`,
//! since the replica can no longer follow niri. The task ends, closing its connection,
//! once no tool holds the stream.
//!
//! Besides the replica, the task passes every event it applies, numbered, to the action
//! tools' waiters (`waiter.rs`), and tells them when a connection ends.

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::time::Duration;

use niri_ipc::state::{EventStreamState, EventStreamStatePart as _};
use niri_ipc::{Event, KeyboardLayouts, Reply, Request, Response, Window, Workspace};
use serde::Serialize;
use tokio::io::{AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader};
use tokio::net::UnixStream;
use tokio::sync::{broadcast, watch};
use tokio::time::Instant;

use super::scene::{self, Moves, Shifted};
use super::waiter::{Numbers, Update, View, Waiter, relaid_by};
use crate::error::{ErrorName, ToolError};

/// For connecting, the request's reply, and a tool waiting for the initial state.
const DEADLINE: Duration = Duration::from_secs(2);
const RECONNECT_DELAY: Duration = Duration::from_secs(1);
/// Parse failures before the stream stops. Ordinary disconnects don't count.
const PARSE_FAILURES: u32 = 2;
/// The kinds of event the server never reads: only niri-ipc's `casts` state takes the
/// screencast events, which nothing reads, and niri `main` after 26.04 sends
/// `TouchpadToggled` on connect and whenever the touchpad is toggled, which the server
/// never reads either. The waiters see no change in any of them. They are dropped before
/// parsing, so one that doesn't parse, such as a cast of a kind or an event added after
/// the pinned niri-ipc, doesn't end the stream. All of the screencast events are dropped,
/// not only those that don't parse: niri-ipc's reducer panics on a `CastStopped` whose
/// cast it never saw. Any other kind, including one niri adds later, still ends the
/// stream when it doesn't parse, since the state or a waiter may depend on it.
const IGNORED: [&str; 4] = [
    "CastsChanged",
    "CastStartedOrChanged",
    "CastStopped",
    "TouchpadToggled",
];
/// What a pixel aim's refusal says moved when a connection after the first got niri's
/// initial state (`Replica::shifted`).
const RECONNECTED: &str =
    "niri's event stream reconnected, and niri may have moved windows meanwhile,";
/// What it says moved when the first connection got niri's initial state.
const STARTED: &str = "the server had just started reading niri's events, and niri may have been moving windows then,";

/// Events a waiter may fall behind by before it gives up. niri itself drops readers 64
/// events behind.
const UPDATES: usize = 256;

/// The reader task's view of the stream.
#[derive(Debug)]
enum Connection {
    /// Why the last connection ended, with the name a tool should report.
    Connecting {
        last_error: Option<ToolError>,
    },
    Connected(Box<Replica>),
    /// Why the stream stopped for good.
    SchemaIncompatible {
        reason: String,
    },
}

/// niri's state as replayed from the stream, and which parts of niri's initial burst
/// have arrived. niri sends the workspaces, the windows, the keyboard layouts (if any)
/// and the overview state in that order (`EventStreamState::replicate`).
#[derive(Debug, Default)]
struct Replica {
    state: EventStreamState,
    workspaces: bool,
    windows: bool,
    overview: bool,
    /// Whether niri's last config load failed, once niri has said, which it does right
    /// after the overview state.
    config_failed: Option<bool>,
    /// The number of the last event applied, counted across connections.
    seq: u64,
    /// Which connection, counted from 1, this replica comes from.
    connection: u64,
    /// When niri last activated a workspace on each output, by output name, or changed
    /// which workspaces an output has, since the initial state: each starts an animation
    /// whose end niri doesn't report.
    activated: HashMap<String, Instant>,
    /// When niri last moved, resized or floated each window, by id, moved it to another
    /// workspace or opened it, since the initial state, and the time before: a floating
    /// window animates to the place niri reports at once.
    relaid: HashMap<u64, Stamps>,
    /// When niri last relaid a floating window on the workspace each output shows, by
    /// output name, or one that was floating there: a window that moves off an element
    /// still covers it while it animates away.
    floated: HashMap<String, Instant>,
    /// When niri last opened or closed the overview, which animates every output, or when
    /// this replica got its initial state: a switch may have been under way as the server
    /// started reading, or have started while the stream was down.
    everywhere: Option<Instant>,
    /// When the windows on each output last moved since the initial state, by output name
    /// (`scene::moved`), or when this replica got its initial state.
    shifted: HashMap<String, Shifted>,
}

impl Replica {
    fn apply(&mut self, seq: u64, event: Event) {
        let initialized = self.initialized();
        let before = initialized.then(|| scene::scenes(&self.state));
        if initialized {
            self.note_animation(&event);
        }
        self.workspaces |= matches!(event, Event::WorkspacesChanged { .. });
        self.windows |= matches!(event, Event::WindowsChanged { .. });
        self.overview |= matches!(event, Event::OverviewOpenedOrClosed { .. });
        if let Event::ConfigLoaded { failed } = event {
            self.config_failed = Some(failed);
        }
        self.state.apply(event);
        if let Some(before) = before {
            let at = Instant::now();
            for (output, what) in scene::moved(&before, &scene::scenes(&self.state)) {
                self.shifted.insert(output, Shifted { at, what });
            }
        }
        self.seq = seq;
        if !initialized && self.initialized() {
            let at = Instant::now();
            self.everywhere = Some(at);
            // A switch or a move may have been under way as the server started reading, or
            // have started while the stream was down.
            let what = if self.connection > 1 {
                RECONNECTED
            } else {
                STARTED
            };
            for output in scene::scenes(&self.state).into_keys() {
                let what = what.to_owned();
                self.shifted.insert(output, Shifted { at, what });
            }
        }
    }

    const fn initialized(&self) -> bool {
        self.workspaces && self.windows && self.overview
    }

    fn note_animation(&mut self, event: &Event) {
        let now = Instant::now();
        if let Event::WorkspaceActivated { id, .. } = event
            && let Some(output) = self
                .state
                .workspaces
                .workspaces
                .get(id)
                .and_then(|workspace| workspace.output.clone())
        {
            self.activated.insert(output, now);
        }
        if let Event::WorkspacesChanged { workspaces } = event {
            // niri sends a switch as part of this event, not as `WorkspaceActivated`, when
            // a workspace was also added, removed or moved in the same refresh.
            for output in rearranged(self.state.workspaces.workspaces.values(), workspaces) {
                self.activated.insert(output, now);
            }
        }
        if matches!(event, Event::OverviewOpenedOrClosed { .. }) {
            self.everywhere = Some(now);
        }
        let relaid = relaid_by(&self.state.windows.windows, event);
        for output in self.floating_outputs(event, &relaid) {
            self.floated.insert(output, now);
        }
        for id in relaid {
            let before = self.relaid.get(&id).map(|stamps| stamps.last);
            self.relaid.insert(id, Stamps { last: now, before });
        }
        if let Event::WindowClosed { id } = event {
            self.relaid.remove(id);
        }
    }

    /// The outputs where a window among `ids` floated on the shown workspace before `event`
    /// or floats there after it. A window on a workspace not shown covers nothing.
    fn floating_outputs(&self, event: &Event, ids: &[u64]) -> Vec<String> {
        let known = &self.state.windows.windows;
        let after = |id: u64| -> Option<&Window> {
            if let Event::WindowsChanged { windows } = event {
                return windows.iter().find(|window| window.id == id);
            }
            if let Event::WindowOpenedOrChanged { window } = event {
                return (window.id == id).then_some(window);
            }
            None
        };
        ids.iter()
            .flat_map(|id| [known.get(id), after(*id)])
            .flatten()
            .filter(|window| window.is_floating)
            .filter_map(|window| {
                let workspace = self
                    .state
                    .workspaces
                    .workspaces
                    .get(&window.workspace_id?)?;
                workspace.output.clone().filter(|_| workspace.is_active)
            })
            .collect()
    }

    /// When the view on `output`, or `window` on it, last started to move, as far as niri
    /// reported it: a floating window there moving, resizing or opening counts, since it
    /// may cover `window`'s elements, or stop covering them, only once it has animated.
    fn animated(&self, output: &str, window: u64) -> Option<Instant> {
        let latest = self.activated.get(output).copied().max(self.everywhere);
        let latest = latest.max(self.floated.get(output).copied());
        latest.max(self.relaid.get(&window).map(|stamps| stamps.last))
    }

    /// How the view on `output`, or `window` on it, stands `settle` after niri last
    /// reported it moving.
    fn motion(&self, output: &str, window: u64, settle: Duration) -> Motion {
        if self
            .animated(output, window)
            .is_none_or(|at| at.elapsed() >= settle)
        {
            return Motion::Settled;
        }
        let restless = self.relaid.get(&window).is_some_and(|stamps| {
            stamps.last.elapsed() < settle
                && stamps
                    .before
                    .is_some_and(|before| stamps.last.duration_since(before) < settle)
        });
        if restless {
            Motion::Restless
        } else {
            Motion::Moving
        }
    }
}

/// When niri last relaid a window, and the time before that.
#[derive(Debug, Clone, Copy)]
struct Stamps {
    last: Instant,
    before: Option<Instant>,
}

/// Whether the view an element is shown in may still be moving.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Motion {
    /// Nothing niri reported moved it within the settle interval.
    Settled,
    /// A workspace switch, the overview, or the element's window moving started within it.
    Moving,
    /// niri moved or resized the element's window again within the settle interval of the
    /// time before, as an app that keeps resizing itself does: waiting may never help.
    Restless,
}

/// The outputs whose workspaces, or whose active workspace, differ between `before` and
/// `after`.
fn rearranged<'a>(
    before: impl Iterator<Item = &'a Workspace>,
    after: &'a [Workspace],
) -> Vec<String> {
    let before = by_output(before);
    let after = by_output(after.iter());
    let outputs: BTreeSet<&str> = before.keys().chain(after.keys()).copied().collect();
    outputs
        .into_iter()
        .filter(|output| before.get(output) != after.get(output))
        .map(str::to_owned)
        .collect()
}

/// Each output's workspaces, and the active one among them.
fn by_output<'a>(
    workspaces: impl Iterator<Item = &'a Workspace>,
) -> BTreeMap<&'a str, (BTreeSet<u64>, Option<u64>)> {
    let mut outputs: BTreeMap<&str, (BTreeSet<u64>, Option<u64>)> = BTreeMap::new();
    for workspace in workspaces {
        let Some(output) = workspace.output.as_deref() else {
            continue;
        };
        let (ids, active) = outputs.entry(output).or_default();
        ids.insert(workspace.id);
        if workspace.is_active {
            *active = Some(workspace.id);
        }
    }
    outputs
}

/// What `status` reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StreamState {
    Connected,
    Disconnected,
    SchemaIncompatible,
}

/// One snapshot of the desktop, taken from the replayed state at one moment.
#[derive(Debug, Serialize)]
pub(crate) struct DesktopState {
    /// By id.
    windows: Vec<Window>,
    /// By output, then index.
    workspaces: Vec<Workspace>,
    /// niri reports no focused window while keyboard focus is outside the layout, for
    /// example on a layer-shell panel, the lock screen or the overview.
    focused_window: Option<u64>,
    overview_open: bool,
    keyboard_layouts: Option<KeyboardLayouts>,
}

/// The tools' handle on the stream.
#[derive(Debug, Clone)]
pub(crate) struct EventStream {
    connection: watch::Receiver<Connection>,
    updates: broadcast::Sender<Update>,
}

/// The reader task's ends of the channels.
#[derive(Debug)]
struct Senders {
    connection: watch::Sender<Connection>,
    updates: broadcast::Sender<Update>,
}

impl EventStream {
    /// Starts the reader task on the current Tokio runtime.
    pub(crate) fn spawn(socket: PathBuf) -> Self {
        Self::start(
            move || {
                let socket = socket.clone();
                async move { UnixStream::connect(&socket).await }
            },
            RECONNECT_DELAY,
        )
    }

    fn start<S, F>(connect: impl FnMut() -> F + Send + 'static, reconnect_delay: Duration) -> Self
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
        F: Future<Output = std::io::Result<S>> + Send + 'static,
    {
        let (sender, connection) = watch::channel(Connection::Connecting { last_error: None });
        let (updates, _) = broadcast::channel(UPDATES);
        let senders = Senders {
            connection: sender,
            updates: updates.clone(),
        };
        tokio::spawn(run(connect, senders, reconnect_delay));
        Self {
            connection,
            updates,
        }
    }

    pub(crate) fn state(&self) -> StreamState {
        match &*self.connection.borrow() {
            Connection::Connected(replica) if replica.initialized() => StreamState::Connected,
            Connection::Connected(_) | Connection::Connecting { .. } => StreamState::Disconnected,
            Connection::SchemaIncompatible { .. } => StreamState::SchemaIncompatible,
        }
    }

    /// The connection whose initialized state the stream holds, counted from 1; none while
    /// it holds none.
    pub(crate) fn connection(&self) -> Option<u64> {
        match &*self.connection.borrow() {
            Connection::Connected(replica) if replica.initialized() => Some(replica.connection),
            Connection::Connected(_)
            | Connection::Connecting { .. }
            | Connection::SchemaIncompatible { .. } => None,
        }
    }

    /// Whether niri's last config load failed, as the stream last said; none until it has
    /// said it on the current connection. Doesn't wait.
    pub(crate) fn config_failed(&self) -> Option<bool> {
        match &*self.connection.borrow() {
            Connection::Connected(replica) => replica.config_failed,
            Connection::Connecting { .. } | Connection::SchemaIncompatible { .. } => None,
        }
    }

    /// Whether niri activated a workspace on `output`, opened or closed the overview, or
    /// moved, resized, floated or opened `window` or a floating window on the workspace
    /// `output` shows within `settle`, so that the view there may still be moving, and
    /// whether the window keeps moving. Waits up to two seconds for niri's initial state, as
    /// after a reconnect, and fails with the stream's error without it.
    pub(crate) async fn motion(
        &self,
        output: &str,
        window: u64,
        settle: Duration,
    ) -> Result<Motion, ToolError> {
        self.current(DEADLINE, |replica| replica.motion(output, window, settle))
            .await
    }

    /// The current desktop. Waits up to two seconds for niri's initial state, for
    /// example right after the server starts or reconnects.
    pub(crate) async fn desktop(&self) -> Result<DesktopState, ToolError> {
        self.desktop_within(DEADLINE).await
    }

    async fn desktop_within(&self, deadline: Duration) -> Result<DesktopState, ToolError> {
        self.current(deadline, |replica| snapshot(&replica.state))
            .await
    }

    /// When the windows on `output` last moved, and how, since the initial state of the
    /// current connection, and which connection that is. Waits up to two seconds for niri's
    /// initial state.
    pub(crate) async fn shifted(&self, output: &str) -> Result<Moves, ToolError> {
        self.current(DEADLINE, |replica| Moves {
            connection: replica.connection,
            shifted: replica.shifted.get(output).cloned(),
        })
        .await
    }

    /// Registers a waiter for an action: from now on it sees every event niri sends, on top
    /// of the current state. Waits up to two seconds for niri's initial state.
    pub(crate) async fn waiter(&self) -> Result<Waiter, ToolError> {
        // Subscribed before the state is read, so no event falls between the two; the
        // waiter skips events the state already holds by their number.
        let updates = self.updates.subscribe();
        let (view, numbers) = self
            .current(DEADLINE, |replica| {
                let numbers = Numbers {
                    seq: replica.seq,
                    connection: replica.connection,
                };
                (View::of(&replica.state), numbers)
            })
            .await?;
        Ok(Waiter::new(view, numbers, updates))
    }

    /// Reads the initialized replica, waiting up to `deadline` for it.
    async fn current<T>(
        &self,
        deadline: Duration,
        read: impl FnOnce(&Replica) -> T,
    ) -> Result<T, ToolError> {
        let mut connection = self.connection.clone();
        let settled = |current: &Connection| match current {
            Connection::Connected(replica) => replica.initialized(),
            Connection::SchemaIncompatible { .. } => true,
            Connection::Connecting { .. } => false,
        };
        // Whatever the wait ends with, the current value below says what to report. Drop
        // the guard it may return before reading that value.
        drop(tokio::time::timeout(deadline, connection.wait_for(settled)).await);
        let current = connection.borrow();
        match &*current {
            Connection::Connected(replica) if replica.initialized() => Ok(read(replica)),
            Connection::Connected(_) => Err(ToolError::new(
                ErrorName::DeadlineExceeded,
                format!("niri's event stream sent no initial state within {deadline:?}"),
            )),
            Connection::Connecting {
                last_error: Some(error),
            } => Err(ToolError::new(
                error.name,
                format!(
                    "niri's event stream is reconnecting after: {}",
                    error.detail
                ),
            )),
            // Still on the first connect or its reply, which have the same deadline.
            Connection::Connecting { last_error: None } => Err(ToolError::new(
                ErrorName::DeadlineExceeded,
                format!("niri's event stream didn't connect within {deadline:?}"),
            )),
            Connection::SchemaIncompatible { reason } => Err(ToolError::new(
                ErrorName::UpstreamError,
                format!("{reason}; the event stream stays stopped until the server restarts"),
            )),
        }
    }
}

impl DesktopState {
    /// Drops every window's title, which the lock screen hides.
    pub(crate) fn hide_titles(&mut self) {
        for window in &mut self.windows {
            window.title = None;
        }
    }
}

fn snapshot(state: &EventStreamState) -> DesktopState {
    let mut windows: Vec<Window> = state.windows.windows.values().cloned().collect();
    windows.sort_by_key(|window| window.id);
    let mut workspaces: Vec<Workspace> = state.workspaces.workspaces.values().cloned().collect();
    workspaces.sort_by(|a, b| (&a.output, a.idx).cmp(&(&b.output, b.idx)));
    DesktopState {
        focused_window: windows
            .iter()
            .find(|window| window.is_focused)
            .map(|window| window.id),
        windows,
        workspaces,
        overview_open: state.overview.is_open,
        keyboard_layouts: state.keyboard_layouts.keyboard_layouts.clone(),
    }
}

/// How one connection ended.
#[derive(Debug, PartialEq, Eq)]
enum Ended {
    Disconnected(ToolError),
    Unparsable(String),
    /// niri-ipc's reducer panicked on an event, with the event's type name and the
    /// panic's message.
    Panicked(String),
}

/// Connects, reads until the connection ends, and reconnects, until a second
/// unparsable event, an event the reducer panics on, or until no tool holds the stream
/// any more.
async fn run<S, F>(mut connect: impl FnMut() -> F, senders: Senders, reconnect_delay: Duration)
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: Future<Output = std::io::Result<S>>,
{
    let sender = &senders.connection;
    let mut parse_failures = 0;
    let mut numbers = Numbers::default();
    loop {
        let ended = tokio::select! {
            () = sender.closed() => return,
            ended = session(&mut connect, &senders, &mut numbers) => ended,
        };
        // No waiter may go on from a replica that is gone. Nobody listening is fine.
        senders.updates.send(Update::Reset(numbers.connection)).ok();
        match ended {
            Ended::Unparsable(event) => {
                parse_failures += 1;
                if parse_failures >= PARSE_FAILURES {
                    sender.send_replace(Connection::SchemaIncompatible {
                        reason: format!("niri sent an event this build can't parse ({event})"),
                    });
                    return;
                }
                sender.send_replace(Connection::Connecting {
                    last_error: Some(ToolError::new(
                        ErrorName::UpstreamError,
                        format!("unparsable event {event}"),
                    )),
                });
            }
            Ended::Panicked(reason) => {
                sender.send_replace(Connection::SchemaIncompatible { reason });
                return;
            }
            Ended::Disconnected(error) => {
                sender.send_replace(Connection::Connecting {
                    last_error: Some(error),
                });
                tokio::select! {
                    () = sender.closed() => return,
                    () = tokio::time::sleep(reconnect_delay) => {}
                }
            }
        }
    }
}

/// One connection, from connecting until it ends.
async fn session<S, F>(
    connect: &mut impl FnMut() -> F,
    senders: &Senders,
    numbers: &mut Numbers,
) -> Ended
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: Future<Output = std::io::Result<S>>,
{
    match tokio::time::timeout(DEADLINE, connect()).await {
        Ok(Ok(stream)) => read(stream, senders, numbers).await,
        Ok(Err(error)) => Ended::Disconnected(ToolError::new(
            ErrorName::NiriUnavailable,
            format!("connect: {error}"),
        )),
        Err(_) => Ended::Disconnected(ToolError::new(
            ErrorName::DeadlineExceeded,
            format!("connect: no answer within {DEADLINE:?}"),
        )),
    }
}

/// Requests the event stream on `stream` and applies every event to a fresh replica, then
/// passes it on to the waiters with its number. An event the reducer panics on reaches
/// no waiter.
async fn read(
    stream: impl AsyncRead + AsyncWrite + Unpin,
    senders: &Senders,
    numbers: &mut Numbers,
) -> Ended {
    let mut stream = BufReader::new(stream);
    if let Err(error) = start(&mut stream).await {
        return Ended::Disconnected(error);
    }
    numbers.connection += 1;
    senders
        .connection
        .send_replace(Connection::Connected(Box::new(Replica {
            seq: numbers.seq,
            connection: numbers.connection,
            ..Replica::default()
        })));
    let mut line = String::new();
    loop {
        line.clear();
        match stream.read_line(&mut line).await {
            Ok(0) => return Ended::Disconnected(unavailable("niri closed the event stream")),
            Ok(_) => {}
            Err(error) => return Ended::Disconnected(unavailable(format!("read event: {error}"))),
        }
        let event = match parse(&line) {
            Ok(Some(event)) => event,
            Ok(None) => continue,
            Err(name) => return Ended::Unparsable(name),
        };
        numbers.seq += 1;
        let seq = numbers.seq;
        let mut panicked = None;
        senders.connection.send_modify(|connection| {
            if let Connection::Connected(replica) = connection {
                // The half-applied replica is replaced right after, so nothing reads it.
                let applied =
                    panic::catch_unwind(AssertUnwindSafe(|| replica.apply(seq, event.clone())));
                panicked = applied.err();
            }
        });
        if let Some(payload) = panicked {
            return Ended::Panicked(format!(
                "niri-ipc's state panicked on a {} event: {}",
                name(&serde_json::from_str(&line).unwrap_or_default()),
                message(&*payload)
            ));
        }
        senders
            .updates
            .send(Update::Event(seq, Box::new(event)))
            .ok();
    }
}

/// Sends `Request::EventStream` and reads niri's `Handled` reply within the deadline. The
/// error names match the per-request client's.
async fn start(
    stream: &mut BufReader<impl AsyncRead + AsyncWrite + Unpin>,
) -> Result<(), ToolError> {
    let upstream = |detail: String| ToolError::new(ErrorName::UpstreamError, detail);
    let exchange = async {
        let mut request = serde_json::to_vec(&Request::EventStream)
            .map_err(|error| upstream(format!("encode the event stream request: {error}")))?;
        request.push(b'\n');
        stream
            .get_mut()
            .write_all(&request)
            .await
            .map_err(|error| unavailable(format!("request the event stream: {error}")))?;
        let mut reply = String::new();
        let read = stream
            .read_line(&mut reply)
            .await
            .map_err(|error| unavailable(format!("read the event stream reply: {error}")))?;
        if read == 0 {
            return Err(unavailable(
                "niri closed the connection without an event stream reply",
            ));
        }
        match serde_json::from_str::<Reply>(&reply) {
            Ok(Ok(Response::Handled)) => Ok(()),
            Ok(Err(message)) => Err(upstream(format!("niri replied: {message}"))),
            Ok(Ok(_)) => Err(upstream(
                "niri answered the event stream request with another response".to_owned(),
            )),
            Err(error) => Err(upstream(format!("unreadable event stream reply: {error}"))),
        }
    };
    tokio::time::timeout(DEADLINE, exchange)
        .await
        .unwrap_or_else(|_| {
            Err(ToolError::new(
                ErrorName::DeadlineExceeded,
                format!("no event stream reply within {DEADLINE:?}"),
            ))
        })
}

/// Whether niri's last config load failed, from an event stream of its own that ends once
/// niri has said so, as it does on every new stream, all within the deadline.
pub(crate) async fn config_failed(socket: &Path) -> Result<bool, ToolError> {
    let read = async {
        let stream = UnixStream::connect(socket)
            .await
            .map_err(|error| unavailable(format!("connect: {error}")))?;
        config_loaded(BufReader::new(stream)).await
    };
    tokio::time::timeout(DEADLINE, read)
        .await
        .unwrap_or_else(|_| {
            Err(ToolError::new(
                ErrorName::DeadlineExceeded,
                format!("niri said nothing of its config within {DEADLINE:?}"),
            ))
        })
}

async fn config_loaded(
    mut stream: BufReader<impl AsyncRead + AsyncWrite + Unpin>,
) -> Result<bool, ToolError> {
    start(&mut stream).await?;
    let mut line = String::new();
    loop {
        line.clear();
        if stream
            .read_line(&mut line)
            .await
            .map_err(|error| unavailable(format!("read event: {error}")))?
            == 0
        {
            return Err(unavailable(
                "niri closed the event stream before it said how its config loaded",
            ));
        }
        // Only this kind is parsed: the others may be large, or of kinds this build
        // doesn't know.
        if line.starts_with("{\"ConfigLoaded\"")
            && let Ok(Event::ConfigLoaded { failed }) = serde_json::from_str(&line)
        {
            return Ok(failed);
        }
    }
}

fn unavailable(detail: impl Into<String>) -> ToolError {
    ToolError::new(ErrorName::NiriUnavailable, detail)
}

/// Parses one event line: `None`, unparsed, for an event of a kind in `IGNORED`. On
/// failure, returns the event's type name (`name`).
fn parse(line: &str) -> Result<Option<Event>, String> {
    let value: serde_json::Value =
        serde_json::from_str(line).map_err(|_| "a line that isn't JSON".to_owned())?;
    let name = name(&value);
    if value.as_object().is_some_and(|object| object.len() == 1) && IGNORED.contains(&name.as_str())
    {
        return Ok(None);
    }
    serde_json::from_value(value).map(Some).map_err(|_| name)
}

/// The event's type name: the single key of the JSON object, as niri serializes its
/// `Event` enum.
fn name(value: &serde_json::Value) -> String {
    value
        .as_object()
        .and_then(|object| object.keys().next().cloned())
        .unwrap_or_else(|| "a value that isn't an object".to_owned())
}

/// A panic's message, which `panic!` and `expect` give as a `&str` or a `String`.
fn message(payload: &(dyn Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("a panic without a message")
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use tokio::io::{AsyncReadExt as _, DuplexStream, duplex};

    use super::*;

    /// A workspace on `output`, shown or not.
    fn workspace_on(id: u64, output: &str, active: bool) -> Workspace {
        serde_json::from_value(serde_json::json!({
            "id": id, "idx": 1, "name": null, "output": output, "is_urgent": false,
            "is_active": active, "is_focused": active, "active_window_id": null
        }))
        .unwrap()
    }

    // A workspace switch animates on its own output, the overview on every output, and
    // niri's initial state counts as a change on every output, on every connection.
    #[tokio::test(start_paused = true)]
    async fn a_workspace_switch_or_the_overview_animates_the_outputs_it_moves() {
        let mut replica = Replica {
            connection: 1,
            ..Replica::default()
        };
        let workspaces = vec![
            workspace_on(1, "DP-1", true),
            workspace_on(2, "DP-1", false),
            workspace_on(3, "HDMI-A-1", true),
        ];
        replica.apply(1, Event::WorkspacesChanged { workspaces });
        replica.apply(2, Event::WindowsChanged { windows: vec![] });
        replica.apply(3, Event::OverviewOpenedOrClosed { is_open: false });
        // A switch or a move may have been under way when the server started reading.
        let started = Instant::now();
        assert_eq!(replica.animated("DP-1", 9), Some(started));
        let stamp = replica.shifted.get("DP-1").cloned();
        let what = stamp.map(|shifted| (shifted.at, shifted.what));
        assert_eq!(what, Some((started, STARTED.to_owned())));
        tokio::time::advance(Duration::from_secs(5)).await;
        let switched = Instant::now();
        replica.apply(
            4,
            Event::WorkspaceActivated {
                id: 2,
                focused: true,
            },
        );
        assert_eq!(replica.animated("DP-1", 9), Some(switched));
        assert_eq!(replica.animated("HDMI-A-1", 9), Some(started));
        tokio::time::advance(Duration::from_secs(5)).await;
        let toggled = Instant::now();
        replica.apply(5, Event::OverviewOpenedOrClosed { is_open: true });
        assert_eq!(replica.animated("DP-1", 9), Some(toggled));
        assert_eq!(replica.animated("HDMI-A-1", 9), Some(toggled));

        // After a reconnect, a switch may have started while the stream was down, so the
        // initial state counts as a change on every output.
        tokio::time::advance(Duration::from_secs(5)).await;
        let mut rebuilt = Replica {
            connection: 2,
            ..Replica::default()
        };
        let shown = vec![workspace_on(1, "DP-1", true)];
        rebuilt.apply(6, Event::WorkspacesChanged { workspaces: shown });
        rebuilt.apply(7, Event::WindowsChanged { windows: vec![] });
        assert_eq!(rebuilt.animated("DP-1", 9), None);
        rebuilt.apply(8, Event::OverviewOpenedOrClosed { is_open: false });
        assert_eq!(rebuilt.animated("DP-1", 9), Some(Instant::now()));
        assert_eq!(rebuilt.animated("HDMI-A-1", 9), Some(Instant::now()));
        // A pixel aim takes the same uncertainty: every output shown counts as moved then,
        // later than any capture of the connection before.
        let stamped = rebuilt.shifted.get("DP-1").map(|shifted| shifted.at);
        assert_eq!(stamped, Some(Instant::now()));
    }

    // niri reports a floating window's new place at once and animates it there: a move,
    // resize, float or workspace change of a window, or its opening, marks that window and
    // no other. A title or focus change doesn't, and a closed window is forgotten.
    #[tokio::test(start_paused = true)]
    async fn moving_a_window_animates_that_window_only() {
        use crate::niri::waiter::tests::window;
        let mut replica = Replica::default();
        let shown = vec![workspace_on(1, "DP-1", true)];
        replica.apply(1, Event::WorkspacesChanged { workspaces: shown });
        let first = window(7, None, 1, true);
        let windows = vec![first.clone()];
        replica.apply(2, Event::WindowsChanged { windows });
        replica.apply(3, Event::OverviewOpenedOrClosed { is_open: false });
        let started = Instant::now();
        tokio::time::advance(Duration::from_secs(5)).await;
        let retitled = Window {
            title: Some("another".to_owned()),
            is_focused: false,
            ..first.clone()
        };
        replica.apply(4, Event::WindowOpenedOrChanged { window: retitled });
        assert_eq!(replica.animated("DP-1", 7), Some(started));
        let moved = Instant::now();
        let mut layout = first.layout.clone();
        layout.tile_pos_in_workspace_view = Some((40.0, 0.0));
        let changes = vec![(7, layout)];
        replica.apply(5, Event::WindowLayoutsChanged { changes });
        assert_eq!(replica.animated("DP-1", 7), Some(moved));
        assert_eq!(replica.animated("DP-1", 8), Some(started));
        tokio::time::advance(Duration::from_secs(5)).await;
        let opened = Instant::now();
        let second = window(8, None, 1, false);
        replica.apply(6, Event::WindowOpenedOrChanged { window: second });
        assert_eq!(replica.animated("DP-1", 8), Some(opened));
        assert_eq!(replica.animated("DP-1", 7), Some(moved));
        replica.apply(7, Event::WindowClosed { id: 8 });
        assert_eq!(replica.animated("DP-1", 8), Some(started));
    }

    // A window niri moves or resizes again within the settle interval of the time before
    // may keep doing so, as an app that keeps fitting its window to its content does. One
    // moved once, or twice far apart, is only moving, and another window is untouched.
    #[tokio::test(start_paused = true)]
    async fn a_window_relaid_twice_within_the_settle_interval_is_restless() {
        use crate::niri::waiter::tests::window;
        let settle = Duration::from_secs(1);
        let mut replica = Replica::default();
        let shown = vec![workspace_on(1, "DP-1", true)];
        replica.apply(1, Event::WorkspacesChanged { workspaces: shown });
        let first = window(7, None, 1, true);
        let resized = |width| {
            let mut layout = first.layout.clone();
            layout.tile_size = (width, 1.0);
            Event::WindowLayoutsChanged {
                changes: vec![(7, layout)],
            }
        };
        let windows = vec![first.clone(), window(8, None, 1, false)];
        replica.apply(2, Event::WindowsChanged { windows });
        replica.apply(3, Event::OverviewOpenedOrClosed { is_open: false });
        let motion = |held: &Replica, id| held.motion("DP-1", id, settle);
        replica.apply(4, resized(10.0));
        assert_eq!(motion(&replica, 7), Motion::Moving);
        tokio::time::advance(Duration::from_secs(2)).await;
        assert_eq!(motion(&replica, 7), Motion::Settled);
        replica.apply(5, resized(20.0));
        assert_eq!(motion(&replica, 7), Motion::Moving);
        tokio::time::advance(Duration::from_millis(500)).await;
        replica.apply(6, resized(30.0));
        assert_eq!(motion(&replica, 7), Motion::Restless);
        assert_eq!(motion(&replica, 8), Motion::Settled);
        tokio::time::advance(settle).await;
        assert_eq!(motion(&replica, 7), Motion::Settled);
    }

    // A floating window that moves off an element still covers it while it animates, so
    // every window's elements on that output wait as for their own window moving: after
    // another floating window there moves, stops floating or opens. A tiled window moving,
    // a floating one on another output, or one on a workspace the output doesn't show,
    // doesn't count.
    #[tokio::test(start_paused = true)]
    async fn a_floating_window_relaid_on_an_output_moves_the_view_there() {
        use crate::niri::waiter::tests::window;
        let floating = |id, workspace| Window {
            is_floating: true,
            ..window(id, None, workspace, false)
        };
        let moved = |window: &Window| {
            let mut layout = window.layout.clone();
            layout.tile_pos_in_workspace_view = Some((40.0, 0.0));
            Event::WindowLayoutsChanged {
                changes: vec![(window.id, layout)],
            }
        };
        let mut replica = Replica::default();
        let shown = vec![
            workspace_on(1, "DP-1", true),
            workspace_on(2, "HDMI-A-1", true),
            workspace_on(3, "DP-1", false),
        ];
        replica.apply(1, Event::WorkspacesChanged { workspaces: shown });
        let tiled = window(9, None, 1, false);
        let elsewhere = floating(10, 2);
        let hidden = floating(12, 3);
        let windows = vec![
            floating(7, 1),
            floating(8, 1),
            tiled.clone(),
            elsewhere.clone(),
            hidden.clone(),
        ];
        replica.apply(2, Event::WindowsChanged { windows });
        replica.apply(3, Event::OverviewOpenedOrClosed { is_open: false });
        let started = Instant::now();
        tokio::time::advance(Duration::from_secs(5)).await;
        replica.apply(4, moved(&tiled));
        replica.apply(5, moved(&elsewhere));
        replica.apply(6, moved(&hidden));
        assert_eq!(replica.animated("DP-1", 7), Some(started));
        let covering = Instant::now();
        replica.apply(7, moved(&floating(8, 1)));
        assert_eq!(replica.animated("DP-1", 7), Some(covering));
        tokio::time::advance(Duration::from_secs(5)).await;
        let tiling = Instant::now();
        let tiled_now = window(8, None, 1, false);
        replica.apply(8, Event::WindowOpenedOrChanged { window: tiled_now });
        assert_eq!(replica.animated("DP-1", 7), Some(tiling));
        tokio::time::advance(Duration::from_secs(5)).await;
        let opened = Instant::now();
        let opening = floating(11, 1);
        replica.apply(9, Event::WindowOpenedOrChanged { window: opening });
        assert_eq!(replica.animated("DP-1", 7), Some(opened));
    }

    // niri reports a switch inside `WorkspacesChanged` when a workspace was also added,
    // removed or moved: the outputs whose shown workspace or set of workspaces changed
    // animate, and the others don't.
    #[tokio::test(start_paused = true)]
    async fn a_switch_reported_with_the_whole_workspace_list_animates_its_output() {
        let mut replica = Replica::default();
        let workspaces = |active_on_dp1: u64, extra: bool| {
            let list = [
                workspace_on(1, "DP-1", active_on_dp1 == 1),
                workspace_on(2, "DP-1", active_on_dp1 == 2),
                workspace_on(3, "HDMI-A-1", true),
            ];
            let added = extra.then(|| workspace_on(4, "HDMI-A-1", false));
            Event::WorkspacesChanged {
                workspaces: list.into_iter().chain(added).collect(),
            }
        };
        replica.apply(1, workspaces(1, false));
        replica.apply(2, Event::WindowsChanged { windows: vec![] });
        replica.apply(3, Event::OverviewOpenedOrClosed { is_open: false });
        let started = Instant::now();
        tokio::time::advance(Duration::from_secs(5)).await;
        replica.apply(4, workspaces(1, false));
        assert_eq!(replica.animated("DP-1", 9), Some(started));
        let switched = Instant::now();
        replica.apply(5, workspaces(2, false));
        assert_eq!(replica.animated("DP-1", 9), Some(switched));
        assert_eq!(replica.animated("HDMI-A-1", 9), Some(started));
        tokio::time::advance(Duration::from_secs(5)).await;
        let added = Instant::now();
        replica.apply(6, workspaces(2, true));
        assert_eq!(replica.animated("DP-1", 9), Some(switched));
        assert_eq!(replica.animated("HDMI-A-1", 9), Some(added));
    }

    const HANDLED: &str = "{\"Ok\":\"Handled\"}\n";
    const WORKSPACES: &str = "{\"WorkspacesChanged\":{\"workspaces\":[{\"id\":2,\"idx\":2,\"name\":null,\"output\":\"DP-1\",\"is_urgent\":false,\"is_active\":false,\"is_focused\":false,\"active_window_id\":null},{\"id\":1,\"idx\":1,\"name\":null,\"output\":\"DP-1\",\"is_urgent\":false,\"is_active\":true,\"is_focused\":true,\"active_window_id\":7}]}}\n";
    const WINDOWS: &str = "{\"WindowsChanged\":{\"windows\":[{\"id\":9,\"title\":\"b\",\"app_id\":\"foot\",\"pid\":2,\"workspace_id\":1,\"is_focused\":false,\"is_floating\":true,\"is_urgent\":false,\"layout\":{\"pos_in_scrolling_layout\":null,\"tile_size\":[400.0,300.0],\"window_size\":[400,300],\"tile_pos_in_workspace_view\":[0.0,0.0],\"window_offset_in_tile\":[0.0,0.0]}},{\"id\":7,\"title\":\"a\",\"app_id\":\"firefox\",\"pid\":1,\"workspace_id\":1,\"is_focused\":true,\"is_floating\":false,\"is_urgent\":false,\"layout\":{\"pos_in_scrolling_layout\":[1,1],\"tile_size\":[800.0,600.0],\"window_size\":[800,600],\"tile_pos_in_workspace_view\":null,\"window_offset_in_tile\":[0.0,0.0]}}]}}\n";
    const LAYOUTS: &str = "{\"KeyboardLayoutsChanged\":{\"keyboard_layouts\":{\"names\":[\"English (US)\"],\"current_idx\":0}}}\n";
    const OVERVIEW: &str = "{\"OverviewOpenedOrClosed\":{\"is_open\":false}}\n";
    const UNKNOWN: &str = "{\"NotARealEvent\":{}}\n";
    const CONFIG_FAILED: &str = "{\"ConfigLoaded\":{\"failed\":true}}\n";
    /// A cast as niri `main` after 26.04 reports grim's capture, of a kind niri-ipc 26.4.0
    /// doesn't have.
    const CAST_OF_UNKNOWN_KIND: &str = "{\"CastsChanged\":{\"casts\":[{\"stream_id\":3,\"session_id\":1,\"kind\":\"ExtImageCopyCapture\",\"target\":{\"Output\":{\"name\":\"winit\"}},\"is_dynamic_target\":false,\"is_active\":true,\"pid\":40,\"pw_node_id\":null}]}}\n";
    /// The end of that cast, which parses, though no start of it was applied.
    const CAST_STOPPED: &str = "{\"CastStopped\":{\"stream_id\":3}}\n";
    /// Sent by niri `main` after 26.04 on connect and when the touchpad is toggled;
    /// niri-ipc 26.4.0 doesn't have this event variant.
    const TOUCHPAD_TOGGLED: &str = "{\"TouchpadToggled\":{\"on\":true}}\n";
    /// The close of a window niri never reported, which niri-ipc's reducer panics on.
    const CLOSED_UNKNOWN: &str = "{\"WindowClosed\":{\"id\":42}}\n";
    const UNPARSABLE_WINDOWS: &str = "{\"WindowsChanged\":{\"windows\":[{\"id\":\"nine\"}]}}\n";
    const OPENED: &str = "{\"WindowOpenedOrChanged\":{\"window\":{\"id\":11,\"title\":\"c\",\"app_id\":\"foot\",\"pid\":3,\"workspace_id\":1,\"is_focused\":false,\"is_floating\":true,\"is_urgent\":false,\"layout\":{\"pos_in_scrolling_layout\":null,\"tile_size\":[400.0,300.0],\"window_size\":[400,300],\"tile_pos_in_workspace_view\":[0.0,0.0],\"window_offset_in_tile\":[0.0,0.0]}}}}\n";
    /// Longer than any wait in these tests, so the task doesn't reconnect during one.
    const NO_RETRY: Duration = Duration::from_secs(600);
    /// Longer than the two-second handshake deadline. Paused time makes it instant.
    const WAIT: Duration = Duration::from_secs(5);

    /// Connections the reader task gets, in order. With none left, connecting fails.
    fn connector(
        streams: Vec<DuplexStream>,
    ) -> impl FnMut() -> std::future::Ready<std::io::Result<DuplexStream>> {
        let streams = Arc::new(Mutex::new(VecDeque::from(streams)));
        move || {
            std::future::ready(
                streams
                    .lock()
                    .unwrap()
                    .pop_front()
                    .ok_or_else(|| std::io::Error::other("no niri")),
            )
        }
    }

    /// The niri end of a connection, for tests that drive it step by step.
    struct Niri(DuplexStream);

    impl Niri {
        fn pair() -> (DuplexStream, Self) {
            let (client, niri) = duplex(1 << 16);
            (client, Self(niri))
        }

        async fn expect_request(&mut self) {
            let mut request = String::new();
            tokio::time::timeout(WAIT, BufReader::new(&mut self.0).read_line(&mut request))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(request, "\"EventStream\"\n");
        }

        async fn send(&mut self, lines: &[&str]) {
            for line in lines {
                self.0.write_all(line.as_bytes()).await.unwrap();
            }
        }

        /// Whether the client closed its end within `WAIT`.
        async fn closed(mut self) -> bool {
            let mut rest = Vec::new();
            tokio::time::timeout(WAIT, self.0.read_to_end(&mut rest))
                .await
                .is_ok()
        }
    }

    /// A niri that reads the request, writes `lines`, then closes if `close`.
    fn niri(lines: Vec<&'static str>, close: bool) -> DuplexStream {
        let (client, mut niri) = Niri::pair();
        tokio::spawn(async move {
            niri.expect_request().await;
            niri.send(&lines).await;
            if !close {
                std::future::pending::<()>().await;
            }
        });
        client
    }

    fn stream(streams: Vec<DuplexStream>) -> EventStream {
        stream_retrying_after(streams, Duration::from_millis(10))
    }

    fn stream_retrying_after(streams: Vec<DuplexStream>, delay: Duration) -> EventStream {
        EventStream::start(connector(streams), delay)
    }

    async fn reconnecting(events: &EventStream) {
        let mut connection = events.connection.clone();
        tokio::time::timeout(
            WAIT,
            connection.wait_for(|current| {
                matches!(
                    current,
                    Connection::Connecting {
                        last_error: Some(_)
                    }
                )
            }),
        )
        .await
        .unwrap()
        .unwrap();
    }

    #[test]
    fn unknown_and_incomplete_events_fail_to_parse() {
        // C11: an unknown variant, and a known one missing a required field.
        assert_eq!(
            parse("{\"NotARealEvent\":{}}").unwrap_err(),
            "NotARealEvent"
        );
        assert_eq!(parse("{\"WindowClosed\":{}}").unwrap_err(), "WindowClosed");
        assert_eq!(parse("not json").unwrap_err(), "a line that isn't JSON");
        // A missing `Option` field is allowed: this is "focus cleared".
        assert!(matches!(
            parse("{\"WindowFocusChanged\":{}}"),
            Ok(Some(Event::WindowFocusChanged { id: None }))
        ));
    }

    #[test]
    fn events_of_an_ignored_kind_are_dropped_whether_or_not_they_parse() {
        assert!(parse(CAST_OF_UNKNOWN_KIND).unwrap().is_none());
        assert!(parse(CAST_STOPPED).unwrap().is_none());
        assert!(
            parse("{\"CastsChanged\":{\"casts\":[]}}")
                .unwrap()
                .is_none()
        );
        assert!(parse(TOUCHPAD_TOGGLED).unwrap().is_none());
        assert_eq!(parse(UNPARSABLE_WINDOWS).unwrap_err(), "WindowsChanged");
        // The kind is the object's only key, as niri writes it.
        let two_keys = "{\"CastStopped\":{},\"WindowClosed\":{}}";
        assert_eq!(parse(two_keys).unwrap_err(), "CastStopped");
    }

    #[tokio::test(start_paused = true)]
    async fn the_initial_burst_gives_a_sorted_snapshot() {
        let events = stream(vec![niri(
            vec![HANDLED, WORKSPACES, WINDOWS, LAYOUTS, OVERVIEW],
            false,
        )]);
        let desktop = serde_json::to_value(events.desktop().await.unwrap()).unwrap();
        assert_eq!(events.state(), StreamState::Connected);
        assert_eq!(desktop["focused_window"], 7);
        assert_eq!(desktop["overview_open"], false);
        assert_eq!(desktop["keyboard_layouts"]["names"][0], "English (US)");
        let ids = |list: &str| {
            desktop[list]
                .as_array()
                .unwrap()
                .iter()
                .map(|item| item["id"].as_u64().unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids("windows"), [7, 9]);
        assert_eq!(ids("workspaces"), [1, 2]);
    }

    #[tokio::test(start_paused = true)]
    async fn later_events_update_the_snapshot() {
        let (client, mut niri) = Niri::pair();
        let events = stream(vec![client]);
        niri.expect_request().await;
        niri.send(&[HANDLED, WORKSPACES, WINDOWS, OVERVIEW]).await;
        assert_eq!(events.desktop().await.unwrap().focused_window, Some(7));
        niri.send(&[
            "{\"WindowFocusChanged\":{\"id\":null}}\n",
            "{\"WindowClosed\":{\"id\":9}}\n",
        ])
        .await;
        let mut connection = events.connection.clone();
        tokio::time::timeout(
            WAIT,
            connection.wait_for(|current| match current {
                Connection::Connected(replica) => !replica.state.windows.windows.contains_key(&9),
                Connection::Connecting { .. } | Connection::SchemaIncompatible { .. } => false,
            }),
        )
        .await
        .unwrap()
        .unwrap();
        let desktop = events.desktop().await.unwrap();
        assert_eq!(desktop.focused_window, None);
        assert_eq!(desktop.windows.len(), 1);
        assert_eq!(desktop.keyboard_layouts, None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_disconnect_drops_the_state_instead_of_serving_it_stale() {
        let events = stream_retrying_after(
            vec![niri(vec![HANDLED, WORKSPACES, WINDOWS, OVERVIEW], true)],
            NO_RETRY,
        );
        reconnecting(&events).await;
        assert_eq!(events.state(), StreamState::Disconnected);
        assert_eq!(events.connection(), None);
        assert_eq!(
            events.desktop().await.unwrap_err(),
            ToolError::new(
                ErrorName::NiriUnavailable,
                "niri's event stream is reconnecting after: niri closed the event stream"
            )
        );
    }

    #[tokio::test(start_paused = true)]
    async fn one_unparsable_event_reconnects_and_a_second_stops_the_stream() {
        let once = stream(vec![
            niri(vec![HANDLED, WORKSPACES, UNKNOWN], false),
            niri(vec![HANDLED, WORKSPACES, WINDOWS, OVERVIEW], false),
        ]);
        assert!(once.desktop().await.is_ok());

        // The count lasts for the stream's lifetime: a healthy connection between the two
        // failures doesn't reset it.
        let (client, mut second) = Niri::pair();
        let twice = stream(vec![niri(vec![HANDLED, UNKNOWN], false), client]);
        second.expect_request().await;
        second.send(&[HANDLED, WORKSPACES, WINDOWS, OVERVIEW]).await;
        assert!(twice.desktop().await.is_ok());
        second.send(&[UNKNOWN]).await;
        let mut connection = twice.connection.clone();
        tokio::time::timeout(
            WAIT,
            connection.wait_for(|current| matches!(current, Connection::SchemaIncompatible { .. })),
        )
        .await
        .unwrap()
        .unwrap();
        let error = twice.desktop().await.unwrap_err();
        assert_eq!(error.name, ErrorName::UpstreamError);
        assert!(error.detail.contains("(NotARealEvent)"), "{error:?}");
        assert_eq!(twice.state(), StreamState::SchemaIncompatible);
    }

    // niri `main` after 26.04 sends such a cast after every grim capture and again in each
    // connection's initial state, which twice ended the stream for good; its end then
    // parses, and applying it without its start panicked in niri-ipc's reducer.
    #[tokio::test(start_paused = true)]
    async fn a_cast_of_an_unknown_kind_keeps_the_stream_and_later_windows_apply() {
        let (client, mut niri) = Niri::pair();
        let events = stream_retrying_after(vec![client], NO_RETRY);
        niri.expect_request().await;
        niri.send(&[HANDLED, WORKSPACES, CAST_OF_UNKNOWN_KIND, WINDOWS, OVERVIEW])
            .await;
        assert!(events.desktop().await.is_ok());
        niri.send(&[CAST_OF_UNKNOWN_KIND, CAST_STOPPED, OPENED])
            .await;
        let mut connection = events.connection.clone();
        tokio::time::timeout(
            WAIT,
            connection.wait_for(|current| {
                matches!(current, Connection::Connected(replica)
                    if replica.state.windows.windows.contains_key(&11))
            }),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(events.state(), StreamState::Connected);
        assert_eq!(events.connection(), Some(1));
    }

    // niri `main` after 26.04 sends `TouchpadToggled` in each connection's initial burst
    // and whenever the touchpad is toggled, which twice stopped the stream on connect.
    #[tokio::test(start_paused = true)]
    async fn touchpad_toggled_keeps_the_stream_and_later_windows_apply() {
        let (client, mut niri) = Niri::pair();
        let events = stream_retrying_after(vec![client], NO_RETRY);
        niri.expect_request().await;
        niri.send(&[HANDLED, WORKSPACES, WINDOWS, OVERVIEW, TOUCHPAD_TOGGLED])
            .await;
        assert!(events.desktop().await.is_ok());
        niri.send(&["{\"TouchpadToggled\":{\"on\":false}}\n", OPENED])
            .await;
        let mut connection = events.connection.clone();
        tokio::time::timeout(
            WAIT,
            connection.wait_for(|current| {
                matches!(current, Connection::Connected(replica)
                    if replica.state.windows.windows.contains_key(&11))
            }),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(events.state(), StreamState::Connected);
        assert_eq!(events.connection(), Some(1));
    }

    // A panic in the reader task used to end it inside the update, which left the
    // replica as it was and `status` saying `connected` while nothing applied any more.
    #[tokio::test(start_paused = true)]
    async fn an_event_the_reducer_panics_on_stops_the_stream_with_the_panic_message() {
        let (client, mut niri) = Niri::pair();
        let events = stream_retrying_after(vec![client], NO_RETRY);
        niri.expect_request().await;
        niri.send(&[HANDLED, WORKSPACES, WINDOWS, OVERVIEW]).await;
        assert!(events.desktop().await.is_ok());
        let mut updates = events.updates.subscribe();
        niri.send(&[CLOSED_UNKNOWN, OPENED]).await;
        let mut connection = events.connection.clone();
        tokio::time::timeout(
            WAIT,
            connection.wait_for(|current| matches!(current, Connection::SchemaIncompatible { .. })),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(events.state(), StreamState::SchemaIncompatible);
        let error = events.desktop().await.unwrap_err();
        assert_eq!(error.name, ErrorName::UpstreamError);
        assert!(
            error.detail.contains("WindowClosed")
                && error
                    .detail
                    .contains("closed window was missing from the map"),
            "{error:?}"
        );
        // The waiters hear that the replica is gone, not the event.
        assert!(matches!(updates.recv().await, Ok(Update::Reset(1))));
        assert!(niri.closed().await);
    }

    #[tokio::test(start_paused = true)]
    async fn an_unparsable_windows_event_still_ends_the_stream() {
        let events = stream(vec![
            niri(vec![HANDLED, WORKSPACES, UNPARSABLE_WINDOWS], false),
            niri(vec![HANDLED, WORKSPACES, UNPARSABLE_WINDOWS], false),
        ]);
        let mut connection = events.connection.clone();
        tokio::time::timeout(
            WAIT,
            connection.wait_for(|current| matches!(current, Connection::SchemaIncompatible { .. })),
        )
        .await
        .unwrap()
        .unwrap();
        let error = events.desktop().await.unwrap_err();
        assert!(error.detail.contains("(WindowsChanged)"), "{error:?}");
        assert_eq!(events.state(), StreamState::SchemaIncompatible);
    }

    #[tokio::test(start_paused = true)]
    async fn ordinary_disconnects_reconnect_without_counting_as_parse_failures() {
        let events = stream(vec![
            niri(vec![HANDLED, WORKSPACES], true),
            niri(vec![HANDLED, UNKNOWN], false),
            niri(vec![HANDLED, WORKSPACES, WINDOWS, OVERVIEW], false),
        ]);
        assert!(events.desktop().await.is_ok());
        assert_eq!(events.state(), StreamState::Connected);
        // Screenshot refs tell connections apart by this number.
        assert_eq!(events.connection(), Some(3));
    }

    #[tokio::test(start_paused = true)]
    async fn handshake_failures_keep_their_error_names() {
        let unreachable = stream(Vec::new());
        assert_eq!(
            unreachable.desktop().await.unwrap_err(),
            ToolError::new(
                ErrorName::NiriUnavailable,
                "niri's event stream is reconnecting after: connect: no niri"
            )
        );
        assert_eq!(unreachable.state(), StreamState::Disconnected);

        for (reply, name, detail) in [
            (
                "{\"Err\":\"no\"}\n",
                ErrorName::UpstreamError,
                "niri replied: no",
            ),
            (
                "not json\n",
                ErrorName::UpstreamError,
                "unreadable event stream reply",
            ),
        ] {
            let refused = stream_retrying_after(vec![niri(vec![reply], false)], NO_RETRY);
            reconnecting(&refused).await;
            let error = refused.desktop().await.unwrap_err();
            assert_eq!(error.name, name, "{error:?}");
            assert!(error.detail.contains(detail), "{error:?}");
        }

        // niri reads the request but never answers: the handshake's own deadline.
        let silent = stream_retrying_after(vec![niri(Vec::new(), false)], NO_RETRY);
        reconnecting(&silent).await;
        let error = silent.desktop().await.unwrap_err();
        assert_eq!(error.name, ErrorName::DeadlineExceeded, "{error:?}");
        assert!(error.detail.contains("no event stream reply"), "{error:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_snapshot_waits_for_the_initial_state_within_its_deadline() {
        let partial = stream(vec![niri(vec![HANDLED, WORKSPACES], false)]);
        assert_eq!(
            partial
                .desktop_within(Duration::from_millis(100))
                .await
                .unwrap_err()
                .name,
            ErrorName::DeadlineExceeded
        );
    }

    #[tokio::test(start_paused = true)]
    async fn dropping_a_waiting_snapshot_leaves_the_stream_running() {
        let (client, mut niri) = Niri::pair();
        let events = stream(vec![client]);
        niri.expect_request().await;
        niri.send(&[HANDLED, WORKSPACES]).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), events.desktop())
                .await
                .is_err()
        );
        niri.send(&[WINDOWS, OVERVIEW]).await;
        assert!(events.desktop().await.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn the_task_closes_the_connection_when_the_last_handle_goes() {
        let (client, mut niri) = Niri::pair();
        let events = stream(vec![client]);
        niri.expect_request().await;
        niri.send(&[HANDLED, WORKSPACES, WINDOWS, OVERVIEW]).await;
        assert!(events.desktop().await.is_ok());
        let copy = events.clone();
        drop(events);
        assert!(copy.desktop().await.is_ok());
        drop(copy);
        assert!(niri.closed().await);
    }

    // niri says how its last config load went right after the overview state. Until it
    // has, nothing is known: the replica's default of "loaded fine" mustn't be read as
    // niri's answer.
    #[tokio::test]
    async fn says_whether_niris_config_failed_only_once_niri_has_said_it() {
        let lines = vec![
            HANDLED,
            WORKSPACES,
            WINDOWS,
            LAYOUTS,
            OVERVIEW,
            UNKNOWN,
            CONFIG_FAILED,
        ];
        let failed = config_loaded(BufReader::new(niri(lines, false))).await;
        assert_eq!(failed, Ok(true));
        let silent = config_loaded(BufReader::new(niri(vec![HANDLED, OVERVIEW], true))).await;
        assert_eq!(silent.unwrap_err().name, ErrorName::NiriUnavailable);

        let (client, mut niri) = Niri::pair();
        let events = stream(vec![client]);
        niri.expect_request().await;
        niri.send(&[HANDLED, WORKSPACES, WINDOWS, OVERVIEW]).await;
        assert!(events.desktop().await.is_ok());
        assert_eq!(events.config_failed(), None);
        niri.send(&[CONFIG_FAILED]).await;
        let mut connection = events.connection.clone();
        let said = connection.wait_for(
            |current| matches!(current, Connection::Connected(replica) if replica.config_failed.is_some()),
        );
        tokio::time::timeout(WAIT, said).await.unwrap().unwrap();
        assert_eq!(events.config_failed(), Some(true));
    }
}
