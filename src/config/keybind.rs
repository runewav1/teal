//! Keybinding configuration.
//!
//! This wraps [`crate::input::binding::Set`] with the default bindings from
//! Ghostty's `Config.Keybinds.init` and the `keybind` config key.
//!
//! # Divergence from Ghostty
//!
//! - Inspector, quick-terminal, and macOS-menu bindings are omitted until the
//!   corresponding actions exist. Tab and split bindings match Ghostty's
//!   defaults where Mina implements the action.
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
        for entry in DEFAULTS {
            // The constants are part of the build; a failure here is a porting
            // bug, not user input. Keep loading so a bad entry cannot prevent
            // startup.
            debug_assert!(
                set.parse_and_put(entry).is_ok(),
                "invalid default keybind: {entry}"
            );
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
    "ctrl+shift+o=new_split:right",
    "ctrl+shift+e=new_split:down",
    "super+t=new_tab",
    "super+w=close_surface",
    "super+shift+left_bracket=previous_tab",
    "super+shift+right_bracket=next_tab",
    "super+alt+left=goto_split:left",
    "super+alt+right=goto_split:right",
    "super+alt+up=goto_split:up",
    "super+alt+down=goto_split:down",
    "alt+o=new_floating_pane",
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
    "ctrl+shift+c=copy_to_clipboard",
    "ctrl+shift+v=paste_from_clipboard",
    // Increase font size on both the '=' and '+' unshifted keys so layouts
    // with a dedicated plus key work like upstream. `+==` is the '=' key;
    // `++` is the plus key.
    "ctrl+==increase_font_size:1",
    "ctrl++=increase_font_size:1",
    "ctrl+-=decrease_font_size:1",
    "ctrl+0=reset_font_size",
    "shift+Home=scroll_to_top",
    "shift+End=scroll_to_bottom",
    "shift+PageUp=scroll_page_up",
    "shift+PageDown=scroll_page_down",
    "ctrl+shift+a=select_all",
    "ctrl+shift+o=new_split:right",
    "ctrl+shift+e=new_split:down",
    "ctrl+shift+t=new_tab",
    "ctrl+shift+w=close_surface",
    "ctrl+tab=next_tab",
    "ctrl+shift+tab=previous_tab",
    "ctrl+alt+left=goto_split:left",
    "ctrl+alt+right=goto_split:right",
    "ctrl+alt+up=goto_split:up",
    "ctrl+alt+down=goto_split:down",
    "alt+o=new_floating_pane",
    "ctrl+shift+f=toggle_float",
    "alt+f=toggle_float_follow",
];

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
        // codepoint from the platform. Lookup must still find `new_split`.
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
                assert_eq!(leaf.action, Action::NewSplit(SplitDirection::Right));
            }
            other => panic!("expected new_split leaf, got {other:?}"),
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
                Action::NewFloatingPane
            );
        }
    }
}
