//! OSC command parsers.
//!
//! This is a port of `src/terminal/osc/parsers.zig` and the files under
//! `src/terminal/osc/parsers/`.

pub mod change_window_icon;
pub mod change_window_title;
pub mod clipboard_operation;
pub mod color;
pub mod hierarchical_context;
pub mod hyperlink;
pub mod iterm2;
pub mod kitty_clipboard_protocol;
pub mod kitty_color;
pub mod kitty_desktop_notification;
pub mod kitty_dnd_protocol;
pub mod kitty_text_sizing;
pub mod mouse_shape;
pub mod osc9;
pub mod program_status;
pub mod report_pwd;
pub mod rxvt_extension;
pub mod semantic_prompt;
pub mod unknown;
