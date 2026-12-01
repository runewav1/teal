//! Wyhash, matching Zig's `std.hash.Wyhash`.
//!
//! This is a direct port of `lib/std/hash/wyhash.zig` from Zig 0.17.1. The
//! streaming API (`init`, `update`, `finalize`) produces the same result as
//! the one-shot [`hash`] function; the subtle block-buffering rules in
//! `update` exist because Wyhash always folds the final full 48-byte block
//! into the tail instead of running it through [`round`].
//!
//! The helpers [`AutoHash`], [`hash_bytes`], and [`hash_enum_tag`] mirror the
//! subset of `std.hash.autoHash` used by Ghostty's terminal code: byte-aligned
//! integers are hashed as their native-endian bytes, slice-like values are
//! hashed as their bytes followed by their `usize` length, and a two-variant
//! `union(enum)` tag is hashed as a single byte.

const SECRET: [u64; 4] = [
    0xa076_1d64_78bd_642f,
    0xe703_7ed1_a0b4_28db,
    0x8ebc_6af0_9c88_c6e3,
    0x5899_65cc_7537_4cc3,
];

/// The streaming Wyhash state.
pub struct Wyhash {
    a: u64,
    b: u64,
    state: [u64; 3],
    total_len: usize,
    buf: [u8; 48],
    buf_len: usize,
}

impl Wyhash {
    /// Initialize a streaming hasher with the given seed.
    pub fn init(seed: u64) -> Self {
        let state0 = seed ^ mix(seed ^ SECRET[0], SECRET[1]);
        Self {
            a: 0,
            b: 0,
            state: [state0; 3],
            total_len: 0,
            buf: [0; 48],
            buf_len: 0,
        }
    }

    /// Add bytes to the hash.
    ///
    /// Unlike most streaming hashes, Wyhash keeps the most recent full block
    /// unprocessed so that the final 48-byte block can be folded into the tail
    /// by [`Wyhash::finalize`]. Consequently the result only matches
    /// [`hash`] once `finalize` is called.
    pub fn update(&mut self, input: &[u8]) {
        self.total_len += input.len();

        if input.len() <= 48 - self.buf_len {
            let end = self.buf_len + input.len();
            self.buf[self.buf_len..end].copy_from_slice(input);
            self.buf_len = end;
            return;
        }

        let mut i = 0;

        if self.buf_len > 0 {
            i = 48 - self.buf_len;
            self.buf[self.buf_len..48].copy_from_slice(&input[..i]);
            round(&mut self.state, &self.buf);
            self.buf_len = 0;
        }

        while i + 48 < input.len() {
            let block: &[u8; 48] = input[i..i + 48]
                .try_into()
                .expect("slice has exactly 48 bytes");
            round(&mut self.state, block);
            i += 48;
        }

        let remaining = &input[i..];
        if remaining.len() < 16 && i >= 48 {
            // Keep the final 16 bytes of the previous block so the tail read
            // in `final1` can straddle the buffer boundary.
            let rem = 16 - remaining.len();
            self.buf[48 - rem..].copy_from_slice(&input[i - rem..i]);
        }
        self.buf[..remaining.len()].copy_from_slice(remaining);
        self.buf_len = remaining.len();
    }

    /// Finish the hash. Calling this repeatedly returns the same value.
    pub fn finalize(&self) -> u64 {
        // Copy the core state so finalizing does not disturb buffered input.
        let mut result = Self {
            a: self.a,
            b: self.b,
            state: self.state,
            total_len: self.total_len,
            buf: [0; 48],
            buf_len: 0,
        };

        if self.total_len <= 16 {
            result.small_key(&self.buf[..self.buf_len]);
        } else {
            let mut scratch = [0u8; 16];
            let offset;
            let input: &[u8] = if self.buf_len < 16 {
                let rem = 16 - self.buf_len;
                scratch[..rem].copy_from_slice(&self.buf[48 - rem..]);
                scratch[rem..].copy_from_slice(&self.buf[..self.buf_len]);
                offset = rem;
                &scratch
            } else {
                offset = 0;
                &self.buf[..self.buf_len]
            };

            result.final0();
            result.final1(input, offset);
        }

        result.final2()
    }

    fn small_key(&mut self, input: &[u8]) {
        debug_assert!(input.len() <= 16);

        if input.len() >= 4 {
            let end = input.len() - 4;
            let quarter = (input.len() >> 3) << 2;
            self.a = (read4(&input[0..]) << 32) | read4(&input[quarter..]);
            self.b = (read4(&input[end..]) << 32) | read4(&input[end - quarter..]);
        } else if !input.is_empty() {
            self.a = (u64::from(input[0]) << 16)
                | (u64::from(input[input.len() >> 1]) << 8)
                | u64::from(input[input.len() - 1]);
            self.b = 0;
        } else {
            self.a = 0;
            self.b = 0;
        }
    }

