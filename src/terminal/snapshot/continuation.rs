//! CONTINUATION record codec.
//!
//! This is a port of `src/terminal/snapshot/continuation.zig`.
//!
//! The payload is the minimal canonical bytes needed to take a VT stream from
//! ground state to its unfinished state at the snapshot cut. An empty payload
//! explicitly represents ground.

use super::record::{self, Tag};
use super::{Error, Result};
use crate::terminal::stream_continuation;

/// A continuation value: either ground state or canonical replay bytes.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Value {
    /// Neither the VT parser nor the UTF-8 decoder has unfinished state.
    #[default]
    Ground,

    /// Canonical replay-safe stream bytes. Empty is equivalent to ground.
    Bytes(Vec<u8>),
}

impl Value {
    /// The replay bytes, or an empty slice for ground.
    pub fn bytes(&self) -> &[u8] {
        match self {
            Self::Ground => &[],
            Self::Bytes(bytes) => bytes,
        }
    }

    /// True when this value represents no unfinished state.
    pub fn is_ground(&self) -> bool {
        self.bytes().is_empty()
    }
}

const fn map_validate_error(err: stream_continuation::ValidateError) -> Error {
    match err {
        stream_continuation::ValidateError::NoPendingState => Error::NoPendingState,
        stream_continuation::ValidateError::ReplayWouldCommit => Error::ReplayWouldCommit,
        stream_continuation::ValidateError::NonCanonicalContinuation => {
            Error::NonCanonicalContinuation
        }
    }
}

/// Validate a continuation before any snapshot bytes are emitted.
pub fn validate(value: &Value) -> Result<()> {
    let bytes = value.bytes();
    if bytes.len() > u32::MAX as usize {
        return Err(Error::PayloadTooLarge);
    }
    stream_continuation::validate(bytes).map_err(map_validate_error)
}

/// Encode one complete CONTINUATION record.
pub fn encode(value: &Value, stream: &mut record::Writer<'_>) -> Result<()> {
    validate(value)?;
    stream
        .begin(Tag::CONTINUATION)
        .extend_from_slice(value.bytes());
    stream.finish()
}

