//! Native per-key input. A dirty marker covers every possible press until release is
//! acknowledged and, after an extended keymap, niri has sent the compositor's map back.
//! SIGKILL requires recover; destruction alone releases nothing in niri. A paste's
//! `Aftercare` is armed right before the first stroke and told the key went out once the
//! release is acknowledged, before the marker comes off; a release niri never acknowledged
//! drops it, so the keeper keeps the pasted text.

use std::time::Duration;

use tokio::sync::broadcast;
use tokio::time::Instant;

use super::echoes::{self, Turn};
use super::keyboard::{Expect, Focus, Sent, Typing, check_expect, ended, partly, typed_so_far};
use super::keymap::{Key, Plan, plan};
use super::paste::Aftercare;
use super::switches::Switches;
use super::{Input, focused_app_id, shortcuts};
use crate::act::{self, Observed, Outcome};
use crate::control::cleanup;
use crate::control::desk::{Desk, LAST_GATE};
use crate::control::marker::{self, Marker, Native, Written};
use crate::error::{CallError, ErrorName, ToolError};
use crate::niri::{
    self, Socket,
    keyboard::Keyboard,
    waiter::{Update, View, Waited, Waiter},
};
use crate::policy;

/// Past how long a key loop that found the stop flag set stops waiting for the desk's stop
/// watcher, which reads the flag on every change in the runtime directory and once a
/// second.
const STOP_SEEN: Duration = Duration::from_secs(2);

pub(super) async fn type_input(
    input: Input<'_>,
    typing: Typing,
    expect: Expect,
    aftercare: &mut Option<Aftercare>,
) -> Result<Outcome, CallError> {
    let mut waiter = niri::waiter(input.niri.events).await?;
    permitted(input, waiter.view(), &expect)?;
    let bound = echoes::bind(input).await?;
    waiter = niri::waiter(input.niri.events).await?;
    type_seen(input, (waiter, bound), typing, expect, aftercare).await
}

/// What the `expect` check found, if the call may type into the window with focus.
fn permitted(input: Input<'_>, view: &View, expect: &Expect) -> Result<Focus, CallError> {
    let focus = check_expect(expect, view)?;
    if let Some(refused) = policy::refuse_input(input.policy, focused_app_id(view)) {
        return Err(refused.into());
    }
    Ok(focus)
}

/// `type_input` with niri's events from `waiter` and the keyboard from `echoes::bind`. Each part of the plan's text goes out
/// with its own map, uploaded right before its first key, once that key may go out.
async fn type_seen(
    input: Input<'_>,
    (mut waiter, bound): (Waiter, echoes::Bound),
    typing: Typing,
    expect: Expect,
    aftercare: &mut Option<Aftercare>,
) -> Result<Outcome, CallError> {
    let focus = permitted(input, waiter.view(), &expect)?;
    let (mut device, plan) = opened(input, &waiter, bound, &typing).await?;
    let (group, revision) = (device.group, device.revision()?);
    let before = waiter.view().focused_window();
    let call = Call {
        typing: &typing,
        budget: Budget::start(plan.keys().count(), typing.hold()),
        marks: aftercare.is_none(),
        before,
        group,
        focus,
    };
    let decisive = decisive(&typing, plan.keys().count());
    let mut sent = Sent::default();
    for (index, (extended, key)) in plan.strokes().enumerate() {
        let left = checked_before(input, &mut waiter, before, group, Some(index) == decisive)
            .await
            .map_err(|error| partly(error, &typing, sent))?
            .or_else(|| device.switched(waiter.view()));
        if let Some(outcome) = left {
            device
                .finish(waiter.view().keyboard_group())
                .await
                .map_err(|error| partly(error, &typing, sent))?;
            return Ok(ended(outcome, focus, &typing, sent));
        }
        may_press(input, waiter.view(), &call, sent).await?;
        if let Some(map) = extended {
            device
                .extend(&map)
                .map_err(|error| partly(error, &typing, sent))?;
        }
        if device.commit(aftercare, input.niri.desk).await?
            && let Some(outcome) = admitted(input, &mut waiter, &mut device, &call, sent)
                .await
                .map_err(|error| partly(error, &typing, sent))?
        {
            device
                .finish(waiter.view().keyboard_group())
                .await
                .map_err(|error| partly(error, &typing, sent))?;
            return Ok(ended(outcome, focus, &typing, sent));
        }
        // Sent to niri before it failed or ran out of time, the key may still have gone out.
        let stroke = Stroke::of(key, sent);
        let held = call
            .budget
            .bound(strike(input, &mut waiter, &mut device, stroke, &call))
            .await
            .map_err(|error| partly(error, &typing, sent.underway()))?;
        sent = stroke.after;
        // A refusal during a hold came once the key was let go and niri acknowledged that.
        let cut = held.map_err(|error| partly(error, &typing, sent))?;
        // Counts only once `may_press` told the desk the key was going out.
        let answered = typed_so_far(waiter.view(), focus, &typing, sent);
        input.niri.desk.answered(answered);
        let remapped = device.revision()? != revision;
        if let Some(outcome) = cut.or_else(|| remapped.then(|| keymap_changed(waiter.view()))) {
            device
                .finish(waiter.view().keyboard_group())
                .await
                .map_err(|error| partly(error, &typing, sent))?;
            return Ok(ended(outcome, focus, &typing, sent));
        }
    }
    let switched = device.switched(waiter.view());
    device
        .finish(waiter.view().keyboard_group())
        .await
        .map_err(|error| partly(error, &typing, sent))?;
    if let Some(outcome) = switched {
        return Ok(ended(outcome, focus, &typing, sent));
    }
    let outcome = settled(input.niri.socket, &mut waiter, before, group).await;
    Ok(ended(outcome, focus, &typing, sent))
}

/// The device for `typing`, marked as about to send, and the keys planned for it. Where niri
/// makes the device's layout its own, the device follows the user's layout switches.
async fn opened(
    input: Input<'_>,
    waiter: &Waiter,
    (keyboard, turn): echoes::Bound,
    typing: &Typing,
) -> Result<(Device, Plan), CallError> {
    let Bound {
        keyboard,
        group,
        plan,
        shared,
    } = bind(input, waiter.view(), keyboard, typing).await?;
    let mut device = Device::new(keyboard, input, typing, plan.keys(), group).await?;
    device.turn = turn;
    if shared {
        device.switches = Some(Switches::during(waiter, group));
    }
    Ok((device, plan))
}

/// The outcome once every key went out and niri acknowledged the last. niri sends keys to a
/// window it has just focused before its event stream reports the move, so that window may
/// not be in the stream yet; niri's own answer, asked after the last key, has it. The stream
/// is read too, after that answer, up to what it has passed on, so focus that left and came
/// back is seen as far as the stream has reported it.
async fn settled(socket: &Socket, waiter: &mut Waiter, before: Option<u64>, group: u32) -> Outcome {
    let focused = niri::focused_window(socket).await;
    if let Some(outcome) = interrupted(waiter, before, group, Duration::ZERO).await {
        return outcome;
    }
    match focused {
        Ok(focused) if focused == before => {
            Outcome::seen(Observed::Sent, waiter.view(), Vec::new())
        }
        Ok(focused) => moved(focused, waiter.view()),
        Err(error) => Outcome::uncertain(
            Some(true),
            Some(waiter.view()),
            format!(
                "niri didn't say which window had focus after the last key: {}",
                error.detail
            ),
        ),
    }
}

/// The stroke that commits the call: the submitting `Return`, or the last key of a `key`
/// call, such as the `Return` of `["Down", "Down", "Return"]`. niri sends keys to a window
/// it has just focused before its event stream reports the move, so before that stroke
/// niri itself is asked which window has focus.
const fn decisive(typing: &Typing, keys: usize) -> Option<usize> {
    match typing {
        Typing::Text { submit: true, .. } | Typing::Keys { .. } => keys.checked_sub(1),
        Typing::Text { .. } => None,
    }
}

/// The lock state, read again if its last read is older than `LAST_GATE`, then
/// `left_before`: niri's events since the lock was read or the last key, right before this
/// one. niri's answer before the `decisive` stroke can come late enough that the lock read
/// is older than `LAST_GATE` by then; the lock is then read and niri asked once more, so
/// both checks still come right before the key. A second answer as slow leaves the read
/// stale, and `may_press` refuses the key with `lock_stale`.
async fn checked_before(
    input: Input<'_>,
    waiter: &mut Waiter,
    before: Option<u64>,
    group: u32,
    decisive: bool,
) -> Result<Option<Outcome>, ToolError> {
    act::fresh_lock(input.niri).await?;
    let left = left_before(input.niri.socket, waiter, before, group, decisive).await?;
    if left.is_some() || input.niri.desk.lock_fresh() {
        return Ok(left);
    }
    act::fresh_lock(input.niri).await?;
    left_before(input.niri.socket, waiter, before, group, decisive).await
}

/// `interrupted`, and before the `decisive` stroke also focus away from `before` in niri's
/// own answer, then `interrupted` again for what the stream reported while niri answered.
async fn left_before(
    socket: &Socket,
    waiter: &mut Waiter,
    before: Option<u64>,
    group: u32,
    decisive: bool,
) -> Result<Option<Outcome>, ToolError> {
    if let Some(outcome) = interrupted(waiter, before, group, Duration::ZERO).await {
        return Ok(Some(outcome));
    }
    if !decisive {
        return Ok(None);
    }
    let focused = niri::focused_window(socket).await?;
    if focused != before {
        return Ok(Some(moved(focused, waiter.view())));
    }
    Ok(interrupted(waiter, before, group, Duration::ZERO).await)
}

/// After a paste's keeper admitted its key, which can take up to `ADMIT`, the decisive
/// stroke's checks again, right before the key: `checked_before`, which reads the lock
/// again if its last read has aged and asks niri itself which window has focus, since
/// niri can send the key to a window it has just focused before its stream says so, then
/// `may_press`. Nothing is awaited between those and the key. On a refusal or a failed
/// query, the keeper hears `n` and restores the clipboard.
async fn admitted(
    input: Input<'_>,
    waiter: &mut Waiter,
    device: &mut Device,
    call: &Call<'_>,
    sent: Sent,
) -> Result<Option<Outcome>, ToolError> {
    let checked = match checked_before(input, waiter, call.before, call.group, true).await {
        Ok(None) => may_press(input, waiter.view(), call, sent)
            .await
            .map(|()| None),
        other => other,
    };
    if !matches!(checked, Ok(None)) {
        device.withdraw().await;
    }
    checked
}

/// The outcome once niri says focus moved to `focused`.
fn moved(focused: Option<u64>, view: &View) -> Outcome {
    Outcome {
        focused_window: focused,
        detail: Some(moved_to(focused)),
        ..Outcome::seen(Observed::Interrupted, view, Vec::new())
    }
}

/// A virtual keyboard and the keys planned for it.
struct Bound {
    keyboard: Keyboard,
    /// The layout niri has active.
    group: u32,
    plan: Plan,
    /// Whether niri makes the keyboard's layout its own, as 26.12 does.
    shared: bool,
}

/// Binds a virtual keyboard on niri's display and plans `typing`'s keys in the layout
/// niri has active.
async fn bind(
    input: Input<'_>,
    view: &View,
    keyboard: Keyboard,
    typing: &Typing,
) -> Result<Bound, CallError> {
    let group = view.keyboard_group().ok_or_else(|| {
        ToolError::new(
            ErrorName::NiriUnavailable,
            "the active keyboard layout is unknown",
        )
    })?;
    let map = keyboard.map()?;
    let plan = plan(map, group, typing)?;
    let shared = shortcuts::check_keys(input, map, &plan).await?;
    Ok(Bound {
        keyboard,
        group,
        plan,
        shared,
    })
}

/// The outcome once the user switched layouts while keys went out.
fn layout_changed(view: &View) -> Outcome {
    Outcome {
        detail: Some("the active keyboard layout changed while they went out, so some of them may have typed other characters".to_owned()),
        ..Outcome::seen(Observed::Interrupted, view, Vec::new())
    }
}

/// The outcome once the compositor's keymap changed while keys went out.
fn keymap_changed(view: &View) -> Outcome {
    Outcome::uncertain(
        Some(true),
        Some(view),
        "the compositor keymap changed during typing".into(),
    )
}