    const fn final0(&mut self) {
        self.state[0] ^= self.state[1] ^ self.state[2];
    }

    fn final1(&mut self, input_lb: &[u8], start_pos: usize) {
        debug_assert!(input_lb.len() >= 16);
        debug_assert!(input_lb.len() - start_pos <= 48);
        let input = &input_lb[start_pos..];

        let mut i = 0;
        while i + 16 < input.len() {
            self.state[0] = mix(
                read8(&input[i..]) ^ SECRET[1],
                read8(&input[i + 8..]) ^ self.state[0],
            );
            i += 16;
        }

        self.a = read8(&input_lb[input_lb.len() - 16..]);
        self.b = read8(&input_lb[input_lb.len() - 8..]);
    }

    fn final2(&mut self) -> u64 {
        self.a ^= SECRET[1];
        self.b ^= self.state[0];
        let (a, b) = mum(self.a, self.b);
        self.a = a;
        self.b = b;
        mix(
            self.a ^ SECRET[0] ^ self.total_len as u64,
            self.b ^ SECRET[1],
        )
    }
}

/// Hash a single byte string with the given seed.
///
/// This matches `std.hash.Wyhash.hash` exactly.
pub fn hash(seed: u64, input: &[u8]) -> u64 {
    let mut self_ = Wyhash::init(seed);

    if input.len() <= 16 {
        self_.small_key(input);
    } else {
        let mut i = 0;
        if input.len() >= 48 {
            while i + 48 < input.len() {
                let block: &[u8; 48] = input[i..i + 48]
                    .try_into()
                    .expect("slice has exactly 48 bytes");
                round(&mut self_.state, block);
                i += 48;
            }
            self_.final0();
        }
        self_.final1(input, i);
    }

    self_.total_len = input.len();
    self_.final2()
}

/// Hash a value the way `std.hash.autoHash` hashes byte-aligned integers.
///
/// Zig first converts signed integers to their unsigned counterpart and then
/// writes the native-endian bytes, which is identical to writing the
/// two's-complement representation of a signed value.
pub trait AutoHash {
    fn auto_hash(&self, hasher: &mut Wyhash);
}

macro_rules! impl_auto_hash_int {
    ($($ty:ty),* $(,)?) => {
        $(
            impl AutoHash for $ty {
                fn auto_hash(&self, hasher: &mut Wyhash) {
                    hasher.update(&self.to_ne_bytes());
                }
            }
        )*
    };
}

impl_auto_hash_int!(
    u8, u16, u32, u64, u128, usize, i8, i16, i32, i64, i128, isize,
);

/// Hash bytes followed by their length, matching Ghostty's `hashBytes` helper.
pub fn hash_bytes(hasher: &mut Wyhash, bytes: &[u8]) {
    hasher.update(bytes);
    bytes.len().auto_hash(hasher);
}

/// Hash the active tag of a two-variant `union(enum)`.
///
/// Zig infers a `u1` tag type for such a union. `std.hash.autoHash` hashes a
/// non-byte-aligned integer using `ceil(bits / 8) == 1` native-endian byte, so
/// the tag is simply one byte whose value is the variant index.
pub fn hash_enum_tag(hasher: &mut Wyhash, tag: u8) {
    hasher.update(&[tag]);
}

fn round(state: &mut [u64; 3], input: &[u8; 48]) {
    for (i, slot) in state.iter_mut().enumerate() {
        let a = read8(&input[8 * (2 * i)..]);
        let b = read8(&input[8 * (2 * i + 1)..]);
        *slot = mix(a ^ SECRET[i + 1], b ^ *slot);
    }
}

fn read4(data: &[u8]) -> u64 {
    u64::from(u32::from_le_bytes(
        data[..4].try_into().expect("slice has at least 4 bytes"),
    ))
}

fn read8(data: &[u8]) -> u64 {
    u64::from_le_bytes(data[..8].try_into().expect("slice has at least 8 bytes"))
}

/// Multiply two 64-bit values, returning the low and high halves.
fn mum(a: u64, b: u64) -> (u64, u64) {
    let product = u128::from(a) * u128::from(b);
    (product as u64, (product >> 64) as u64)
}

fn mix(a: u64, b: u64) -> u64 {
    let (low, high) = mum(a, b);
    low ^ high
}
