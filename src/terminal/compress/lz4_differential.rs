//! Differential and property tests for the LZ4 block codec.
//!
//! Every generated input must compress into a block which:
//!
//!   1. fits within [`super::lz4::compress_bound`],
//!   2. is structurally valid LZ4 with the stricter guarantees our
//!      compressor documents (final five bytes are literals, matches start
//!      at least twelve bytes before the end), verified by an independent
//!      walker which shares no code with the codec,
//!   3. decompresses to exactly the original bytes, and
//!   4. is rejected when decompressed into a buffer of the wrong size.
//!
//! Valid blocks are additionally mutated (bit flips, splices, truncations)
//! and fed to the decompressor, which must fail cleanly or succeed, but
//! never read or write out of bounds. Rust's bounds checks make any
//! out-of-bounds slice access a test failure.
//!
//! The light suite below runs as a normal unit test and finishes quickly.
//! The exhaustive suite multiplies the same properties across far more
//! sizes, periods, seeds, and mutations; it is slow and therefore skipped
//! unless the environment variable `GHOSTTY_LZ4_SLOW` is set.
//!
//! This is a port of `src/terminal/compress/lz4_differential.zig`.

use super::lz4;

/// Number of trailing block bytes which must be literals, mirroring the
/// documented guarantee of the compressor. Kept as an independent constant
/// so a codec regression cannot silently weaken the check.
const LAST_LITERALS: usize = 5;

/// A match may not begin in the final twelve bytes. See [`LAST_LITERALS`].
const MATCH_FIND_LIMIT: usize = 12;

/// Sizes around every encoding boundary: token nibble limits (14/15),
/// minimum match and find limits (4/12), length-extension steps (15 + 255k),
/// and power-of-two neighborhoods.
const BOUNDARY_SIZES: [usize; 38] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 31, 32, 33, 63, 64, 65,
    254, 255, 256, 269, 270, 271, 272, 1023, 1024, 4095, 4096, 4097,
];

/// Input generators exercising distinct codec behaviors. Every generator is
/// deterministic for a given random state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Generator {
    /// Uniform random bytes; largely incompressible.
    RandomBytes,

    /// Runs of one repeated byte with random lengths; period-one matches.
    Runs,

    /// One repeating pattern; exercises a fixed match period end to end.
    Periodic,

    /// Eight-byte records with random small payloads and zero padding, with
    /// some records repeated; resembles terminal cell memory.
    Cells,

    /// Dictionary words with separators; text-like literal/match mix.
    Words,

    /// Mostly zeros with scattered random bytes; long matches with isolated
    /// literals.
    Sparse,

    /// Random segments of all other generators; exercises transitions.
    Mixed,
}

const GENERATORS: [Generator; 7] = [
    Generator::RandomBytes,
    Generator::Runs,
    Generator::Periodic,
    Generator::Cells,
    Generator::Words,
    Generator::Sparse,
    Generator::Mixed,
];

impl Generator {
    fn fill(self, rng: &mut TestRng, buf: &mut [u8]) {
        match self {
            Generator::RandomBytes => rng.bytes(buf),

            Generator::Runs => {
                let mut i = 0;
                while i < buf.len() {
                    let run = rng.range(1, 300).min(buf.len() - i);
                    let value = rng.byte();
                    buf[i..i + run].fill(value);
                    i += run;
                }
            }

            Generator::Periodic => {
                let period = rng.range(1, 40);
                fill_periodic(rng, buf, period);
            }

            Generator::Cells => {
                let mut i = 0;
                while i + 8 <= buf.len() {
                    let cell = &mut buf[i..i + 8];
                    if i >= 8 && rng.boolean() {
                        // Repeat one of the last 256 records.
                        let back = 8 * rng.range(1, (i / 8).min(256));
                        buf.copy_within(i - back..i - back + 8, i);
                    } else {
                        cell.fill(0);
                        cell[0] = b' ' + rng.byte_below(95);
                        cell[1] = rng.byte_below(4);
                    }
                    i += 8;
                }
                rng.bytes(&mut buf[i..]);
            }

            Generator::Words => {
                const WORDS: [&[u8]; 24] = [
                    b"the",
                    b"terminal",
                    b"page",
                    b"compress",
                    b"row",
                    b"cell",
                    b"style",
                    b"zig",
                    b"lz4",
                    b"block",
                    b"offset",
                    b"match",
                    b"a",
                    b"of",
                    b"and",
                    b"literal",
                    b"0x00",
                    b"0xFF",
                    b"    ",
                    b"\r\n",
                    b"-----",
                    b"=",
                    b"pub fn",
                    b"const",
                ];
                let mut i = 0;
                while i < buf.len() {
                    let word = WORDS[rng.below(WORDS.len())];
                    let n = word.len().min(buf.len() - i);
                    buf[i..i + n].copy_from_slice(&word[..n]);
                    i += n;
                    if i < buf.len() {
                        buf[i] = if rng.boolean() { b' ' } else { b'\n' };
                        i += 1;
                    }
                }
            }

            Generator::Sparse => {
                buf.fill(0);
                if buf.is_empty() {
                    return;
                }
                for _ in 0..buf.len() / 32 + 1 {
                    let at = rng.below(buf.len());
                    buf[at] = rng.byte();
                }
            }

            Generator::Mixed => {
                let mut i = 0;
                while i < buf.len() {
                    let segment = rng.range(1, 2048).min(buf.len() - i);
                    let sub = GENERATORS[rng.below(GENERATORS.len())];
                    if sub != Generator::Mixed {
                        sub.fill(rng, &mut buf[i..i + segment]);
                    }
                    i += segment;
                }
            }
        }
    }
}

