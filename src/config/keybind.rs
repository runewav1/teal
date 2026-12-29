//! Keybinding configuration.
//!
//! This wraps [`crate::input::binding::Set`] with the default bindings from
//! Ghostty's `Config.Keybinds.init` and the `keybind` config key.
//!
//! # Divergence from Ghostty
//!
//! - Inspector, quick-terminal, and macOS-menu bindings are omitted until the
//!   corresponding actions exist. Tab and split bindings match Ghostty's
//!   defaults where Teal implements the action.
//! - Windows adds pane swaps and Partty's window move/maximize bindings.
//! - Ctrl+1 through Ctrl+0 select tabs by position, and Ctrl+Tab switches to
//!   the last accessed tab.
//! - There are no named key tables. Ghostty's `Set` already supports chained
//!   bindings, but the table container is not ported.
//! - Binding-set insertion order is not observable because [`Set`] uses a
//!   `HashMap`; see the input module documentation.

use crate::input::binding;

/// The keybindings for one configuration.
#[derive(Debug, Clone)]
pub struct Keybinds {
    /// The binding set, including the defaults below and any `keybind` entries.
    pub set: binding::Set,
}

impl Default for Keybinds {
    fn default() -> Self {
        Self::with_defaults()
    }
}

impl Keybinds {
    /// Create a set with Ghostty's default bindings for this platform.
    pub fn with_defaults() -> Self {
        let mut set = binding::Set::default();
        for entry in DEFAULTS.iter().chain(TAB_DEFAULTS).chain(WINDOW_DEFAULTS) {
            // The parse must run in release too. `debug_assert!` evaluates its
            // expression only in debug builds, so never put the call inside it.
            if let Err(err) = set.parse_and_put(entry) {
                debug_assert!(false, "invalid default keybind {entry}: {err:?}");
                eprintln!("teal: ignoring invalid default keybind {entry}: {err:?}");
            }
        }
        Self { set }
    }

    /// Parse one `trigger=action` entry.
    ///
    /// Later entries for the same trigger replace earlier ones, matching
    /// upstream.
    pub fn parse(&mut self, value: &str) -> Result<(), binding::Error> {
        self.set.parse_and_put(value)
    }
}

#[cfg(target_os = "macos")]
const DEFAULTS: &[&str] = &[
    "super+shift+,=reload_config",
    "super+,=open_config",
    "Copy=copy_to_clipboard",
    "Paste=paste_from_clipboard",
    "super+c=copy_to_clipboard",
    "performable:super+shift+u=copy_url_to_clipboard",
    "super+v=paste_from_clipboard",
    // `+==` is ctrl/super plus the '=' key; `++` is plus on a dedicated key.
    "super+==increase_font_size:1",
    "super++=increase_font_size:1",
    "super+-=decrease_font_size:1",
    "super+0=reset_font_size",
    "shift+Home=scroll_to_top",
    "shift+End=scroll_to_bottom",
    "shift+PageUp=scroll_page_up",
    "shift+PageDown=scroll_page_down",
    "super+shift+a=select_all",
    r#"ctrl+shift+o=pane.split {"direction":"right"}"#,
    r#"ctrl+shift+e=pane.split {"direction":"down"}"#,
    "super+t=new_tab",
    "super+w=close_surface",
    "super+shift+left_bracket=previous_tab",
    "super+shift+right_bracket=next_tab",
    "super+alt+left=goto_split:left",
    "super+alt+right=goto_split:right",
    "super+alt+up=goto_split:up",
    "super+alt+down=goto_split:down",
    "super+alt+PageDown=goto_split:next",
    "super+alt+PageUp=goto_split:previous",
    "super+shift+alt+left=resize_split:left,25",
    "super+shift+alt+right=resize_split:right,25",
    "super+shift+alt+up=resize_split:up,25",
    "super+shift+alt+down=resize_split:down,25",
    "alt+o=pane.float",
    "ctrl+shift+f=toggle_float",
    "alt+f=toggle_float_follow",
];