/// Decode and validate one CONTINUATION record.
pub fn decode(
    reader: &mut record::Reader<'_>,
    record_header: record::Header,
    max_bytes: usize,
) -> Result<Value> {
    if record_header.tag != Tag::CONTINUATION {
        return Err(Error::UnexpectedRecordTag);
    }
    let payload = reader.payload();
    if payload.len() > max_bytes {
        return Err(Error::ContinuationLimitExceeded);
    }
    if payload.is_empty() {
        return Ok(Value::Ground);
    }
    stream_continuation::validate(payload).map_err(map_validate_error)?;
    Ok(Value::Bytes(payload.to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::snapshot::fixture;

    fn golden_ground() -> Vec<u8> {
        fixture::parse(include_str!("testdata/continuation-ground-v1.hex"))
    }

    fn golden_utf8() -> Vec<u8> {
        fixture::parse(include_str!("testdata/continuation-utf8-v1.hex"))
    }

    fn golden_esc() -> Vec<u8> {
        fixture::parse(include_str!("testdata/continuation-esc-v1.hex"))
    }

    fn golden_csi() -> Vec<u8> {
        fixture::parse(include_str!("testdata/continuation-csi-v1.hex"))
    }

    fn golden_osc() -> Vec<u8> {
        fixture::parse(include_str!("testdata/continuation-osc-v1.hex"))
    }

    fn golden_dcs() -> Vec<u8> {
        fixture::parse(include_str!("testdata/continuation-dcs-v1.hex"))
    }

    fn golden_apc() -> Vec<u8> {
        fixture::parse(include_str!("testdata/continuation-apc-v1.hex"))
    }

    #[test]
    fn continuation_golden_records() {
        let values = [
            ("continuation-ground-v1.hex", Value::Ground, golden_ground()),
            (
                "continuation-utf8-v1.hex",
                Value::Bytes(b"\xF0\x9F\x98".to_vec()),
                golden_utf8(),
            ),
            (
                "continuation-esc-v1.hex",
                Value::Bytes(b"\x1b".to_vec()),
                golden_esc(),
            ),
            (
                "continuation-csi-v1.hex",
                Value::Bytes(b"\x1b[31".to_vec()),
                golden_csi(),
            ),
            (
                "continuation-osc-v1.hex",
                Value::Bytes(b"\x1b]2;title".to_vec()),
                golden_osc(),
            ),
            (
                "continuation-dcs-v1.hex",
                Value::Bytes(b"\x1bPqdata".to_vec()),
                golden_dcs(),
            ),
            (
                "continuation-apc-v1.hex",
                Value::Bytes(b"\x1b_Gdata".to_vec()),
                golden_apc(),
            ),
        ];

        for (path, value, expected) in values {
            let mut encoded = Vec::new();
            let mut stream = record::Writer::new(&mut encoded);
            encode(&value, &mut stream).unwrap();
            drop(stream);
            fixture::expect_equal(path, &expected, &encoded);
        }
    }

    #[test]
    fn continuation_validates_supported_unfinished_states() {
        for bytes in [
            &b"\x1b"[..],
            b"\x1b[31",
            b"\x1b]2;title",
            b"\x1b]2;title\x1b",
            b"\x1bPqdata",
            b"\x1b_Gdata",
            b"\x1b_Gdata\x1b",
            b"\xF0\x9F\x98",
        ] {
            validate(&Value::Bytes(bytes.to_vec())).unwrap();
        }
    }

    #[test]
    fn empty_continuation_bytes_encode_and_decode_as_ground() {
        validate(&Value::Bytes(Vec::new())).unwrap();
        let mut encoded = Vec::new();
        let mut stream = record::Writer::new(&mut encoded);
        encode(&Value::Bytes(Vec::new()), &mut stream).unwrap();
        drop(stream);
        assert_eq!(golden_ground(), encoded);

        let mut reader = record::Reader::new(&encoded);
        let header = reader.next_header().unwrap();
        assert_eq!(Value::Ground, decode(&mut reader, header, 0).unwrap());
    }

    #[test]
    fn continuation_rejects_invalid_semantic_shapes() {
        assert_eq!(
            Err(Error::NoPendingState),
            validate(&Value::Bytes(b"\x1b[31m".to_vec()))
        );
        assert_eq!(
            Err(Error::ReplayWouldCommit),
            validate(&Value::Bytes(b"\x1b[31\x07".to_vec()))
        );
        assert_eq!(
            Err(Error::NonCanonicalContinuation),
            validate(&Value::Bytes(b"prefix\x1b[31".to_vec()))
        );
        assert_eq!(
            Err(Error::NonCanonicalContinuation),
            validate(&Value::Bytes(b"\x1b[31\x1b[4".to_vec()))
        );
    }

    #[test]
    fn continuation_record_round_trip_and_cap() {
        for value in [
            Value::Ground,
            Value::Bytes(b"\x1b[31".to_vec()),
            Value::Bytes(b"\xF0\x9F".to_vec()),
        ] {
            let mut encoded = Vec::new();
            let mut stream = record::Writer::new(&mut encoded);
            encode(&value, &mut stream).unwrap();
            drop(stream);

            let mut reader = record::Reader::new(&encoded);
            let header = reader.next_header().unwrap();
            let decoded = decode(&mut reader, header, 1024).unwrap();
            match value {
                Value::Ground => assert_eq!(Value::Ground, decoded),
                Value::Bytes(expected) => assert_eq!(Value::Bytes(expected), decoded),
            }
        }

        let mut encoded = Vec::new();
        let mut stream = record::Writer::new(&mut encoded);
        encode(&Value::Bytes(b"\x1b[31".to_vec()), &mut stream).unwrap();
        drop(stream);
        let mut reader = record::Reader::new(&encoded);
        let header = reader.next_header().unwrap();
        assert_eq!(
            Err(Error::ContinuationLimitExceeded),
            decode(&mut reader, header, 3)
        );
        // Framing validation consumes the complete record before the payload
        // limit is checked, so the reader is positioned at its end.
        assert_eq!(encoded.len(), reader.position());
    }

    #[test]
    fn continuation_record_rejects_truncation_checksum_and_tag() {
        let csi = golden_csi();
        for len in 0..csi.len() {
            let mut reader = record::Reader::new(&csi[..len]);
            assert!(reader.next_header().is_err());
        }

        let mut invalid_checksum = csi;
        invalid_checksum[6] ^= 1;
        let mut reader = record::Reader::new(&invalid_checksum);
        assert_eq!(Err(Error::InvalidChecksum), reader.next_header());

        let mut wrong_tag = Vec::new();
        record::test_write_raw(&mut wrong_tag, Tag::READY.value(), b"").unwrap();
        let mut reader = record::Reader::new(&wrong_tag);
        let header = reader.next_header().unwrap();
        assert_eq!(
            Err(Error::UnexpectedRecordTag),
            decode(&mut reader, header, 1024)
        );
    }
}