/// Fill `buf` with one repeating pattern of the given period.
fn fill_periodic(rng: &mut TestRng, buf: &mut [u8], period: usize) {
    if buf.is_empty() {
        return;
    }
    let head = period.min(buf.len());
    rng.bytes(&mut buf[..head]);
    for i in head..buf.len() {
        buf[i] = buf[i - period];
    }
}

/// Small deterministic PRNG used by the property suite.
struct TestRng(u64);

impl TestRng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn byte(&mut self) -> u8 {
        self.next() as u8
    }

    fn byte_below(&mut self, upper: u8) -> u8 {
        (self.next() % u64::from(upper)) as u8
    }

    fn below(&mut self, upper: usize) -> usize {
        (self.next() % upper as u64) as usize
    }

    fn range(&mut self, low: usize, high: usize) -> usize {
        low + self.below(high - low + 1)
    }

    fn boolean(&mut self) -> bool {
        self.next() & 1 != 0
    }

    fn bytes(&mut self, output: &mut [u8]) {
        for byte in output {
            *byte = self.byte();
        }
    }

    fn float(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
}

/// Reusable buffers sized for the largest input a suite generates.
struct Workspace {
    input: Vec<u8>,
    encoded: Vec<u8>,
    decoded: Vec<u8>,
    table: Box<lz4::HashTable>,
}

impl Workspace {
    fn new(max_input: usize) -> Self {
        Self {
            input: vec![0u8; max_input],
            encoded: vec![0u8; lz4::compress_bound(max_input).unwrap()],
            // One extra byte so wrong-size decompression can be tested above
            // the exact length as well as below it.
            decoded: vec![0u8; max_input + 1],
            table: Box::new([0u32; lz4::HASH_TABLE_SIZE]),
        }
    }
}

/// Compress one input and verify every property promised by the codec.
/// Returns the encoded length so callers can reuse the encoded block.
fn expect_codec_properties(ws: &mut Workspace, input_len: usize) -> usize {
    let input = &ws.input[..input_len];
    let encoded_len = lz4::compress(input, &mut ws.encoded, &mut ws.table).unwrap();
    assert!(
        encoded_len <= lz4::compress_bound(input.len()).unwrap(),
        "encoded block exceeded compressBound"
    );
    expect_valid_block(&ws.encoded[..encoded_len], input.len());

    // Exact-size decompression must reproduce the input bit for bit. The
    // output is poisoned first so unwritten bytes cannot pass as correct.
    let output = &mut ws.decoded[..input.len()];
    output.fill(0xAA);
    assert_eq!(
        input.len(),
        lz4::decompress(&ws.encoded[..encoded_len], output).unwrap()
    );
    assert_eq!(input, output);

    // The exact-size contract must reject both smaller and larger buffers.
    if !input.is_empty() {
        assert_eq!(
            Err(lz4::DecompressError::OutputTooSmall),
            lz4::decompress(
                &ws.encoded[..encoded_len],
                &mut ws.decoded[..input.len() - 1],
            )
        );
    }
    assert_eq!(
        Err(lz4::DecompressError::OutputSizeMismatch),
        lz4::decompress(
            &ws.encoded[..encoded_len],
            &mut ws.decoded[..input.len() + 1],
        )
    );

    encoded_len
}

