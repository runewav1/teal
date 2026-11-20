//! Snapshot envelope.
//!
//! This is a port of `src/terminal/snapshot/envelope.zig`.
//!
//! Every snapshot begins with exactly one ten-byte envelope:
//!
//! | Offset | Size | Field              |
//! | -----: | ---: | :----------------- |
//! |      0 |    8 | `GHOSTSNP` magic   |
//! |      8 |    2 | Version (`u16`)    |

use super::io;
use super::{Error, Result};

/// Identifies a Ghostty terminal snapshot.
pub const MAGIC: &[u8; 8] = b"GHOSTSNP";

/// The snapshot format version this build reads and writes.
pub const VERSION: u16 = 1;

/// Number of bytes in the fixed envelope.
pub const ENCODED_LEN: usize = MAGIC.len() + 2;

/// Append the envelope.
pub fn encode(out: &mut Vec<u8>) {
    out.extend_from_slice(MAGIC);
    io::write_int(out, VERSION);
}

/// Decode and validate the envelope.
pub fn decode(reader: &mut io::Reader<'_>) -> Result<()> {
    let magic = reader.read_exact(MAGIC.len())?;
    if magic != MAGIC {
        return Err(Error::InvalidMagic);
    }
    if reader.read_int::<u16>()? != VERSION {
        return Err(Error::UnsupportedVersion);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::snapshot::fixture;

    #[test]
    fn golden_encoding() {
        let mut buf = Vec::new();
        encode(&mut buf);
        let reference = fixture::parse(include_str!("testdata/envelope-v1.hex"));
        fixture::expect_equal("envelope-v1.hex", &reference, &buf);

        let mut reader = io::Reader::new(&reference);
        decode(&mut reader).unwrap();
    }

    #[test]
    fn reject_invalid_magic_and_version() {
        let mut reader = io::Reader::new(b"GHOSTSNX\x01\x00");
        assert_eq!(Err(Error::InvalidMagic), decode(&mut reader));

        let mut reader = io::Reader::new(b"GHOSTSNP\x00\x00");
        assert_eq!(Err(Error::UnsupportedVersion), decode(&mut reader));
    }

    #[test]
    fn reject_every_truncation() {
        let reference = fixture::parse(include_str!("testdata/envelope-v1.hex"));
        for len in 0..ENCODED_LEN {
            let mut reader = io::Reader::new(&reference[..len]);
            assert_eq!(Err(Error::EndOfStream), decode(&mut reader));
        }
    }
}
