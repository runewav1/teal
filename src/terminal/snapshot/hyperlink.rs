//! Snapshot hyperlink entry encoding.
//!
//! This is a port of `src/terminal/snapshot/hyperlink.zig`.
//!
//! Each entry contains a URI and either an implicit numeric ID or an explicit
//! byte-string ID. URIs and explicit IDs are non-empty arbitrary byte strings
//! with a `u32` length prefix.
//!
//! | Kind | Layout                                                        |
//! | ---: | :------------------------------------------------------------ |
//! |    1 | `u8` kind, `u32` ID, `u32` URI len, URI bytes                 |
//! |    2 | `u8` kind, `u32` ID len, ID bytes, `u32` URI len, URI bytes   |

use super::io;
use super::{Error, Result};
use crate::terminal::hyperlink::{Hyperlink, HyperlinkId, Id};
use crate::terminal::page::Page;

const KIND_IMPLICIT: u8 = 1;
const KIND_EXPLICIT: u8 = 2;

/// Encode one hyperlink entry.
pub fn encode(value: &Hyperlink, out: &mut Vec<u8>) -> Result<()> {
    if value.uri.is_empty() {
        return Err(Error::InvalidUri);
    }
    if value.uri.len() > u32::MAX as usize {
        return Err(Error::StringTooLong);
    }

    match &value.id {
        HyperlinkId::Implicit(id) => {
            out.push(KIND_IMPLICIT);
            io::write_int(out, *id);
            io::write_int(out, value.uri.len() as u32);
            out.extend_from_slice(&value.uri);
        }
        HyperlinkId::Explicit(id) => {
            if id.is_empty() {
                return Err(Error::InvalidExplicitId);
            }
            if id.len() > u32::MAX as usize {
                return Err(Error::StringTooLong);
            }
            out.push(KIND_EXPLICIT);
            io::write_int(out, id.len() as u32);
            out.extend_from_slice(id);
            io::write_int(out, value.uri.len() as u32);
            out.extend_from_slice(&value.uri);
        }
    }
    Ok(())
}

/// Decode one allocator-owned hyperlink entry.
pub fn decode(reader: &mut io::Reader<'_>) -> Result<Hyperlink> {
    let kind = reader.read_u8()?;
    match kind {
        KIND_IMPLICIT => {
            let id = reader.read_int::<u32>()?;
            let uri_len = reader.read_int::<u32>()? as usize;
            if uri_len == 0 {
                return Err(Error::InvalidUri);
            }
            let uri = reader.read_exact(uri_len)?.to_vec();
            Ok(Hyperlink {
                id: HyperlinkId::Implicit(id),
                uri,
            })
        }
        KIND_EXPLICIT => {
            let id_len = reader.read_int::<u32>()? as usize;
            if id_len == 0 {
                return Err(Error::InvalidExplicitId);
            }
            let id = reader.read_exact(id_len)?.to_vec();
            let uri_len = reader.read_int::<u32>()? as usize;
            if uri_len == 0 {
                return Err(Error::InvalidUri);
            }
            let uri = reader.read_exact(uri_len)?.to_vec();
            Ok(Hyperlink {
                id: HyperlinkId::Explicit(id),
                uri,
            })
        }
        _ => Err(Error::InvalidKind),
    }
}

