//! Keyboard, mouse, and paste input.
//!
//! Modules in this directory are ported from the corresponding files under
//! Ghostty's `src/input/`. The platform runtime converts native window events
//! into these types; the encoders turn them into the byte sequences expected
//! by the terminal program.

pub mod function_keys;
pub mod key;
pub mod key_encode;
pub mod key_mods;
pub mod keycodes;
pub mod kitty;
pub mod mouse;
pub mod mouse_encode;
pub mod paste;
pub mod winit_bridge;
