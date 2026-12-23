//! Owner API protocol and module boundary.
//!
//! `private` contains Rust-only abstractions over live owner state.
//! `public` contains the JSON resources, methods, and schemas built on them.

pub(crate) mod format;
pub(crate) mod private;
mod public;

pub(crate) use private::Mutation;
pub(crate) use public::{ENDPOINT_ENV, Operation, PREFIX, Query};
