//! Teal terminal emulator.
//!
//! The terminal VT core lives in [`terminal`]. The application, renderer,
//! font, PTY, and windowing layers will be added on top of it.

// Every unsafe operation inside an `unsafe fn` must carry its own explicit
// block, so the preconditions it relies on are visible at the operation.
#![deny(unsafe_op_in_unsafe_fn)]

#[macro_use]
pub(crate) mod diag;
pub mod action;
pub mod app;
pub use remote::attachments as attachment;
pub use remote::attachments::ssh as attachment_ssh;
mod api;
pub mod cli;
pub mod config;
mod control;
pub mod datastruct;
mod drag;
#[cfg(windows)]
#[doc(hidden)]
pub mod editor;
pub mod effects;
pub mod font;
pub mod input;
pub mod io_thread;
pub mod pty;
pub mod remote;
pub mod renderer;
pub mod session;
pub mod shell_integration;
pub mod simd;
pub mod terminal;
pub(crate) mod termio;
mod user_actions;
pub mod workspace;
