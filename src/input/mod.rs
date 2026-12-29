//! Keyboard, mouse, and paste input.
//!
//! Most modules in this directory are ported from the corresponding files
//! under Ghostty's `src/input/`. The platform runtime converts native window
//! events into these types; the encoders turn them into the byte sequences
//! expected by the terminal program.
//!
//! The host-glue modules are [`clipboard`] (system clipboard access through
//! `arboard`), [`cursor`] (terminal mouse shape to winit cursor icon), [`ime`]
//! (IME enablement and preedit state), [`scroll`] (wheel accumulation and
//! kinetic scrolling), and [`winit_bridge`] (winit event conversion and
//! key/paste encoding).

pub mod binding;
pub mod clipboard;
pub mod command;
pub mod cursor;
pub mod function_keys;
pub mod ime;
pub mod key;
pub mod key_encode;
pub mod key_mods;
pub mod keycodes;
pub mod kitty;
pub(crate) mod link;
pub mod mouse;
pub mod mouse_encode;
pub mod pane;
pub mod paste;
pub mod scroll;
pub mod winit_bridge;
