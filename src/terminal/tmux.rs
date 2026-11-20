//! tmux protocols.
//!
//! This is a port of `src/terminal/tmux.zig` and its `tmux/` submodules.
//!
//! # Divergence from Ghostty
//!
//! - `control.zig` uses Oniguruma for its structured notifications. This port
//!   replaces every pattern with a hand-written matcher; the exact accepted
//!   syntax and greediness are documented in [`control`].
//! - Layout trees and parser notifications own their data instead of borrowing
//!   arena or parser buffers.
//! - `output.zig`'s comptime `FormatStruct`/`parseFormatStruct` pair becomes
//!   explicit Rust structs implementing [`output::FormatStruct`], parsed by
//!   the generic [`output::parse_format_struct`].
//! - The viewer boxes pane terminals so persistent VT streams keep a stable
//!   handler pointer, and returns owned actions instead of arena-backed
//!   slices.

pub mod control;
pub mod layout;
pub mod output;
pub mod viewer;

pub use control::{ControlError, ControlNotification, ControlParser, State};
pub use layout::{Checksum, Content, Layout, LayoutError, ParseError};
pub use output::{
    FormatStruct, ListPanes, ListWindows, ParseError as OutputParseError, TmuxVersion, Value,
    VarError, Variable, format, parse_format_struct,
};
pub use viewer::{
    Action, ActionTag, CapturePane, Command, CommandQueue, Input, Pane, State as ViewerState,
    Viewer, ViewerError, Window,
};
