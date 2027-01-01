//! Native modifiers shared with a pointer gesture's single dirty marker.

use super::{
    Input,
    echoes::{self, Turn},
    keyboard::parse_combo,
    keymap::held_mask,
    native, shortcuts,
};
use crate::control::marker::Native;
use crate::error::{CallError, ErrorName, ToolError};
use crate::niri::{
    self, Socket,
    keyboard::Keyboard,
    waiter::{View, Waiter},
};
use crate::stop_key::shortcuts::Gesture;

#[derive(Debug)]
pub(super) struct Held {
    keyboard: Keyboard,
    /// niri's socket, asked for the active layout before the layout is restored.
    socket: Socket,
    mask: u32,
    /// The layout niri last reported to the gesture.
    group: u32,
    active: bool,
    /// Keeps a typing call's late echoes from being repaired during the gesture.
    #[expect(dead_code, reason = "held for its drop")]
    turn: Option<Turn>,
}

pub(super) fn check(keys: &[String]) -> Result<(), CallError> {
    if keys.is_empty() {
        return Ok(());
    }
    if keys.len() > 5 {
        return Err(CallError::InvalidArguments(
            "keys takes at most five held modifiers".into(),
        ));
    }
    parse_combo(&format!("{}+a", keys.join("+"))).map_err(CallError::InvalidArguments)?;
    Ok(())
}

/// The keyboard that holds `keys`, if any. `waiter` then starts over from niri's state now.
pub(super) async fn bind(
    input: Input<'_>,
    keys: &[String],
    waiter: &mut Waiter,
) -> Result<Option<echoes::Bound>, ToolError> {
    if keys.is_empty() {
        return Ok(None);
    }
    let bound = echoes::bind(input).await?;
    *waiter = niri::waiter(input.niri.events).await?;
    Ok(Some(bound))
}

impl Held {
    pub(super) async fn prepare(
        input: Input<'_>,
        view: &View,
        bound: Option<echoes::Bound>,
        keys: &[String],
        gesture: Option<Gesture>,
    ) -> Result<Option<Self>, CallError> {
        let Some((keyboard, turn)) = bound else {
            return Ok(None);
        };
        let group = view.keyboard_group().ok_or_else(|| {
            ToolError::new(
                ErrorName::NiriUnavailable,
                "the active keyboard layout is unknown",
            )
        })?;
        let combo = format!("{}+a", keys.join("+"));
        let names = parse_combo(&combo).map_err(CallError::InvalidArguments)?.0;
        let map = keyboard.map()?;
        let mask = held_mask(map, &names)?;
        if let Some(gesture) = gesture {
            shortcuts::check_gesture(input, map, mask, gesture).await?;
        }
        Ok(Some(Self {
            keyboard,
            turn,
            socket: input.niri.socket.clone(),
            mask,
            group,
            active: false,
        }))
    }

    pub(super) const fn marker(&self) -> Native {
        Native {
            codes: Vec::new(),
            group: self.group,
        }
    }

    pub(super) async fn begin(&mut self) -> Result<(), ToolError> {
        self.active = true;
        self.keyboard.modifiers(self.mask, self.group)?;
        self.keyboard.sync().await
    }

    /// Releases the modifiers and puts the latest compositor keymap back in the layout niri
    /// has active by now, as native typing's cleanup does. niri is asked first, since 26.12
    /// makes the layout sent with a release its own. An error, the restore unproved included,
    /// leaves the gesture's marker for `recover`.
    pub(super) async fn released(&mut self) -> Result<(), ToolError> {
        if let Ok(group) = niri::keyboard_group(&self.socket).await {
            self.group = group;
        }
        native::restore_active(&mut self.keyboard, self.group).await?;
        self.active = false;
        Ok(())
    }
}

/// The last resort, when `released` never ran or failed: the modifiers must not stay down.
impl Drop for Held {
    fn drop(&mut self) {
        if self.active {
            self.keyboard.release_now(&[], self.group).ok();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{fresh_dir, wayland::Compositor};

    const BASE: &str = include_str!("../../tests/fixtures/us-de.xkb");
    /// Control in the fixture.
    const CONTROL: u32 = 4;

    /// niri's keyboard configuration changes and its layout switches while a gesture holds
    /// Control: the release leaves clients with the new compositor keymap and zero modifiers
    /// in the layout now active, not the keymap and layout the gesture began in.
    #[tokio::test]
    async fn a_release_restores_the_keymap_and_layout_niri_has_now() {
        for upgraded in [false, true] {
            released_after_a_switch(upgraded).await;
        }
    }

    async fn released_after_a_switch(upgraded: bool) {
        let dir = fresh_dir("held-restore");
        let niri = Compositor::start(&dir, BASE);
        if upgraded {
            niri.upgrade(&dir, "");
        }
        let keyboard = Keyboard::bind(niri.display(), std::process::id())
            .await
            .unwrap();
        let mut held = Held {
            turn: None,
            keyboard,
            socket: niri.niri_socket(),
            mask: CONTROL,
            group: 0,
            active: false,
        };
        held.begin().await.unwrap();
        let before = niri.seen();
        assert_eq!(before.last_modifiers(), Some((CONTROL, 0)));
        niri.configure(&BASE.replace("[Return]", "[KP_Enter]"))
            .await;
        niri.switch(1).await;
        held.released().await.unwrap();
        let seen = niri.seen();
        assert_eq!(seen.active, seen.compositor, "clients kept an old keymap");
        assert_ne!(
            seen.compositor, before.compositor,
            "the configuration didn't change"
        );
        assert_eq!(seen.last_modifiers(), Some((0, 1)), "26.12: {upgraded}");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
