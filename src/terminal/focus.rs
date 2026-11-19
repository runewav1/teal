//! Focus reporting.
//!
//! This is a port of `src/terminal/focus.zig`.
//!
//! # Divergence from Ghostty
//!
//! [`encode`] appends to a [`Vec<u8>`] instead of writing to a `std.Io.Writer`.
//! The emitted bytes are identical, and appending to a vector cannot fail.

/// Maximum number of bytes that [`encode`] will write. Any users of this
/// should be resilient to this changing, so this is always a specific value
/// (e.g. we don't add unnecessary padding).
pub const MAX_ENCODE_SIZE: usize = 3;

/// A focus event that can be reported to the application running in the
/// terminal when focus reporting mode (mode 1004) is enabled.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Event {
    Gained,
    Lost,
}

/// Encode a focus in/out report (CSI I / CSI O).
pub fn encode(event: Event, out: &mut Vec<u8>) {
    out.extend_from_slice(match event {
        Event::Gained => b"\x1B[I",
        Event::Lost => b"\x1B[O",
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_focus_gained() {
        let mut buf = Vec::with_capacity(MAX_ENCODE_SIZE);
        encode(Event::Gained, &mut buf);
        assert_eq!(b"\x1B[I", buf.as_slice());
    }

    #[test]
    fn encode_focus_lost() {
        let mut buf = Vec::with_capacity(MAX_ENCODE_SIZE);
        encode(Event::Lost, &mut buf);
        assert_eq!(b"\x1B[O", buf.as_slice());
    }
}
