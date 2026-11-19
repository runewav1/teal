//! Kitty clipboard protocol (OSC 5522) write transactions: the
//! stateful accumulation of wdata chunks and walias aliases until the
//! commit packet arrives. See `clipboard` for the protocol overview.
//!
//! This is a port of `src/terminal/kitty/clipboard_write.zig`.
//!
//! # Divergence from Ghostty
//!
//! - [`WriteState`] owns its spool, entries, and aliases. Zig uses an arena
//!   allocator plus array lists tied to an allocator; this port drops the
//!   allocator parameters and releases memory on drop.
//! - The scalar streaming decoder from `src/simd/base64.zig` is provided by
//!   [`super::clipboard_command::base64`].
//! - The `log.warn` calls for exceeding the MIME or alias limit are omitted;
//!   the protocol behavior (ignore the excess) is unchanged.
//! - [`Committed`] borrows the state for its lifetime; Zig's `Committed.deinit`
//!   is unnecessary because the contents `Vec` frees itself.

use crate::terminal::clipboard::{Content, Location};
use crate::terminal::osc::parsers::kitty_clipboard_protocol::Operation;

use super::clipboard_command::base64::Streaming;
use super::clipboard_command::{MAX_MIME_LEN, Metadata, Payload};

/// Default maximum total decoded bytes accumulated by one write
/// transaction. Embedders can override this per-transaction via
/// [`Options`] (Ghostty exposes it as the `clipboard-write-limit-bytes`
/// configuration).
pub const MAX_WRITE_SIZE: usize = 64 * 1024 * 1024;

/// Maximum MIME types and aliases per write transaction.
pub const MAX_WRITE_MIMES: usize = 64;
pub const MAX_WRITE_ALIASES: usize = 64;

/// The error from a write transaction operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteError {
    /// The transaction exceeds [`Options::max_size`]. The caller must fail
    /// the whole transaction with EFBIG and abort it.
    TooLarge,

    /// The payload stream is not valid base64, or aliases are not valid
    /// UTF-8. The caller must fail the whole transaction with EINVAL and
    /// abort it.
    Invalid,
}

/// Options for a write transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    /// Maximum total decoded bytes accumulated by the transaction.
    pub max_size: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            max_size: MAX_WRITE_SIZE,
        }
    }
}

/// The state of one in-flight write transaction: a single `type=write`
/// plus all the `wdata` chunks and `walias` aliases until completion
/// or error.
#[derive(Debug)]
pub struct WriteState {
    loc: Location,
    id: String,
    pw: String,
    name: String,
    spool: Vec<u8>,
    entries: Vec<Entry>,
    aliases: Vec<Alias>,

    /// Maximum total decoded bytes this transaction will accumulate.
    /// Captured at init so a change to the configured limit doesn't
    /// apply to a transaction already in flight.
    max_size: usize,

    /// Index into entries currently receiving data.
    current: Option<usize>,

    /// Decodes the concatenated payload stream of the entry currently
    /// receiving data. Per the spec's "Encoding of payloads" section,
    /// individual wdata packet payloads split one base64 stream at
    /// arbitrary boundaries; only the concatenation per MIME type must
    /// be valid, correctly padded base64.
    decoder: Streaming,
}

#[derive(Debug)]
struct Entry {
    /// Owned by the transaction.
    mime: String,
    start: usize,
    len: usize,
}

#[derive(Debug)]
struct Alias {
    /// Owned by the transaction.
    alias: String,

    /// The target is stored inline rather than in the transaction's owned
    /// strings because it can be overwritten by any number of walias
    /// packets; this keeps repeated updates from growing memory.
    target_buf: [u8; MAX_MIME_LEN],
    target_len: usize,
}

impl Alias {
    fn target(&self) -> &[u8] {
        &self.target_buf[..self.target_len]
    }

