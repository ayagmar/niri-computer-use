//! Echoes of an extended keymap after the call that used it, on niri 26.12.
//!
//! An input method that has grabbed the keyboard sends each of a call's keys back through a
//! virtual keyboard of its own, with the map the key came in. One that is late does so after
//! the call restored the compositor's map: niri then makes the extended map the seat's again,
//! in its first layout, and keeps the user's layout aside. Nothing changes that until a
//! physical key comes, and then niri goes back to the layout it kept, over any switch the user
//! made since.
//!
//! So a call that used an extended map leaves its keyboard behind for `WATCH`. niri sends that
//! keyboard each map it makes the seat's, so an echo shows at once. The watch then has niri put
//! the compositor's map and the layout it kept back itself (`Keyboard::hand_back`), which
//! leaves the keys and modifiers the user holds alone, and puts back a switch the user made in
//! between, which only niri's event stream still has. An echo also switches, to the layouts the
//! call sent, and the one it ends in isn't taken for the user's. So a switch back to a layout
//! the user left during the call is lost, if it falls in the milliseconds before the repair.
//!
//! A repair sends no key, so it goes on behind the lock screen and after the stop key too: the
//! layout is the user's. A call and a repair take turns (`Turn`). A switch niri handles
//! together with the repair, before it reports it, is lost. So is one back to the layout niri
//! kept within about 20 ms of the switch away: niri already has that layout by then, and
//! reports nothing. Only a program switches that fast, and a bind's key puts niri's map back
//! before it switches.

use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use niri_ipc::{Action, Event, LayoutSwitchTarget};
use tokio::sync::{broadcast, mpsc};
use tokio::task::AbortHandle;
use tokio::time::Instant;

use super::Input;
use crate::error::ToolError;
use crate::niri::{self, Socket, keyboard::Keyboard, waiter::Update};

/// How long after a call its echoes are watched for.
const WATCH: Duration = Duration::from_secs(10);
/// The layout niri makes an echo's map the seat's in.
const OPENED: u32 = 0;
/// How long niri's event stream gets to report a map change its display already has.
const REPORT: Duration = Duration::from_millis(100);
/// How long a call waits for its turn: a repair takes milliseconds, a cancelled call's cleanup
/// may take longer. It then goes ahead without one, and leaves no watch.
const TURN: Duration = Duration::from_secs(2);

/// What the desk's calls know of each other's extended maps.
#[derive(Debug)]
pub(crate) struct Echoes {
    /// The one place in this channel is the turn; nothing is ever sent.
    turns: mpsc::Sender<()>,
    _open: mpsc::Receiver<()>,
    known: Mutex<Known>,
}

#[derive(Debug, Default)]
struct Known {
    maps: Vec<Extended>,
    watch: Option<AbortHandle>,
}

/// An extended map whose echoes may still come.
#[derive(Debug)]
struct Extended {
    /// Serialized.
    map: String,
    /// The layouts its echoes may end in, after the last call to use it.
    sent_in: Vec<u32>,
    /// When its echoes no longer come.
    ends: Instant,
}

impl Known {
    fn serialized(&self) -> Vec<String> {
        self.maps.iter().map(|known| known.map.clone()).collect()
    }

    /// Adds `uploaded`, whose echoes end in one of `sent_in`, and drops the maps whose echoes no longer come.
    fn add(&mut self, uploaded: &[String], sent_in: &[u32]) {
        let now = Instant::now();
        self.maps
            .retain(|known| known.ends > now && !uploaded.contains(&known.map));
        self.maps.extend(uploaded.iter().map(|map| Extended {
            map: map.clone(),
            sent_in: sent_in.to_vec(),
            ends: now + WATCH,
        }));
    }

    fn sent_in(&self, map: Option<&str>) -> Vec<u32> {
        let known = self.maps.iter().find(|known| Some(&*known.map) == map);
        known.map_or_else(Vec::new, |known| known.sent_in.clone())
    }
}

impl Default for Echoes {
    fn default() -> Self {
        let (turns, open) = mpsc::channel(1);
        Self {
            turns,
            _open: open,
            known: Mutex::default(),
        }
    }
}

