//! The keys niri keeps for itself. From niri 26.12 on, a virtual keyboard's keys pass
//! niri's own binds before the focused window gets them, and its modifiers count for the
//! binds on the pointer, so a key the config binds would run its action instead of
//! reaching the app. This matches a key against the config as niri does (`find_bind` and
//! `bind_matches_trigger` in v26.12 `src/input/mod.rs`), and errs towards a match.
//!
//! Not seen here, since neither niri's IPC nor its config lists them: shortcuts apps
//! register through the `GlobalShortcuts` portal, and the keys of niri's own dialogs.

use xkbcommon::xkb::{self, Keysym, keysyms};

use super::binds::{self, MOD};
use super::kdl;

/// A key as niri compares it: what it types and the modifiers held, in `binds`' bits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Pressed {
    /// The symbol the key gives with the modifiers held.
    pub(crate) modified: Keysym,
    /// The symbols it gives without them, in the active layout and, when that one isn't
    /// Latin, in the first that is.
    pub(crate) raw: Vec<Keysym>,
    pub(crate) modifiers: u8,
}

/// What a gesture with held modifiers does that niri can bind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Gesture {
    /// `MouseLeft`, `MouseRight` or `MouseMiddle`.
    Button(&'static str),
    Scroll,
}

/// The binds of a config, and which modifier `Mod` is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Shortcuts {
    mod_key: u8,
    binds: Vec<Bound>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Bound {
    /// The key as the config writes it.
    shown: String,
    trigger: Trigger,
    modifiers: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Trigger {
    Key(Keysym),
    /// A modifier by itself, in `binds`' bits.
    Modifier(u8),
    /// A mouse button, a scroll or a stylus button, in lower case.
    Pointer(String),
}

/// The binds niri's window switcher has until a config writes its own
/// (`default_binds` in `niri-config/src/recent_windows.rs`).
const SWITCHER: [&str; 8] = [
    "Alt+Tab",
    "Alt+Shift+Tab",
    "Alt+grave",
    "Alt+Shift+grave",
    "Mod+Tab",
    "Mod+Shift+Tab",
    "Mod+grave",
    "Mod+Shift+grave",
];

/// What the config's sections say of keys, besides `binds`.
#[derive(Debug, Default)]
pub(super) struct Sections {
    /// `recent-windows`' switch, on unless a section turns it off.
    switcher_off: bool,
    /// The switcher's binds, once a section writes any.
    switcher: Option<Vec<String>>,
    mod_key: Option<u8>,
    mod_key_nested: Option<u8>,
}

impl Sections {
    /// Takes in one `recent-windows` section, as niri merges them.
    pub(super) fn recent_windows(&mut self, section: &kdl::Node) {
        for child in &section.children {
            match child.name.as_str() {
                "on" => self.switcher_off = false,
                "binds" => self
                    .switcher
                    .get_or_insert_default()
                    .extend(child.children.iter().map(|bind| bind.name.clone())),
                _ => {}
            }
        }
        if section.children.iter().any(|child| child.name == "off") {
            self.switcher_off = true;
        }
    }

    /// Takes in one `input` section. Errors on a modifier niri refuses.
    pub(super) fn input(&mut self, section: &kdl::Node) -> Result<(), String> {
        for child in &section.children {
            let setting = match child.name.as_str() {
                "mod-key" => &mut self.mod_key,
                "mod-key-nested" => &mut self.mod_key_nested,
                _ => continue,
            };
            let name = child.args.first().map_or("", String::as_str);
            let modifier = binds::modifier(name)
                .filter(|&modifier| modifier != MOD)
                .ok_or_else(|| format!("{}: niri knows no modifier {name}", child.name))?;
            *setting = Some(modifier);
        }
        Ok(())
    }

    /// The modifier `Mod` stands for (`Backend::mod_key` in `src/backend/mod.rs`): a niri
    /// running in a window has its own.
    fn mod_key(&self, nested: bool) -> u8 {
        if !nested {
            return self.mod_key.unwrap_or(binds::SUPER);
        }
        let other = if self.mod_key == Some(binds::ALT) {
            binds::SUPER
        } else {
            binds::ALT
        };
        self.mod_key_nested.unwrap_or(other)
    }

    /// Every key niri keeps: `bound`, the keys of its `binds` sections, and the switcher's.
    pub(super) fn shortcuts<'a>(
        &self,
        bound: impl Iterator<Item = &'a str>,
        nested: bool,
    ) -> Result<Shortcuts, String> {
        let written = self.switcher.iter().flatten().map(String::as_str);
        let default = SWITCHER.iter().copied().filter(|_| self.switcher.is_none());
        let switcher = written.chain(default).filter(|_| !self.switcher_off);
        let binds = bound.map(Bound::read).chain(switcher.map(Bound::read));
        Ok(Shortcuts {
            mod_key: self.mod_key(nested),
            binds: binds.collect::<Result<_, _>>()?,
        })
    }
}

