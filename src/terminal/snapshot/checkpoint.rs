//! READY and FINISH snapshot marker records.
//!
//! This is a port of `src/terminal/snapshot/checkpoint.zig`.
//!
//! Both markers have empty payloads, independently framed and protected by the
//! same CRC32C as every other record.

use super::record::{self, Tag};
use super::{Error, Result};

/// Selects one of the two marker positions in a snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Separates renderable state from history.
    Ready,
    /// Terminates the snapshot.
    Finish,
}

impl Kind {
    const fn tag(self) -> Tag {
        match self {
            Self::Ready => Tag::READY,
            Self::Finish => Tag::FINISH,
        }
    }
}

/// Append one empty marker record.
pub fn encode(kind: Kind, stream: &mut record::Writer<'_>) -> Result<()> {
    let _ = stream.begin(kind.tag());
    stream.finish()
}

/// Decode one marker record and require its payload to be empty.
pub fn decode(kind: Kind, header: record::Header, payload: &[u8]) -> Result<()> {
    if header.tag != kind.tag() {
        return Err(Error::UnexpectedRecordTag);
    }
    if !payload.is_empty() {
        return Err(Error::PayloadNotExhausted);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::snapshot::fixture;

    fn ready_fixture() -> Vec<u8> {
        fixture::parse(include_str!("testdata/checkpoint-ready-v1.hex"))
    }

    #[test]
    fn ready_golden_encoding() {
        let mut snapshot = b"abc".to_vec();
        let mut stream = record::Writer::new(&mut snapshot);
        encode(Kind::Ready, &mut stream).unwrap();
        drop(stream);

        let reference = ready_fixture();
        fixture::expect_equal("checkpoint-ready-v1.hex", &reference, &snapshot);

        let mut reader = record::Reader::new(&reference[3..]);
        let header = reader.next_header().unwrap();
        decode(Kind::Ready, header, reader.payload()).unwrap();
    }

    #[test]
    fn ready_and_finish_are_empty_marker_records() {
        let mut snapshot = b"prefix".to_vec();
        let mut stream = record::Writer::new(&mut snapshot);
        let ready_offset = stream.writer().len();
        encode(Kind::Ready, &mut stream).unwrap();
        let finish_offset = stream.writer().len();
        encode(Kind::Finish, &mut stream).unwrap();
        drop(stream);

        assert_eq!(record::Header::LEN, finish_offset - ready_offset);
        assert_eq!(record::Header::LEN, snapshot.len() - finish_offset);

        let mut reader = record::Reader::new(&snapshot[6..]);
        let header = reader.next_header().unwrap();
        decode(Kind::Ready, header, reader.payload()).unwrap();
        let finish = reader.next_header().unwrap();
        decode(Kind::Finish, finish, reader.payload()).unwrap();
    }

    #[test]
    fn checkpoint_rejects_wrong_tags_and_nonempty_payloads() {
        let mut snapshot = Vec::new();
        let mut stream = record::Writer::new(&mut snapshot);
        encode(Kind::Ready, &mut stream).unwrap();
        drop(stream);

        let mut reader = record::Reader::new(&snapshot);
        let header = reader.next_header().unwrap();
        assert_eq!(
            Err(Error::UnexpectedRecordTag),
            decode(Kind::Finish, header, reader.payload())
        );

        let mut invalid = Vec::new();
        let mut stream = record::Writer::new(&mut invalid);
        stream.begin(Tag::READY).push(0);
        stream.finish().unwrap();
        drop(stream);

        let mut reader = record::Reader::new(&invalid);
        let header = reader.next_header().unwrap();
        assert_eq!(
            Err(Error::PayloadNotExhausted),
            decode(Kind::Ready, header, reader.payload())
        );
    }

    #[test]
    fn finish_leaves_continuation_bytes_unread() {
        let mut finished = Vec::new();
        let mut stream = record::Writer::new(&mut finished);
        encode(Kind::Finish, &mut stream).unwrap();
        stream.writer().push(0);
        drop(stream);

        let mut reader = record::Reader::new(&finished);
        let header = reader.next_header().unwrap();
        decode(Kind::Finish, header, reader.payload()).unwrap();
        assert_eq!(1, finished.len() - reader.position());
    }
}
