//! Snapshot record framing.
//!
//! This is a port of `src/terminal/snapshot/record.zig`.
//!
//! Records begin immediately after the snapshot envelope and continue
//! back-to-back until `FINISH`. Every record has a fixed ten-byte header
//! followed by exactly `payload_len` bytes:
//!
//! | Offset | Size          | Field                  |
//! | -----: | ------------: | :--------------------- |
//! |      0 |             2 | Tag (`u16`)            |
//! |      2 |             4 | Payload length (`u32`) |
//! |      6 |             4 | CRC32C (`u32`)         |
//! |     10 | `payload_len` | Payload                |
//!
//! The CRC covers the encoded tag and payload length followed by the payload.
//! Records with unknown tags are skipped after their length and CRC are
//! validated, which lets newer encoders add optional records without changing
//! the snapshot version.
//!
//! # Divergence from Ghostty
//!
//! Upstream streaming readers validate a payload's CRC while decoding it.
//! This port validates the complete record before exposing its payload slice,
//! so a corrupt record always fails at [`Reader::next_header`]. The decoder's
//! exact-exhaustion rule is enforced by each payload decoder, which must
//! consume the entire slice. CRC32C and the little-endian primitives are
//! implemented locally because the crate is std-only.

use super::io;
use super::{Error, Result};

/// CRC32C as specified by the snapshot format (Castagnoli polynomial,
/// reflected, init and final XOR `0xFFFF_FFFF`).
#[derive(Debug, Clone, Copy)]
pub struct Crc32c {
    state: u32,
}

impl Crc32c {
    /// The reflected Castagnoli polynomial.
    const POLYNOMIAL: u32 = 0x82F6_3B78;

    /// Create a hasher with the standard initial value.
    pub const fn new() -> Self {
        Self { state: 0xFFFF_FFFF }
    }

    /// Feed bytes into the checksum.
    pub fn update(&mut self, bytes: &[u8]) {
        #[cfg(target_arch = "x86_64")]
        if bytes.len() >= 32 && std::is_x86_feature_detected!("sse4.2") {
            // SAFETY: SSE4.2 is available on this CPU.
            self.state = unsafe { update_sse42(self.state, bytes) };
            return;
        }
        self.update_portable(bytes);
    }

    fn update_portable(&mut self, bytes: &[u8]) {
        let mut state = self.state;
        for &byte in bytes {
            state = (state >> 8) ^ CRC_TABLE[((state ^ u32::from(byte)) & 0xFF) as usize];
        }
        self.state = state;
    }

    /// Finish and return the checksum.
    pub const fn finalize(self) -> u32 {
        self.state ^ 0xFFFF_FFFF
    }

