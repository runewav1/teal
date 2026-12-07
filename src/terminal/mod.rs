//! Terminal state and protocols.
//!
//! Modules in this directory are ported from the corresponding files under
//! Ghostty's `src/terminal/`.

pub mod ansi;
pub mod apc;
pub mod bitmap_allocator;
pub mod charsets;
pub mod clipboard;
pub mod color;
pub mod compress;
pub mod csi;
pub mod cursor;
pub mod dcs;
pub mod device_attributes;
pub mod device_status;
pub mod focus;
pub mod formatter;
pub mod fraction;
pub mod hash_map;
pub mod highlight;
pub mod hyperlink;
pub mod kitty;
pub mod mem;
pub mod modes;
pub mod mouse;
pub mod osc;
pub mod page;
pub mod page_alloc;
pub mod pagelist;
pub mod parse_table;
pub mod parser;
pub mod paste;
pub mod point;
pub mod pwd;
pub mod ref_counted_set;
pub mod render;
pub mod screen;
pub mod screen_set;
pub mod search;
pub mod selection;
pub mod selection_codepoints;
pub mod selection_gesture;
pub mod sgr;
pub mod size;
pub mod size_report;
pub mod snapshot;
pub mod stream;
pub mod stream_continuation;
pub mod stream_terminal;
pub mod string_map;
pub mod style;
pub mod sys;
pub mod tabstops;
// The upstream file is `Terminal.zig`, so this module's name matches its
// containing module. Keep the name for path parity with the port.
#[allow(clippy::module_inception)]
pub mod terminal;
pub mod terminfo;
pub mod text_sizing;
pub mod tmux;
pub mod unicode;
pub mod utf8_decoder;
pub mod wyhash;
pub mod x11_color;
pub mod xt_checksum;
