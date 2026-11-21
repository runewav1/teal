//! SIMD helpers for the terminal hot paths.
//!
//! These are ports of Ghostty's `src/simd/` fast paths, limited to the parts
//! the terminal stream uses today. Ghostty calls into C++ for AVX2/NEON; this
//! module uses `std::arch` so the terminal core stays dependency-free.
//!
//! # Divergence from Ghostty
//!
//! - Only the printable-ASCII scanner is ported for now. Ghostty's SIMD
//!   UTF-8 decoder, codepoint-width table, and base64 decoder remain scalar.
//! - AVX2 and SSE2 are selected at runtime; other architectures use the
//!   scalar fallback until NEON is added.
//! - The scanner stops at ESC, C0 controls, and non-ASCII bytes. DEL (`0x7F`)
//!   stays in the printable run, matching the scalar stream behavior.

use std::sync::OnceLock;

/// Runtime switch for benchmarking: `MINA_SIMD=0` forces the scalar scanner.
fn simd_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("MINA_SIMD").map_or(true, |value| {
            !matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "0" | "false" | "off" | "no"
            )
        })
    })
}

/// Length of the leading run of printable ASCII bytes.
///
/// The run stops at ESC (`0x1B`), any C0 control (`0x00..=0x1F`), or a
/// non-ASCII byte (`>= 0x80`). DEL (`0x7F`) is treated as printable because
/// the scalar terminal path prints it.
#[must_use]
pub fn printable_ascii_run(input: &[u8]) -> usize {
    if !simd_enabled() {
        return printable_ascii_run_scalar(input);
    }

    #[cfg(target_arch = "x86_64")]
    {
        if std::is_x86_feature_detected!("avx2") {
            // SAFETY: the feature check above guarantees AVX2 is present.
            return unsafe { printable_ascii_run_avx2(input) };
        }
        if std::is_x86_feature_detected!("sse2") {
            // SAFETY: x86_64 always has SSE2, and the check keeps this
            // explicit for the target-feature contract.
            return unsafe { printable_ascii_run_sse2(input) };
        }
    }

    printable_ascii_run_scalar(input)
}

fn printable_ascii_run_scalar(input: &[u8]) -> usize {
    input
        .iter()
        .position(|&byte| !(0x20..=0x7F).contains(&byte))
        .unwrap_or(input.len())
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn printable_ascii_run_avx2(input: &[u8]) -> usize {
    use std::arch::x86_64::{
        _mm256_cmpgt_epi8, _mm256_loadu_si256, _mm256_movemask_epi8, _mm256_set1_epi8,
    };

    let mut offset = 0;
    let limit = _mm256_set1_epi8(0x20);
    while offset + 32 <= input.len() {
        // SAFETY: the bounds check guarantees a full 32-byte load.
        let bytes = unsafe { _mm256_loadu_si256(input.as_ptr().add(offset).cast()) };
        // Signed comparison: bytes >= 0x80 are negative and therefore also
        // compare less than 0x20. This covers controls, ESC, and non-ASCII.
        let special = _mm256_cmpgt_epi8(limit, bytes);
        let mask = _mm256_movemask_epi8(special) as u32;
        if mask != 0 {
            return offset + mask.trailing_zeros() as usize;
        }
        offset += 32;
    }
    offset + printable_ascii_run_scalar(&input[offset..])
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse2")]
unsafe fn printable_ascii_run_sse2(input: &[u8]) -> usize {
    use std::arch::x86_64::{_mm_cmpgt_epi8, _mm_loadu_si128, _mm_movemask_epi8, _mm_set1_epi8};

    let mut offset = 0;
    let limit = _mm_set1_epi8(0x20);
    while offset + 16 <= input.len() {
        // SAFETY: the bounds check guarantees a full 16-byte load.
        let bytes = unsafe { _mm_loadu_si128(input.as_ptr().add(offset).cast()) };
        let special = _mm_cmpgt_epi8(limit, bytes);
        let mask = _mm_movemask_epi8(special) as u32;
        if mask != 0 {
            return offset + mask.trailing_zeros() as usize;
        }
        offset += 16;
    }
    offset + printable_ascii_run_scalar(&input[offset..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_input() {
        assert_eq!(printable_ascii_run(b""), 0);
    }

    #[test]
    fn full_run() {
        assert_eq!(printable_ascii_run(b"hello world"), 11);
    }

    #[test]
    fn stops_at_escape() {
        assert_eq!(printable_ascii_run(b"hello\x1b[31m"), 5);
    }

    #[test]
    fn stops_at_c0_controls() {
        assert_eq!(printable_ascii_run(b"abc\ndef"), 3);
        assert_eq!(printable_ascii_run(b"abc\rdef"), 3);
        assert_eq!(printable_ascii_run(b"abc\tdef"), 3);
    }

    #[test]
    fn stops_at_non_ascii() {
        assert_eq!(printable_ascii_run(b"abc\xc3\xa9"), 3);
    }

    #[test]
    fn del_is_printable() {
        assert_eq!(printable_ascii_run(b"abc\x7fdef"), 7);
    }

    #[test]
    fn crosses_simd_widths() {
        for length in [0usize, 1, 15, 16, 17, 31, 32, 33, 63, 64, 65, 1024] {
            let input = vec![b'a'; length];
            assert_eq!(printable_ascii_run(&input), length, "length {length}");
        }

        for position in [0usize, 1, 15, 16, 31, 32, 63, 64, 100] {
            let mut input = vec![b'a'; 128];
            input[position] = b'\x1b';
            assert_eq!(printable_ascii_run(&input), position, "position {position}");
        }

        let mut input = vec![b'a'; 128];
        input[37] = 0xC3;
        assert_eq!(printable_ascii_run(&input), 37);
    }
}