    /// Compute the checksum of one slice.
    pub fn hash(bytes: &[u8]) -> u32 {
        let mut crc = Self::new();
        crc.update(bytes);
        crc.finalize()
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.2")]
unsafe fn update_sse42(state: u32, bytes: &[u8]) -> u32 {
    use std::arch::x86_64::{_mm_crc32_u8, _mm_crc32_u64};
    let mut crc = u64::from(state);
    let (words, remainder) = bytes.as_chunks::<8>();
    for word in words {
        crc = _mm_crc32_u64(crc, u64::from_le_bytes(*word));
    }
    let mut crc = crc as u32;
    for &byte in remainder {
        crc = _mm_crc32_u8(crc, byte);
    }
    crc
}

impl Default for Crc32c {
    fn default() -> Self {
        Self::new()
    }
}

/// A generated lookup table for the reflected CRC32C polynomial.
const CRC_TABLE: [u32; 256] = build_crc_table();

const fn build_crc_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ Crc32c::POLYNOMIAL
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

/// Identifies the layout and meaning of a record payload.
///
/// Any 16-bit value is a valid tag; this build only knows the constants
/// defined here. Use [`Tag::known`] to decide whether to decode or skip.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Tag(pub u16);

impl Tag {
    /// Terminal-wide live state.
    pub const TERMINAL: Self = Self(1);
    /// One live screen and its page sequence.
    pub const SCREEN: Self = Self(2);
    /// One complete logical terminal page.
    pub const PAGE: Self = Self(3);
    /// One screen's history manifest and page sequence.
    pub const HISTORY: Self = Self(4);
    /// Marker separating renderable state from history.
    pub const READY: Self = Self(5);
    /// Marker terminating the snapshot.
    pub const FINISH: Self = Self(6);
    /// Canonical unfinished stream input.
    pub const CONTINUATION: Self = Self(7);
    /// One screen's Kitty graphics storage.
    pub const KITTY_IMAGE_STORAGE: Self = Self(8);
    /// The pixels of one image or animation frame.
    pub const KITTY_IMAGE_PAYLOAD: Self = Self(9);
    /// Kitty placements pinned to the preceding history page.
    pub const KITTY_IMAGE_PAGE_PLACEMENTS: Self = Self(10);
    /// Registered drag source client ID, without any live gesture or data.
    pub const DRAG_SOURCE: Self = Self(11);

    /// True if this build decodes records with this tag.
    pub const fn known(self) -> bool {
        matches!(self.0, 1..=11)
    }

    /// The numeric wire value.
    pub const fn value(self) -> u16 {
        self.0
    }
}

/// The fixed framing that precedes every record payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    /// The record's tag, including unknown tags.
    pub tag: Tag,
    /// Number of payload bytes following the header.
    pub payload_len: u32,
    /// CRC32C over the encoded tag, payload length, and payload.
    pub crc32c: u32,
}

impl Header {
    /// Number of bytes in the fixed header.
    pub const LEN: usize = 10;

    /// Encode the fixed header into `out`.
    pub fn encode(self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.tag.0.to_le_bytes());
        out.extend_from_slice(&self.payload_len.to_le_bytes());
        out.extend_from_slice(&self.crc32c.to_le_bytes());
    }

    /// Decode one fixed header from a reader.
    pub fn decode(reader: &mut io::Reader<'_>) -> Result<Self> {
        Ok(Self {
            tag: Tag(reader.read_int::<u16>()?),
            payload_len: reader.read_int::<u32>()?,
            crc32c: reader.read_int::<u32>()?,
        })
    }
}

/// Reads one independently applicable history unit from a length-delimited
/// snapshot suffix. A page and its optional graphics placements stay together.
pub(crate) struct HistoryReader {
    remaining: usize,
    pending: Option<([u8; Header::LEN], Header)>,
}