#[cfg(not(target_os = "macos"))]
const DEFAULTS: &[&str] = &[
    "ctrl+shift+,=reload_config",
    "ctrl+,=open_config",
    // Dedicated Copy/Paste keys, then the platform-conventional shortcuts.
    "Copy=copy_to_clipboard",
    "Paste=paste_from_clipboard",
    "ctrl+Insert=copy_to_clipboard",
    "shift+Insert=paste_from_clipboard",
    "performable:ctrl+c=copy_to_clipboard",
    "ctrl+shift+c=copy_to_clipboard",
    "performable:ctrl+shift+u=copy_url_to_clipboard",
    "ctrl+shift+v=paste_from_clipboard",
    // Increase font size on both the '=' and '+' unshifted keys so layouts
    // with a dedicated plus key work like upstream. `+==` is the '=' key;
    // `++` is the plus key.
    "ctrl+==increase_font_size:1",
    "ctrl++=increase_font_size:1",
    "ctrl+-=decrease_font_size:1",
    "shift+Home=scroll_to_top",
    "shift+End=scroll_to_bottom",
    "shift+PageUp=scroll_page_up",
    "shift+PageDown=scroll_page_down",
    "ctrl+shift+a=select_all",
    r#"ctrl+shift+o=pane.split {"direction":"right"}"#,
    r#"ctrl+shift+e=pane.split {"direction":"down"}"#,
    "ctrl+shift+t=new_tab",
    "ctrl+shift+w=close_surface",
    "ctrl+shift+tab=previous_tab",
    "ctrl+alt+left=goto_split:left",
    "ctrl+alt+right=goto_split:right",
    "ctrl+alt+up=goto_split:up",
    "ctrl+alt+down=goto_split:down",
    "ctrl+alt+PageDown=goto_split:next",
    "ctrl+alt+PageUp=goto_split:previous",
    "ctrl+shift+alt+left=resize_split:left,25",
    "ctrl+shift+alt+right=resize_split:right,25",
    "ctrl+shift+alt+up=resize_split:up,25",
    "ctrl+shift+alt+down=resize_split:down,25",
    "alt+o=pane.float",
    "ctrl+shift+f=toggle_float",
    "alt+f=toggle_float_follow",
];

const TAB_DEFAULTS: &[&str] = &[
    "ctrl+1=goto_tab:1",
    "ctrl+2=goto_tab:2",
    "ctrl+3=goto_tab:3",
    "ctrl+4=goto_tab:4",
    "ctrl+5=goto_tab:5",
    "ctrl+6=goto_tab:6",
    "ctrl+7=goto_tab:7",
    "ctrl+8=goto_tab:8",
    "ctrl+9=goto_tab:9",
    "ctrl+0=goto_tab:10",
    "ctrl+tab=last_accessed_tab",
];

#[cfg(windows)]
const WINDOW_DEFAULTS: &[&str] = &[
    // Match Windows Terminal and Partty. Users can unbind this to send Ctrl+V
    // to terminal programs (for example, Vim's visual block mode).
    "ctrl+v=paste_from_clipboard",
    "performable:ctrl+shift+left=swap_split:left",
    "performable:ctrl+shift+right=swap_split:right",
    "performable:ctrl+shift+up=swap_split:up",
    "performable:ctrl+shift+down=swap_split:down",
    // Ported from Partty's window actions.
    "alt+shift+left=window_move_prev_monitor",
    "alt+shift+right=window_move_next_monitor",
    "alt+shift+up=window_maximize",
    "alt+shift+down=window_restore",
];

