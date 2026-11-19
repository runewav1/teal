//! Terminal state and protocols.
//!
//! Modules in this directory are ported from the corresponding files under
//! Ghostty's `src/terminal/`.

pub mod apc;
pub mod bitmap_allocator;
pub mod color;
pub mod compress;
pub mod fraction;
pub mod hash_map;
pub mod hyperlink;
pub mod page;
pub mod page_alloc;
pub mod parser;
pub mod ref_counted_set;
pub mod sgr;
pub mod size;
pub mod style;
pub mod x11_color;