impl Bound {
    fn read(shown: &str) -> Result<Self, String> {
        let (modifiers, name) = binds::split(shown)?;
        let trigger = if let Some(modifier) = binds::modifier(name) {
            Trigger::Modifier(modifier)
        } else if ["mouse", "wheelscroll", "touchpadscroll", "tabletstylus"]
            .iter()
            .any(|kind| name.to_ascii_lowercase().starts_with(kind))
        {
            Trigger::Pointer(name.to_ascii_lowercase())
        } else {
            Trigger::Key(keysym(name).ok_or_else(|| format!("{shown}: niri knows no key {name}"))?)
        };
        Ok(Self {
            shown: shown.to_owned(),
            trigger,
            modifiers,
        })
    }
}

/// The keysym niri reads `name` as: in any case, and without its `XF86` if need be.
fn keysym(name: &str) -> Option<Keysym> {
    if name.contains('\0') {
        return None;
    }
    [name.to_owned(), format!("XF86{name}")]
        .iter()
        .map(|name| xkb::keysym_from_name(name, xkb::KEYSYM_CASE_INSENSITIVE))
        .find(|&sym| sym != Keysym::NoSymbol)
}

/// The modifier a modifier's own key sets, 0 for any other key (`ModKey::from_keysym`).
const fn modifier_of(sym: Keysym) -> u8 {
    match sym {
        Keysym::Control_L | Keysym::Control_R => binds::CTRL,
        Keysym::Shift_L | Keysym::Shift_R => binds::SHIFT,
        Keysym::Alt_L | Keysym::Alt_R => binds::ALT,
        Keysym::Super_L | Keysym::Super_R => binds::SUPER,
        Keysym::ISO_Level3_Shift => binds::LEVEL3,
        Keysym::ISO_Level5_Shift => binds::LEVEL5,
        _ => 0,
    }
}

/// niri switches the screen to another virtual terminal, or suspends the computer, on
/// these whatever its config binds.
const fn built_in(sym: Keysym) -> bool {
    matches!(
        sym.raw(),
        keysyms::KEY_XF86Switch_VT_1..=keysyms::KEY_XF86Switch_VT_12 | keysyms::KEY_XF86PowerOff
    )
}

/// `XF86Screensaver` and `XF86ScreenSaver` are two keysyms no case mapping joins, and a
/// name can mean either.
fn same(bound: Keysym, pressed: Keysym) -> bool {
    let either = |sym: Keysym| matches!(sym, Keysym::XF86_ScreenSaver | Keysym::XF86_Screensaver);
    bound == pressed || (either(bound) && either(pressed))
}

impl Shortcuts {
    /// The bind niri runs instead of passing `key` on, as the config writes it.
    pub(crate) fn takes(&self, key: &Pressed) -> Option<String> {
        if built_in(key.modified) {
            return Some(xkb::keysym_get_name(key.modified));
        }
        self.binds
            .iter()
            .find(|bind| self.key_hits(bind, key))
            .map(|bind| bind.shown.clone())
    }

