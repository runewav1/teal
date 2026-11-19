//! Kitty drag and drop protocol (OSC 72).
//!
//! Specification: <https://sw.kovidgoyal.net/kitty/dnd-protocol/>
//!
//! The protocol lets a program running in the terminal participate in
//! native OS drag and drop. A client registers to accept drops (t=a);
//! the terminal then forwards native drag movement (t=m) and drops
//! (t=M) to it and serves the dropped data on request (t=r), instead
//! of the traditional behavior of pasting dropped paths or text.
//!
//! This is a port of `src/terminal/kitty/dnd.zig`.
//!
//! ## Divergences
//!
//! These will be fixed in the future:
//!
//!   * Dropped data is captured eagerly at drop time from a curated
//!     set of representations the embedder can serve (typically
//!     text/uri-list and text/plain), rather than fetched from the OS
//!     on demand. Consequently the native drag session concludes at
//!     drop time and the client's concluding operation (t=r with
//!     x=y=Y=0) only frees the held data, and kitty's 128-entry
//!     request queue and EMFILE overflow handling are unnecessary
//!     because requests are served synchronously in order.
//!   * Every client is treated as local: machine IDs (t=a:x=1) are
//!     accepted and ignored, responses never carry the X=1 remote
//!     marker, and remote file transfer requests (t=r with y or Y
//!     keys) are answered with EINVAL. A remote client (e.g. over
//!     ssh) can still receive text drops; only file-content transfer
//!     is unavailable.
//!   * The terminal never initiates drags (drag out): enabling and
//!     disabling offers (t=o:x=1, t=o:x=2) are accepted and ignored,
//!     and since the terminal never sends a drag start request a
//!     conforming client never offers a drag. Direct offers (t=o:x=0)
//!     and drag data/start commands (t=p, t=P) are refused with EPERM.
//!
//! These are on purpose forever:
//!
//!   * Responses echo the requesting command's terminator (ST or BEL)
//!     per ghostty convention; kitty always uses ST. Terminal-
//!     initiated events always use ST.
//!
//! # Divergence from Ghostty
//!
//! - All protocol state owns its data in `Vec`s instead of an allocator;
//!   see [`State`] and [`handle_command`].
//! - `dnd.zig`'s declaration-only test block (`_ = dnd_command;` and
//!   friends) exists to force lazy Zig analysis of the imported modules.
//!   Rust compiles every module it is told about, so that test is omitted;
//!   the modules' own tests and the end-to-end tests in `dnd_test.rs` cover
//!   the same code.

pub use super::dnd_command::{Chunking, EventType, Metadata, Operation, Operations, Request};
pub use super::dnd_drop::{
    DropTarget, Event, Item, MAX_MIME_LIST_BYTES, MoveEvent, OwnedItem, State, handle_command,
};
pub use super::dnd_response::{Errno, ErrorKind, RequestKeys, encode, encode_error};
