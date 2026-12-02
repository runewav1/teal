//! Standard-alphabet Base64 decoding. Protocol callers handle padding.

use super::simd_enabled;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Base64Error;

pub(crate) const fn value(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// Decode unpadded input, ignoring unused bits in the final sextet.
pub(crate) fn decode_unpadded(input: &[u8]) -> Result<Vec<u8>, Base64Error> {
    if input.len() % 4 == 1 {
        return Err(Base64Error);
    }
    let mut output = Vec::with_capacity(input.len() / 4 * 3 + input.len() % 4 * 3 / 4);
    let mut tail = input;
    if input.len() >= 16 && simd_enabled() {
        #[cfg(target_arch = "x86_64")]
        if std::is_x86_feature_detected!("ssse3") {
            // SAFETY: SSSE3 was detected at runtime.
            tail = unsafe { decode_ssse3(tail, &mut output)? };
        }
        #[cfg(target_arch = "aarch64")]
        if std::arch::is_aarch64_feature_detected!("neon") {
            // SAFETY: NEON was detected at runtime.
            tail = unsafe { decode_neon(tail, &mut output)? };
        }
    }
    let (groups, rem) = tail.as_chunks::<4>();
    let digit = |byte| value(byte).ok_or(Base64Error);
    for &[a, b, c, d] in groups {
        let (a, b, c, d) = (digit(a)?, digit(b)?, digit(c)?, digit(d)?);
        output.extend_from_slice(&[(a << 2) | (b >> 4), (b << 4) | (c >> 2), (c << 6) | d]);
    }
    if let [a, b, rest @ ..] = rem {
        let (a, b) = (digit(*a)?, digit(*b)?);
        output.push((a << 2) | (b >> 4));
        if let [c] = rest {
            output.push((b << 4) | (digit(*c)? >> 2));
        }
    }
    Ok(output)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "ssse3")]