    fn key_hits(&self, bind: &Bound, key: &Pressed) -> bool {
        let mut pressed = std::iter::once(key.modified).chain(key.raw.iter().copied());
        // A modifier's key can complete a bind made of modifiers alone in any order.
        let alone = match bind.trigger {
            Trigger::Key(sym) => modifier_of(sym),
            Trigger::Modifier(modifier) => modifier,
            Trigger::Pointer(_) => return false,
        };
        if alone != 0 {
            let needs = self.with_mod(bind.modifiers | alone);
            return pressed.any(|sym| self.with_mod(modifier_of(sym)) & needs != 0);
        }
        self.with_mod(bind.modifiers) == self.with_mod(key.modifiers)
            && pressed.any(|sym| matches!(bind.trigger, Trigger::Key(bound) if same(bound, sym)))
    }

    /// What niri does itself with `gesture` while `modifiers` are held: a bind as the
    /// config writes it, or `Mod`, with which it moves and resizes windows.
    pub(crate) fn takes_gesture(&self, gesture: Gesture, modifiers: u8) -> Option<String> {
        let held = self.with_mod(modifiers);
        if held & MOD != 0 {
            return Some("Mod".to_owned());
        }
        self.binds
            .iter()
            .find(|bind| {
                let Trigger::Pointer(name) = &bind.trigger else {
                    return false;
                };
                let hits = match gesture {
                    Gesture::Button(button) => name.eq_ignore_ascii_case(button),
                    Gesture::Scroll => name.contains("scroll"),
                };
                hits && self.with_mod(bind.modifiers) == held
            })
            .map(|bind| bind.shown.clone())
    }

