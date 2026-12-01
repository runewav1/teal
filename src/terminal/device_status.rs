//! Device status reports.
//!
//! This is a port of `src/terminal/device_status.zig`.
//!
//! # Divergence from Ghostty
//!
//! Encoders append to a [`String`] instead of writing to a `std.Io.Writer`.
//! Writing to a `String` cannot fail, so the encoders are infallible.
//!
//! [`Request`] uses explicit `u16` discriminants instead of a packed tag
//! struct. The question bit is still bit 15, so the backing values match
//! Ghostty's `Tag`.

/// The color scheme reported in response to a `CSI ? 996 n` query.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ColorScheme {
    Light = 0,
    Dark = 1,
}

/// The visibility state reported in response to a `CSI ? 998 n` query or when
/// DEC mode 2033 is enabled.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Visibility {
    PotentiallyVisible = 0,
    NotVisible = 1,
}

/// Maximum number of bytes that [`encode_color_scheme_report`] will write.
///
/// Both color scheme reports are nine bytes long.
pub const MAX_COLOR_SCHEME_REPORT_ENCODE_SIZE: usize = 9;

/// Maximum number of bytes that [`encode_visibility_report`] will write.
pub const MAX_VISIBILITY_REPORT_ENCODE_SIZE: usize = "\x1B[?999;2n".len();

/// Encode a color scheme report response for `CSI ? 996 n` queries.
pub fn encode_color_scheme_report(out: &mut String, scheme: ColorScheme) {
    out.push_str(match scheme {
        ColorScheme::Dark => "\x1B[?997;1n",
        ColorScheme::Light => "\x1B[?997;2n",
    });
}

/// Encode a visibility report response for `CSI ? 998 n` queries and DEC mode
/// 2033 notifications.
pub fn encode_visibility_report(out: &mut String, visibility: Visibility) {
    out.push_str(match visibility {
        Visibility::PotentiallyVisible => "\x1B[?999;1n",
        Visibility::NotVisible => "\x1B[?999;2n",
    });
}

/// The bit in a [`Request`] backing value that marks a `?` request.
const QUESTION_BIT: u16 = 1 << 15;

/// The available device status requests.
///
/// The backing values pack the question bit into bit 15, so `CSI 6 n` and
/// `CSI ? 6 n` are distinct requests with the same numeric parameter.
#[repr(u16)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Request {
    /// `CSI 5 n`
    OperatingStatus = 5,

    /// `CSI 6 n`
    CursorPosition = 6,

    /// `CSI ? 6 n` (DECXCPR): the extended cursor position report, which
    /// adds a page number rather than the plain CPR.
    CursorPositionExtended = QUESTION_BIT | 6,

    /// `CSI ? 996 n`
    ColorScheme = QUESTION_BIT | 996,

    /// `CSI ? 998 n`
    Visibility = QUESTION_BIT | 998,
}

/// Return the request for a numeric parameter and whether it had a `?`
/// prefix.
pub const fn req_from_int(value: u16, question: bool) -> Option<Request> {
    Some(match (value, question) {
        (5, false) => Request::OperatingStatus,
        (6, false) => Request::CursorPosition,
        (6, true) => Request::CursorPositionExtended,
        (996, true) => Request::ColorScheme,
        (998, true) => Request::Visibility,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_color_scheme_report_dark() {
        assert_eq!(MAX_COLOR_SCHEME_REPORT_ENCODE_SIZE, 9);

        let mut buf = String::with_capacity(MAX_COLOR_SCHEME_REPORT_ENCODE_SIZE);
        encode_color_scheme_report(&mut buf, ColorScheme::Dark);
        assert_eq!(buf, "\x1B[?997;1n");
    }

    #[test]
    fn encode_color_scheme_report_light() {
        let mut buf = String::with_capacity(MAX_COLOR_SCHEME_REPORT_ENCODE_SIZE);
        encode_color_scheme_report(&mut buf, ColorScheme::Light);
        assert_eq!(buf, "\x1B[?997;2n");
    }

    #[test]
    fn visibility_report() {
        let mut buf = String::with_capacity(MAX_VISIBILITY_REPORT_ENCODE_SIZE);
        encode_visibility_report(&mut buf, Visibility::PotentiallyVisible);
        assert_eq!(buf, "\x1B[?999;1n");

        buf.clear();
        encode_visibility_report(&mut buf, Visibility::NotVisible);
        assert_eq!(buf, "\x1B[?999;2n");
    }
}
