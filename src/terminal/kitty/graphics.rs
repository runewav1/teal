//! Kitty graphics protocol support.
//!
//! This is a port of `src/terminal/kitty/graphics.zig`.
//!
//! # Divergence from Ghostty
//!
//! Command execution takes an explicit `Screen`, [`CellMetrics`], and
//! [`ScrollRegion`] instead of a `Terminal`, because `Terminal` is not ported
//! yet. The data types and behavior are otherwise the same.

pub use super::graphics_animation::Animation;
pub use super::graphics_command::{Command, Parser as CommandParser, Response};
pub use super::graphics_exec::execute;
pub use super::graphics_image::{Image, LoadingImage};
pub use super::graphics_pixel as pixel;
pub use super::graphics_render::Placement as RenderPlacement;
pub use super::graphics_storage::{CellMetrics, ImageStorage, ScrollRegion, next_generation};
pub use super::graphics_unicode as unicode;

/// The Kitty graphics unicode placeholder codepoint.
pub const PLACEHOLDER: u32 = unicode::PLACEHOLDER;
