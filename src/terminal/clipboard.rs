//! Clipboard requests and MIME type helpers.
//!
//! This is a port of `src/terminal/clipboard.zig`.
//!
//! # Divergence from Ghostty
//!
//! - The C ABI surface is replaced with Rust types. The `*anyopaque` context
//!   and function-pointer reply pair become a borrowed [`FnMut`] closure, so
//!   there is no separate `reply_ctx` field.
//! - [`MimeReader`] is a trait rather than a context plus function pointer.
//!   Writing to a [`Vec<u8>`] cannot fail, so the only error left is
//!   [`MimeReaderError::ReadFailed`].
//! - MIME types are `&str` instead of `[]const u8`; data stays binary-safe as
//!   `&[u8]`. All borrows carry a lifetime.
//! - The non-exhaustive `_` arms on the C enums are dropped. Rust callers do
//!   not pass arbitrary C integers, so the enums can be exhaustive.
//! - `reply` consumes the request, which statically enforces the "at most
//!   once" rule that Ghostty documents.
//! - `Write.Status`, `Write.Result`, and `Read.Status`, `Read.Result` are
//!   flattened to [`WriteStatus`], [`WriteResult`], [`ReadStatus`], and
//!   [`ReadResult`], with the nested `Success` payloads as [`WriteSuccess`]
//!   and [`ReadSuccess`]. Rust enums are already tagged unions, so the Zig
//!   union tag/layout is not reproduced.

/// The clipboard destination for a write.
#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Location {
    Standard = 0,
    Selection = 1,
    Primary = 2,
}

/// MIME types that name plain text across the platforms terminals run on. We
/// accept the union everywhere since serving text under any of these names is
/// harmless.
pub fn is_text_mime(mime: &str) -> bool {
    const NAMES: [&str; 5] = [
        "text/plain",
        "text/plain;charset=utf-8",
        "UTF8_STRING",
        "TEXT",
        "STRING",
    ];
    NAMES.contains(&mime)
}

/// A single representation of clipboard data.
///
/// The MIME type and data are borrowed and only valid for the duration of a
/// clipboard write callback. Data is binary-safe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Content<'a> {
    pub mime: &'a str,
    pub data: &'a [u8],
}

/// The error from reading a clipboard representation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MimeReaderError {
    /// The data could not be read.
    ReadFailed,
}

/// Requests content of a specific mime-type. For now this is used for
/// on-demand clipboard access since content can be large (particularly
/// non-text content), but it is generic so that this could handle other
/// mime-typed sources in the future like maybe drag-and-drop.
///
/// C: GhosttyMimeReader
pub trait MimeReader {
    /// Write all the data of the representation named by `mime` to `sink`, in
    /// as many writes as is convenient. `mime` is borrowed, only valid for the
    /// duration of the call, and nothing written to the sink is retained, so
    /// the data may be borrowed from anywhere. Return
    /// [`MimeReaderError::ReadFailed`] if the data can't be produced.
    fn read(&mut self, mime: &str, sink: &mut Vec<u8>) -> Result<(), MimeReaderError>;
}

/// A request from the running program to write a clipboard.
///
/// Writes are synchronous: the effect callback must answer through `reply`
/// before it returns, and the request (including its reply context) is
/// invalid afterwards. An embedder that needs user consent must block until
/// it has an answer; the VT stream waits with it. Protocols without a write
/// acknowledgement (OSC 52, OSC 1337 Copy) discard the reply.
///
/// Contents are borrowed and only valid for the duration of the callback.
/// An empty contents slice clears the destination.
pub struct Write<'a> {
    pub location: Location,
    pub contents: &'a [Content<'a>],

    /// Name of the writing program for permission prompts, if the protocol
    /// carries one. Empty otherwise.
    pub name: &'a str,

    /// True if the terminal already holds a session grant for this request
    /// (kitty clipboard protocol passwords). The embedder should skip any
    /// permission prompt and perform the write.
    pub granted: bool,

    /// True if the program supplied a session password, so the embedder may
    /// offer to remember the user's decision via
    /// [`WriteSuccess::remember`]. When false, remember is ignored.
    pub can_remember: bool,

    /// Terminal-owned reply state, only valid during the callback. This is
    /// Callback that sends the reply.
    pub reply_fn: &'a mut dyn FnMut(WriteResult),
}

impl Write<'_> {
    /// Answer the write. The request is consumed so it can be answered at most
    /// once.
    pub fn reply(self, result: WriteResult) {
        (self.reply_fn)(result);
    }
}

