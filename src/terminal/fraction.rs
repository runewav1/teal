//! Parsing of decimal fractions in the unit interval `[0, 1]`.
//!
//! Escape sequences that carry fractional parameters (XTerm `rgbi:` colour
//! specifications, glyph protocol padding) only ever need plain decimal values
//! such as `"0.5"`. Using a full floating point parser for these pulls much
//! more code into the binary, so this implements only the restricted subset the
//! protocol needs.
//!
//! This is a port of `src/terminal/fraction.zig`.

/// Parse a decimal fraction in the range `[0, 1]` inclusive.
///
/// Accepts an optional leading `+` or `-` sign followed by decimal digits with
/// an optional decimal point (`"0.5"`, `".5"`, `"1."`, `"1"`); at least one
/// digit is required. Exponent and hexadecimal float syntax are not supported.
/// Returns `None` for invalid syntax and for any value outside `[0, 1]` (so
/// negative values other than `-0` are rejected).
///
/// Results are correctly rounded for inputs of up to 15 fractional digits;
/// further digits are validated but ignored, which can move the result by less
/// than `1e-15`.
pub fn parse(value: &[u8]) -> Option<f64> {
    let mut v = value;
    let mut negative = false;
    if let Some(&first) = v.first() {
        match first {
            b'+' => v = &v[1..],
            b'-' => {
                negative = true;
                v = &v[1..];
            }
            _ => {}
        }
    }

    let mut i = 0;
    let mut int_part = 0.0f64;
    while i < v.len() && v[i] != b'.' {
        let d = v[i];
        if !d.is_ascii_digit() {
            return None;
        }
        int_part = int_part.mul_add(10.0, f64::from(d - b'0'));
        i += 1;
    }

    let mut digits = i;
    let mut frac: u64 = 0;
    let mut scale: u64 = 1;
    if i < v.len() {
        debug_assert_eq!(v[i], b'.');
        i += 1;
        while i < v.len() {
            let d = v[i];
            if !d.is_ascii_digit() {
                return None;
            }
            // Stop accumulating after 15 digits so that `frac` and `scale`
            // both stay exactly representable in `f64` (and cannot overflow),
            // making the division below round only once.
            if scale < 1_000_000_000_000_000 {
                frac = frac * 10 + u64::from(d - b'0');
                scale *= 10;
            }
            digits += 1;
            i += 1;
        }
    }
    if digits == 0 {
        return None;
    }

    // `frac` and `scale` are both exact in `f64` (below 2^53 and a power of
    // ten no greater than 1e15), so this division rounds only once.
    let magnitude = int_part + (frac as f64) / (scale as f64);
    let result = if negative { -magnitude } else { magnitude };

    // Range check. Written so that `-0` passes and any out-of-range or
    // non-finite value fails.
    if !(0.0..=1.0).contains(&result) {
        return None;
    }
    Some(result)
}

#[cfg(test)]
mod tests {
    use super::parse;

    fn p(value: &str) -> Option<f64> {
        parse(value.as_bytes())
    }

    #[test]
    fn plain_values() {
        assert_eq!(Some(0.0), p("0"));
        assert_eq!(Some(1.0), p("1"));
        assert_eq!(Some(0.5), p("0.5"));
        assert_eq!(Some(0.25), p("0.25"));
        assert_eq!(Some(1.0), p("1.0"));
        assert_eq!(Some(1.0), p("1.000000"));
        assert_eq!(Some(0.0), p("0.0"));
    }

    #[test]
    fn partial_forms() {
        assert_eq!(Some(0.5), p(".5"));
        assert_eq!(Some(1.0), p("1."));
        assert_eq!(Some(0.0), p("00.00"));
    }

    #[test]
    fn signs() {
        assert_eq!(Some(0.5), p("+0.5"));
        assert_eq!(Some(0.0), p("-0"));
        assert_eq!(Some(0.0), p("-0.000"));
        assert_eq!(None, p("-0.5"));
        assert_eq!(None, p("-1"));
    }

    #[test]
    fn matches_standard_rounding() {
        assert_eq!("0.3".parse::<f64>().ok(), p("0.3"));
        assert_eq!(
            "0.123456789012345".parse::<f64>().ok(),
            p("0.123456789012345")
        );
    }

    #[test]
    fn overlong_fraction_is_truncated_to_15_digits() {
        let overlong = format!("0.{}", "3".repeat(400));
        assert_eq!(p("0.333333333333333"), p(&overlong));
    }

    #[test]
    fn out_of_range() {
        assert_eq!(None, p("1.0000001"));
        assert_eq!(None, p("2"));
        assert_eq!(None, p("255"));
        assert_eq!(None, p(&"1".repeat(400)));
    }

    #[test]
    fn invalid_syntax() {
        for value in [
            "", ".", "+", "-", "+.", "abc", "0.5x", "0x0.8", "0..5", "0.5.5", " 0.5", "0.5 ",
            "1e-1", "nan", "inf",
        ] {
            assert_eq!(None, p(value), "expected {value:?} to be rejected");
        }
    }
}