/// Structurally validate one encoded block against the LZ4 block format and
/// the stricter guarantees documented by our compressor. This deliberately
/// reimplements the format rather than reusing codec internals.
fn expect_valid_block(encoded: &[u8], raw_len: usize) {
    let mut ip = 0usize;
    let mut op = 0usize;
    let mut last_match_end = 0usize;

    loop {
        // Every sequence, including the final one, starts with a token.
        assert!(ip < encoded.len(), "block ended before its token");
        let token = encoded[ip];
        ip += 1;

        let mut literal_len = usize::from(token >> 4);
        if literal_len == 15 {
            literal_len += read_extension(encoded, &mut ip);
        }
        assert!(encoded.len() - ip >= literal_len);
        ip += literal_len;
        op += literal_len;

        // The final sequence contains only literals and ends the block.
        if ip == encoded.len() {
            assert_eq!(raw_len, op);
            if last_match_end > 0 {
                assert!(raw_len - last_match_end >= LAST_LITERALS);
            }
            return;
        }

        assert!(encoded.len() - ip >= 2);
        let offset = u16::from_le_bytes([encoded[ip], encoded[ip + 1]]);
        ip += 2;
        assert!(offset >= 1);
        assert!(usize::from(offset) <= op);

        // Our compressor starts matches at least `MATCH_FIND_LIMIT` bytes
        // before the end and never lets one run into the final literals.
        assert!(op + MATCH_FIND_LIMIT <= raw_len);
        let mut match_len = usize::from(token & 0x0F) + 4;
        if token & 0x0F == 15 {
            match_len += read_extension(encoded, &mut ip);
        }
        op += match_len;
        assert!(op + LAST_LITERALS <= raw_len);
        last_match_end = op;
    }
}

/// Read one length extension: bytes of 255 accumulate until a terminator
/// below 255, which is included in the sum.
fn read_extension(encoded: &[u8], ip: &mut usize) -> usize {
    let mut total = 0usize;
    loop {
        assert!(*ip < encoded.len(), "truncated length extension");
        let value = encoded[*ip];
        *ip += 1;
        total += usize::from(value);
        if value != 255 {
            return total;
        }
    }
}

/// Decode deterministic corruptions of a valid block. Any result is
/// acceptable except memory unsafety; Rust's bounds checks turn an
/// out-of-bounds access into a test failure. Mutations may still form a
/// valid block, so output contents are intentionally not asserted.
fn expect_mutation_safety(
    ws: &mut Workspace,
    rng: &mut TestRng,
    encoded_len: usize,
    raw_len: usize,
    mutations: usize,
) {
    let original = ws.encoded[..encoded_len].to_vec();

    for _ in 0..mutations {
        let (encoded, decoded) = (&mut ws.encoded[..encoded_len], &mut ws.decoded[..raw_len]);
        encoded.copy_from_slice(&original);

        match rng.below(4) {
            // Flip up to eight random bits.
            0 => {
                for _ in 0..rng.range(1, 8) {
                    let at = rng.below(encoded.len());
                    encoded[at] ^= 1 << rng.below(8);
                }
            }
            // Overwrite one random byte. Token and length bytes are the most
            // interesting targets and small blocks are mostly tokens.
            1 => {
                let at = rng.below(encoded.len());
                encoded[at] = rng.byte();
            }
            // Splice random garbage over a random span.
            2 => {
                let at = rng.below(encoded.len());
                let span = rng.range(1, 16).min(encoded.len() - at);
                rng.bytes(&mut encoded[at..at + span]);
            }
            // Decode a random prefix of the intact block.
            _ => {}
        }

        let len = if rng.boolean() {
            rng.below(encoded.len())
        } else {
            encoded.len()
        };
        let _ = lz4::decompress(&encoded[..len], decoded);
    }
}

/// Workload knobs shared by the light and exhaustive suites.
struct Budget {
    /// Upper bound and step of the contiguous small-size sweep applied to
    /// every generator.
    sweep_max: usize,
    sweep_step: usize,

    /// Number and maximum size of random-parameter inputs.
    random_inputs: usize,
    random_max: usize,

    /// Explicit match periods checked with [`fill_periodic`].
    periods: &'static [usize],
    period_len: usize,