#[cfg(not(windows))]
const WINDOW_DEFAULTS: &[&str] = &[];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installs_platform_defaults() {
        let keybinds = Keybinds::with_defaults();
        assert!(!keybinds.set.bindings.is_empty());

        #[cfg(not(target_os = "macos"))]
        let trigger = binding::Trigger::parse("ctrl+shift+v").unwrap();
        #[cfg(target_os = "macos")]
        let trigger = binding::Trigger::parse("super+v").unwrap();

        assert!(keybinds.set.bindings.contains_key(&trigger));
    }

    #[cfg(windows)]
    #[test]
    fn windows_ctrl_v_pastes_and_can_be_unbound() {
        let mut keybinds = Keybinds::with_defaults();
        let trigger = binding::Trigger::parse("ctrl+v").unwrap();
        assert_eq!(
            keybinds.set.get(trigger).unwrap().as_leaf().unwrap().action,
            binding::Action::PasteFromClipboard,
        );

        keybinds.parse("ctrl+v=unbind").unwrap();
        assert!(!keybinds.set.bindings.contains_key(&trigger));
    }

    #[test]
    fn installs_pane_cycle_shortcuts() {
        use binding::{Action, SplitFocusDirection, Trigger, Value};

        let keybinds = Keybinds::with_defaults();
        let modifier = if cfg!(target_os = "macos") {
            "super"
        } else {
            "ctrl"
        };
        for (suffix, direction) in [
            ("alt+PageDown", SplitFocusDirection::Next),
            ("alt+PageUp", SplitFocusDirection::Previous),
        ] {
            let trigger = Trigger::parse(&format!("{modifier}+{suffix}")).unwrap();
            let leaf = keybinds.set.bindings.get(&trigger).and_then(Value::as_leaf);
            assert_eq!(
                leaf.map(|leaf| &leaf.action),
                Some(&Action::GotoSplit(direction))
            );
        }
    }

    #[test]
    fn tab_shortcuts_select_exact_positions_and_can_be_rebound() {
        use binding::{Action, Trigger, Value};

        let mut keybinds = Keybinds::with_defaults();
        let action = |keybinds: &Keybinds, chord: &str| {
            let trigger = Trigger::parse(chord).unwrap();
            keybinds
                .set
                .bindings
                .get(&trigger)
                .and_then(Value::as_leaf)
                .map(|leaf| leaf.action.clone())
        };
        for tab in 1..=10 {
            let chord = format!("ctrl+{}", tab % 10);
            assert_eq!(action(&keybinds, &chord), Some(Action::GotoTab(tab)));
        }
        assert_eq!(action(&keybinds, "ctrl+tab"), Some(Action::LastAccessedTab));

        keybinds.parse("ctrl+tab=next_tab").unwrap();
        keybinds.parse("alt+j=last_accessed_tab").unwrap();
        keybinds.parse("ctrl+0=unbind").unwrap();
        assert_eq!(action(&keybinds, "ctrl+tab"), Some(Action::NextTab));
        assert_eq!(action(&keybinds, "alt+j"), Some(Action::LastAccessedTab));
        assert_eq!(action(&keybinds, "ctrl+0"), None);
    }

    #[cfg(windows)]
    #[test]
    fn pane_swap_defaults_can_be_unbound_and_remapped() {
        use binding::{Action, SplitResizeDirection, Trigger, Value};

        let mut keybinds = Keybinds::with_defaults();
        for (key, direction) in [
            ("left", SplitResizeDirection::Left),
            ("right", SplitResizeDirection::Right),
            ("up", SplitResizeDirection::Up),
            ("down", SplitResizeDirection::Down),
        ] {
            let trigger = Trigger::parse(&format!("ctrl+shift+{key}")).unwrap();
            let leaf = keybinds
                .set
                .bindings
                .get(&trigger)
                .and_then(Value::as_leaf)
                .unwrap();
            assert_eq!(leaf.action, Action::SwapSplit(direction));
            assert!(leaf.flags.performable);
        }
        let default = Trigger::parse("ctrl+shift+left").unwrap();
        keybinds.parse("ctrl+shift+left=unbind").unwrap();
        assert!(!keybinds.set.bindings.contains_key(&default));
        keybinds.parse("performable:alt+j=swap_split:left").unwrap();
        let remap = Trigger::parse("alt+j").unwrap();
        let leaf = keybinds
            .set
            .bindings
            .get(&remap)
            .and_then(Value::as_leaf)
            .unwrap();
        assert_eq!(leaf.action, Action::SwapSplit(SplitResizeDirection::Left));
        assert!(leaf.flags.performable);
    }

    #[cfg(windows)]
    #[test]
    fn installs_partty_window_shortcuts() {
        use binding::{Action, MonitorDirection, Trigger, Value};

        let keybinds = Keybinds::with_defaults();
        for (chord, action) in [
            (
                "alt+shift+left",
                Action::MoveWindowToMonitor(MonitorDirection::Previous),
            ),
            (
                "alt+shift+right",
                Action::MoveWindowToMonitor(MonitorDirection::Next),
            ),
            ("alt+shift+up", Action::SetWindowMaximized(true)),
            ("alt+shift+down", Action::SetWindowMaximized(false)),
        ] {
            let trigger = Trigger::parse(chord).unwrap();
            let leaf = keybinds.set.bindings.get(&trigger).and_then(Value::as_leaf);
            assert_eq!(
                leaf.map(|leaf| &leaf.action),
                Some(&action),
                "{chord} should be {action:?}"
            );
        }
    }

    #[test]
    fn parses_and_overwrites_a_binding() {
        let mut keybinds = Keybinds::with_defaults();
        keybinds.parse("ctrl+shift+x=ignore").unwrap();
        let trigger = binding::Trigger::parse("ctrl+shift+x").unwrap();
        assert!(keybinds.set.bindings.contains_key(&trigger));
    }

    #[test]
    fn rejects_invalid_bindings() {
        let mut keybinds = Keybinds::with_defaults();
        assert!(keybinds.parse("not-a-binding").is_err());
        assert!(keybinds.parse("ctrl+shift+x=not_an_action").is_err());
    }

    #[test]
    fn defaults_resolve_split_tab_and_float_chords() {
        use crate::input::binding::{Action, SplitDirection, Value};
        use crate::input::key::{Action as KeyAction, Key, KeyEvent};
        use crate::input::key_mods::Mods;

        let keybinds = Keybinds::with_defaults();

        // Simulate Windows Ctrl+Shift+O: physical KeyO, no text, no unshifted
        // codepoint from the platform. Lookup must still find `pane.split`.
        let event = KeyEvent {
            action: KeyAction::Press,
            key: Key::KeyO,
            mods: Mods {
                ctrl: true,
                shift: true,
                ..Mods::default()
            },
            consumed_mods: Mods::default(),
            composing: false,
            utf8: "",
            unshifted_codepoint: 0,
        };
        match keybinds.set.get_event(&event) {
            Some(Value::Leaf(leaf)) => {
                assert_eq!(leaf.action, Action::split(SplitDirection::Right, None));
            }
            other => panic!("expected pane.split leaf, got {other:?}"),
        }

        #[cfg(not(target_os = "macos"))]
        {
            let tab = KeyEvent {
                action: KeyAction::Press,
                key: Key::KeyT,
                mods: Mods {
                    ctrl: true,
                    shift: true,
                    ..Mods::default()
                },
                consumed_mods: Mods::default(),
                composing: false,
                utf8: "",
                unshifted_codepoint: 0,
            };
            assert_eq!(
                keybinds
                    .set
                    .get_event(&tab)
                    .unwrap()
                    .as_leaf()
                    .unwrap()
                    .action,
                Action::NewTab
            );

            let float = KeyEvent {
                action: KeyAction::Press,
                key: Key::KeyO,
                mods: Mods {
                    alt: true,
                    ..Mods::default()
                },
                consumed_mods: Mods::default(),
                composing: false,
                utf8: "",
                unshifted_codepoint: 0,
            };
            assert_eq!(
                keybinds
                    .set
                    .get_event(&float)
                    .unwrap()
                    .as_leaf()
                    .unwrap()
                    .action,
                Action::floating(None)
            );
        }
    }
}
