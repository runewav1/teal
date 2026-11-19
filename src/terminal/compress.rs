//! Compression primitives used by the terminal.
//!
//! This namespace contains only the representation and codecs. Policy about
//! which pages to compress, when to decommit their resident memory, and when
//! to restore them belongs to the page list.
//!
//! This is a Rust port of `src/terminal/compress.zig`.

/// The raw LZ4 block codec used for terminal page memory.
pub mod lz4;

/// A compressed terminal page which retains its original virtual mapping.
pub mod page;

pub use page::Page;

#[cfg(test)]
mod lz4_differential;

#[cfg(test)]
mod tests {
    #[test]
    fn ref_all_decls() {
        use super::*;
        let _ = lz4::compress_bound(0);
        let _ = lz4::HASH_TABLE_SIZE;
    }
}
