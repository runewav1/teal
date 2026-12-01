//! Helpers for parsing metadata shared by Kitty OSC protocols.
//!
//! This is a port of `src/terminal/osc/kitty_metadata.zig`.
//!
//! Kitty OSC 99 and OSC 5522 encode metadata as colon-separated `key=value`
//! fields. The iterator in this module lazily searches that metadata for one
//! key, preserving the order of repeated values without allocating.
//!
//! Parsing is intentionally tolerant. Whitespace around keys and values is
//! trimmed, while malformed fields, non-matching keys, and invalid values are
//! skipped. Returned values are slices of the original metadata and remain
//! valid only as long as that input remains valid.
//!
//! # Divergence from Ghostty
//!
//! Zig specializes [`ValueIterator`] at comptime for a key and optional
//! validator. Rust has no comptime equivalent, so both are stored as borrowed
//! slices at runtime. Behavior is otherwise unchanged.

/// ASCII whitespace, matching `std.ascii.whitespace`.
pub(crate) const ASCII_WHITESPACE: &[u8] = b" \t\n\r\x0b\x0c";

pub(crate) fn trim_ascii(mut s: &[u8]) -> &[u8] {
    while let [first, rest @ ..] = s {
        if !ASCII_WHITESPACE.contains(first) {
            break;
        }
        s = rest;
    }
    while let [rest @ .., last] = s {
        if !ASCII_WHITESPACE.contains(last) {
            break;
        }
        s = rest;
    }
    s
}

/// Return an iterator over values whose key exactly matches `key`.
///
/// If `valid_value_characters` is `Some`, every byte in a returned value must
/// appear in that character set. Passing `None` disables value validation.
///
/// The returned values borrow `metadata` and are valid for the lifetime of
/// that input.
#[derive(Debug, Clone)]
pub struct ValueIterator<'a> {
    metadata: &'a [u8],
    pos: usize,
    key: &'a [u8],
    valid_value_characters: Option<&'a [u8]>,
}

impl<'a> ValueIterator<'a> {
    /// Initialize an iterator borrowing `metadata`.
    pub const fn new(
        metadata: &'a [u8],
        key: &'a [u8],
        valid_value_characters: Option<&'a [u8]>,
    ) -> Self {
        Self {
            metadata,
            pos: 0,
            key,
            valid_value_characters,
        }
    }

    /// Return the next valid matching value, or `None` when none remain.
    pub fn next_value(&mut self) -> Option<&'a [u8]> {
        while self.pos < self.metadata.len() {
            let end = self.metadata[self.pos..]
                .iter()
                .position(|&b| b == b':')
                .map(|i| self.pos + i)
                .unwrap_or(self.metadata.len());
            let field = &self.metadata[self.pos..end];
            self.pos = if end < self.metadata.len() {
                end + 1
            } else {
                end
            };

            let Some(equals) = field.iter().position(|&b| b == b'=') else {
                continue;
            };
            let field_key = trim_ascii(&field[..equals]);
            if field_key != self.key {
                continue;
            }

            let value = trim_ascii(&field[equals + 1..]);
            if let Some(valid) = self.valid_value_characters
                && value.iter().any(|b| !valid.contains(b))
            {
                continue;
            }

            return Some(value);
        }

        None
    }
}

impl<'a> Iterator for ValueIterator<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        self.next_value()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skips_malformed_and_prefix_matching_keys() {
        let mut it = ValueIterator::new(b"id-extra=wrong:id: id = first :id=second", b"id", None);

        assert_eq!(it.next(), Some(b"first".as_slice()));
        assert_eq!(it.next(), Some(b"second".as_slice()));
        assert_eq!(it.next(), None);
    }

    #[test]
    fn skips_values_containing_disallowed_characters() {
        let mut it = ValueIterator::new(b"i=a?:i=abc", b"i", Some(b"abc"));

        assert_eq!(it.next(), Some(b"abc".as_slice()));
        assert_eq!(it.next(), None);
    }
}
