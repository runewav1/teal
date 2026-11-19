//! Kitty clipboard protocol (OSC 5522).
//!
//! This implements the protocol semantics on top of the raw OSC capture in
//! [`crate::terminal::osc::parsers::kitty_clipboard_protocol`]:
//!
//! The behavior here is modeled on the kitty reference implementation
//! (kitty/clipboard.py) rather than only the prose spec, since the two
//! disagree in places. Notable reference behaviors we reproduce:
//!
//!   * Malformed metadata (any record without '=', including an empty
//!     metadata section) and an unknown or missing `type` silently drop
//!     the request with no response.
//!   * All base64 (payloads and the `mime`, `name`, and `pw` metadata
//!     values) is strict RFC 4648 per the spec's "Encoding of payloads"
//!     section: characters outside the standard alphabet (including
//!     whitespace) and incorrect padding are rejected, never silently
//!     skipped. An invalid value on `wdata` or `walias` aborts an
//!     in-flight write with EINVAL; an invalid `read` is dropped with
//!     no response since reads have no error status.
//!   * Decoded metadata and MIME-list payloads must be valid UTF-8. An
//!     invalid value on `wdata` or `walias`, or a `walias` without a
//!     target MIME type, aborts an in-flight write with EINVAL.
//!   * The `wdata` payloads for one MIME type form a single base64
//!     stream split at arbitrary packet boundaries; only the
//!     concatenation must be correctly padded. Like kitty (which
//!     resets its streaming decoder on EOF), a packet ending exactly
//!     at terminal padding restarts the stream, so independently
//!     encoded chunks also work.
//!   * `mime`, `name`, and `pw` metadata values are base64-encoded UTF-8;
//!     everything else is verbatim. Unknown keys are ignored.
//!   * `id` is sanitized by stripping characters outside [a-zA-Z0-9-_+.]
//!     and truncating to 512 bytes, then echoed verbatim in every
//!     response packet (omitted when empty).
//!   * A `type=write` silently replaces any in-flight transaction. A
//!     commit (`type=wdata` without a MIME type) with no in-flight
//!     transaction is silently ignored.
//!   * Responses never send a payload section for an empty payload,
//!     except the targets ('.') listing DATA packet which is always sent.
//!
//! Specification: <https://sw.kovidgoyal.net/kitty/clipboard/>
//!
//! This is a port of `src/terminal/kitty/clipboard.zig`.
//!
//! # Divergence from Ghostty
//!
//! [`Metadata`] and [`Payload`] own their decoded bytes, and [`Grants`]
//! owns its entries, so there is no allocator argument or explicit `deinit`.
//! All wire formats, limits, and state machines are unchanged.

pub use crate::terminal::clipboard::Content;
pub use crate::terminal::osc::Terminator;
pub use crate::terminal::osc::parsers::kitty_clipboard_protocol::{OSC, Operation, Status};

pub use super::clipboard_command::{
    MAX_ID_LEN, MAX_MIME_LEN, MAX_NAME_LEN, MAX_PW_LEN, Metadata, MetadataError, Payload,
    PayloadError, read_prompt_exempt,
};
pub use super::clipboard_grants::{Grants, OTP_LEN, generate_otp};
pub use super::clipboard_response::{
    MAX_LISTING_MIMES, MAX_READ_MIMES, PasteEvent, READ_CHUNK_SIZE, ReadSuccess, Response,
    TARGETS_MIME,
};
pub use super::clipboard_write::{
    Committed, MAX_WRITE_ALIASES, MAX_WRITE_MIMES, MAX_WRITE_SIZE, Options, WriteError, WriteState,
};