/// What stays the same for each key of a call.
struct Call<'a> {
    typing: &'a Typing,
    budget: Budget,
    /// Whether to tell the desk each key is going out. `paste`'s keeper reports whether
    /// its key went out instead.
    marks: bool,
    /// The window that had focus when the call began.
    before: Option<u64>,
    /// The layout the keys were planned in.
    group: u32,
    /// What the `expect` check found.
    focus: Focus,
}

/// A key, and how much of the call went out once it did.
#[derive(Clone, Copy)]
struct Stroke {
    key: Key,
    after: Sent,
}

impl Stroke {
    /// `key`, going out after `sent`.
    const fn of(key: Key, mut sent: Sent) -> Self {
        sent.add_key(key.character);
        Self { key, after: sent }
    }
}

/// Whether the next key may go out: the stop flag isn't set, the focused app in `view` isn't
/// denied, the call's time isn't up, and the lock state was read at most `LAST_GATE` ago.
/// With `marks`, tells the desk the key is going out.
async fn may_press(
    input: Input<'_>,
    view: &View,
    call: &Call<'_>,
    sent: Sent,
) -> Result<(), ToolError> {
    if input
        .runtime
        .stopped()
        .map_err(|error| upstream(&format!("read stop flag: {error}")))?
    {
        if call.marks && !sent.nothing() {
            // Keys went out, so the call ends `uncertain`, as the desk's stop watcher ends
            // it once it sees the same flag.
            tokio::time::sleep(STOP_SEEN).await;
        }
        return Err(ToolError::new(
            ErrorName::Stopped,
            format!(
                "stopped after {} characters and {} keys",
                sent.chars, sent.keys
            ),
        ));
    }
    if let Some(refused) = policy::refuse_input(input.policy, focused_app_id(view)) {
        return Err(partly(refused, call.typing, sent));
    }
    call.budget
        .check()
        .map_err(|error| partly(error, call.typing, sent))?;
    let unlocked = if call.marks {
        input.niri.desk.sending_input()
    } else {
        input.niri.desk.fresh()
    };
    unlocked.map_err(|error| partly(error, call.typing, sent))
}

/// How a hold ended, once its key was let go and niri acknowledged that: after the whole
/// hold (`None`), cut short by the outcome in `Some`, or refused by a denied app or a
/// locked screen.
type HoldEnd = Result<Option<Outcome>, ToolError>;

/// Sends `stroke`'s key: pressed and let go at once, or, when the call holds its keys,
/// pressed, held down for the hold (`hold_down`), and let go whatever ended the hold. Once
/// niri acknowledged a held key's press, the desk has it as sent, so a stop or a moved lease
/// during the hold counts it. Returns how the hold ended; an error is the stroke's own, after
/// which the key may or may not have gone out.
async fn strike(
    input: Input<'_>,
    waiter: &mut Waiter,
    device: &mut Device,
    stroke: Stroke,
    call: &Call<'_>,
) -> Result<HoldEnd, ToolError> {
    let Some(hold) = call.typing.hold() else {
        return device.stroke(stroke.key).await.map(|()| Ok(None));
    };
    device.press(stroke.key)?;
    device.sync().await?;
    let pressed = typed_so_far(waiter.view(), call.focus, call.typing, stroke.after);
    input.niri.desk.answered(pressed);
    let group = device.held_in(stroke.key);
    let ended = hold_down(input, waiter, call, (hold, group)).await;
    device.lift(stroke.key)?;
    device.sync().await?;
    Ok(ended)
}

/// Waits out `hold` with a key down, which has niri in layout `group`, applying niri's events
/// as they come: focus or the layout moving (`interrupted`) ends it early with that outcome.
/// At least every `LAST_GATE`, the focused app is checked against the deny list and the lock
/// state read again when its last read has aged, and a denied app or a locked screen ends it
/// with that error. A stop or a lost lease cancels the call, whose device lets the key go as
/// it drops.
async fn hold_down(
    input: Input<'_>,
    waiter: &mut Waiter,
    call: &Call<'_>,
    (hold, group): (Duration, u32),
) -> Result<Option<Outcome>, ToolError> {
    let began = Instant::now();
    loop {
        let left = hold.saturating_sub(began.elapsed());
        if left.is_zero() {
            return Ok(None);
        }
        let slice = left.min(LAST_GATE);
        if let Some(outcome) = interrupted(waiter, call.before, group, slice).await {
            return Ok(Some(let_go_early(outcome, began.elapsed(), hold)));
        }
        if let Some(refused) = policy::refuse_input(input.policy, focused_app_id(waiter.view())) {
            return Err(refused);
        }
        act::fresh_lock(input.niri).await?;
    }
}

/// `outcome`, saying the key it cut short was let go `after` that long of its `hold`.
fn let_go_early(outcome: Outcome, after: Duration, hold: Duration) -> Outcome {
    let early = format!(
        "the held key was let go after {} of {} ms",
        after.as_millis(),
        hold.as_millis()
    );
    let detail = match &outcome.detail {
        Some(detail) => format!("{detail}; {early}"),
        None => early,
    };
    Outcome {
        detail: Some(detail),
        ..outcome
    }
}

/// How long niri may report another layout before it counts as switched. niri 26.12 makes a
/// virtual keyboard's map the seat's own: it reports that map in its first layout, and the
/// layout sent along with it right after.
const LAYOUT_SETTLES: Duration = Duration::from_millis(50);

/// Waits up to `LAYOUT_SETTLES` for the layout, just seen leaving `group`, to come back to
/// it, or for focus to leave `before`. No key goes out meanwhile.
async fn settles_back(waiter: &mut Waiter, before: Option<u64>, group: u32) -> Waited<()> {
    waiter
        .until(LAYOUT_SETTLES, |view| {
            (view.focused_window() != before || view.keyboard_group() == Some(group)).then_some(())
        })
        .await
}

/// `interrupted` once focus left `before` or the layout left `group` for good, waiting up
/// to `limit` for niri's events to say so.
async fn interrupted(
    waiter: &mut Waiter,
    before: Option<u64>,
    group: u32,
    limit: Duration,
) -> Option<Outcome> {
    let ends = Instant::now() + limit;
    let end = loop {
        let left = ends.saturating_duration_since(Instant::now());
        let end = waiter
            .until(left, |view| {
                (view.focused_window() != before || view.keyboard_group() != Some(group))
                    .then_some(())
            })
            .await;
        let layout_only =
            matches!(end, Waited::Done(())) && waiter.view().focused_window() == before;
        if !layout_only {
            break end;
        }
        match settles_back(waiter, before, group).await {
            Waited::Done(()) if waiter.view().focused_window() == before => {}
            Waited::Lost(reason) => break Waited::Lost(reason),
            Waited::Done(()) | Waited::Timeout => break end,
        }
    };
    match end {
        Waited::Timeout => None,
        Waited::Done(()) => {
            let view = waiter.view();
            let focused = view.focused_window();
            Some(if focused == before {
                layout_changed(view)
            } else {
                moved(focused, view)
            })
        }
        Waited::Lost(reason) => Some(Outcome::uncertain(Some(true), Some(waiter.view()), reason)),
    }
}

/// What an `interrupted` call says of the keys that went out once focus moved to `focused`.
fn moved_to(focused: Option<u64>) -> String {
    focused.map_or_else(
        || "focus left the window while they went out, so some of them may have reached what took it".to_owned(),
        |id| format!("focus moved to window {id} while they went out, so some of them may have reached it"),
    )
}

/// A key's share of its call's time: three frames at 60 Hz. The slowest steady rate
/// measured, a nested niri drawing every frame, was two (32 ms).
const PER_KEY: Duration = Duration::from_millis(50);
/// The least time a call gets, so a short one isn't cut off by a single slow frame.
const MIN_TIME: Duration = Duration::from_secs(3);

/// The keys' time: `PER_KEY` for each key, and at least `MIN_TIME`, then the call's hold for
/// each key on top, so a held key leaves a tapping call's time for the checks and round
/// trips around it. It runs from before the first key until niri has acknowledged the
/// last. Each round trip has its own
/// deadline, but a niri that answers every one late could otherwise stretch a call
/// without end. Binding and planning before have their round trips' deadlines, and the
/// release after runs within the cleanup's. A call out of time stops, before its next key
/// or while one waits for niri, and the dropped device's cleanup releases the keys.
struct Budget {
    length: Duration,
    ends: Instant,
}

impl Budget {
    fn start(keys: usize, hold: Option<Duration>) -> Self {
        let keys = u32::try_from(keys).unwrap_or(u32::MAX);
        let holds = hold.unwrap_or_default().saturating_mul(keys);
        let length = PER_KEY
            .saturating_mul(keys)
            .max(MIN_TIME)
            .saturating_add(holds);
        Self {
            length,
            ends: Instant::now() + length,
        }
    }

    /// Refuses to start another key once the time is up.
    fn check(&self) -> Result<(), ToolError> {
        if Instant::now() < self.ends {
            return Ok(());
        }
        Err(self.over(""))
    }

    /// Runs a key's `stroke` until the time is up.
    async fn bound<T>(
        &self,
        stroke: impl Future<Output = Result<T, ToolError>>,
    ) -> Result<T, ToolError> {
        tokio::time::timeout_at(self.ends, stroke)
            .await
            .unwrap_or_else(|_| Err(self.over(": niri hadn't acknowledged the key last sent")))
    }

    fn over(&self, pending: &str) -> ToolError {
        ToolError::new(
            ErrorName::DeadlineExceeded,
            format!(
                "native typing took longer than its {:?}{pending}",
                self.length
            ),
        )
    }
}

struct Device {
    keyboard: Option<Keyboard>,
    marker: Option<Written>,
    /// niri's socket, asked for the active layout before the layout is restored.
    socket: Socket,
    /// The layout niri last reported to this call.
    group: u32,
    /// Whether a key is down in another layout than `group`.
    away: bool,
    /// The user's layout switches, where niri makes the layout of the call's keys its own.
    switches: Option<Switches>,
    aftercare: Option<Aftercare>,
    /// The deadline of the cleanup task the release runs in, which a cleanup started when
    /// the device drops takes over.
    ends: Option<Instant>,
    /// Keeps echoes of earlier calls from being repaired during this one.
    turn: Option<Turn>,
    /// niri's event stream since the release began, where niri makes the layout its own.
    updates: Option<broadcast::Receiver<Update>>,
}

impl Device {
    async fn new(
        keyboard: Keyboard,
        input: Input<'_>,
        typing: &Typing,
        keys: impl Iterator<Item = &Key>,
        group: u32,
    ) -> Result<Self, ToolError> {
        let mut codes: Vec<u32> = keys.map(|key| key.code.0).collect();
        codes.sort_unstable();
        codes.dedup();
        let mut marker = Marker::pending(typing.tool(), Vec::new());
        marker.keyboard = Some(Native {
            codes: codes.clone(),
            group,
        });
        let marker = Written::write(input.runtime, marker)
            .await
            .map_err(|error| marker::unwritten(&error))?;
        Ok(Self {
            keyboard: Some(keyboard),
            marker: Some(marker),
            socket: input.niri.socket.clone(),
            group,
            away: false,
            switches: None,
            aftercare: None,
            ends: None,
            turn: None,
            updates: None,
        })
    }

    fn keyboard(&mut self) -> Result<&mut Keyboard, ToolError> {
        self.keyboard
            .as_mut()
            .ok_or_else(|| upstream("native keyboard is gone"))
    }

    fn revision(&mut self) -> Result<u64, ToolError> {
        Ok(self.keyboard()?.revision())
    }

    /// Uploads `map` for the keys that follow.
    fn extend(&mut self, map: &str) -> Result<(), ToolError> {
        self.keyboard()?.extend(map)
    }

    /// Takes `aftercare`, if it is still there, and arms it. Says whether it did.
    async fn commit(
        &mut self,
        aftercare: &mut Option<Aftercare>,
        desk: &Desk,
    ) -> Result<bool, ToolError> {
        let Some(taken) = aftercare.take() else {
            return Ok(false);
        };
        self.aftercare = Some(taken.arm(desk).await?);
        Ok(true)
    }