    fn set_target(&mut self, value: &[u8]) {
        debug_assert!(value.len() <= MAX_MIME_LEN);
        self.target_buf[..value.len()].copy_from_slice(value);
        self.target_len = value.len();
    }
}

impl WriteState {
    /// Begin a transaction from a type=write packet.
    pub fn new(meta: &Metadata, opts: Options) -> Self {
        debug_assert_eq!(meta.op, Operation::Write);
        Self {
            loc: meta.loc,
            id: meta.id.clone(),
            pw: meta.pw.clone(),
            name: meta.name.clone(),
            spool: Vec::new(),
            entries: Vec::new(),
            aliases: Vec::new(),
            max_size: opts.max_size,
            current: None,
            decoder: Streaming::default(),
        }
    }

    /// Accumulate one wdata chunk carrying data for `meta.mime` (which
    /// must be non-empty; an empty mime is a commit, not data).
    ///
    /// Returns [`WriteError::TooLarge`] when the transaction exceeds
    /// `max_size` and [`WriteError::Invalid`] when the payload stream is not
    /// valid base64. The caller must fail the whole transaction with EFBIG
    /// or EINVAL respectively and abort it, as required by the protocol.
    pub fn data(&mut self, meta: &Metadata, payload: &[u8]) -> Result<(), WriteError> {
        debug_assert_eq!(meta.op, Operation::Wdata);
        debug_assert!(!meta.mime.is_empty());

        // Switch the receiving entry if this chunk is for a different
        // MIME type than the last one.
        'entry: {
            if let Some(idx) = self.current {
                if self.entries[idx].mime == meta.mime {
                    break 'entry;
                }

                // Finalize the previous region. Its concatenated
                // stream must have ended on a complete base64 group,
                // otherwise the data was not correctly padded.
                self.finish_current()?;
                let entry = &mut self.entries[idx];
                entry.len = self.spool.len() - entry.start;
            }

            // Re-using an earlier MIME type starts a fresh region,
            // overwriting the previous mapping.
            if let Some(idx) = self
                .entries
                .iter()
                .position(|entry| entry.mime == meta.mime)
            {
                let start = self.spool.len();
                let entry = &mut self.entries[idx];
                entry.start = start;
                entry.len = 0;
                self.current = Some(idx);
                break 'entry;
            }

            if self.entries.len() >= MAX_WRITE_MIMES {
                self.current = None;
                return Ok(());
            }

            let start = self.spool.len();
            self.entries.push(Entry {
                mime: meta.mime.clone(),
                start,
                len: 0,
            });
            self.current = Some(self.entries.len() - 1);
        }

        // The payloads for one MIME region concatenate into a single
        // strict base64 stream, decoded directly into the spool. Invalid
        // data aborts the transaction; per the spec it must not be
        // silently discarded "since that turns corrupted data into
        // apparently valid data".
        let decoded = self
            .decoder
            .feed(payload)
            .map_err(|_| WriteError::Invalid)?;

        // The limit covers all decoded data in the transaction. Going
        // over it aborts the entire write; partial clipboard contents
        // must never reach the embedder.
        let remaining = self.max_size.saturating_sub(self.spool.len());
        if decoded.len() > remaining {
            return Err(WriteError::TooLarge);
        }
        self.spool.extend_from_slice(&decoded);

