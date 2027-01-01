//! Refuses keys and gestures niri would run as its own shortcuts. niri 26.12 takes a
//! virtual keyboard's keys and modifiers like a real one's, so a key its config binds
//! runs that bind and never reaches the app; niri 26.04 passes them straight on.

use super::Input;
use super::keymap::{Plan, held_modifiers, pressed};
use crate::error::{CallError, ErrorName, ToolError};
use crate::niri;
use crate::niri::events::EventStream;
use crate::niri::version::{Release, release};
use crate::stop_key::shortcuts::{Gesture, Shortcuts};

/// The keys niri keeps for itself, or `None` when it passes on every key it is sent.
async fn kept(input: Input<'_>) -> Result<Option<Shortcuts>, ToolError> {
    let socket = input.niri.socket;
    if release(&niri::version(socket).await?) < Release::V26_12 {
        return Ok(None);
    }
    let config_failed = input.niri.events.ok().and_then(EventStream::config_failed);
    let kept = input.shortcuts.shortcuts(socket, config_failed).await?;
    Ok(Some(kept))
}

/// Refuses `plan`, made from the compositor's keymap `map`, when niri would run one of its
/// keys as a shortcut. Says whether niri takes a virtual keyboard's input as a real one's,
/// its layout included.
pub(super) async fn check_keys(
    input: Input<'_>,
    map: &str,
    plan: &Plan,
) -> Result<bool, CallError> {
    let Some(kept) = kept(input).await? else {
        return Ok(false);
    };
    for key in pressed(map, plan)? {
        if let Some(bind) = kept.takes(&key) {
            return Err(refused(&format!(
                "niri runs {bind} as its own shortcut, so that key wouldn't reach the app; nothing was sent. To do what the shortcut does, use niri_action"
            )));
        }
    }
    Ok(true)
}

/// Refuses a gesture niri would act on itself with the modifiers `mask` of `map` held.
pub(super) async fn check_gesture(
    input: Input<'_>,
    map: &str,
    mask: u32,
    gesture: Gesture,
) -> Result<(), CallError> {
    let Some(kept) = kept(input).await? else {
        return Ok(());
    };
    kept.takes_gesture(gesture, held_modifiers(map, mask)?)
        .map_or(Ok(()), |bind| {
            Err(refused(&format!(
                "niri acts on this gesture itself while these keys are held ({bind}), so it wouldn't reach the app; nothing was sent. Move windows and workspaces with niri_action"
            )))
        })
}

fn refused(detail: &str) -> CallError {
    ToolError::new(ErrorName::Refused, detail).into()
}