    /// Number of corrupted decode attempts per mutation base block.
    mutations: usize,
}

impl Budget {
    fn max_input(&self) -> usize {
        self.random_max
            .max(self.period_len)
            .max(*BOUNDARY_SIZES.last().unwrap())
    }
}

const LIGHT_BUDGET: Budget = Budget {
    sweep_max: 96,
    sweep_step: 1,
    random_inputs: 24,
    random_max: 32 * 1024,
    // One period per copy strategy: byte propagation (3), pattern words
    // (1/2/4/8), word strides (9), wide strides (17), plus the 64 KiB
    // window edge cases.
    periods: &[1, 2, 3, 4, 8, 9, 17, 65534, 65535, 65536, 65537],
    period_len: 160 * 1024,
    mutations: 64,
};

const EXHAUSTIVE_BUDGET: Budget = Budget {
    sweep_max: 2048,
    sweep_step: 1,
    random_inputs: 512,
    random_max: 512 * 1024,
    periods: &[
        1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 23, 24, 31, 32, 33, 48,
        63, 64, 65, 127, 128, 255, 256, 257, 4095, 4096, 32768, 65533, 65534, 65535, 65536, 65537,
        65538,
    ],
    period_len: 320 * 1024,
    mutations: 4096,
};

fn run_suite(budget: &Budget, seed: u64) {
    let mut rng = TestRng::new(seed);
    let mut ws = Workspace::new(budget.max_input());

    // Every generator across every boundary size and the small-size sweep.
    // Small inputs hit the literal-only format edges: below the minimum
    // match sizes, around nibble limits, and around extension steps.
    for generator in GENERATORS {
        for &size in &BOUNDARY_SIZES {
            generator.fill(&mut rng, &mut ws.input[..size]);
            let _ = expect_codec_properties(&mut ws, size);
        }

        let mut size = 0usize;
        while size <= budget.sweep_max {
            generator.fill(&mut rng, &mut ws.input[..size]);
            let _ = expect_codec_properties(&mut ws, size);
            size += budget.sweep_step;
        }
    }

    // Random generator and size pairs, biased toward interesting sizes by
    // squaring so both tiny and large inputs appear.
    for _ in 0..budget.random_inputs {
        let generator = GENERATORS[rng.below(GENERATORS.len())];
        let scale = rng.float();
        let size = (scale * scale * budget.random_max as f64) as usize;
        generator.fill(&mut rng, &mut ws.input[..size]);
        let encoded_len = expect_codec_properties(&mut ws, size);

        // Reuse a handful of these encodings as corruption bases.
        expect_mutation_safety(
            &mut ws,
            &mut rng,
            encoded_len,
            size,
            budget.mutations / budget.random_inputs + 1,
        );
    }

    // Directed match periods, including the 64 KiB window edge where the
    // compressor's 16-bit position arithmetic wraps.
    for &period in budget.periods {
        fill_periodic(&mut rng, &mut ws.input[..budget.period_len], period);
        let _ = expect_codec_properties(&mut ws, budget.period_len);
    }

    // Dedicated corruption run over a text-like block, plus an exhaustive
    // truncation sweep: every prefix of a valid block must decode cleanly
    // or fail cleanly.
    {
        let size = (16 * 1024).min(budget.random_max);
        Generator::Words.fill(&mut rng, &mut ws.input[..size]);
        let encoded_len = expect_codec_properties(&mut ws, size);
        expect_mutation_safety(&mut ws, &mut rng, encoded_len, size, budget.mutations);

        for prefix in 0..encoded_len {
            let _ = lz4::decompress(&ws.encoded[..prefix], &mut ws.decoded[..size]);
        }
    }
}

#[test]
fn lz4_differential_light() {
    run_suite(&LIGHT_BUDGET, 0x4C5A_3403);
}

#[test]
fn lz4_differential_exhaustive() {
    // Slow. Enable explicitly, ideally together with a test filter:
    //   GHOSTTY_LZ4_SLOW=1 cargo test lz4_differential_exhaustive
    if std::env::var_os("GHOSTTY_LZ4_SLOW").is_none() {
        return;
    }

    // Several independent seeds; the suite is deterministic per seed.
    for seed in 0..4u64 {
        run_suite(&EXHAUSTIVE_BUDGET, 0x4C5A_4000 + seed);
    }
}