impl HistoryReader {
    pub(crate) fn new(length: usize) -> Self {
        Self {
            remaining: length,
            pending: None,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.remaining == 0 && self.pending.is_none()
    }

    fn read_header(
        &mut self,
        source: &mut (impl std::io::Read + ?Sized),
    ) -> std::io::Result<([u8; Header::LEN], Header)> {
        if self.remaining < Header::LEN {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        let mut bytes = [0; Header::LEN];
        source.read_exact(&mut bytes)?;
        self.remaining -= Header::LEN;
        let header = Header::decode(&mut io::Reader::new(&bytes))
            .map_err(|_| std::io::ErrorKind::InvalidData)?;
        if header.payload_len as usize > self.remaining {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        Ok((bytes, header))
    }

    fn read_record(
        &mut self,
        source: &mut (impl std::io::Read + ?Sized),
        out: &mut Vec<u8>,
        (bytes, header): ([u8; Header::LEN], Header),
    ) -> std::io::Result<()> {
        out.extend_from_slice(&bytes);
        let start = out.len();
        let length = header.payload_len as usize;
        out.resize(start + length, 0);
        source.read_exact(&mut out[start..])?;
        self.remaining -= length;
        Ok(())
    }

    pub(crate) fn read_unit(
        &mut self,
        source: &mut (impl std::io::Read + ?Sized),
        out: &mut Vec<u8>,
    ) -> std::io::Result<()> {
        out.clear();
        let mut manifests = 0;
        loop {
            let record = match self.pending.take() {
                Some(record) => record,
                None => self.read_header(source)?,
            };
            let tag = record.1.tag;
            if tag == Tag::HISTORY {
                manifests += 1;
                if manifests > 2 || record.1.payload_len as usize != super::history::Header::LEN {
                    return Err(std::io::ErrorKind::InvalidData.into());
                }
            }
            self.read_record(source, out, record)?;
            if tag == Tag::PAGE && self.remaining != 0 {
                let following = self.read_header(source)?;
                if following.1.tag == Tag::KITTY_IMAGE_PAGE_PLACEMENTS {
                    self.read_record(source, out, following)?;
                } else {
                    self.pending = Some(following);
                }
            }
            if tag != Tag::HISTORY {
                return Ok(());
            }
        }
    }
}

/// Compute the CRC of one record from its tag, length, and payload.
fn checksum(tag: Tag, payload_len: u32, payload: &[u8]) -> u32 {
    let mut crc = Crc32c::new();
    crc.update(&tag.0.to_le_bytes());
    crc.update(&payload_len.to_le_bytes());
    crc.update(payload);
    crc.finalize()
}

/// A reader that yields complete, checksum-validated record payloads.
///
/// Call [`Reader::next_header`] to validate and consume one record, then
/// [`Reader::payload`] to borrow its payload. Unknown records are skipped
/// automatically.
pub struct Reader<'a> {
    io: io::Reader<'a>,
    payload: &'a [u8],
}

impl<'a> Reader<'a> {
    /// Create a record reader over a complete snapshot (after the envelope).
    pub const fn new(data: &'a [u8]) -> Self {
        Self {
            io: io::Reader::new(data),
            payload: &[],
        }
    }

    /// The current byte offset within the input.
    pub const fn position(&self) -> usize {
        self.io.position()
    }

    /// The complete source slice given to the reader.
    pub const fn source(&self) -> &'a [u8] {
        self.io.data()
    }

    /// The payload of the most recent record returned by
    /// [`Reader::next_header`].
    pub const fn payload(&self) -> &'a [u8] {
        self.payload
    }

    /// Read the next header whose tag this build knows, skipping unknown
    /// records after validating their CRC.
    pub fn next_header(&mut self) -> Result<Header> {
        loop {
            let header = Header::decode(&mut self.io)?;
            let payload = self.io.read_exact(header.payload_len as usize)?;
            if checksum(header.tag, header.payload_len, payload) != header.crc32c {
                return Err(Error::InvalidChecksum);
            }
            if header.tag.known() {
                self.payload = payload;
                return Ok(header);
            }
        }
    }
}

/// A writer that frames complete records into a destination buffer.
///
/// Only one payload is buffered at a time. Completed records append their
/// header and payload immediately.
pub struct Writer<'a> {
    destination: &'a mut Vec<u8>,
    scratch: Vec<u8>,
    active_tag: Option<Tag>,
}

impl<'a> Writer<'a> {
    /// Create a record writer that appends to `destination`.
    pub const fn new(destination: &'a mut Vec<u8>) -> Self {
        Self {
            destination,
            scratch: Vec::new(),
            active_tag: None,
        }
    }

    /// Return the destination for unframed snapshot bytes.
    pub fn writer(&mut self) -> &mut Vec<u8> {
        assert!(self.active_tag.is_none());
        self.destination
    }

    /// Begin one record and return its reusable payload buffer.
    pub fn begin(&mut self, tag: Tag) -> &mut Vec<u8> {
        assert!(self.active_tag.is_none());
        assert!(self.scratch.is_empty());
        self.active_tag = Some(tag);
        &mut self.scratch
    }