impl Echoes {
    fn known(&self) -> MutexGuard<'_, Known> {
        self.known.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The right to send keyboard input: no echo is repaired while a call holds it.
#[derive(Debug)]
pub(super) struct Turn {
    _held: mpsc::OwnedPermit<()>,
    echoes: Arc<Echoes>,
}

/// A keyboard for a call, and its turn unless that didn't come in time.
pub(super) type Bound = (Keyboard, Option<Turn>);

/// Binds them. While an echo's map is the seat's, niri's own map and the user's layout are out
/// of reach, so the watch gets to repair that first. A call plans from a `Waiter` it makes
/// after this.
pub(super) async fn bind(input: Input<'_>) -> Result<Bound, ToolError> {
    let display = input.display.path().map_err(Clone::clone)?;
    let pid = niri::pid(input.niri.socket).await?;
    Turn::bind(input.niri.desk.echoes(), display, pid).await
}

impl Turn {
    async fn bind(echoes: &Arc<Echoes>, display: &Path, pid: u32) -> Result<Bound, ToolError> {
        let ends = Instant::now() + TURN;
        loop {
            let turn = tokio::time::timeout_at(ends, Self::take(echoes)).await;
            let maps = echoes.known().serialized();
            let mut keyboard = Keyboard::bind_past(display, pid, &maps).await?;
            if !keyboard.has_echo() {
                return Ok((keyboard, turn.ok().flatten()));
            }
            drop(turn);
            keyboard.echoed(false, ends).await?;
        }
    }

    /// Waits for a repair under way, or a cancelled call's cleanup.
    async fn take(echoes: &Arc<Echoes>) -> Option<Self> {
        Some(Self {
            _held: echoes.turns.clone().reserve_owned().await.ok()?,
            echoes: Arc::clone(echoes),
        })
    }

    /// Ends the turn and watches for echoes of the maps `keyboard` knows, in place of an
    /// earlier call's watch. `updates` is niri's event stream since before the call restored
    /// the compositor's map.
    pub(super) fn watch(
        self,
        keyboard: Keyboard,
        socket: Socket,
        updates: broadcast::Receiver<Update>,
    ) {
        let echoes = Arc::clone(&self.echoes);
        let mut known = self.echoes.known();
        known.add(keyboard.uploaded(), keyboard.sent_in());
        let layouts = Layouts::new(updates);
        let watch = tokio::spawn(async move {
            // Without niri there is no layout to put back.
            repair_until(keyboard, &socket, layouts, &echoes).await.ok();
            // A call that has the turn now replaces the maps, and this watch with them.
            let turn = echoes.turns.reserve().await;
            echoes.known().maps.clear();
            drop(turn);
        });
        let earlier = known.watch.replace(watch.abort_handle());
        drop(known);
        if let Some(earlier) = earlier {
            earlier.abort();
        }
    }
}

async fn repair_until(
    mut keyboard: Keyboard,
    socket: &Socket,
    mut layouts: Layouts,
    echoes: &Echoes,
) -> Result<(), ToolError> {
    let ends = Instant::now() + WATCH;
    while Instant::now() < ends {
        layouts.read();
        layouts.opened = false;
        keyboard.echoed(true, ends).await?;
        let turn = echoes.turns.reserve().await;
        // A call may have restored the map since.
        keyboard.sync().await?;
        if keyboard.has_echo() {
            let sent_in = echoes.known().sent_in(keyboard.echo());
            repair(&mut keyboard, socket, &mut layouts, &sent_in).await?;
        }
        drop(turn);
    }
    Ok(())
}

/// Has niri put its map and the layout it kept back, then switches to the layout the user
/// switched to while the echo's map was the seat's, unless they switched again since. An
/// echo switches too, and ends in one of `sent_in`: in those, the layout niri kept stands.
async fn repair(
    keyboard: &mut Keyboard,
    socket: &Socket,
    layouts: &mut Layouts,
    sent_in: &[u32],
) -> Result<(), ToolError> {
    layouts.until(|layouts| layouts.opened).await;
    // niri answers after the requests that came before, so it has reported their switches.
    niri::keyboard_group(socket).await?;
    layouts.read();
    let reported = layouts.count;
    let asked = niri::keyboard_group(socket).await?;
    layouts.read();
    if layouts.count == reported && asked != layouts.switched.unwrap_or(OPENED) {
        // niri is yet to report this switch, if it does before its map is back.
        layouts.switched = Some(asked);
    }
    layouts.begin();
    keyboard.hand_back(asked).await?;
    layouts
        .until(|layouts| layouts.changes > layouts.since)
        .await;
    let Some(switched) = layouts.ended.filter(|ended| !sent_in.contains(ended)) else {
        return Ok(());
    };
    let now = niri::keyboard_group(socket).await?;
    layouts.read();
    if layouts.switched.is_some() || now == switched {
        return Ok(());
    }
    let Ok(index) = u8::try_from(switched) else {
        return Ok(());
    };
    let layout = LayoutSwitchTarget::Index(index);
    // Best effort: niri refuses only a layout it no longer has.
    niri::act(socket, Action::SwitchLayout { layout }, || Ok(()))
        .await
        .ok();
    // So that a call waiting for its turn finds that layout in niri's event stream.
    layouts.until(|layouts| layouts.switched.is_some()).await;
    Ok(())
}

/// What niri's event stream said of the layout around its map changes.
#[derive(Debug)]
struct Layouts {
    updates: broadcast::Receiver<Update>,
    /// How many map changes it reported.
    changes: u64,
    /// Whether a map change came since this was cleared.
    opened: bool,
    /// How many switches it reported.
    count: u64,
    /// The layout last switched to under the latest map.
    switched: Option<u32>,
    /// `switched` as the first map change since `begin` found it.
    ended: Option<u32>,
    /// `changes` when the repair under way began.
    since: u64,
}

impl Layouts {
    const fn new(updates: broadcast::Receiver<Update>) -> Self {
        Self {
            updates,
            changes: 0,
            opened: false,
            count: 0,
            switched: None,
            ended: None,
            since: 0,
        }
    }