        Ok(())
    }

    /// Finish the decode stream of the entry currently receiving data.
    /// Returns [`WriteError::Invalid`] when the stream ends mid-group, i.e.
    /// the concatenated payload was not correctly padded.
    fn finish_current(&mut self) -> Result<(), WriteError> {
        self.decoder.finish().map_err(|_| WriteError::Invalid)
    }

    /// Register aliases from a walias packet: `meta.mime` is the target
    /// (the type that carries data) and the payload is a base64-encoded,
    /// whitespace-separated list of aliases. Returns [`WriteError::Invalid`]
    /// for an undecodable payload, which aborts the transaction with EINVAL.
    pub fn alias(&mut self, meta: &Metadata, payload: &[u8]) -> Result<(), WriteError> {
        debug_assert_eq!(meta.op, Operation::Walias);
        debug_assert!(!meta.mime.is_empty());

        let decoded = Payload::new(payload).map_err(|_| WriteError::Invalid)?;
        if !decoded.is_valid_utf8() {
            return Err(WriteError::Invalid);
        }

        // Associate the aliases
        for name in decoded.mime_iterator() {
            if name.len() > MAX_MIME_LEN {
                continue;
            }

            // A repeated alias overwrites its previous target.
            if let Some(alias) = self
                .aliases
                .iter_mut()
                .find(|alias| alias.alias.as_bytes() == name)
            {
                alias.set_target(meta.mime.as_bytes());
            } else {
                if self.aliases.len() >= MAX_WRITE_ALIASES {
                    return Ok(());
                }

                let alias = std::str::from_utf8(name)
                    .map_err(|_| WriteError::Invalid)?
                    .to_owned();
                let mut entry = Alias {
                    alias,
                    target_buf: [0; MAX_MIME_LEN],
                    target_len: 0,
                };
                entry.set_target(meta.mime.as_bytes());
                self.aliases.push(entry);
            }
        }

        Ok(())
    }

    /// Commit the transaction (a wdata packet without a MIME type).
    /// The returned value borrows this state and is valid until it is
    /// dropped or the state is mutated.
    ///
    /// Returns [`WriteError::Invalid`] when the last region's concatenated
    /// payload was not correctly padded; the caller must fail the transaction
    /// with EINVAL and abort it.
    pub fn commit(&mut self) -> Result<Committed<'_>, WriteError> {
        // Finalize the region receiving data.
        if let Some(idx) = self.current {
            self.finish_current()?;
            let entry = &mut self.entries[idx];
            entry.len = self.spool.len() - entry.start;
            self.current = None;
        }

        // Resolve the final MIME map: entries in arrival order, then
        // aliases applied sequentially against the evolving map so
        // chained aliases work like kitty's dict iteration. An alias
        // whose target has no mapping is dropped; an alias colliding
        // with an existing name overwrites it.
        let mut contents: Vec<Content<'_>> =
            Vec::with_capacity(self.entries.len() + self.aliases.len());

        for entry in &self.entries {
            contents.push(Content {
                mime: entry.mime.as_str(),
                data: &self.spool[entry.start..entry.start + entry.len],
            });
        }

        for alias in &self.aliases {
            let Some(target) = contents
                .iter()
                .find(|content| content.mime.as_bytes() == alias.target())
                .copied()
            else {
                continue;
            };

            if let Some(content) = contents
                .iter_mut()
                .find(|content| content.mime.as_bytes() == alias.alias.as_bytes())
            {
                content.data = target.data;
            } else {
                contents.push(Content {
                    mime: alias.alias.as_str(),
                    data: target.data,
                });
            }
        }

        Ok(Committed {
            loc: self.loc,
            id: self.id.as_str(),
            pw: self.pw.as_str(),
            name: self.name.as_str(),
            contents,
        })
    }
}

