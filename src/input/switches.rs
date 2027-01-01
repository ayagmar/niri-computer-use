//! The user's own layout switches during a native call on niri 26.12, which makes a virtual
//! keyboard's layout the seat's: a key already on its way when the user switches puts the
//! layout back, and niri then answers with the one the keys went out in. Its event stream
//! still has the switch.
//!
//! A key tapped in another layout never shows there (`Keyboard::tap`); one held in another
//! layout does, once.
//!
//! niri reports a layout only where it differs once niri has handled all that came in, so some
//! switches can't be told: one a key undoes before niri gets to report it, one to the layout a
//! key is held in, and one the user takes back within about 60 ms, whose way back looks like a
//! key's. The first two are lost, and the last leaves the user in the layout between.

use niri_ipc::Event;
use tokio::sync::broadcast;

use crate::niri::waiter::{Update, Waiter};

#[derive(Debug)]
pub(super) struct Switches {
    updates: broadcast::Receiver<Update>,
    /// The layout active when the call began, which each key puts back.
    base: u32,
    /// The other layout a key is held in, until niri reports it.
    held: Option<u32>,
    last: Option<u32>,
}

impl Switches {
    /// Follows what `waiter` gets from now on, during a call begun in layout `base`.
    pub(super) fn during(waiter: &Waiter, base: u32) -> Self {
        Self {
            updates: waiter.later(),
            base,
            held: None,
            last: None,
        }
    }

    /// What the stream says from now on, for a reader of its own.
    pub(super) fn later(&self) -> broadcast::Receiver<Update> {
        self.updates.resubscribe()
    }

    /// Whether the call began in layout `group`.
    pub(super) const fn began_in(&self, group: u32) -> bool {
        self.base == group
    }

    /// A key is about to be held in layout `group`. What the stream said before is the user's.
    pub(super) fn holding(&mut self, group: u32) {
        self.last();
        self.held = (group != self.base).then_some(group);
    }

    /// The layout the user last switched to, as far as the stream has said, if it isn't the
    /// one the call began in. A new keymap's first layout comes as `KeyboardLayoutsChanged`,
    /// so it doesn't count.
    pub(super) fn last(&mut self) -> Option<u32> {
        loop {
            match self.updates.try_recv() {
                Ok(Update::Event(_, event)) => self.note(&event),
                Ok(Update::Reset(_)) | Err(broadcast::error::TryRecvError::Lagged(_)) => {}
                Err(_) => return self.last,
            }
        }
    }

    /// The layout to leave niri in, which answered `asked` with every key let go: the user's,
    /// where a key of the call may have undone the switch to it.
    pub(super) fn left_in(&mut self, asked: u32) -> u32 {
        if asked != self.base {
            return asked;
        }
        self.last().unwrap_or(asked)
    }

    fn note(&mut self, event: &Event) {
        let Event::KeyboardLayoutSwitched { idx } = event else {
            return;
        };
        let group = u32::from(*idx);
        if group == self.base {
            return;
        }
        if self.held == Some(group) {
            self.held = None;
        } else {
            self.last = Some(group);
        }
    }
}