unsafe fn decode_ssse3<'a>(input: &'a [u8], output: &mut Vec<u8>) -> Result<&'a [u8], Base64Error> {
    use std::arch::x86_64::*;

    let (blocks, tail) = input.as_chunks::<16>();
    for block in blocks {
        // SAFETY: the block is exactly 16 bytes and the load is unaligned.
        let bytes = unsafe { _mm_loadu_si128(block.as_ptr().cast()) };
        let range = |lo: u8, hi: u8| {
            _mm_and_si128(
                _mm_cmpgt_epi8(bytes, _mm_set1_epi8((lo - 1) as i8)),
                _mm_cmpgt_epi8(_mm_set1_epi8((hi + 1) as i8), bytes),
            )
        };
        let upper = range(b'A', b'Z');
        let lower = range(b'a', b'z');
        let number = range(b'0', b'9');
        let plus = _mm_cmpeq_epi8(bytes, _mm_set1_epi8(b'+' as i8));
        let slash = _mm_cmpeq_epi8(bytes, _mm_set1_epi8(b'/' as i8));
        let valid = _mm_or_si128(
            _mm_or_si128(upper, lower),
            _mm_or_si128(number, _mm_or_si128(plus, slash)),
        );
        if _mm_movemask_epi8(valid) != 0xffff {
            return Err(Base64Error);
        }
        let adjust = _mm_or_si128(
            _mm_or_si128(
                _mm_and_si128(upper, _mm_set1_epi8(-65)),
                _mm_and_si128(lower, _mm_set1_epi8(-71)),
            ),
            _mm_or_si128(
                _mm_and_si128(number, _mm_set1_epi8(4)),
                _mm_or_si128(
                    _mm_and_si128(plus, _mm_set1_epi8(19)),
                    _mm_and_si128(slash, _mm_set1_epi8(16)),
                ),
            ),
        );
        let sextets = _mm_add_epi8(bytes, adjust);
        // Pack pairs as a*64+b, then combine pairs into 24-bit groups.
        let pairs = _mm_maddubs_epi16(sextets, _mm_set1_epi16(0x0140));
        let groups = _mm_madd_epi16(pairs, _mm_set1_epi32(0x0001_1000));
        let packed = _mm_shuffle_epi8(
            groups,
            _mm_setr_epi8(2, 1, 0, 6, 5, 4, 10, 9, 8, 14, 13, 12, -1, -1, -1, -1),
        );
        let mut bytes = [0u8; 16];
        // SAFETY: the destination is exactly 16 bytes and the store is unaligned.
        unsafe { _mm_storeu_si128(bytes.as_mut_ptr().cast(), packed) };
        output.extend_from_slice(&bytes[..12]);
    }
    Ok(tail)
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn decode_neon<'a>(input: &'a [u8], output: &mut Vec<u8>) -> Result<&'a [u8], Base64Error> {
    use std::arch::aarch64::*;

    let (blocks, tail) = input.as_chunks::<16>();
    // Each output byte combines two adjacent sextets with these shifts.
    let left_lanes = [0, 1, 2, 4, 5, 6, 8, 9, 10, 12, 13, 14, 16, 16, 16, 16];
    let right_lanes = [1, 2, 3, 5, 6, 7, 9, 10, 11, 13, 14, 15, 16, 16, 16, 16];
    let left_shifts = [2, 4, 6, 2, 4, 6, 2, 4, 6, 2, 4, 6, 0, 0, 0, 0];
    let right_shifts = [-4, -2, 0, -4, -2, 0, -4, -2, 0, -4, -2, 0, 0, 0, 0, 0];
    // SAFETY: all tables and input blocks are exactly 16 lanes wide.
    let (left_lanes, right_lanes, left_shifts, right_shifts) = unsafe {
        (
            vld1q_u8(left_lanes.as_ptr()),
            vld1q_u8(right_lanes.as_ptr()),
            vld1q_s8(left_shifts.as_ptr()),
            vld1q_s8(right_shifts.as_ptr()),
        )
    };
    for block in blocks {
        let bytes = unsafe { vld1q_u8(block.as_ptr()) };
        let range = |lo, hi| {
            vandq_u8(
                vcgeq_u8(bytes, vdupq_n_u8(lo)),
                vcleq_u8(bytes, vdupq_n_u8(hi)),
            )
        };
        let upper = range(b'A', b'Z');
        let lower = range(b'a', b'z');
        let number = range(b'0', b'9');
        let plus = vceqq_u8(bytes, vdupq_n_u8(b'+'));
        let slash = vceqq_u8(bytes, vdupq_n_u8(b'/'));
        let valid = vorrq_u8(
            vorrq_u8(upper, lower),
            vorrq_u8(number, vorrq_u8(plus, slash)),
        );
        if vminvq_u8(valid) == 0 {
            return Err(Base64Error);
        }
        let adjust = vorrq_u8(
            vorrq_u8(
                vandq_u8(upper, vdupq_n_u8(191)),
                vandq_u8(lower, vdupq_n_u8(185)),
            ),
            vorrq_u8(
                vandq_u8(number, vdupq_n_u8(4)),
                vorrq_u8(
                    vandq_u8(plus, vdupq_n_u8(19)),
                    vandq_u8(slash, vdupq_n_u8(16)),
                ),
            ),
        );
        let sextets = vaddq_u8(bytes, adjust);
        let left = vshlq_u8(vqtbl1q_u8(sextets, left_lanes), left_shifts);
        let right = vshlq_u8(vqtbl1q_u8(sextets, right_lanes), right_shifts);
        let mut bytes = [0u8; 16];
        // SAFETY: the destination is exactly 16 bytes.
        unsafe { vst1q_u8(bytes.as_mut_ptr(), vorrq_u8(left, right)) };
        output.extend_from_slice(&bytes[..12]);
    }
    Ok(tail)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_every_alphabet_value_and_checks_every_vector_lane() {
        const ENCODED: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        const DECODED: &[u8] = &[
            0x00, 0x10, 0x83, 0x10, 0x51, 0x87, 0x20, 0x92, 0x8b, 0x30, 0xd3, 0x8f, 0x41, 0x14,
            0x93, 0x51, 0x55, 0x97, 0x61, 0x96, 0x9b, 0x71, 0xd7, 0x9f, 0x82, 0x18, 0xa3, 0x92,
            0x59, 0xa7, 0xa2, 0x9a, 0xab, 0xb2, 0xdb, 0xaf, 0xc3, 0x1c, 0xb3, 0xd3, 0x5d, 0xb7,
            0xe3, 0x9e, 0xbb, 0xf3, 0xdf, 0xbf,
        ];
        for len in 0..=ENCODED.len() {
            if len % 4 == 1 {
                assert_eq!(decode_unpadded(&ENCODED[..len]), Err(Base64Error));
            } else {
                assert_eq!(
                    decode_unpadded(&ENCODED[..len]).unwrap(),
                    DECODED[..len * 3 / 4]
                );
            }
        }
        let mut input = [b'A'; 34];
        for i in 0..input.len() {
            for invalid in [b'=', b' ', b'-', b'_', 0x80, 0xff] {
                input[i] = invalid;
                assert_eq!(decode_unpadded(&input), Err(Base64Error));
            }
            input[i] = b'A';
        }
    }
}