    /// Tells a paste's keeper, which admitted the key, that it won't go out after all.
    async fn withdraw(&mut self) {
        if let Some(aftercare) = self.aftercare.take() {
            aftercare.withdraw().await;
        }
    }

    /// Sends one key pair with the key's modifiers in the key's layout, then zero modifiers
    /// in the active layout, so a key found in another layout leaves the client in the one
    /// niri has active.
    async fn stroke(&mut self, key: Key) -> Result<(), ToolError> {
        let active = self.group;
        self.keyboard()?
            .tap(key.code.0, (key.modifiers, key.group), active)?;
        self.sync().await
    }

    /// Presses `key` with its modifiers in its layout, to be held until `lift`.
    fn press(&mut self, key: Key) -> Result<(), ToolError> {
        self.away = key.group != self.group;
        if let Some(switches) = &mut self.switches {
            switches.holding(key.group);
        }
        let keyboard = self.keyboard()?;
        keyboard.modifiers(key.modifiers, key.group)?;
        keyboard.key(key.code.0, true)
    }

    /// The layout niri has active while `key` is down: the key's own, where niri makes that
    /// the seat's, otherwise the one the call last knew.
    const fn held_in(&self, key: Key) -> u32 {
        if self.switches.is_some() {
            key.group
        } else {
            self.group
        }
    }

    /// Lets `key` go, then sends zero modifiers in the active layout.
    fn lift(&mut self, key: Key) -> Result<(), ToolError> {
        let active = self.group;
        let keyboard = self.keyboard()?;
        keyboard.key(key.code.0, false)?;
        keyboard.modifiers(0, active)?;
        self.away = false;
        Ok(())
    }

    /// The outcome once the user switched layouts, though a key already on its way may have
    /// put the layout back since, so that `interrupted` sees none.
    fn switched(&mut self, view: &View) -> Option<Outcome> {
        self.switches.as_mut()?.last()?;
        Some(layout_changed(view))
    }

    /// Releases what a dropped call left pressed, as far as that can go out before niri says
    /// which layout is active: the keys, and with one of another layout down also the
    /// modifiers, in the layout the call last knew, since niri 26.12 would answer with that
    /// key's. Without a runtime nothing can ask niri, so then too everything goes out now.
    fn let_go(&self, keyboard: &mut Keyboard) -> Result<(), ToolError> {
        if self.away || tokio::runtime::Handle::try_current().is_err() {
            return keyboard.release_now(&[], self.group);
        }
        keyboard.lift_now()
    }

    /// Waits until niri has handled everything sent so far.
    async fn sync(&mut self) -> Result<(), ToolError> {
        self.keyboard()?.sync().await
    }

    /// Releases everything and puts the latest compositor keymap back in the layout niri
    /// has active, or without niri's answer in the one its event stream last reported,
    /// `group`, if it reported one: a layout the user switched to meanwhile stays. Then
    /// tells a paste's keeper the key went out and clears the marker. That runs in a
    /// cleanup task, within the cleanup's deadline, so a dropped call can't cut it short or
    /// leave the keeper without its `p`.
    async fn finish(mut self, group: Option<u32>) -> Result<(), ToolError> {
        if let Some(group) = group {
            self.group = group;
        }
        let aftercare = self.aftercare.take();
        let ends = cleanup::deadline();
        self.ends = Some(ends);
        let finished = cleanup::spawn(ends, async move {
            self.release().await?;
            if let Some(aftercare) = aftercare {
                aftercare.sent().await;
            }
            self.clear().await?;
            if let Some(keyboard) = self.keyboard.take() {
                watch(
                    keyboard,
                    self.turn.take(),
                    self.updates.take(),
                    &self.socket,
                );
            }
            Ok(())
        });
        finished
            .await
            .map_err(|error| upstream(&format!("the release task ended: {error}")))?
    }

    async fn release(&mut self) -> Result<(), ToolError> {
        let mut switches = self.switches.take();
        self.updates = switches.as_ref().map(Switches::later);
        let group = active_layout(&self.socket, switches.as_mut(), self.group).await;
        self.group = group;
        let socket = self.socket.clone();
        let keyboard = self.keyboard()?;
        keyboard.release(&[], group).await?;
        keyboard.restore(group).await?;
        left_since(keyboard, &socket, switches, group).await
    }

    async fn clear(&mut self) -> Result<(), ToolError> {
        if let Some(marker) = self.marker.take() {
            marker
                .clear()
                .await
                .map_err(|error| upstream(&format!("clear native input-dirty marker: {error}")))?;
        }
        Ok(())
    }
}

impl Drop for Device {
    fn drop(&mut self) {
        let (Some(mut keyboard), Some(marker)) = (self.keyboard.take(), self.marker.take()) else {
            return;
        };
        if self.let_go(&mut keyboard).is_err() {
            return;
        }
        if tokio::runtime::Handle::try_current().is_ok() {
            let aftercare = self.aftercare.take();
            cleanup::spawn(
                self.ends.unwrap_or_else(cleanup::deadline),
                acknowledge_release(
                    keyboard,
                    marker,
                    aftercare,
                    (self.socket.clone(), self.switches.take(), self.group),
                    self.turn.take(),
                ),
            );
        }
    }
}

/// Once niri has acknowledged the keys' release, which went out at once, releases the
/// modifiers and puts the latest compositor keymap back in the layout niri has active by
/// now (`active_layout`, given `layout`). Then, after telling a paste's keeper the key went
/// out, clears the marker. Unacknowledged or not restored, the marker stays, and the keeper,
/// dropped, keeps the pasted text.
async fn acknowledge_release(
    mut keyboard: Keyboard,
    marker: Written,
    aftercare: Option<Aftercare>,
    layout: (Socket, Option<Switches>, u32),
    turn: Option<Turn>,
) -> Result<(), ToolError> {
    keyboard.sync().await?;
    let (socket, mut switches, known) = layout;
    let updates = switches.as_ref().map(Switches::later);
    let group = active_layout(&socket, switches.as_mut(), known).await;
    restore_active(&mut keyboard, group).await?;
    left_since(&mut keyboard, &socket, switches, group).await?;
    if let Some(aftercare) = aftercare {
        aftercare.sent().await;
    }
    marker
        .clear()
        .await
        .map_err(|error| upstream(&format!("clear native input-dirty marker: {error}")))?;
    watch(keyboard, turn, updates, &socket);
    Ok(())
}

/// Leaves `keyboard` to watch for late echoes of the extended maps it uploaded, if any, where
/// niri makes them the seat's.
fn watch(
    keyboard: Keyboard,
    turn: Option<Turn>,
    updates: Option<broadcast::Receiver<Update>>,
    socket: &Socket,
) {
    if let (false, Some(turn), Some(updates)) = (keyboard.uploaded().is_empty(), turn, updates) {
        turn.watch(keyboard, socket.clone(), updates);
    }
}

/// The layout to leave niri in: the one the user last switched to, where a key of the call may
/// have undone that (`switches`), otherwise the one niri says is active, or without its answer
/// `known`. The turn given up lets the stream's task pass on what niri sent before that answer;
/// if it hasn't by then, the answer stands.
async fn active_layout(socket: &Socket, switches: Option<&mut Switches>, known: u32) -> u32 {
    let asked = niri::keyboard_group(socket).await.unwrap_or(known);
    tokio::task::yield_now().await;
    switches.map_or(asked, |switches| switches.left_in(asked))
}

/// Puts back a switch the user made after `active_layout` said `group`, which the release sent
/// in `group` then undid. Only while the user hadn't switched before: a layout they go back to
/// from another stays.
async fn left_since(
    keyboard: &mut Keyboard,
    socket: &Socket,
    switches: Option<Switches>,
    group: u32,
) -> Result<(), ToolError> {
    let Some(mut switches) = switches.filter(|switches| switches.began_in(group)) else {
        return Ok(());
    };
    let asked = niri::keyboard_group(socket).await.unwrap_or(group);
    tokio::task::yield_now().await;
    let left = switches.left_in(asked);
    if left == asked {
        return Ok(());
    }
    keyboard.modifiers(0, left)?;
    keyboard.sync().await
}

/// Releases everything and puts the latest base map back with zero modifiers in `group`,
/// the layout niri had active before any of this went out: niri 26.12 makes a layout sent
/// its own. Sends the modifiers once more after niri has taken the map: in the nested
/// trials, this device saw the map a dropped call restored come back only after a further
/// input, and the client sometimes got no modifiers event for one of the two. Then proves
/// clients and the device hold the latest base map; an error leaves the caller's marker for
/// `recover`. A held pointer modifier's release ends the same way.
pub(super) async fn restore_active(keyboard: &mut Keyboard, group: u32) -> Result<(), ToolError> {
    keyboard.release(&[], group).await?;
    keyboard.put_back(group).await?;
    keyboard.modifiers(0, group)?;
    keyboard.sync().await?;
    if keyboard.restored() {
        return Ok(());
    }
    Err(upstream(
        "the last keymap niri sent clients isn't its latest compositor keymap",
    ))
}