    /// Finish and append the active record's header and payload.
    pub fn finish(&mut self) -> Result<()> {
        let tag = self.active_tag.expect("no active record");
        self.active_tag = None;
        let payload = std::mem::take(&mut self.scratch);
        let Ok(len) = u32::try_from(payload.len()) else {
            self.scratch = payload;
            return Err(Error::PayloadTooLarge);
        };
        let header = Header {
            tag,
            payload_len: len,
            crc32c: checksum(tag, len, &payload),
        };
        header.encode(self.destination);
        self.destination.extend_from_slice(&payload);
        self.scratch = payload;
        self.scratch.clear();
        Ok(())
    }

    /// Discard the active record without emitting any bytes.
    pub fn cancel(&mut self) {
        self.scratch.clear();
        self.active_tag = None;
    }
}

/// Test helper that appends one complete record with any raw tag.
pub fn test_write_raw(out: &mut Vec<u8>, tag: u16, payload: &[u8]) -> Result<()> {
    let len = u32::try_from(payload.len()).map_err(|_| Error::PayloadTooLarge)?;
    let tag = Tag(tag);
    Header {
        tag,
        payload_len: len,
        crc32c: checksum(tag, len, payload),
    }
    .encode(out);
    out.extend_from_slice(payload);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::snapshot::fixture;

    #[test]
    fn incremental_crc_matches_portable_for_unaligned_payloads_and_tails() {
        let bytes: Vec<_> = (0..=255u8).collect();
        for len in 0..=255 {
            let mut crc = Crc32c::new();
            let mut reference = Crc32c::new();
            for slice in [&bytes[..6], &bytes[1..1 + len]] {
                crc.update(slice);
                reference.update_portable(slice);
            }
            assert_eq!(crc.finalize(), reference.finalize());
        }
    }

    #[test]
    fn golden_page_record_header_and_checksum() {
        let page_header = fixture::parse(concat!(
            "50 00 18 00 00 00 00 00 ",
            "00 00 00 00 00 00 00 00 ",
            "00 00 00 00 00 00 00 00"
        ));
        let tag = Tag::PAGE;
        let len = page_header.len() as u32;
        assert_eq!(0x7178_441b, checksum(tag, len, &page_header));

        let header = Header {
            tag,
            payload_len: len,
            crc32c: 0x7178_441b,
        };
        let mut out = Vec::new();
        header.encode(&mut out);
        let reference = fixture::parse(include_str!("testdata/record-page-header-v1.hex"));
        fixture::expect_equal("record-page-header-v1.hex", &reference, &out);

        let mut reader = io::Reader::new(&reference);
        assert_eq!(header, Header::decode(&mut reader).unwrap());
    }

    #[test]
    fn headers_decode_unknown_tags() {
        for tag in [0u16, 12, u16::MAX] {
            let mut buf = [0u8; Header::LEN];
            buf[0..2].copy_from_slice(&tag.to_le_bytes());
            let mut reader = io::Reader::new(&buf);
            let header = Header::decode(&mut reader).unwrap();
            assert_eq!(tag, header.tag.value());
            assert!(!header.tag.known());
        }
    }

    #[test]
    fn record_reader_skips_unknown_records() {
        let mut encoded = Vec::new();
        test_write_raw(&mut encoded, 0, b"").unwrap();
        test_write_raw(&mut encoded, 0x7fff, b"unknown payload").unwrap();
        test_write_raw(&mut encoded, Tag::PAGE.value(), b"page").unwrap();

        let mut reader = Reader::new(&encoded);
        assert_eq!(Tag::PAGE, reader.next_header().unwrap().tag);
        assert_eq!(b"page", reader.payload());
    }

    #[test]
    fn record_reader_rejects_a_corrupted_unknown_record() {
        let mut encoded = Vec::new();
        test_write_raw(&mut encoded, 0x7fff, b"unknown payload").unwrap();
        test_write_raw(&mut encoded, Tag::PAGE.value(), b"page").unwrap();
        encoded[Header::LEN] ^= 1;

        let mut reader = Reader::new(&encoded);
        assert_eq!(Err(Error::InvalidChecksum), reader.next_header());
    }

    #[test]
    fn reject_every_header_truncation() {
        let fixture = fixture::parse(include_str!("testdata/record-page-header-v1.hex"));
        for len in 0..Header::LEN {
            let mut reader = io::Reader::new(&fixture[..len]);
            assert_eq!(Err(Error::EndOfStream), Header::decode(&mut reader));
        }
    }

    #[test]
    fn record_reader_verifies_exhaustion_and_checksum() {
        let payload = b"snapshot payload";
        let mut encoded = Vec::new();
        test_write_raw(&mut encoded, Tag::PAGE.value(), payload).unwrap();
        encoded.extend_from_slice(b"next");

        let mut reader = Reader::new(&encoded);
        assert_eq!(Tag::PAGE, reader.next_header().unwrap().tag);
        assert_eq!(payload, reader.payload());
        assert_eq!(&b"next"[..], reader.io.read_exact(4).unwrap());
    }

    #[test]
    fn record_reader_rejects_remaining_bytes_and_invalid_checksum() {
        // Framing validates the CRC before exposing a payload, so the
        // remaining-bytes half of this upstream test is enforced by payload
        // decoders in this port (see the PAGE tests). The checksum half still
        // runs here.
        let payload = b"payload";
        let header = Header {
            tag: Tag::PAGE,
            payload_len: payload.len() as u32,
            crc32c: 0,
        };
        let mut encoded = Vec::new();
        header.encode(&mut encoded);
        encoded.extend_from_slice(payload);

        let mut reader = Reader::new(&encoded);
        assert_eq!(Err(Error::InvalidChecksum), reader.next_header());
    }

    #[test]
    fn payload_limit_does_not_consume_the_next_record() {
        let payload = b"ab";
        let mut encoded = Vec::new();
        test_write_raw(&mut encoded, Tag::PAGE.value(), payload).unwrap();
        encoded.extend_from_slice(b"next");

        let mut reader = Reader::new(&encoded);
        assert_eq!(Tag::PAGE, reader.next_header().unwrap().tag);
        assert_eq!(payload, reader.payload());
        assert_eq!(&b"next"[..], reader.io.read_exact(4).unwrap());
    }

    #[test]
    fn record_writer_buffers_a_payload_and_appends_framing() {
        let mut destination = b"prefix".to_vec();
        let mut stream = Writer::new(&mut destination);
        stream.begin(Tag::PAGE).extend_from_slice(b"payload");
        stream.finish().unwrap();
        drop(stream);

        assert_eq!(b"prefix", &destination[0..6]);
        let mut reader = Reader::new(&destination[6..]);
        let header = reader.next_header().unwrap();
        assert_eq!(Tag::PAGE, header.tag);
        assert_eq!(7, header.payload_len);
        assert_eq!(b"payload", reader.payload());
    }

    #[test]
    fn record_writer_cancel_preserves_preceding_bytes() {
        let mut destination = b"prefix".to_vec();
        let mut stream = Writer::new(&mut destination);
        stream.begin(Tag::PAGE).extend_from_slice(b"partial");
        stream.cancel();
        assert_eq!(b"prefix", &stream.writer()[..]);

        stream.begin(Tag::PAGE).extend_from_slice(b"next");
        stream.finish().unwrap();
        drop(stream);

        let mut reader = Reader::new(&destination[6..]);
        assert_eq!(Tag::PAGE, reader.next_header().unwrap().tag);
        assert_eq!(b"next", reader.payload());
    }

    #[test]
    fn record_writer_clears_active_state_after_finish() {
        let mut destination = Vec::new();
        let mut stream = Writer::new(&mut destination);
        stream.begin(Tag::PAGE).push(0);
        stream.finish().unwrap();
        assert!(stream.active_tag.is_none());
        assert!(stream.scratch.is_empty());
    }
}