/// The status of a clipboard write reply.
#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WriteStatus {
    Success = 0,
    Denied = 1,
    Unsupported = 2,
    Busy = 3,
    InvalidData = 4,
    IoError = 5,
}

/// The reply to a clipboard write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteResult {
    /// The write was denied by policy or the user.
    Denied,

    /// The embedder cannot write this clipboard.
    Unsupported,

    /// The clipboard is temporarily unavailable.
    Busy,

    /// One or more representations contain invalid data.
    InvalidData,

    /// Writing the clipboard failed.
    IoError,

    /// The write succeeded.
    Success(WriteSuccess),
}

/// The payload of a successful clipboard write.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct WriteSuccess {
    /// Record a session grant so future requests from the same program skip
    /// the permission prompt. Only honored when the request set
    /// [`Write::can_remember`].
    pub remember: bool,
}

/// A request from the running program to read a clipboard.
///
/// Reads are synchronous: the effect callback must answer through `reply`
/// before it returns, and the request (including its reply context) is
/// invalid afterwards. An embedder that needs user consent must block until
/// it has an answer; the VT stream waits with it.
pub struct Read<'a> {
    pub location: Location,

    /// The MIME types the program wants, in order of preference. The reply
    /// should carry every requested representation the clipboard has;
    /// unrequested ones are ignored. Protocols that only carry text (OSC 52)
    /// request `"text/plain"`.
    pub mimes: &'a [&'a str],

    /// The program also wants the list of MIME types available on the
    /// clipboard, delivered as [`ReadSuccess::available`].
    pub list: bool,

    /// Name of the requesting program for permission prompts, if the protocol
    /// carries one. Empty otherwise.
    pub name: &'a str,

    /// True if the terminal already holds a session grant for this request
    /// (kitty clipboard protocol passwords). The embedder should skip any
    /// permission prompt and serve the read.
    ///
    /// Always false when `mimes` is empty: such a request is served without a
    /// prompt (kitty's targets-listing exemption), so the terminal never
    /// consults grants for it and a one-time password is preserved for the
    /// follow-up data read.
    pub granted: bool,

    /// Password of an authorized read, if present. Hosts may bind the
    /// authorization to the data offered by the corresponding paste event.
    pub grant_password: Option<&'a str>,

    /// True if the program supplied a session password, so the embedder may
    /// offer to remember the user's decision via
    /// [`ReadSuccess::remember`]. When false, remember is ignored.
    pub can_remember: bool,

    /// Terminal-owned reply state, only valid during the callback. This is
    /// Callback that sends the reply.
    pub reply_fn: &'a mut dyn FnMut(ReadResult<'_>),
}

impl Read<'_> {
    /// Answer the read. The request is consumed so it can be answered at most
    /// once. Result memory is borrowed only for the duration of this call.
    pub fn reply(self, result: ReadResult<'_>) {
        (self.reply_fn)(result);
    }
}

/// The status of a clipboard read reply.
#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReadStatus {
    Success = 0,
    Denied = 1,
    Unsupported = 2,
    Busy = 3,
    IoError = 4,
}

/// The reply to a clipboard read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadResult<'a> {
    /// The read was denied by policy or the user.
    Denied,

    /// The embedder cannot read this clipboard.
    Unsupported,

    /// The clipboard is temporarily unavailable.
    Busy,

    /// Reading the clipboard failed.
    IoError,

    /// The read succeeded. All memory is borrowed for the duration of the
    /// reply call.
    Success(ReadSuccess<'a>),
}

/// The payload of a successful clipboard read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ReadSuccess<'a> {
    /// Representations of the clipboard contents, one per requested MIME type
    /// the clipboard has. Protocols that carry a single text value use the
    /// first entry with a text MIME type (see [`is_text_mime`]).
    pub contents: &'a [Content<'a>],

    /// All MIME types available on the clipboard. Only used when the request
    /// set [`Read::list`].
    pub available: &'a [&'a str],

    /// Record a session grant so future requests from the same program skip
    /// the permission prompt. Only honored when the request set
    /// [`Read::can_remember`].
    pub remember: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_text_mime_test() {
        assert!(is_text_mime("text/plain"));
        assert!(is_text_mime("UTF8_STRING"));
        assert!(!is_text_mime("image/png"));
        assert!(!is_text_mime("."));
    }
}