    /// `modifiers` with `Mod` and the modifier it stands for both set when either is.
    const fn with_mod(&self, modifiers: u8) -> u8 {
        let both = MOD | self.mod_key;
        if modifiers & both == 0 {
            modifiers
        } else {
            modifiers | both
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shortcuts of a config of `text`.
    fn config(text: &str, nested: bool) -> Shortcuts {
        let mut sections = Sections::default();
        let mut bound = Vec::new();
        for node in kdl::parse(text).unwrap() {
            match node.name.as_str() {
                "binds" => bound.extend(node.children.iter().map(|bind| bind.name.clone())),
                "input" => sections.input(&node).unwrap(),
                "recent-windows" => sections.recent_windows(&node),
                other => panic!("{other}"),
            }
        }
        sections
            .shortcuts(bound.iter().map(String::as_str), nested)
            .unwrap()
    }

    fn key(modifiers: u8, sym: Keysym) -> Pressed {
        Pressed {
            modified: sym,
            raw: vec![sym],
            modifiers,
        }
    }

    #[test]
    fn a_bound_key_is_taken_only_with_its_own_modifiers() {
        let niri = config(
            "binds { Mod+T { close-window; }; Print { screenshot; } }",
            false,
        );
        assert_eq!(
            niri.takes(&key(binds::SUPER, Keysym::t)).as_deref(),
            Some("Mod+T")
        );
        assert_eq!(niri.takes(&key(0, Keysym::Print)).as_deref(), Some("Print"));
        for passes in [
            key(0, Keysym::t),
            key(binds::CTRL, Keysym::t),
            key(binds::SUPER | binds::SHIFT, Keysym::t),
            key(binds::SUPER, Keysym::y),
        ] {
            assert_eq!(niri.takes(&passes), None, "{passes:?}");
        }
    }

    // niri tries the symbol with the modifiers and the one without: Shift+1 types `!`, and
    // a bind for either takes it.
    #[test]
    fn a_shifted_key_matches_by_either_symbol() {
        let shifted = Pressed {
            modified: Keysym::exclam,
            raw: vec![Keysym::_1],
            modifiers: binds::SHIFT,
        };
        for bind in ["Shift+1", "Shift+exclam"] {
            let niri = config(&format!("binds {{ {bind} {{ close-window; }} }}"), false);
            assert_eq!(niri.takes(&shifted).as_deref(), Some(bind));
        }
        let plain = config("binds { exclam { close-window; } }", false);
        assert_eq!(plain.takes(&shifted), None);
    }

    #[test]
    fn mod_is_the_modifier_niri_uses_where_it_runs() {
        let text = "binds { Mod+Q { close-window; } }";
        let taken = |config_text: &str, nested, modifiers| {
            config(config_text, nested)
                .takes(&key(modifiers, Keysym::q))
                .is_some()
        };
        assert!(taken(text, false, binds::SUPER));
        assert!(!taken(text, false, binds::ALT));
        assert!(taken(text, true, binds::ALT));
        assert!(!taken(text, true, binds::SUPER));
        let alt = format!("input {{ mod-key \"Alt\"; }}\n{text}");
        assert!(taken(&alt, false, binds::ALT));
        assert!(taken(&alt, true, binds::SUPER));
        let own = format!("input {{ mod-key-nested \"Ctrl\"; }}\n{text}");
        assert!(taken(&own, true, binds::CTRL));
        assert!(taken(&own, false, binds::SUPER));
        // A bind that names the modifier itself is the same key.
        assert!(taken(
            "binds { Super+Q { close-window; } }",
            false,
            binds::SUPER
        ));
    }

    #[test]
    fn the_window_switchers_keys_are_taken_unless_it_is_off_or_rebound() {
        let tab = key(binds::ALT, Keysym::Tab);
        assert_eq!(config("", false).takes(&tab).as_deref(), Some("Alt+Tab"));
        assert_eq!(config("recent-windows { off; }", false).takes(&tab), None);
        let rebound = config(
            "recent-windows { binds { Ctrl+Tab { next-window; } } }",
            false,
        );
        assert_eq!(rebound.takes(&tab), None);
        assert!(rebound.takes(&key(binds::CTRL, Keysym::Tab)).is_some());
    }

    #[test]
    fn niris_built_in_keys_are_taken_without_a_bind() {
        let niri = config("recent-windows { off; }", false);
        let vt = Pressed {
            modified: Keysym::XF86_Switch_VT_2,
            raw: vec![Keysym::F2],
            modifiers: binds::CTRL | binds::ALT,
        };
        assert_eq!(niri.takes(&vt).as_deref(), Some("XF86Switch_VT_2"));
        assert!(niri.takes(&key(0, Keysym::XF86_PowerOff)).is_some());
        assert_eq!(niri.takes(&key(0, Keysym::F2)), None);
    }

    #[test]
    fn a_modifiers_own_key_is_taken_by_a_bind_of_modifiers_alone() {
        for bind in ["Mod", "Super", "Super_L", "Ctrl+Super"] {
            let niri = config(&format!("binds {{ {bind} {{ toggle-overview; }} }}"), false);
            assert!(niri.takes(&key(0, Keysym::Super_L)).is_some(), "{bind}");
            assert_eq!(niri.takes(&key(0, Keysym::Shift_L)), None, "{bind}");
            assert_eq!(niri.takes(&key(binds::SUPER, Keysym::t)), None, "{bind}");
        }
    }

    #[test]
    fn a_key_named_without_xf86_or_in_another_case_is_found() {
        let niri = config(
            "binds { audiomute { toggle-overview; }; screensaver { quit; } }",
            false,
        );
        assert!(niri.takes(&key(0, Keysym::XF86_AudioMute)).is_some());
        assert!(niri.takes(&key(0, Keysym::XF86_ScreenSaver)).is_some());
        assert!(Bound::read("Mod+NotAKey").is_err());
        assert!(Bound::read("Hyper+T").is_err());
    }

    #[test]
    fn a_gesture_is_taken_with_mod_held_or_by_its_own_bind() {
        let niri = config(
            "binds { Ctrl+MouseMiddle { close-window; }; Ctrl+Shift+WheelScrollDown { focus-column-left; } }",
            false,
        );
        let (left, middle) = (Gesture::Button("MouseLeft"), Gesture::Button("MouseMiddle"));
        assert_eq!(
            niri.takes_gesture(left, binds::SUPER).as_deref(),
            Some("Mod")
        );
        assert_eq!(niri.takes_gesture(left, binds::CTRL), None);
        assert!(niri.takes_gesture(middle, binds::CTRL).is_some());
        assert_eq!(niri.takes_gesture(Gesture::Scroll, binds::CTRL), None);
        assert!(
            niri.takes_gesture(Gesture::Scroll, binds::CTRL | binds::SHIFT)
                .is_some()
        );
    }
}