    const fn begin(&mut self) {
        self.since = self.changes;
        self.ended = None;
    }

    fn read(&mut self) {
        loop {
            match self.updates.try_recv() {
                Ok(update) => self.note(&update),
                Err(broadcast::error::TryRecvError::Lagged(_)) => self.switched = None,
                Err(_) => return,
            }
        }
    }

    /// Reads on until `done`, for at most `REPORT`, then what else has come.
    async fn until(&mut self, done: impl Fn(&Self) -> bool) {
        let ends = Instant::now() + REPORT;
        self.read();
        while !done(self) {
            match tokio::time::timeout_at(ends, self.updates.recv()).await {
                Ok(Ok(update)) => self.note(&update),
                Ok(Err(broadcast::error::RecvError::Lagged(_))) => self.switched = None,
                Ok(Err(broadcast::error::RecvError::Closed)) | Err(_) => return,
            }
        }
        self.read();
    }

    fn note(&mut self, update: &Update) {
        let Update::Event(_, event) = update else {
            self.switched = None;
            return;
        };
        if let Event::KeyboardLayoutsChanged { .. } = &**event {
            let switched = self.switched.take();
            if self.changes == self.since {
                self.ended = switched;
            }
            self.changes += 1;
            self.opened = true;
        } else if let Event::KeyboardLayoutSwitched { idx } = &**event {
            self.count += 1;
            self.switched = Some(u32::from(*idx));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::niri::events::EventStream;
    use crate::test_support::{fresh_dir, wayland::Compositor};

    const BASE: &str = include_str!("../../tests/fixtures/us-de.xkb");
    /// Two symbols the fixture lacks, as a key's levels.
    const ZHE: &str = "0x6d6, 0x6f6";
    const YA: &str = "0x6d1, 0x6f1";
    /// Past every repair under way.
    const REPAIRED: Duration = Duration::from_millis(400);

    /// A call's keyboard that uploaded an extended map, and what watches it.
    struct Rig {
        dir: std::path::PathBuf,
        niri: Compositor,
        stream: EventStream,
        echoes: Arc<Echoes>,
        extended: String,
    }

    impl Rig {
        fn new(name: &str) -> Self {
            let dir = fresh_dir(name);
            let niri = Compositor::start(&dir, BASE);
            niri.upgrade(&dir, "");
            Self {
                stream: niri.events(),
                niri,
                dir,
                echoes: Arc::default(),
                extended: String::new(),
            }
        }

        async fn bind(&self) -> (Keyboard, Turn) {
            let (keyboard, turn) =
                Turn::bind(&self.echoes, self.niri.display(), std::process::id())
                    .await
                    .unwrap();
            (keyboard, turn.unwrap())
        }

        /// A call that typed `symbol` through an extended map and restored niri's own.
        async fn call(&mut self, symbol: &str) {
            self.call_during(symbol, None).await;
        }

        /// `call`, with the user's switch to layout `to` after its last key.
        async fn call_during(&mut self, symbol: &str, to: Option<u32>) {
            let (mut keyboard, turn) = self.bind().await;
            let updates = self.stream.waiter().await.unwrap().later();
            let map = keyboard.map().unwrap().replacen("0x79, 0x59", symbol, 1);
            assert_ne!(map, keyboard.map().unwrap());
            keyboard.extend(&map).unwrap();
            let layout = self.layout().await;
            // A key of the other layout, in the same call.
            keyboard.tap(38, (0, 1 - layout), layout).unwrap();
            keyboard.sync().await.unwrap();
            self.extended = self.niri.seen().active;
            if let Some(to) = to {
                self.niri.user_switches(to).await;
            }
            let left = to.unwrap_or(layout);
            keyboard.release(&[], left).await.unwrap();
            keyboard.restore(left).await.unwrap();
            turn.watch(keyboard, self.niri.niri_socket(), updates);
        }

        /// An echo in `layout`, and the user's switch to the other one.
        async fn echo_and_switch(&self, layout: u32, switches: Option<When>) {
            let switch = self.niri.user_switches(1 - layout);
            let echo = self.niri.echo(&self.extended, layout);
            match switches {
                None => echo.await,
                Some(When::Before) => {
                    switch.await;
                    echo.await;
                }
                Some(When::Under) => {
                    echo.await;
                    switch.await;
                }
                Some(When::After) => {
                    echo.await;
                    tokio::time::sleep(REPAIRED).await;
                    switch.await;
                }
            }
        }

        async fn layout(&self) -> u32 {
            niri::keyboard_group(&self.niri.niri_socket())
                .await
                .unwrap()
        }

        fn restored(&self) -> bool {
            let seen = self.niri.seen();
            seen.active == seen.compositor
        }

        fn ended(self) {
            drop(self.stream);
            std::fs::remove_dir_all(self.dir).unwrap();
        }
    }

    /// A late echo brings the extended map back; niri's own returns by itself, so the next
    /// physical key no longer undoes a switch, whenever the user made it.
    #[tokio::test]
    async fn a_late_echo_undoes_no_switch() {
        for when in [
            None,
            Some(When::Before),
            Some(When::Under),
            Some(When::After),
        ] {
            undoes_no_switch(0, when).await;
            undoes_no_switch(1, when).await;
        }
    }

    /// When the user switches: before the echo, while its map is the seat's, or after that.
    #[derive(Debug, Clone, Copy)]
    enum When {
        Before,
        Under,
        After,
    }

    /// The call and its echo are in `layout`; the user switches to the other one.
    async fn undoes_no_switch(layout: u32, switches: Option<When>) {
        let mut rig = Rig::new("echo-switch");
        rig.niri.switch(layout).await;
        rig.call(ZHE).await;
        rig.echo_and_switch(layout, switches).await;
        tokio::time::sleep(REPAIRED).await;
        assert!(rig.restored());
        rig.niri.physical(38).await;
        let expected = switches.map_or(layout, |_| 1 - layout);
        assert_eq!(rig.layout().await, expected, "from {layout}, {switches:?}");
        rig.ended();
    }

    /// An echo is still in the layout the user left during the call.
    #[tokio::test]
    async fn an_echo_undoes_no_switch_made_during_its_call() {
        for layout in [0, 1] {
            let mut rig = Rig::new("echo-during");
            rig.niri.switch(layout).await;
            rig.call_during(ZHE, Some(1 - layout)).await;
            rig.niri.echo(&rig.extended, layout).await;
            tokio::time::sleep(REPAIRED).await;
            assert!(rig.restored());
            assert_eq!(rig.layout().await, 1 - layout);
            rig.ended();
        }
    }

    /// Every echo is repaired, those of an earlier call's map too, but not during a call.
    #[tokio::test]
    async fn echoes_wait_for_a_call_and_outlast_it() {
        let mut rig = Rig::new("echo-call");
        rig.call(ZHE).await;
        let first = rig.extended.clone();
        rig.call(YA).await;
        for map in [&first, &rig.extended, &first] {
            rig.niri.echo(map, 0).await;
            tokio::time::sleep(REPAIRED).await;
            assert!(rig.restored());
        }
        let (mut keyboard, turn) = rig.bind().await;
        rig.niri.echo(&first, 0).await;
        keyboard.sync().await.unwrap();
        assert_eq!(keyboard.revision(), 0, "an echo passed for niri's own map");
        tokio::time::sleep(REPAIRED).await;
        assert!(!rig.restored(), "repaired during a call");
        drop(turn);
        tokio::time::sleep(REPAIRED).await;
        assert!(rig.restored());
        rig.ended();
    }

    /// A call that begins while an echo's map is the seat's still gets niri's own map, in the
    /// user's layout, even with its turn before the watch's.
    #[tokio::test]
    async fn a_call_begins_from_niris_own_map() {
        let mut rig = Rig::new("echo-begin");
        rig.niri.switch(1).await;
        rig.call(ZHE).await;
        let earlier = Turn::take(&rig.echoes).await;
        let echoed = async {
            rig.niri.echo(&rig.extended, 1).await;
            tokio::time::sleep(REPAIRED).await;
            assert!(!rig.restored(), "repaired during a call");
            drop(earlier);
        };
        // The call waits for its turn first, so it gets that before the watch does.
        let ((mut keyboard, _turn), ()) = tokio::join!(biased; rig.bind(), echoed);
        assert!(rig.restored());
        assert_eq!(rig.layout().await, 1);
        keyboard.sync().await.unwrap();
        assert!(keyboard.map().is_ok());
        assert_eq!(keyboard.revision(), 0);
        rig.ended();
    }

    /// Maps whose echoes no longer come are forgotten, though calls follow each other.
    #[tokio::test]
    async fn old_maps_are_forgotten() {
        let mut known = Known::default();
        known.add(&["old".into(), "new".into()], &[0]);
        known.maps[0].ends = Instant::now();
        known.add(&["new".into(), "newest".into()], &[1]);
        assert_eq!(known.serialized(), ["new", "newest"]);
        assert_eq!(known.sent_in(Some("new")), [1]);
    }

    /// The watch presses nothing, leaves another keymap alone, and is over after `WATCH`.
    #[tokio::test]
    async fn the_watch_presses_nothing_and_ends() {
        let mut rig = Rig::new("echo-end");
        rig.call(ZHE).await;
        let typed = rig.niri.seen().keys.len();
        rig.niri.echo(&rig.extended, 0).await;
        tokio::time::sleep(REPAIRED).await;
        assert_eq!(rig.niri.seen().keys.len(), typed);
        let own = rig.extended.replacen(ZHE, YA, 1);
        assert_ne!(own, rig.extended);
        rig.niri.echo(&own, 0).await;
        tokio::time::sleep(REPAIRED).await;
        assert!(!rig.restored(), "touched another program's map");
        rig.niri.physical(38).await;
        tokio::time::sleep(WATCH).await;
        assert_eq!(rig.echoes.known().serialized(), Vec::<String>::new());
        rig.niri.echo(&rig.extended, 0).await;
        tokio::time::sleep(REPAIRED).await;
        assert!(!rig.restored(), "still watched");
        rig.ended();
    }
}
