//! SIMD helpers for the terminal hot paths.
//!
//! The terminal stream uses these scans to keep regular input off the
//! per-byte state machine. Ghostty uses Zig vectors and Highway; Teal uses
//! `std::arch` with a scalar fallback.

use std::sync::OnceLock;

pub(crate) mod base64;

/// Runtime switch for benchmarking: `TEAL_SIMD=0` forces scalar scans.
pub(crate) fn simd_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("TEAL_SIMD").map_or(true, |value| {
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
    scan::<PRINTABLE>(input).unwrap_or(input.len())
}

/// Length of the leading APC payload, excluding cancel and escape bytes.
pub(crate) fn apc_payload_run(input: &[u8]) -> usize {
    scan::<APC>(input).unwrap_or(input.len())
}

/// Length of the leading OSC payload, stopping at any C0 control.
pub(crate) fn osc_payload_run(input: &[u8]) -> usize {
    scan::<OSC>(input).unwrap_or(input.len())
}

/// Length of the leading DCS payload.
///
/// Stops at CAN (`0x18`), SUB (`0x1A`), ESC (`0x1B`), and DEL (`0x7F`).
/// Every other byte, including high bytes through `0xFF`, is DCS payload.
pub(crate) fn dcs_payload_run(input: &[u8]) -> usize {
    scan::<DCS>(input).unwrap_or(input.len())
}

/// Index of the final ESC byte in a VT continuation.
pub(crate) fn last_escape(input: &[u8]) -> Option<usize> {
    scan::<ESC_REVERSE>(input)
}

const PRINTABLE: u8 = 0;
const APC: u8 = 1;
const OSC: u8 = 2;
const ESC_REVERSE: u8 = 3;
const DCS: u8 = 4;

#[inline]
fn scan<const KIND: u8>(input: &[u8]) -> Option<usize> {
    if input.len() >= 16 && simd_enabled() {
        #[cfg(target_arch = "x86_64")]
        {
            if input.len() >= 32 && std::is_x86_feature_detected!("avx2") {
                // SAFETY: AVX2 was detected at runtime.
                return unsafe { scan_avx2::<KIND>(input) };
            }
            // SAFETY: SSE2 is baseline on x86_64.
            return unsafe { scan_sse2::<KIND>(input) };
        }
        #[cfg(target_arch = "aarch64")]
        if std::arch::is_aarch64_feature_detected!("neon") {
            // SAFETY: NEON was detected at runtime.
            return unsafe { scan_neon::<KIND>(input) };
        }
    }
    scan_scalar::<KIND>(input)
}

#[inline]
fn scan_scalar<const KIND: u8>(input: &[u8]) -> Option<usize> {
    match KIND {
        PRINTABLE => input.iter().position(|&b| !(0x20..=0x7F).contains(&b)),
        APC => input
            .iter()
            .position(|&b| matches!(b, 0x18 | 0x1A | 0x1B | 0x80..=0xFF)),
        OSC => input.iter().position(|&b| b < 0x20),
        ESC_REVERSE => input.iter().rposition(|&b| b == 0x1B),
        DCS => input
            .iter()
            .position(|&b| matches!(b, 0x18 | 0x1A | 0x1B | 0x7F)),
        _ => unreachable!(),
    }
}

#[inline(always)]
fn scan_blocks<const KIND: u8, const N: usize>(
    input: &[u8],
    mut find: impl FnMut(&[u8; N]) -> Option<usize>,
) -> Option<usize> {
    if KIND == ESC_REVERSE {
        let (head, blocks) = input.as_rchunks::<N>();
        for (i, block) in blocks.iter().enumerate().rev() {
            if let Some(lane) = find(block) {
                return Some(head.len() + i * N + lane);
            }
        }
        return scan_scalar::<KIND>(head);
    }
    let (blocks, tail) = input.as_chunks::<N>();
    for (i, block) in blocks.iter().enumerate() {
        if let Some(lane) = find(block) {
            return Some(i * N + lane);
        }
    }
    scan_scalar::<KIND>(tail).map(|lane| blocks.len() * N + lane)
}

#[cfg(target_arch = "x86_64")]
macro_rules! x86_scan {
    ($name:ident, $feature:literal, $width:literal, $load:ident, $splat:ident,
     $gt:ident, $eq:ident, $and:ident, $or:ident, $movemask:ident) => {
        #[target_feature(enable = $feature)]
        unsafe fn $name<const KIND: u8>(input: &[u8]) -> Option<usize> {
            scan_blocks::<KIND, $width>(input, |block| {
                use std::arch::x86_64::*;

                // SAFETY: block is exactly one vector wide; loads are unaligned.
                let bytes = unsafe { $load(block.as_ptr().cast()) };
                let mask = match KIND {
                    // Signed comparison also catches bytes >= 0x80.
                    PRINTABLE => $gt($splat(0x20), bytes),
                    APC => $or(
                        bytes,
                        $or(
                            $eq(bytes, $splat(0x18)),
                            $or($eq(bytes, $splat(0x1A)), $eq(bytes, $splat(0x1B))),
                        ),
                    ),
                    OSC => $eq($and(bytes, $splat(0xE0u8 as i8)), $splat(0)),
                    ESC_REVERSE => $eq(bytes, $splat(0x1B)),
                    DCS => $or(
                        $or($eq(bytes, $splat(0x18)), $eq(bytes, $splat(0x1A))),
                        $or($eq(bytes, $splat(0x1B)), $eq(bytes, $splat(0x7F))),
                    ),
                    _ => unreachable!(),
                };
                let bits = $movemask(mask) as u32;
                (bits != 0).then(|| {
                    if KIND == ESC_REVERSE {
                        31 - bits.leading_zeros() as usize
                    } else {
                        bits.trailing_zeros() as usize
                    }
                })
            })
        }
    };
}

#[cfg(target_arch = "x86_64")]
x86_scan!(
    scan_sse2,
    "sse2",
    16,
    _mm_loadu_si128,
    _mm_set1_epi8,
    _mm_cmpgt_epi8,
    _mm_cmpeq_epi8,
    _mm_and_si128,
    _mm_or_si128,
    _mm_movemask_epi8
);
#[cfg(target_arch = "x86_64")]
x86_scan!(
    scan_avx2,
    "avx2",
    32,
    _mm256_loadu_si256,
    _mm256_set1_epi8,
    _mm256_cmpgt_epi8,
    _mm256_cmpeq_epi8,
    _mm256_and_si256,
    _mm256_or_si256,
    _mm256_movemask_epi8
);

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn scan_neon<const KIND: u8>(input: &[u8]) -> Option<usize> {
    use std::arch::aarch64::*;

    scan_blocks::<KIND, 16>(input, |block| {
        // SAFETY: block is exactly one vector wide.
        let bytes = unsafe { vld1q_u8(block.as_ptr()) };
        let stop = match KIND {
            PRINTABLE => vcltq_s8(vreinterpretq_s8_u8(bytes), vdupq_n_s8(0x20)),
            APC => vorrq_u8(
                vorrq_u8(bytes, vceqq_u8(bytes, vdupq_n_u8(0x18))),
                vorrq_u8(
                    vceqq_u8(bytes, vdupq_n_u8(0x1A)),
                    vceqq_u8(bytes, vdupq_n_u8(0x1B)),
                ),
            ),
            OSC => vcltq_u8(bytes, vdupq_n_u8(0x20)),
            ESC_REVERSE => vceqq_u8(bytes, vdupq_n_u8(0x1B)),
            DCS => vorrq_u8(
                vorrq_u8(
                    vceqq_u8(bytes, vdupq_n_u8(0x18)),
                    vceqq_u8(bytes, vdupq_n_u8(0x1A)),
                ),
                vorrq_u8(
                    vceqq_u8(bytes, vdupq_n_u8(0x1B)),
                    vceqq_u8(bytes, vdupq_n_u8(0x7F)),
                ),
            ),
            _ => unreachable!(),
        };
        // NEON has no byte movemask. Only inspect lanes in a matching block.
        if vmaxvq_u8(stop) >= 0x80 {
            scan_scalar::<KIND>(block)
        } else {
            None
        }
    })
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
    fn dcs_payload_stops_only_at_terminators_and_del() {
        assert_eq!(dcs_payload_run(b"payload"), 7);
        assert_eq!(dcs_payload_run(b"pay\x1bload"), 3);
        assert_eq!(dcs_payload_run(b"pay\x18load"), 3);
        assert_eq!(dcs_payload_run(b"pay\x1aload"), 3);
        assert_eq!(dcs_payload_run(b"pay\x7fload"), 3);
        assert_eq!(dcs_payload_run(b"pay\x00\x07load"), 9);
        assert_eq!(dcs_payload_run(b"pay\xc3\xa9load"), 9);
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

    #[test]
    fn string_scans_match_scalar_for_all_bytes_at_chunk_boundaries() {
        for length in [15, 16, 17, 31, 32, 33, 67] {
            let mut storage = vec![b'x'; length + 1];
            let input = &mut storage[1..];
            for index in 0..length {
                for byte in 0..=u8::MAX {
                    input[index] = byte;
                    assert_eq!(scan::<APC>(input), scan_scalar::<APC>(input));
                    assert_eq!(scan::<OSC>(input), scan_scalar::<OSC>(input));
                    assert_eq!(scan::<DCS>(input), scan_scalar::<DCS>(input));
                    assert_eq!(last_escape(input), scan_scalar::<ESC_REVERSE>(input));
                }
                input[index] = b'x';
            }
        }
        let mut input = [b'x'; 100];
        input[1] = 0x1B;
        input[47] = 0x1B;
        input[75] = 0x1B;
        assert_eq!(last_escape(&input), Some(75));
        assert_eq!(last_escape(&input[..75]), Some(47));
    }
}
