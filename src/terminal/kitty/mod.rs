//! Kitty terminal protocols.
//!
//! Modules in this directory are ported from the corresponding files under
//! Ghostty's `src/terminal/kitty/`.

pub mod clipboard;
pub mod clipboard_command;
pub mod clipboard_grants;
pub mod clipboard_response;
pub mod clipboard_write;
pub mod color;
pub mod dnd;
mod dnd_command;
mod dnd_drop;
mod dnd_response;
pub(crate) mod dnd_source;
#[cfg(test)]
mod dnd_test;
pub mod graphics;
pub mod graphics_animation;
pub mod graphics_command;
pub mod graphics_exec;
pub mod graphics_image;
pub mod graphics_pixel;
pub mod graphics_render;
pub mod graphics_storage;
pub mod graphics_unicode;
pub mod key;
pub mod windows;

// Names matching upstream `kitty.zig`.
pub use key::{FlagStack as KeyFlagStack, Flags as KeyFlags, SetMode as KeySetMode};
