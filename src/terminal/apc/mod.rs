//! APC (Application Program Command) support.
//!
//! This module is a Rust port of the `apc` directory from
//! [ghostty-org/ghostty](https://github.com/ghostty-org/ghostty/tree/main/src/terminal/apc)
//! as of commit `3f2fe1472882349ca140a83deca150573a7018fb`.
//!
//! The only protocol currently defined here is the Glyph Protocol. See
//! [`glyph`] for the protocol documentation and entry points.

pub mod glyph;

pub use glyph::{CommandParser, Glossary, Request, Response, execute};