/// Decode one hyperlink directly into page-owned storage.
///
/// Returns the native ID assigned by the destination page, or zero when the
/// encoded value cannot be represented.
pub fn decode_page(page: &mut Page, reader: &mut io::Reader<'_>) -> Result<Id> {
    let kind = reader.read_u8()?;
    let link = match kind {
        KIND_IMPLICIT => {
            let id = reader.read_int::<u32>()?;
            let uri_len = reader.read_int::<u32>()? as usize;
            if uri_len == 0 {
                return Ok(0);
            }
            let uri = reader.read_exact(uri_len)?.to_vec();
            Hyperlink {
                id: HyperlinkId::Implicit(id),
                uri,
            }
        }
        KIND_EXPLICIT => {
            let id_len = reader.read_int::<u32>()? as usize;
            if id_len == 0 {
                let uri_len = reader.read_int::<u32>()? as usize;
                reader.discard(uri_len)?;
                return Ok(0);
            }
            let id = reader.read_exact(id_len)?.to_vec();
            let uri_len = reader.read_int::<u32>()? as usize;
            if uri_len == 0 {
                return Ok(0);
            }
            let uri = reader.read_exact(uri_len)?.to_vec();
            Hyperlink {
                id: HyperlinkId::Explicit(id),
                uri,
            }
        }
        _ => return Err(Error::InvalidKind),
    };

    // Capacity failures degrade only this optional hyperlink. `insert_hyperlink`
    // frees any partial string allocations itself.
    Ok(page.insert_hyperlink(&link).unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::page::Page;
    use crate::terminal::snapshot::fixture;

    fn implicit_fixture() -> Vec<u8> {
        fixture::parse(include_str!("testdata/hyperlink-implicit-v1.hex"))
    }

    fn explicit_fixture() -> Vec<u8> {
        fixture::parse(include_str!("testdata/hyperlink-explicit-v1.hex"))
    }

    #[test]
    fn golden_implicit_encoding() {
        let value = Hyperlink {
            id: HyperlinkId::Implicit(0x0102_0304),
            uri: b"uri".to_vec(),
        };
        let mut buf = Vec::new();
        encode(&value, &mut buf).unwrap();
        let reference = implicit_fixture();
        fixture::expect_equal("hyperlink-implicit-v1.hex", &reference, &buf);

        let mut reader = io::Reader::new(&reference);
        assert_eq!(value, decode(&mut reader).unwrap());
    }

    #[test]
    fn golden_explicit_encoding() {
        let value = Hyperlink {
            id: HyperlinkId::Explicit(b"id".to_vec()),
            uri: b"uri".to_vec(),
        };
        let mut buf = Vec::new();
        encode(&value, &mut buf).unwrap();
        let reference = explicit_fixture();
        fixture::expect_equal("hyperlink-explicit-v1.hex", &reference, &buf);

        let mut reader = io::Reader::new(&reference);
        assert_eq!(value, decode(&mut reader).unwrap());
    }

    #[test]
    fn encode_rejects_invalid_strings_before_writing() {
        let cases = [
            (
                Hyperlink {
                    id: HyperlinkId::Implicit(1),
                    uri: Vec::new(),
                },
                Error::InvalidUri,
            ),
            (
                Hyperlink {
                    id: HyperlinkId::Explicit(Vec::new()),
                    uri: b"uri".to_vec(),
                },
                Error::InvalidExplicitId,
            ),
            (
                Hyperlink {
                    id: HyperlinkId::Explicit(b"id".to_vec()),
                    uri: Vec::new(),
                },
                Error::InvalidUri,
            ),
        ];

        for (value, expected) in cases {
            let mut encoded = Vec::new();
            assert_eq!(Err(expected), encode(&value, &mut encoded));
            assert!(encoded.is_empty());
        }
    }

    #[test]
    fn decode_rejects_empty_strings() {
        let cases = [
            (
                &b"\x01\x04\x03\x02\x01\x00\x00\x00\x00"[..],
                Error::InvalidUri,
            ),
            (&b"\x02\x00\x00\x00\x00"[..], Error::InvalidExplicitId),
            (
                &b"\x02\x02\x00\x00\x00id\x00\x00\x00\x00"[..],
                Error::InvalidUri,
            ),
        ];

        for (fixture, expected) in cases {
            let mut reader = io::Reader::new(fixture);
            assert_eq!(Err(expected), decode(&mut reader));
        }
    }

    #[test]
    fn decode_page_ignores_empty_strings() {
        let fixtures: [&[u8]; 3] = [
            b"\x01\x04\x03\x02\x01\x00\x00\x00\x00",
            b"\x02\x00\x00\x00\x00\x03\x00\x00\x00uri",
            b"\x02\x02\x00\x00\x00id\x00\x00\x00\x00",
        ];

        for fixture in fixtures {
            let mut page = Page::init(crate::terminal::page::Capacity {
                cols: 1,
                rows: 1,
                styles: 0,
                hyperlink_bytes: 512,
                hyperlink_cells: 16,
                grapheme_bytes: 0,
                string_bytes: 16,
            })
            .unwrap();

            let mut reader = io::Reader::new(fixture);
            assert_eq!(0, decode_page(&mut page, &mut reader).unwrap());
            assert_eq!(0, page.hyperlink_count());
            assert!(reader.read_u8().is_err());
            page.deinit();
        }
    }

    #[test]
    fn decode_rejects_invalid_kinds() {
        for kind in [0u8, 3, u8::MAX] {
            let fixture = [kind];
            let mut reader = io::Reader::new(&fixture);
            assert_eq!(Err(Error::InvalidKind), decode(&mut reader));
        }
    }

    #[test]
    fn reject_every_truncation() {
        for fixture in [implicit_fixture(), explicit_fixture()] {
            for len in 0..fixture.len() {
                let mut reader = io::Reader::new(&fixture[..len]);
                assert_eq!(Err(Error::EndOfStream), decode(&mut reader));
            }
        }
    }
}