fn upstream(detail: &str) -> ToolError {
    ToolError::new(ErrorName::UpstreamError, detail)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::runtime::RuntimeDir;
    use crate::input::keyboard::Typing;
    use crate::input::keymap::Part;
    use std::path::Path;

    use crate::act::Niri;
    use crate::control::LockSources;
    use crate::error::CallError;
    use crate::input::paste::{
        Aftercare, Clipboard, Report, SLOW_ADMISSION, STOPPED_WAITING, desk_read, fake_aftercare,
    };
    use crate::niri::waiter::{Update, tests as events};
    use crate::noctalia;
    use crate::policy::Loaded;
    use crate::test_support::{
        fresh_dir,
        wayland::{APP_ID, Compositor, initial_events},
    };
    use niri_ipc::Event;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::sync::broadcast;

    const BASE: &str = include_str!("../../tests/fixtures/us-de.xkb");
    /// evdev codes in the fixture's first layout: `a`, `z` and Shift.
    const A: u32 = 40;
    const Z: u32 = 44;
    const HELD: u32 = 42;
    /// The fixture's `<ENTER>`, Return.
    const RETURN: u32 = 36 - 8;
    /// evdev codes of the fixture's spare keys, `<I60>` and `<I61>`.
    const I60: u32 = 60 - 8;
    const I61: u32 = 61 - 8;

    /// A character's key on `code`, with no modifiers, in the first layout.
    const fn character(code: u32) -> Key {
        Key {
            code: crate::input::keymap::Evdev(code),
            modifiers: 0,
            group: 0,
            character: true,
        }
    }

    /// Each key's press, then its release.
    fn presses(keys: &[Key]) -> Vec<(u32, bool)> {
        keys.iter()
            .flat_map(|key| [(key.code.0, true), (key.code.0, false)])
            .collect()
    }

    /// A device on the fake niri in `dir`, with `text` planned in layout 0 in one part: its
    /// extended keymap uploaded, if the layout lacks some of the text's symbols.
    async fn typing(niri: &Compositor, text: &str) -> (Device, Vec<Key>) {
        let keyboard = Keyboard::bind(niri.display(), std::process::id())
            .await
            .unwrap();
        let typing = Typing::Text {
            text: text.to_owned(),
            submit: false,
        };
        let [part] =
            <[Part; 1]>::try_from(plan(keyboard.map().unwrap(), 0, &typing).unwrap().parts)
                .unwrap();
        let mut device = Device {
            keyboard: Some(keyboard),
            marker: None,
            socket: niri.niri_socket(),
            group: 0,
            away: false,
            switches: None,
            aftercare: None,
            ends: None,
            turn: None,
            updates: None,
        };
        if let Some(map) = &part.extended {
            device.extend(map).unwrap();
        }
        (device, part.keys)
    }

    /// Text beyond the layout goes out through an extended keymap, which clients then hold;
    /// the call ends with every key released, zero modifiers and the compositor's keymap back
    /// in clients and active in niri, so the user's next key sends no keymap.
    #[tokio::test]
    async fn a_call_with_an_extended_keymap_ends_with_the_compositors_back() {
        let dir = fresh_dir("native-extension");
        let niri = Compositor::start(&dir, BASE);
        let (mut device, keys) = typing(&niri, "é").await;
        let pairs = presses(&keys);
        assert_eq!(pairs.len(), 2);
        for key in keys {
            device.stroke(key).await.unwrap();
        }
        let during = niri.seen();
        assert_eq!(during.keys, pairs, "each key pressed and released once");
        assert_ne!(
            during.active, during.compositor,
            "the extension reached clients"
        );
        device.finish(Some(0)).await.unwrap();
        let seen = niri.seen();
        assert_eq!(seen.active, seen.compositor);
        assert!(seen.held_keys().is_empty(), "{:?}", seen.keys);
        assert_eq!(seen.last_modifiers(), Some((0, 0)));
        niri.physical(38).await;
        assert_eq!(
            niri.seen().keymaps,
            seen.keymaps,
            "a physical key sent a keymap"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    // niri 26.12 runs a virtual key it has a bind for and passes it to no app, so the call
    // is refused before its first key; niri 26.04 passes every key on.
    #[tokio::test]
    async fn niri_26_12_refuses_a_key_it_would_run_as_a_shortcut() {
        let dir = fresh_dir("native-shortcut");
        let niri = Compositor::start(&dir, BASE);
        let combo = || Typing::Keys {
            combos: vec!["a".to_owned(), "ctrl+a".to_owned()],
            hold: None,
        };
        let rig = Rig::new(&niri, &dir, Loaded::Missing, None);
        let type_keys = async |typing| {
            let expect = Expect::App(APP_ID.to_owned());
            type_input(rig.input(), typing, expect, &mut None).await
        };
        let sent = type_keys(combo()).await;
        assert!(sent.is_ok(), "{sent:?}");
        marker_cleared(&niri, &dir).await;
        niri.upgrade(&dir, "binds { Ctrl+A { close-window; }; }");
        let before = niri.seen().keys;
        assert_ne!(before, []);
        let Err(CallError::Tool(refused)) = type_keys(combo()).await else {
            panic!("not refused");
        };
        assert_eq!(refused.name, ErrorName::Refused);
        assert!(refused.detail.contains("Ctrl+A"), "{refused:?}");
        assert_eq!(niri.seen().keys, before, "a key went out");
        let plain = type_keys(text("aé")).await;
        assert!(plain.is_ok(), "{plain:?}");
        // A config niri itself couldn't load says nothing of the keys it keeps.
        niri.upgrade(&dir, "binds { Ctrl+NotAKey { close-window; }; }");
        let after_text = niri.seen().keys;
        assert!(type_keys(text("a")).await.is_err());
        assert_eq!(niri.seen().keys, after_text, "a key went out");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A call dropped mid-text, as a cancellation drops it, releases at once and, once niri
    /// has acknowledged that, puts the compositor's keymap back in the layout niri has active
    /// before its marker comes off. niri 26.12 makes a layout the call sends its own, so the
    /// release must not send the one the call began in.
    #[tokio::test]
    async fn a_dropped_call_restores_the_compositors_keymap_before_its_marker_goes() {
        for upgraded in [false, true] {
            dropped_after_a_switch(upgraded).await;
        }
    }

    async fn dropped_after_a_switch(upgraded: bool) {
        let dir = fresh_dir("native-dropped");
        let niri = Compositor::start(&dir, BASE);
        if upgraded {
            niri.upgrade(&dir, "");
        }
        let runtime = RuntimeDir::of(&niri.env(&dir)).unwrap();
        runtime.create().unwrap();
        let (mut device, keys) = typing(&niri, "éa").await;
        device.marker = Some(
            Written::write(&runtime, Marker::pending("type_text", Vec::new()))
                .await
                .unwrap(),
        );
        device.stroke(keys[0]).await.unwrap();
        // A key still down when the call drops, as between a press and its release.
        let keyboard = device.keyboard().unwrap();
        keyboard.key(HELD, true).unwrap();
        keyboard.sync().await.unwrap();
        assert_eq!(niri.seen().held_keys(), [HELD]);
        niri.switch(1).await;
        drop(device);
        marker_cleared(&niri, &dir).await;
        let seen = niri.seen();
        assert_eq!(seen.active, seen.compositor);
        assert_eq!(seen.keys.last(), Some(&(HELD, false)), "{:?}", seen.keys);
        assert!(seen.held_keys().is_empty(), "{:?}", seen.keys);
        assert_eq!(
            seen.last_modifiers(),
            Some((0, 1)),
            "not in the layout switched to, 26.12: {upgraded}"
        );
        assert_eq!(niri::keyboard_group(&niri.niri_socket()).await.unwrap(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Serves Noctalia's status for `env`: the screen unlocked, and from the `locked_from`th
    /// read on, counted from 1, locked.
    fn noctalia_status(env: &crate::Env, locked_from: Option<usize>) {
        let listener = tokio::net::UnixListener::bind(noctalia::socket(env).unwrap()).unwrap();
        tokio::spawn(async move {
            let mut reads = 0;
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = Vec::new();
                stream.read_to_end(&mut request).await.ok();
                reads += 1;
                let locked = locked_from.is_some_and(|from| reads >= from);
                let status = format!(r#"{{"locked": {locked}}}"#);
                stream.write_all(status.as_bytes()).await.ok();
            }
        });
    }

    /// What a test's call types against besides the fake: the policy, from which read on
    /// Noctalia says the screen is locked, and a paste's keeper, if the call pastes.
    struct Setup {
        policy: Loaded,
        locked_from: Option<usize>,
        aftercare: Option<Aftercare>,
    }

    const PLAIN: Setup = Setup {
        policy: Loaded::Missing,
        locked_from: None,
        aftercare: None,
    };

    fn text(text: &str) -> Typing {
        Typing::Text {
            text: text.to_owned(),
            submit: false,
        }
    }

    /// Types `typing` through the entry point with `expect` on the fake's focused window,
    /// with the screen unlocked, and niri's events from `waiter` when given.
    async fn type_through(
        niri: &Compositor,
        dir: &Path,
        typing: Typing,
        waiter: Option<Waiter>,
    ) -> Result<Outcome, CallError> {
        type_with(niri, dir, typing, waiter, PLAIN).await
    }

    /// What a test's call runs against besides the fake: its environment with Noctalia's
    /// status served, runtime directory, niri connections, desk and policy.
    struct Rig {
        env: crate::Env,
        runtime: RuntimeDir,
        socket: Socket,
        events: niri::events::EventStream,
        desk: Desk,
        policy: Loaded,
        shortcuts: crate::stop_key::KeysReader,
    }

    impl Rig {
        fn new(niri: &Compositor, dir: &Path, policy: Loaded, locked_from: Option<usize>) -> Self {
            let env = crate::Env {
                wayland_display: Some("fake-noctalia".into()),
                ..niri.env(dir)
            };
            noctalia_status(&env, locked_from);
            let runtime = RuntimeDir::of(&env).unwrap();
            runtime.create().unwrap();
            Self {
                runtime,
                socket: niri.niri_socket(),
                events: niri.events(),
                desk: Desk::start(&env),
                policy,
                shortcuts: crate::stop_key::KeysReader::on(dir.join("proc")),
                env,
            }
        }

        fn input(&self) -> Input<'_> {
            Input {
                niri: Niri {
                    socket: &self.socket,
                    events: Ok(&self.events),
                    desk: &self.desk,
                    locks: LockSources {
                        env: &self.env,
                        noctalia: true,
                    },
                    live: &crate::test_support::NO_LIVE,
                },
                display: &self.env.display,
                runtime: &self.runtime,
                policy: &self.policy,
                a11y: None,
                shortcuts: &self.shortcuts,
            }
        }
    }

    /// `type_through` with `setup`'s policy, lock state and paste keeper.
    async fn type_with(
        niri: &Compositor,
        dir: &Path,
        typing: Typing,
        waiter: Option<Waiter>,
        mut setup: Setup,
    ) -> Result<Outcome, CallError> {
        let rig = Rig::new(niri, dir, setup.policy, setup.locked_from);
        let input = rig.input();
        let expect = Expect::App(APP_ID.to_owned());
        match waiter {
            Some(waiter) => {
                let bound = echoes::bind(input).await.unwrap();
                let seen = (waiter, bound);
                type_seen(input, seen, typing, expect, &mut setup.aftercare).await
            }
            None => type_input(input, typing, expect, &mut setup.aftercare).await,
        }
    }

    /// Waits until the call's marker in `dir` is gone, as the cleanup's deadline allows.
    async fn marker_cleared(niri: &Compositor, dir: &Path) {
        let runtime = RuntimeDir::of(&niri.env(dir)).unwrap();
        let until = Instant::now() + cleanup::LIMIT;
        while marker::read(&runtime).is_some() {
            assert!(Instant::now() < until, "the marker stayed");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn a_call_types_each_key_once_and_clears_its_marker() {
        let dir = fresh_dir("native-entry");
        let niri = Compositor::start(&dir, BASE);
        let outcome = type_through(&niri, &dir, text("az"), None).await.unwrap();
        assert_eq!(outcome.observed, Observed::Sent);
        assert_eq!(
            niri.seen().keys,
            [(A, true), (A, false), (Z, true), (Z, false)]
        );
        marker_cleared(&niri, &dir).await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A waiter on the fake's events that sees focus move to window 2 while niri handles the
    /// `press`th key press, before it acknowledges it.
    async fn focus_moves_at(niri: &Compositor, press: usize) -> Waiter {
        let view = events::view_of(initial_events(0));
        let (waiter, updates) = events::waiter(view, 0);
        let moved = Event::WindowFocusChanged { id: Some(2) };
        niri.on_press(press, move || {
            updates.send(Update::Event(1, Box::new(moved))).ok();
        })
        .await;
        waiter
    }

    #[tokio::test]
    async fn submit_presses_return_once_all_of_the_text_went_out() {
        let dir = fresh_dir("native-submit");
        let niri = Compositor::start(&dir, BASE);
        let typing = Typing::Text {
            text: "az".to_owned(),
            submit: true,
        };
        let outcome = type_through(&niri, &dir, typing, None).await.unwrap();
        assert_eq!(outcome.observed, Observed::Sent);
        assert_eq!((outcome.typed, outcome.submitted), (None, Some(true)));
        assert_eq!(
            niri.seen().keys,
            [
                (A, true),
                (A, false),
                (Z, true),
                (Z, false),
                (RETURN, true),
                (RETURN, false)
            ]
        );
        marker_cleared(&niri, &dir).await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Focus moves while the first character goes out: the rest of the text and the
    /// submitting `Return` aren't typed, and the outcome says so.
    #[tokio::test]
    async fn focus_moving_mid_text_stops_the_rest_and_its_return() {
        let dir = fresh_dir("native-submit-moved");
        let niri = Compositor::start(&dir, BASE);
        let waiter = focus_moves_at(&niri, 1).await;
        let typing = Typing::Text {
            text: "az".to_owned(),
            submit: true,
        };
        let outcome = type_through(&niri, &dir, typing, Some(waiter))
            .await
            .unwrap();
        assert_eq!(outcome.observed, Observed::Interrupted);
        assert_eq!((outcome.typed, outcome.submitted), (Some(1), Some(false)));
        assert_eq!(
            outcome.detail.as_deref(),
            Some(
                "typed 1 of 2 characters, not yet the submitting Return; focus left the window while they went out, so some of them may have reached what took it"
            )
        );
        assert_eq!(niri.seen().keys, [(A, true), (A, false)]);
        marker_cleared(&niri, &dir).await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// niri gives another window focus while it handles the last key, and its event stream
    /// hasn't said so when the call ends: niri's own answer makes the call `interrupted`,
    /// with all of the text counted and where some of it may have gone.
    #[tokio::test]
    async fn focus_the_stream_reports_only_after_the_last_key_interrupts_the_call() {
        let dir = fresh_dir("native-quiet-focus");
        let niri = Compositor::start(&dir, BASE);
        niri.focus_quietly_at(2, Some(2)).await;
        let outcome = type_through(&niri, &dir, text("az"), None).await.unwrap();
        assert_eq!(outcome.observed, Observed::Interrupted);
        assert_eq!((outcome.typed, outcome.focused_window), (None, Some(2)));
        assert_eq!(
            outcome.detail.as_deref(),
            Some(
                "typed 2 of 2 characters; focus moved to window 2 while they went out, so some of them may have reached it"
            )
        );
        assert_eq!(
            niri.seen().keys,
            [(A, true), (A, false), (Z, true), (Z, false)]
        );
        marker_cleared(&niri, &dir).await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// niri gives another window focus while it handles the last character, and its event
    /// stream hasn't said so before the submitting `Return`: niri's own answer, asked before
    /// `Return`, stops the call, so `Return` doesn't confirm whatever took focus.
    #[tokio::test]
    async fn focus_the_stream_hasnt_reported_before_the_return_stops_it() {
        let dir = fresh_dir("native-quiet-submit");
        let niri = Compositor::start(&dir, BASE);
        niri.focus_quietly_at(2, Some(2)).await;
        let typing = Typing::Text {
            text: "az".to_owned(),
            submit: true,
        };
        let outcome = type_through(&niri, &dir, typing, None).await.unwrap();
        assert_eq!(niri.seen().keys, presses(&[A, Z].map(character)));
        assert_eq!(outcome.observed, Observed::Interrupted);
        assert_eq!(
            (outcome.submitted, outcome.focused_window),
            (Some(false), Some(2))
        );
        marker_cleared(&niri, &dir).await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A one-key `key` call goes nowhere once niri has given another window focus that its
    /// event stream hasn't reported yet.
    #[tokio::test]
    async fn a_single_key_waits_for_niri_to_confirm_focus() {
        let dir = fresh_dir("native-quiet-key");
        let niri = Compositor::start(&dir, BASE);
        niri.focus_quietly(Some(2));
        let typing = Typing::keys(vec!["Return".to_owned()]);
        let outcome = type_through(&niri, &dir, typing, None).await.unwrap();
        assert_eq!(niri.seen().keys, []);
        assert_eq!(
            (outcome.observed, outcome.pressed),
            (Observed::Interrupted, Some(0))
        );
        marker_cleared(&niri, &dir).await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The event stream reports focus moving while niri answers the request before the
    /// decisive key, and niri's answer, from just before, still names the window: the key
    /// doesn't go out.
    #[tokio::test]
    async fn focus_the_stream_reports_during_the_check_before_the_last_key_stops_it() {
        let dir = fresh_dir("native-focus-asked");
        let niri = Compositor::start(&dir, BASE);
        let view = events::view_of(initial_events(0));
        let (waiter, updates) = events::waiter(view, 0);
        let moved = Event::WindowFocusChanged { id: Some(2) };
        niri.on_focus_request(move || {
            updates.send(Update::Event(1, Box::new(moved))).ok();
        });
        let typing = Typing::keys(vec!["Return".to_owned()]);
        let outcome = type_through(&niri, &dir, typing, Some(waiter))
            .await
            .unwrap();
        assert_eq!(niri.seen().keys, []);
        assert_eq!(outcome.observed, Observed::Interrupted);
        marker_cleared(&niri, &dir).await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// niri answers the request before the decisive key slowly enough that the lock read
    /// checked before it is older than `LAST_GATE` by the answer: the lock is read again and
    /// niri asked again, and the key goes out rather than failing `lock_stale`.
    #[tokio::test]
    async fn a_slow_focus_answer_before_the_last_key_doesnt_leave_the_lock_read_stale() {
        let dir = fresh_dir("native-slow-focus-answer");
        let niri = Compositor::start(&dir, BASE);
        niri.answer_focus_late(LAST_GATE + Duration::from_millis(50));
        let typing = Typing::keys(vec!["Return".to_owned()]);
        let outcome = type_through(&niri, &dir, typing, None).await.unwrap();
        assert_eq!(outcome.observed, Observed::Sent);
        assert_eq!(niri.seen().keys, [(RETURN, true), (RETURN, false)]);
        marker_cleared(&niri, &dir).await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The last key of a `key` call with several, such as the `Return` of
    /// `["Down", "Down", "Return"]`, doesn't go out once niri has given another window focus
    /// that its event stream hasn't reported.
    #[tokio::test]
    async fn the_last_of_several_keys_waits_for_niri_to_confirm_focus() {
        let dir = fresh_dir("native-quiet-last-key");
        let niri = Compositor::start(&dir, BASE);
        niri.focus_quietly_at(2, Some(2)).await;
        let outcome = type_through(&niri, &dir, three_keys(), None).await.unwrap();
        assert_eq!(niri.seen().keys, presses(&[Z, A].map(character)));
        assert_eq!(
            (outcome.observed, outcome.pressed),
            (Observed::Interrupted, Some(2))
        );
        marker_cleared(&niri, &dir).await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// niri can't say where focus is once the keys went out: the call isn't `sent` but
    /// `uncertain`, with niri's message.
    #[tokio::test]
    async fn no_answer_on_focus_after_the_last_key_leaves_the_call_uncertain() {
        let dir = fresh_dir("native-focus-unanswered");
        let niri = Compositor::start(&dir, BASE);
        niri.fail_focus_at(1, "niri is shutting down").await;
        let outcome = type_through(&niri, &dir, text("zaz"), None).await.unwrap();
        assert_eq!(
            (outcome.observed, outcome.accepted),
            (Observed::Uncertain, Some(true))
        );
        let detail = outcome.detail.unwrap_or_default();
        assert!(detail.contains("niri is shutting down"), "{detail}");
        assert_eq!(niri.seen().keys, presses(&[Z, A, Z].map(character)));
        marker_cleared(&niri, &dir).await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// niri can't say where focus is before a `key` call's last key: that key doesn't go
    /// out, and the failure counts the keys that did.
    #[tokio::test]
    async fn no_answer_on_focus_before_the_last_key_keeps_it_back() {
        let dir = fresh_dir("native-focus-unanswered-key");
        let niri = Compositor::start(&dir, BASE);
        niri.fail_focus_at(1, "niri is shutting down").await;
        let Err(CallError::Tool(error)) = type_through(&niri, &dir, three_keys(), None).await
        else {
            panic!("the last key wasn't refused");
        };
        assert!(error.may_have_sent);
        assert!(
            error.detail.starts_with("pressed 2 of 3"),
            "{}",
            error.detail
        );
        assert!(
            error.detail.contains("niri is shutting down"),
            "{}",
            error.detail
        );
        assert_eq!(niri.seen().keys, presses(&[Z, A].map(character)));
        marker_cleared(&niri, &dir).await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn three_keys() -> Typing {
        Typing::keys(vec!["z".to_owned(), "a".to_owned(), "z".to_owned()])
    }

    /// `key` presses its combinations in order.
    #[tokio::test]
    async fn key_presses_each_combination_in_order() {
        let dir = fresh_dir("native-keys");
        let niri = Compositor::start(&dir, BASE);
        let outcome = type_through(&niri, &dir, three_keys(), None).await.unwrap();
        assert_eq!((outcome.observed, outcome.pressed), (Observed::Sent, None));
        assert_eq!(niri.seen().keys, presses(&[Z, A, Z].map(character)));
        marker_cleared(&niri, &dir).await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// `key` presses no combination after focus moved, and says how many went out.
    #[tokio::test]
    async fn key_stops_once_focus_moves() {
        let dir = fresh_dir("native-keys-moved");
        let niri = Compositor::start(&dir, BASE);
        let waiter = focus_moves_at(&niri, 2).await;
        let outcome = type_through(&niri, &dir, three_keys(), Some(waiter))
            .await
            .unwrap();
        assert_eq!(
            (outcome.observed, outcome.pressed),
            (Observed::Interrupted, Some(2))
        );
        assert_eq!(niri.seen().keys, presses(&[Z, A].map(character)));
        marker_cleared(&niri, &dir).await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The focused window's app becomes one the policy denies while the second key goes
    /// out: the third isn't pressed, and the refusal counts the two that were.
    #[tokio::test]
    async fn a_window_whose_app_becomes_denied_gets_no_more_keys() {
        let dir = fresh_dir("native-keys-denied");
        let niri = Compositor::start(&dir, BASE);
        let view = events::view_of(initial_events(0));
        let mut window = view.windows()[&1].clone();
        let (waiter, updates) = events::waiter(view, 0);
        window.app_id = Some("b".to_owned());
        let denied = Event::WindowOpenedOrChanged { window };
        niri.on_press(2, move || {
            updates.send(Update::Event(1, Box::new(denied))).ok();
        })
        .await;
        let setup = Setup {
            policy: Loaded::Valid(policy::parse("deny_input_app_ids = [\"b\"]\n", false).unwrap()),
            locked_from: None,
            aftercare: None,
        };
        let Err(CallError::Tool(error)) =
            type_with(&niri, &dir, three_keys(), Some(waiter), setup).await
        else {
            panic!("the third key wasn't refused");
        };
        assert_eq!(error.name, ErrorName::AppDenied);
        assert!(error.may_have_sent);
        assert!(
            error.detail.starts_with("pressed 2 of 3"),
            "{}",
            error.detail
        );
        assert_eq!(niri.seen().keys, presses(&[Z, A].map(character)));
        marker_cleared(&niri, &dir).await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The screen locks while the first key goes out, slowly enough that the lock state is
    /// read again before the second: the second isn't typed, and the refusal counts the
    /// first.
    #[tokio::test]
    async fn a_screen_locked_before_the_next_key_gets_no_more_keys() {
        let dir = fresh_dir("native-keys-locked");
        let niri = Compositor::start(&dir, BASE);
        niri.slow_keys(Duration::from_millis(300)).await;
        let setup = Setup {
            policy: Loaded::Missing,
            locked_from: Some(2),
            aftercare: None,
        };
        let Err(CallError::Tool(error)) = type_with(&niri, &dir, text("az"), None, setup).await
        else {
            panic!("the second key wasn't refused");
        };
        assert_eq!(error.name, ErrorName::ScreenLocked);
        assert!(error.may_have_sent);
        assert!(
            error.detail.starts_with("typed 1 of 2 characters"),
            "{}",
            error.detail
        );
        niri.slow_keys(Duration::ZERO).await;
        marker_cleared(&niri, &dir).await;
        assert_eq!(niri.seen().keys, [(A, true), (A, false)]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Text needing more spare keys than the map has goes out in parts: clients get each
    /// part's map before its keys, `é` and `ß` the same spare key in turn, and then the
    /// compositor's map back.
    #[tokio::test]
    async fn a_call_with_more_missing_symbols_than_spare_keys_types_them_all() {
        let dir = fresh_dir("native-parts");
        let niri = Compositor::start(&dir, BASE);
        let outcome = type_through(&niri, &dir, text("é→ß"), None).await.unwrap();
        assert_eq!(outcome.observed, Observed::Sent);
        assert_eq!(outcome.typed, None, "all of it went out");
        marker_cleared(&niri, &dir).await;
        let seen = niri.seen();
        assert_eq!(seen.keys, presses(&[I60, I61, I60].map(character)));
        assert_eq!(seen.keymaps.len(), 3, "two maps, then the compositor's");
        assert_ne!(seen.keymaps[0], seen.keymaps[1]);
        assert!(!seen.keymaps[..2].contains(&seen.compositor));
        assert_eq!(seen.active, seen.compositor);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Focus moves once the first part went out: the call ends `interrupted` with what it
    /// typed, and never uploads the second part's map: the device holds the compositor's
    /// map, then the first part's, then the compositor's again.
    #[tokio::test]
    async fn a_focus_change_between_parts_ends_the_call_with_the_first_part() {
        let dir = fresh_dir("native-parts-moved");
        let niri = Compositor::start(&dir, BASE);
        let waiter = focus_moves_at(&niri, 2).await;
        let outcome = type_through(&niri, &dir, text("é→ß"), Some(waiter))
            .await
            .unwrap();
        assert_eq!(outcome.observed, Observed::Interrupted);
        assert_eq!(outcome.typed, Some(2));
        marker_cleared(&niri, &dir).await;
        let seen = niri.seen();
        assert_eq!(seen.keys, presses(&[I60, I61].map(character)));
        assert_eq!(
            seen.uploads,
            [
                seen.compositor.clone(),
                seen.keymaps[0].clone(),
                seen.compositor.clone()
            ],
            "bound with the compositor's map, the first part's, then the compositor's back"
        );
        assert_ne!(seen.keymaps[0], seen.compositor);
        assert_eq!(seen.active, seen.compositor);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The stop flag set once the first part went out: the call ends `stopped`, and never
    /// uploads the second part's map.
    #[tokio::test]
    async fn a_stop_between_parts_ends_the_call_before_the_next_map() {
        let dir = fresh_dir("native-parts-stopped");
        let niri = Compositor::start(&dir, BASE);
        let runtime = RuntimeDir::of(&niri.env(&dir)).unwrap();
        niri.on_press(2, move || runtime.stop().unwrap()).await;
        let Err(CallError::Tool(error)) = type_through(&niri, &dir, text("é→ß"), None).await
        else {
            panic!("the call went on past the stop");
        };
        assert_eq!(error.name, ErrorName::Stopped, "{}", error.detail);
        assert_eq!(error.detail, "stopped after 2 characters and 0 keys");
        marker_cleared(&niri, &dir).await;
        let seen = niri.seen();
        assert_eq!(seen.keys, presses(&[I60, I61].map(character)));
        assert_eq!(
            seen.keymaps.len(),
            2,
            "the first part's map, then the compositor's"
        );
        assert_eq!(
            seen.uploads.len(),
            3,
            "bound, the first part's, the compositor's"
        );
        assert_eq!(seen.active, seen.compositor);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// With the second layout active, which lacks `a`, `ctrl+a` goes out in the first
    /// layout, and the call leaves the focused client in the second.
    #[tokio::test]
    async fn a_key_from_another_layout_leaves_the_active_layout_in_place() {
        let dir = fresh_dir("native-other-layout");
        let niri = Compositor::start(&dir, BASE);
        niri.switch(1).await;
        let keys = Typing::keys(vec!["ctrl+a".to_owned()]);
        let outcome = type_through(&niri, &dir, keys, None).await.unwrap();
        assert_eq!(outcome.observed, Observed::Sent);
        marker_cleared(&niri, &dir).await;
        let seen = niri.seen();
        assert_eq!(seen.keys, [(A, true), (A, false)]);
        let ctrl = crate::input::keymap::held_mask(BASE, &["ctrl"]).unwrap();
        let sent = seen.modifiers.iter().position(|&mods| mods == (ctrl, 0));
        let after = sent.and_then(|at| seen.modifiers.get(at + 1));
        assert_eq!(after, Some(&(0, 1)), "{:?}", seen.modifiers);
        assert_eq!(seen.last_modifiers(), Some((0, 1)), "{:?}", seen.modifiers);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Each key acknowledged in 1.9 s, inside a round trip's two seconds, but the second
    /// overruns the two keys' three: the call ends `deadline_exceeded` while niri still
    /// holds it, says what it typed, and the cleanup releases everything.
    #[tokio::test]
    async fn a_call_whose_last_key_overruns_its_time_ends_and_is_released() {
        let dir = fresh_dir("native-overrun");
        let niri = Compositor::start(&dir, BASE);
        niri.slow_keys(Duration::from_millis(1900)).await;
        let started = Instant::now();
        let Err(CallError::Tool(error)) = type_through(&niri, &dir, text("az"), None).await else {
            panic!("the call ended in time");
        };
        assert!(
            started.elapsed() < Duration::from_millis(3500),
            "{:?}",
            started.elapsed()
        );
        assert_eq!(error.name, ErrorName::DeadlineExceeded);
        assert!(
            error
                .detail
                .contains("typed 1 of 2 characters, and more may have gone out; then native typing took longer than its 3s: niri hadn't acknowledged the key last sent"),
            "{}",
            error.detail
        );
        niri.slow_keys(Duration::ZERO).await;
        marker_cleared(&niri, &dir).await;
        let seen = niri.seen();
        assert!(seen.held_keys().is_empty(), "{:?}", seen.keys);
        assert_eq!(
            seen.last_modifiers().map(|(depressed, _)| depressed),
            Some(0)
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The first key sent to niri but not acknowledged within the round trip's two seconds
    /// may still go out, and does here: the error says so though nothing was counted.
    #[tokio::test]
    async fn a_first_key_niri_didnt_acknowledge_may_have_gone_out() {
        let dir = fresh_dir("native-first-late");
        let niri = Compositor::start(&dir, BASE);
        niri.slow_keys(Duration::from_millis(2100)).await;
        let Err(CallError::Tool(error)) = type_through(&niri, &dir, text("a"), None).await else {
            panic!("the call ended in time");
        };
        assert_eq!(error.name, ErrorName::DeadlineExceeded);
        assert!(
            error
                .detail
                .starts_with("typed 0 of 1 characters, and more may have gone out; then "),
            "{}",
            error.detail
        );
        assert!(error.may_have_sent);
        niri.slow_keys(Duration::ZERO).await;
        marker_cleared(&niri, &dir).await;
        assert_eq!(niri.seen().keys, [(A, true), (A, false)]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The refusal of the second key of "az" after the first went out, with the lock state
    /// last read `ago` and the call's time ending at `ends`.
    async fn second_key_refused(test: &str, ago: Duration, ends: Instant) -> ToolError {
        let dir = fresh_dir(test);
        let env = crate::test_support::niri_env(&dir);
        let runtime = RuntimeDir::of(&env).unwrap();
        runtime.create().unwrap();
        let desk = desk_read(&dir, ago);
        let unread = ToolError::new(ErrorName::NiriUnavailable, "no event stream in this test");
        let input = Input {
            niri: Niri {
                socket: &env.niri_socket,
                events: Err(&unread),
                desk: &desk,
                locks: LockSources {
                    env: &env,
                    noctalia: false,
                },
                live: &crate::test_support::NO_LIVE,
            },
            display: &env.display,
            runtime: &runtime,
            policy: &Loaded::Missing,
            a11y: None,
            shortcuts: &crate::stop_key::KeysReader::default(),
        };
        let typing = Typing::Text {
            text: "az".to_owned(),
            submit: false,
        };
        let call = Call {
            typing: &typing,
            budget: Budget {
                length: MIN_TIME,
                ends,
            },
            marks: true,
            before: None,
            group: 0,
            focus: Focus::Unchecked,
        };
        let mut sent = Sent::default();
        sent.add_key(true);
        let error = may_press(input, &View::default(), &call, sent)
            .await
            .unwrap_err();
        std::fs::remove_dir_all(dir).unwrap();
        error
    }

    /// Once the call's time is up, the next key doesn't start, though the stop flag, the
    /// deny list and the lock state would let it, and the refusal counts what was typed.
    #[tokio::test]
    async fn no_key_starts_once_the_time_is_up() {
        let error = second_key_refused("native-time-up", Duration::ZERO, Instant::now()).await;
        assert_eq!(error.name, ErrorName::DeadlineExceeded);
        assert_eq!(
            error.detail,
            "typed 1 of 2 characters; then native typing took longer than its 3s"
        );
    }

    // A key refused because the lock state's last read is too old, once another key went
    // out, must not tell the agent to try once more: the call would type that key again.
    #[tokio::test]
    async fn a_stale_lock_read_after_a_key_went_out_isnt_called_safe_to_repeat() {
        let ends = Instant::now() + MIN_TIME;
        let error = second_key_refused("native-stale", Duration::from_secs(1), ends).await;
        assert_eq!(error.name, ErrorName::LockStale);
        assert!(error.may_have_sent);
        assert!(
            error
                .detail
                .starts_with("typed 1 of 2 characters; then the lock state was last read over"),
            "{}",
            error.detail
        );
        assert!(!error.detail.contains("try once more"), "{}", error.detail);
    }

    /// A call gets 50 ms a key, here 7.5 s, and a short one 3 s; held keys get their holds
    /// on top, here 11 s for two keys held 4 s each. Past them, the next key is refused with
    /// `deadline_exceeded`.
    #[tokio::test(start_paused = true)]
    async fn a_call_gets_its_keys_time_and_at_least_three_seconds() {
        let budget = Budget::start(150, None);
        let short = Budget::start(2, None);
        let held = Budget::start(2, Some(Duration::from_secs(4)));
        tokio::time::advance(Duration::from_millis(2900)).await;
        short.check().unwrap();
        tokio::time::advance(Duration::from_millis(4500)).await;
        budget.check().unwrap();
        short.check().unwrap_err();
        tokio::time::advance(Duration::from_millis(100)).await;
        let error = budget.check().unwrap_err();
        assert_eq!(error.name, ErrorName::DeadlineExceeded);
        held.check().unwrap();
        tokio::time::advance(Duration::from_millis(3400)).await;
        held.check().unwrap();
        tokio::time::advance(Duration::from_millis(100)).await;
        held.check().unwrap_err();
    }

    /// `key ["z"]` held for `ms`.
    fn held_z(ms: u64) -> Typing {
        Typing::Keys {
            combos: vec!["z".to_owned()],
            hold: Some(Duration::from_millis(ms)),
        }
    }

    /// Waits until the fake sees a key down.
    async fn until_held(niri: &Compositor) {
        while niri.seen().held_keys().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// How long the fake saw a key down, from when it first did until none is.
    async fn held_for(niri: &Compositor) -> Duration {
        until_held(niri).await;
        let down = Instant::now();
        while !niri.seen().held_keys().is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        down.elapsed()
    }

    /// A held key goes down once, stays down for its hold, then goes up, with the
    /// modifiers back to none and the marker cleared.
    #[tokio::test]
    async fn a_held_key_stays_down_for_its_hold_then_goes_up() {
        let dir = fresh_dir("native-held");
        let niri = Compositor::start(&dir, BASE);
        let watched = tokio::time::timeout(Duration::from_secs(10), held_for(&niri));
        let (outcome, held) = tokio::join!(type_through(&niri, &dir, held_z(400), None), watched);
        assert_eq!(outcome.unwrap().observed, Observed::Sent);
        let held = held.unwrap();
        assert!(held >= Duration::from_millis(350), "{held:?}");
        let seen = niri.seen();
        assert_eq!(seen.keys, [(Z, true), (Z, false)]);
        assert_eq!(seen.last_modifiers(), Some((0, 0)));
        marker_cleared(&niri, &dir).await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Focus moving while a key is held lets it go at once, rather than at the end of its
    /// hold, and the call is `interrupted`, saying how long it was held.
    #[tokio::test]
    async fn focus_moving_while_a_key_is_held_lets_it_go_at_once() {
        let dir = fresh_dir("native-held-moved");
        let niri = Compositor::start(&dir, BASE);
        let view = events::view_of(initial_events(0));
        let (waiter, updates) = events::waiter(view, 0);
        let move_focus = async {
            until_held(&niri).await;
            let moved = Event::WindowFocusChanged { id: Some(2) };
            updates.send(Update::Event(1, Box::new(moved))).ok();
        };
        let began = Instant::now();
        let typed = type_through(&niri, &dir, held_z(5000), Some(waiter));
        let (outcome, ()) = tokio::join!(typed, move_focus);
        let outcome = outcome.unwrap();
        assert!(began.elapsed() < Duration::from_secs(4));
        assert_eq!(outcome.observed, Observed::Interrupted);
        let detail = outcome.detail.unwrap_or_default();
        assert!(
            detail.starts_with("pressed 1 of 1 keys; focus left the window"),
            "{detail}"
        );
        assert!(detail.contains("the held key was let go after"), "{detail}");
        assert_eq!(niri.seen().keys, [(Z, true), (Z, false)]);
        marker_cleared(&niri, &dir).await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The user switching layouts while a key is held ends the hold, and niri stays in the
    /// layout switched to: on 26.12 the modifiers that go out with the release would
    /// otherwise switch it back.
    #[tokio::test]
    async fn a_switch_while_a_key_is_held_stays() {
        for upgraded in [false, true] {
            switched_while_held(upgraded).await;
        }
    }

    async fn switched_while_held(upgraded: bool) {
        let dir = fresh_dir("native-held-switch");
        let niri = Compositor::start(&dir, BASE);
        if upgraded {
            niri.upgrade(&dir, "");
        }
        let (waiter, updates) = events::waiter(events::view_of(initial_events(0)), 0);
        let switch = async {
            until_held(&niri).await;
            niri.switch(1).await;
            report(&updates, &[1]);
        };
        let typed = type_through(&niri, &dir, held_z(5000), Some(waiter));
        let (outcome, ()) = tokio::join!(typed, switch);
        assert_eq!(outcome.unwrap().observed, Observed::Interrupted);
        assert_eq!(niri.seen().keys, [(Z, true), (Z, false)]);
        assert_eq!(niri.seen().last_modifiers(), Some((0, 1)));
        assert_eq!(niri::keyboard_group(&niri.niri_socket()).await.unwrap(), 1);
        marker_cleared(&niri, &dir).await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Sends the waiter's channel a switch to each of `layouts`, in order.
    fn report(updates: &broadcast::Sender<Update>, layouts: &[u8]) {
        for (seq, &idx) in (1..).zip(layouts) {
            let switched = Event::KeyboardLayoutSwitched { idx };
            updates
                .send(Update::Event(seq, Box::new(switched)))
                .unwrap();
        }
    }

    /// On niri 26.12 a key already on its way when the user switches layouts puts the layout
    /// back at once. The call still ends there, and leaves niri in the layout switched to.
    #[tokio::test]
    async fn a_switch_a_key_undoes_ends_the_call_and_comes_back() {
        let dir = fresh_dir("native-undone-switch");
        let niri = Compositor::start(&dir, BASE);
        niri.upgrade(&dir, "");
        let (waiter, updates) = events::waiter(events::view_of(initial_events(0)), 0);
        // The stream stays open while the call ends.
        let stream = updates.clone();
        niri.on_press(2, move || report(&stream, &[1, 0])).await;
        let outcome = type_through(&niri, &dir, text("aaaa"), Some(waiter))
            .await
            .unwrap();
        assert_eq!(outcome.observed, Observed::Interrupted);
        assert!(outcome.detail.unwrap().contains("layout changed"));
        assert_eq!(niri.seen().keys.len(), 4, "two of the four keys");
        assert_eq!(niri::keyboard_group(&niri.niri_socket()).await.unwrap(), 1);
        marker_cleared(&niri, &dir).await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// So it is where the call also sends a key in the layout the user switches to: niri never
    /// reports that key's layout, so the report is the user's.
    #[tokio::test]
    async fn a_switch_to_a_layout_the_call_also_types_in_comes_back() {
        assert_eq!(
            with_a_shared_layout(Some(&[1, 0])).await,
            (Observed::Interrupted, vec![1], 1),
            "only the way back to the user's layout shows"
        );
        assert_eq!(
            with_a_shared_layout(None).await,
            (Observed::Sent, vec![], 0),
            "niri was seen in a key's layout"
        );
    }

    /// Sends keys of layout 0 around one of layout 1 on niri 26.12, whose event stream says
    /// `reports` at the second. Returns how the call ended, the layouts niri showed, and
    /// the one it is left in.
    async fn with_a_shared_layout(reports: Option<&'static [u8]>) -> (Observed, Vec<u32>, u32) {
        let dir = fresh_dir("native-shared-layout");
        let niri = Compositor::start(&dir, BASE);
        niri.upgrade(&dir, "");
        let (waiter, updates) = events::waiter(events::view_of(initial_events(0)), 0);
        if let Some(reports) = reports {
            niri.on_press(2, move || report(&updates, reports)).await;
        }
        let combos = ["a", "ctrl+adiaeresis", "a", "a"].map(str::to_owned);
        let call = type_through(&niri, &dir, Typing::keys(combos.to_vec()), Some(waiter));
        let outcome = Box::pin(call).await.unwrap();
        let left = niri::keyboard_group(&niri.niri_socket()).await.unwrap();
        marker_cleared(&niri, &dir).await;
        let switched = niri.seen().switched;
        std::fs::remove_dir_all(dir).unwrap();
        (outcome.observed, switched, left)
    }

    /// On niri 26.12 a held key from another layout has niri in that layout for the hold: no
    /// switch, so the hold runs out.
    #[tokio::test]
    async fn a_held_key_from_another_layout_is_held_to_its_end() {
        let dir = fresh_dir("native-held-other");
        let niri = Compositor::start(&dir, BASE);
        niri.upgrade(&dir, "");
        let (waiter, updates) = events::waiter(events::view_of(initial_events(0)), 0);
        let stream = updates.clone();
        niri.on_press(1, move || report(&stream, &[1])).await;
        let typing = Typing::Keys {
            combos: vec!["ctrl+adiaeresis".to_owned()],
            hold: Some(Duration::from_millis(400)),
        };
        let back = async {
            let held = held_for(&niri).await;
            let back = Event::KeyboardLayoutSwitched { idx: 0 };
            updates.send(Update::Event(2, Box::new(back))).unwrap();
            held
        };
        let typed = type_through(&niri, &dir, typing, Some(waiter));
        let (outcome, held) = tokio::join!(typed, back);
        let outcome = outcome.unwrap();
        assert_eq!(outcome.observed, Observed::Sent, "{:?}", outcome.detail);
        assert!(held >= Duration::from_millis(350), "{held:?}");
        assert_eq!(niri::keyboard_group(&niri.niri_socket()).await.unwrap(), 0);
        marker_cleared(&niri, &dir).await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The user who switches back to the call's layout during such a hold ends it early.
    #[tokio::test]
    async fn a_switch_back_during_a_hold_in_another_layout_ends_it() {
        let dir = fresh_dir("native-held-back");
        let niri = Compositor::start(&dir, BASE);
        niri.upgrade(&dir, "");
        let (waiter, updates) = events::waiter(events::view_of(initial_events(0)), 0);
        let typing = Typing::Keys {
            combos: vec!["ctrl+adiaeresis".to_owned()],
            hold: Some(Duration::from_secs(5)),
        };
        let switch = async {
            until_held(&niri).await;
            report(&updates, &[1]);
            tokio::time::sleep(LAYOUT_SETTLES * 2).await;
            assert_ne!(niri.seen().held_keys(), Vec::<u32>::new());
            niri.switch(0).await;
            let back = Event::KeyboardLayoutSwitched { idx: 0 };
            updates.send(Update::Event(2, Box::new(back))).unwrap();
        };
        let typed = type_through(&niri, &dir, typing, Some(waiter));
        let (outcome, ()) = tokio::join!(typed, switch);
        assert_eq!(outcome.unwrap().observed, Observed::Interrupted);
        assert_eq!(niri.seen().held_keys(), Vec::<u32>::new());
        assert_eq!(niri::keyboard_group(&niri.niri_socket()).await.unwrap(), 0);
        marker_cleared(&niri, &dir).await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A switch made once niri said which layout is active, which the release then undid, comes
    /// back too, but not over one the user made before it.
    #[tokio::test]
    async fn a_switch_during_the_release_comes_back() {
        for (left, expected) in [(0, 1), (1, 0)] {
            let dir = fresh_dir("native-late-switch");
            let niri = Compositor::start(&dir, BASE);
            niri.upgrade(&dir, "");
            let (waiter, updates) = events::waiter(events::view_of(initial_events(0)), 0);
            let mut keyboard = Keyboard::bind(niri.display(), std::process::id())
                .await
                .unwrap();
            let switches = Some(Switches::during(&waiter, 0));
            report(&updates, &[1, 0]);
            left_since(&mut keyboard, &niri.niri_socket(), switches, left)
                .await
                .unwrap();
            let now = niri::keyboard_group(&niri.niri_socket()).await.unwrap();
            assert_eq!(now, expected, "released in {left}");
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    /// A switch a key undid also comes back when the call is dropped before it saw it.
    #[tokio::test]
    async fn a_dropped_call_brings_back_a_switch_its_key_undid() {
        let dir = fresh_dir("native-undone-dropped");
        let niri = Compositor::start(&dir, BASE);
        niri.upgrade(&dir, "");
        let runtime = RuntimeDir::of(&niri.env(&dir)).unwrap();
        runtime.create().unwrap();
        let (mut device, keys) = typing(&niri, "éa").await;
        let marker = Marker::pending("type_text", Vec::new());
        device.marker = Some(Written::write(&runtime, marker).await.unwrap());
        let (waiter, updates) = events::waiter(events::view_of(initial_events(0)), 0);
        device.switches = Some(Switches::during(&waiter, 0));
        niri.switch(1).await;
        device.stroke(keys[0]).await.unwrap();
        report(&updates, &[1, 0]);
        assert_eq!(niri::keyboard_group(&niri.niri_socket()).await.unwrap(), 0);
        drop(device);
        marker_cleared(&niri, &dir).await;
        assert_eq!(niri::keyboard_group(&niri.niri_socket()).await.unwrap(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The screen locking while a key is held lets it go at once, and the call fails with
    /// `screen_locked`, counting the key, which went down and came back up, as pressed.
    #[tokio::test]
    async fn a_screen_locked_while_a_key_is_held_lets_it_go() {
        let dir = fresh_dir("native-held-locked");
        let niri = Compositor::start(&dir, BASE);
        let setup = Setup {
            policy: Loaded::Missing,
            locked_from: Some(2),
            aftercare: None,
        };
        let began = Instant::now();
        let Err(CallError::Tool(error)) = type_with(&niri, &dir, held_z(5000), None, setup).await
        else {
            panic!("the held key wasn't let go for the lock");
        };
        assert!(began.elapsed() < Duration::from_secs(4));
        assert_eq!(error.name, ErrorName::ScreenLocked);
        assert!(error.may_have_sent);
        assert!(
            error.detail.starts_with("pressed 1 of 1 keys; then "),
            "{}",
            error.detail
        );
        assert_eq!(niri.seen().keys, [(Z, true), (Z, false)]);
        marker_cleared(&niri, &dir).await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The focused window's app becoming denied while a key is held lets it go at once,
    /// and the call fails with `app_denied`, counting the key as pressed.
    #[tokio::test]
    async fn a_window_whose_app_becomes_denied_while_a_key_is_held_lets_it_go() {
        let dir = fresh_dir("native-held-denied");
        let niri = Compositor::start(&dir, BASE);
        let view = events::view_of(initial_events(0));
        let mut window = view.windows()[&1].clone();
        let (waiter, updates) = events::waiter(view, 0);
        window.app_id = Some("b".to_owned());
        let deny = async {
            until_held(&niri).await;
            let denied = Event::WindowOpenedOrChanged { window };
            updates.send(Update::Event(1, Box::new(denied))).ok();
        };
        let setup = Setup {
            policy: Loaded::Valid(policy::parse("deny_input_app_ids = [\"b\"]\n", false).unwrap()),
            ..PLAIN
        };
        let began = Instant::now();
        let typed = type_with(&niri, &dir, held_z(5000), Some(waiter), setup);
        let (typed, ()) = tokio::join!(typed, deny);
        let Err(CallError::Tool(error)) = typed else {
            panic!("the held key wasn't let go for the denied app");
        };
        assert!(began.elapsed() < Duration::from_secs(4));
        assert_eq!(error.name, ErrorName::AppDenied);
        assert!(error.may_have_sent);
        assert!(
            error.detail.starts_with("pressed 1 of 1 keys; then "),
            "{}",
            error.detail
        );
        assert_eq!(niri.seen().keys, [(Z, true), (Z, false)]);
        marker_cleared(&niri, &dir).await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A stop while a key is held ends the call `uncertain` with the held key counted as
    /// pressed, since niri acknowledged its press before the hold began.
    #[tokio::test]
    async fn a_stop_while_a_key_is_held_counts_it_as_pressed() {
        let dir = fresh_dir("native-held-stopped");
        let niri = Compositor::start(&dir, BASE);
        let rig = Rig::new(&niri, &dir, Loaded::Missing, None);
        let me = crate::test_support::session(1);
        let free = std::future::ready(None);
        rig.desk
            .acquire(&me, "me/1", free, std::future::ready(None))
            .await
            .unwrap();
        let mut aftercare = None;
        let expect = Expect::App(APP_ID.to_owned());
        let work = type_input(rig.input(), held_z(5000), expect, &mut aftercare);
        let refusal = async {
            rig.desk.lock_read(Instant::now());
            None
        };
        let finish = |worked| std::future::ready(Outcome::concluded(worked));
        let stop = async {
            until_held(&niri).await;
            rig.runtime.stop().unwrap();
        };
        let (acted, ()) = tokio::join!(rig.desk.act(&me, refusal, work, finish), stop);
        let outcome = acted.unwrap();
        assert_eq!(
            outcome.observed,
            Observed::Uncertain,
            "{:?}",
            outcome.detail
        );
        assert_eq!(outcome.accepted, Some(true), "{:?}", outcome.detail);
        assert_eq!(outcome.pressed, None);
        // A cancelled call releases its key as its device drops, before the marker goes.
        marker_cleared(&niri, &dir).await;
        assert_eq!(niri.seen().keys, [(Z, true), (Z, false)]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn device() -> Device {
        Device {
            keyboard: None,
            marker: None,
            group: 0,
            socket: Socket::unknown("no niri in this test"),
            away: false,
            switches: None,
            aftercare: None,
            ends: None,
            turn: None,
            updates: None,
        }
    }

    #[tokio::test]
    async fn a_paste_key_its_keeper_doesnt_admit_is_never_committed() {
        let dir = fresh_dir("commit-unadmitted");
        let mut device = device();
        let (aftercare, _done) = fake_aftercare(STOPPED_WAITING).await;
        let mut aftercare = Some(aftercare);
        let desk = desk_read(&dir, Duration::ZERO);
        let error = device.commit(&mut aftercare, &desk).await.unwrap_err();
        assert!(
            error.detail.contains("nothing was pasted"),
            "{}",
            error.detail
        );
        // The stroke after the commit doesn't run, and nothing says the key went out.
        assert!(aftercare.is_none() && device.aftercare.is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The user's stop key sets the stop flag while the keeper admits the paste key, after
    /// the stop was last checked: the key is never committed, and the keeper hears `n` and
    /// restores the clipboard.
    #[tokio::test]
    async fn a_paste_key_stopped_while_its_keeper_admits_it_is_never_committed() {
        let dir = fresh_dir("commit-stopped");
        let mut device = device();
        let (aftercare, done) = fake_aftercare(SLOW_ADMISSION).await;
        let mut aftercare = Some(aftercare);
        let desk = desk_read(&dir, Duration::ZERO);
        let runtime = RuntimeDir::of(&crate::test_support::niri_env(&dir)).unwrap();
        let stopper = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            runtime.stop().unwrap();
        });
        let error = device.commit(&mut aftercare, &desk).await.unwrap_err();
        stopper.await.unwrap();
        assert_eq!(error.name, ErrorName::Stopped, "{}", error.detail);
        assert!(aftercare.is_none() && device.aftercare.is_none());
        assert_eq!(
            done.await.unwrap().unwrap(),
            Report::Done {
                read: false,
                clipboard: Clipboard::Restored,
                detail: Some("after n".to_owned())
            }
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The keeper's admission may outlast the lock read: the key is then never committed,
    /// and the keeper hears `n` and restores the clipboard.
    #[tokio::test]
    async fn a_paste_key_admitted_after_the_lock_read_aged_is_never_committed() {
        let dir = fresh_dir("commit-aged-lock");
        let mut device = device();
        let (aftercare, done) = fake_aftercare(SLOW_ADMISSION).await;
        let mut aftercare = Some(aftercare);
        // Fresh when the `k` goes out, older than `LAST_GATE` once the keeper admits.
        let desk = desk_read(&dir, Duration::from_millis(200));
        let error = device.commit(&mut aftercare, &desk).await.unwrap_err();
        assert_eq!(error.name, ErrorName::LockStale, "{}", error.detail);
        assert!(aftercare.is_none() && device.aftercare.is_none());
        assert_eq!(
            done.await.unwrap().unwrap(),
            Report::Done {
                read: false,
                clipboard: Clipboard::Restored,
                detail: Some("after n".to_owned())
            }
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A paste's call on the fake, with `setup`'s policy and lock state, whose keeper
    /// admits the key only once `meanwhile` has run with the fake and the sender of niri's
    /// event stream, and the keeper's last report.
    async fn pasted_while_admitting(
        test: &str,
        setup: Setup,
        meanwhile: impl FnOnce(&Compositor, &broadcast::Sender<Update>),
    ) -> (Result<Outcome, CallError>, Report, Vec<(u32, bool)>) {
        let dir = fresh_dir(test);
        let niri = Compositor::start(&dir, BASE);
        let (waiter, updates) = events::waiter(events::view_of(initial_events(0)), 0);
        let (k, go) = (dir.join("k"), dir.join("go"));
        let script = format!(
            r#"dd bs=1 count=1 status=none >/dev/null; touch '{}'; while [ ! -e '{}' ]; do sleep 0.01; done; echo '{{"report":"armed"}}'; c=$(dd bs=1 count=1 status=none); echo "{{\"report\":\"done\",\"read\":false,\"clipboard\":\"restored\",\"detail\":\"after $c\"}}""#,
            k.display(),
            go.display()
        );
        let (aftercare, done) = fake_aftercare(&script).await;
        let admitting = async {
            while !k.exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            meanwhile(&niri, &updates);
            std::fs::write(&go, "").unwrap();
        };
        let setup = Setup {
            aftercare: Some(aftercare),
            ..setup
        };
        // The fixture's layouts have no `v`; any combination stands in for the paste key.
        let paste = Typing::keys(vec!["ctrl+a".to_owned()]);
        let (typed, ()) = tokio::join!(
            Box::pin(type_with(&niri, &dir, paste, Some(waiter), setup)),
            admitting
        );
        let report = done.await.unwrap().unwrap();
        marker_cleared(&niri, &dir).await;
        let keys = niri.seen().keys;
        std::fs::remove_dir_all(dir).unwrap();
        (typed, report, keys)
    }

    /// `meanwhile` for `pasted_while_admitting`: niri's stream reports `event`.
    fn reported(event: Event) -> impl FnOnce(&Compositor, &broadcast::Sender<Update>) {
        move |_, updates| {
            updates.send(Update::Event(1, Box::new(event))).ok();
        }
    }

    /// The keeper's last report once it heard `n` after admitting the key.
    fn withdrawn() -> Report {
        Report::Done {
            read: false,
            clipboard: Clipboard::Restored,
            detail: Some("after n".to_owned()),
        }
    }

    /// What `interrupted` says once niri, with layout 1 active, sent the `reported` events: nothing
    /// when the call goes on.
    async fn ended(reported: Vec<Event>) -> String {
        let (mut waiter, updates) = events::waiter(events::view_of(initial_events(1)), 0);
        for (number, event) in (1..).zip(reported) {
            let update = Update::Event(number, Box::new(event));
            updates.send(update).unwrap();
        }
        interrupted(&mut waiter, Some(1), 1, Duration::ZERO)
            .await
            .and_then(|outcome| outcome.detail)
            .unwrap_or_default()
    }

    /// niri 26.12 taking on the call's own map reports it in its first layout, then the one
    /// sent with it: no switch. A layout that stays away from the call's is one, and so is
    /// focus leaving meanwhile.
    #[tokio::test]
    async fn only_a_layout_that_stays_switched_interrupts() {
        let first = || Event::KeyboardLayoutSwitched { idx: 0 };
        let swap = || Event::KeyboardLayoutsChanged {
            keyboard_layouts: crate::test_support::wayland::layouts(0),
        };
        let back = || Event::KeyboardLayoutSwitched { idx: 1 };
        let left = || Event::WindowFocusChanged { id: Some(2) };
        assert_eq!(ended(vec![swap(), back()]).await, "");
        assert_eq!(ended(vec![swap(), back(), swap(), back()]).await, "");
        let switched = "the active keyboard layout changed";
        assert!(ended(vec![first()]).await.starts_with(switched));
        assert!(ended(vec![swap()]).await.starts_with(switched));
        let moved = ended(vec![swap(), left(), back()]).await;
        assert!(moved.starts_with("focus left the window"), "{moved}");
    }

    /// The event stream ending before a changed layout settles says that, not that the
    /// layout switched.
    #[tokio::test]
    async fn a_stream_lost_while_the_layout_settles_is_uncertain() {
        let (mut waiter, updates) = events::waiter(events::view_of(initial_events(1)), 0);
        let first = Event::KeyboardLayoutSwitched { idx: 0 };
        updates.send(Update::Event(1, Box::new(first))).unwrap();
        updates.send(Update::Reset(2)).unwrap();
        let outcome = interrupted(&mut waiter, Some(1), 1, Duration::ZERO)
            .await
            .unwrap();
        assert_eq!(outcome.observed, Observed::Uncertain);
    }

    /// The user focuses another window while the keeper admits the paste key, after niri
    /// last confirmed focus: the key doesn't go out, the keeper hears `n` and restores the
    /// clipboard, and the call ends `interrupted` with nothing pressed.
    #[tokio::test]
    async fn focus_moving_while_the_keeper_admits_the_paste_key_keeps_it_back() {
        let moved = Event::WindowFocusChanged { id: Some(2) };
        let (typed, report, keys) =
            pasted_while_admitting("paste-admit-moved", PLAIN, reported(moved)).await;
        assert_eq!(keys, []);
        assert_eq!(report, withdrawn());
        let outcome = typed.unwrap();
        assert_eq!(
            (outcome.observed, outcome.pressed),
            (Observed::Interrupted, Some(0))
        );
    }

    /// The focused window's app becomes one the policy denies while the keeper admits the
    /// paste key: the key doesn't go out, the keeper hears `n`, and the call is refused
    /// with `app_denied`, nothing sent.
    #[tokio::test]
    async fn an_app_denied_while_the_keeper_admits_the_paste_key_gets_none() {
        let view = events::view_of(initial_events(0));
        let mut window = view.windows()[&1].clone();
        window.app_id = Some("b".to_owned());
        let denied = Event::WindowOpenedOrChanged { window };
        let policy = Loaded::Valid(policy::parse("deny_input_app_ids = [\"b\"]\n", false).unwrap());
        let setup = Setup { policy, ..PLAIN };
        let (typed, report, keys) =
            pasted_while_admitting("paste-admit-denied", setup, reported(denied)).await;
        assert_eq!(keys, []);
        assert_eq!(report, withdrawn());
        let Err(CallError::Tool(error)) = typed else {
            panic!("the paste key wasn't refused");
        };
        assert_eq!(error.name, ErrorName::AppDenied);
        assert!(!error.may_have_sent);
    }

    /// niri gives another window focus while the keeper admits the paste key, and its
    /// event stream hasn't said so when the key would go out: niri's own answer, asked
    /// after the admission, keeps the key back, the keeper hears `n`, and the call ends
    /// `interrupted` with nothing pressed.
    #[tokio::test]
    async fn focus_only_niri_reports_while_the_keeper_admits_the_paste_key_keeps_it_back() {
        let (typed, report, keys) =
            pasted_while_admitting("paste-admit-quiet", PLAIN, |niri, _| {
                niri.focus_quietly(Some(2));
            })
            .await;
        assert_eq!(keys, []);
        assert_eq!(report, withdrawn());
        let outcome = typed.unwrap();
        assert_eq!(
            (outcome.observed, outcome.pressed, outcome.focused_window),
            (Observed::Interrupted, Some(0), Some(2))
        );
    }

    /// niri's answer after the keeper admitted the paste key comes once the lock read is
    /// older than `LAST_GATE`, and the screen locks meanwhile: the lock is read again before
    /// the key, which then doesn't go out, the keeper hears `n`, and the call is refused
    /// with `screen_locked`, nothing sent. A refusal for the aged read alone would be
    /// `lock_stale`.
    #[tokio::test]
    async fn a_lock_read_aged_after_the_paste_key_was_admitted_is_read_again() {
        // The first read is the call's own; the second, the one after admission.
        let setup = Setup {
            locked_from: Some(2),
            ..PLAIN
        };
        let (typed, report, keys) = pasted_while_admitting("paste-admit-aged", setup, |niri, _| {
            niri.answer_focus_late(LAST_GATE + Duration::from_millis(50));
        })
        .await;
        assert_eq!(keys, []);
        assert_eq!(report, withdrawn());
        let Err(CallError::Tool(error)) = typed else {
            panic!("the paste key went out on an aged lock read");
        };
        assert_eq!(error.name, ErrorName::ScreenLocked, "{}", error.detail);
        assert!(!error.may_have_sent);
    }
}