/// The result of a committed transaction. All slices borrow the
/// [`WriteState`]'s memory and are valid until it is mutated or dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Committed<'a> {
    pub loc: Location,
    pub id: &'a str,
    pub pw: &'a str,
    pub name: &'a str,
    pub contents: Vec<Content<'a>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metadata(op: Operation) -> Metadata {
        Metadata {
            op,
            loc: Location::Standard,
            id: String::new(),
            mime: String::new(),
            pw: String::new(),
            name: String::new(),
        }
    }

    fn wdata(mime: &str) -> Metadata {
        Metadata {
            mime: mime.to_owned(),
            ..metadata(Operation::Wdata)
        }
    }

    fn walias(mime: &str) -> Metadata {
        Metadata {
            mime: mime.to_owned(),
            ..metadata(Operation::Walias)
        }
    }

    fn write_meta() -> Metadata {
        metadata(Operation::Write)
    }

    #[test]
    fn write_basic_transaction() {
        let begin_meta = Metadata {
            id: "42".to_owned(),
            ..write_meta()
        };
        let mut state = WriteState::new(&begin_meta, Options::default());

        // "Ghostty"
        state.data(&wdata("text/plain"), b"R2hvc3R0eQ==").unwrap();

        let committed = state.commit().unwrap();
        assert_eq!("42", committed.id);
        assert_eq!(Location::Standard, committed.loc);
        assert_eq!(1, committed.contents.len());
        assert_eq!("text/plain", committed.contents[0].mime);
        assert_eq!(b"Ghostty", committed.contents[0].data);
    }

    #[test]
    fn write_chunked_data_accumulates() {
        let begin_meta = write_meta();
        let mut state = WriteState::new(&begin_meta, Options::default());

        // "Hello", "World"
        state.data(&wdata("text/plain"), b"SGVsbG8=").unwrap();
        state.data(&wdata("text/plain"), b"V29ybGQ=").unwrap();

        let committed = state.commit().unwrap();
        assert_eq!(b"HelloWorld", committed.contents[0].data);
    }

    #[test]
    fn write_multiple_mimes_in_order() {
        let begin_meta = write_meta();
        let mut state = WriteState::new(&begin_meta, Options::default());

        // "a", "b"
        state.data(&wdata("text/plain"), b"YQ==").unwrap();
        state.data(&wdata("text/html"), b"Yg==").unwrap();

        let committed = state.commit().unwrap();
        assert_eq!(2, committed.contents.len());
        assert_eq!("text/plain", committed.contents[0].mime);
        assert_eq!(b"a", committed.contents[0].data);
        assert_eq!("text/html", committed.contents[1].mime);
        assert_eq!(b"b", committed.contents[1].data);
    }

    #[test]
    fn write_reused_mime_overwrites() {
        let begin_meta = write_meta();
        let mut state = WriteState::new(&begin_meta, Options::default());

        // "a", "b", "c"
        state.data(&wdata("text/plain"), b"YQ==").unwrap();
        state.data(&wdata("text/html"), b"Yg==").unwrap();
        state.data(&wdata("text/plain"), b"Yw==").unwrap();

        let committed = state.commit().unwrap();
        assert_eq!(2, committed.contents.len());
        // Position preserved, data replaced.
        assert_eq!("text/plain", committed.contents[0].mime);
        assert_eq!(b"c", committed.contents[0].data);
    }

    #[test]
    fn write_invalid_base64_chunk_aborts_the_transaction() {
        // Invalid characters anywhere in the stream are WriteError::Invalid,
        // which the handlers turn into an EINVAL abort. These mirror
        // kitty's own tests for the spec change.
        let invalid_payloads = [
            b"!!!".as_slice(),
            b"SGVs!!!bG8=",
            b"\nZGF0YSB3aXRoIGEgbmV3bGluZQ==",
        ];
        for payload in invalid_payloads {
            let begin_meta = write_meta();
            let mut state = WriteState::new(&begin_meta, Options::default());
            assert_eq!(
                Err(WriteError::Invalid),
                state.data(&wdata("text/plain"), payload)
            );
        }

        // Also after an earlier valid chunk for the same MIME type.
        {
            let begin_meta = write_meta();
            let mut state = WriteState::new(&begin_meta, Options::default());
            // "good"
            state.data(&wdata("text/plain"), b"Z29vZA==").unwrap();
            assert_eq!(
                Err(WriteError::Invalid),
                state.data(&wdata("text/plain"), b"SGVs!!!bG8=")
            );
        }
    }

    #[test]
    fn write_chunks_split_one_base64_stream_at_arbitrary_boundaries() {
        // The concatenation of all payloads per MIME type is the base64
        // stream; individual packets need not be a multiple of four bytes.
        let encoded = b"c29tZSBkYXRh"; // "some data"
        let splits: [&[usize]; 2] = [&[3, 7], &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11]];
        for split in splits {
            let begin_meta = write_meta();
            let mut state = WriteState::new(&begin_meta, Options::default());

            let mut prev = 0;
            for &end in split {
                state
                    .data(&wdata("text/plain"), &encoded[prev..end])
                    .unwrap();
                prev = end;
            }
            state.data(&wdata("text/plain"), &encoded[prev..]).unwrap();

            let committed = state.commit().unwrap();
            assert_eq!(b"some data", committed.contents[0].data);
        }
    }

    #[test]
    fn write_incorrectly_padded_stream_aborts_at_commit() {
        let begin_meta = write_meta();
        let mut state = WriteState::new(&begin_meta, Options::default());

        // "Hello" without its final padding byte: every chunk decodes,
        // but the stream ends mid-group so the commit reports it.
        state.data(&wdata("text/plain"), b"SGVsbG8").unwrap();
        assert_eq!(Err(WriteError::Invalid), state.commit());
    }

    #[test]
    fn write_incorrectly_padded_stream_aborts_at_mime_switch() {
        let begin_meta = write_meta();
        let mut state = WriteState::new(&begin_meta, Options::default());

        state.data(&wdata("text/plain"), b"SGVsbG8").unwrap();
        assert_eq!(
            Err(WriteError::Invalid),
            state.data(&wdata("text/html"), b"PGI+aGk8L2I+")
        );
    }

    #[test]
    fn write_independently_padded_chunks_accumulate() {
        // A packet payload ending exactly at terminal padding resets the
        // stream, so clients that base64-encode every chunk independently
        // keep working (matching kitty, which resets its streaming
        // decoder on EOF). Padding followed by more data within a single
        // packet stays invalid.
        let begin_meta = write_meta();
        let mut state = WriteState::new(&begin_meta, Options::default());

        // "good", "more"
        state.data(&wdata("text/plain"), b"Z29vZA==").unwrap();
        state.data(&wdata("text/plain"), b"bW9yZQ==").unwrap();

        let committed = state.commit().unwrap();
        assert_eq!(b"goodmore", committed.contents[0].data);
    }

    #[test]
    fn write_data_after_padding_within_one_chunk_aborts() {
        let begin_meta = write_meta();
        let mut state = WriteState::new(&begin_meta, Options::default());

        assert_eq!(
            Err(WriteError::Invalid),
            state.data(&wdata("text/plain"), b"Z29vZA==bW9yZQ==")
        );
    }

    #[test]
    fn write_aliases_resolve_at_commit() {
        let begin_meta = write_meta();
        let mut state = WriteState::new(&begin_meta, Options::default());

        // "Ghostty"
        state.data(&wdata("text/plain"), b"R2hvc3R0eQ==").unwrap();

        // Alias "TEXT UTF8_STRING" -> text/plain.
        state
            .alias(&walias("text/plain"), b"VEVYVCBVVEY4X1NUUklORw==")
            .unwrap();

        let committed = state.commit().unwrap();
        assert_eq!(3, committed.contents.len());
        assert_eq!("TEXT", committed.contents[1].mime);
        assert_eq!(b"Ghostty", committed.contents[1].data);
        assert_eq!("UTF8_STRING", committed.contents[2].mime);
        assert_eq!(b"Ghostty", committed.contents[2].data);
    }

    #[test]
    fn write_repeated_alias_updates_do_not_grow_memory() {
        let begin_meta = write_meta();
        let mut state = WriteState::new(&begin_meta, Options { max_size: 0 });

        // Alias "a" -> a max-length target.
        let target = "x".repeat(MAX_MIME_LEN);
        let alias_meta = walias(&target);
        state.alias(&alias_meta, b"YQ==").unwrap();
        let capacity = state.aliases.capacity();

        // Overwriting the same alias must not retain superseded targets.
        for _ in 0..1000 {
            state.alias(&alias_meta, b"YQ==").unwrap();
        }
        assert_eq!(capacity, state.aliases.capacity());
        assert_eq!(1, state.aliases.len());
        assert_eq!(target.as_bytes(), state.aliases[0].target());
    }

    #[test]
    fn write_alias_payload_must_be_valid_utf8() {
        let begin_meta = write_meta();
        let mut state = WriteState::new(&begin_meta, Options::default());

        // Valid base64 encoding of a single 0xff byte.
        assert_eq!(
            Err(WriteError::Invalid),
            state.alias(&walias("text/plain"), b"/w==")
        );
    }

    #[test]
    fn write_default_limit_when_unset() {
        let begin_meta = write_meta();
        let state = WriteState::new(&begin_meta, Options::default());
        assert_eq!(MAX_WRITE_SIZE, state.max_size);
    }

    #[test]
    fn write_text_over_limit_rejects_transaction() {
        let begin_meta = write_meta();
        let mut state = WriteState::new(&begin_meta, Options { max_size: 8 });

        assert_eq!(
            Err(WriteError::TooLarge),
            // "HelloWorld"
            state.data(&wdata("text/plain"), b"SGVsbG9Xb3JsZA==")
        );
    }

    #[test]
    fn write_text_crossing_limit_across_chunks_rejects_transaction() {
        let begin_meta = write_meta();
        let mut state = WriteState::new(&begin_meta, Options { max_size: 8 });

        // "Hello"
        state.data(&wdata("text/plain"), b"SGVsbG8=").unwrap();
        assert_eq!(
            Err(WriteError::TooLarge),
            // "World"
            state.data(&wdata("text/plain"), b"V29ybGQ=")
        );
    }

    #[test]
    fn write_data_exactly_at_limit_is_accepted() {
        let begin_meta = write_meta();
        let mut state = WriteState::new(&begin_meta, Options { max_size: 5 });

        // "Hello"
        state.data(&wdata("text/plain"), b"SGVsbG8=").unwrap();

        let committed = state.commit().unwrap();
        assert_eq!(b"Hello", committed.contents[0].data);
    }

    #[test]
    fn write_non_text_under_limit_is_unaffected() {
        let begin_meta = write_meta();
        let mut state = WriteState::new(&begin_meta, Options { max_size: 8 });

        // "\x89PNG"
        state.data(&wdata("image/png"), b"iVBORw==").unwrap();

        let committed = state.commit().unwrap();
        assert_eq!(b"\x89PNG", committed.contents[0].data);
    }

    #[test]
    fn write_non_text_over_limit_rejects_transaction() {
        let begin_meta = write_meta();
        let mut state = WriteState::new(&begin_meta, Options { max_size: 8 });

        assert_eq!(
            Err(WriteError::TooLarge),
            // "HelloWorld"
            state.data(&wdata("image/png"), b"SGVsbG9Xb3JsZA==")
        );
    }

    #[test]
    fn write_total_data_across_mime_types_is_limited() {
        let begin_meta = write_meta();
        let mut state = WriteState::new(&begin_meta, Options { max_size: 8 });

        // "Hello"
        state.data(&wdata("text/plain"), b"SGVsbG8=").unwrap();

        assert_eq!(
            Err(WriteError::TooLarge),
            // "World"
            state.data(&wdata("image/png"), b"V29ybGQ=")
        );
    }

    #[test]
    fn write_alias_without_data_target_is_dropped() {
        let begin_meta = write_meta();
        let mut state = WriteState::new(&begin_meta, Options::default());

        // "TEXT"
        state.alias(&walias("text/plain"), b"VEVYVA==").unwrap();

        let committed = state.commit().unwrap();
        assert_eq!(0, committed.contents.len());
    }
}
