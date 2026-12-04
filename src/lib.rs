//! Teal terminal emulator.
//!
//! The terminal VT core lives in [`terminal`]. The application, renderer,
//! font, PTY, and windowing layers will be added on top of it.

pub mod action;
pub mod app;
pub mod cli;
pub mod config;
pub mod datastruct;
#[cfg(windows)]
#[doc(hidden)]
pub mod editor;
pub mod effects;
pub mod font;
pub mod input;
pub mod io_thread;
pub mod pty;
pub mod renderer;
pub mod session;
pub mod shell_integration;
pub mod simd;
pub mod terminal;
pub(crate) mod termio;
pub mod workspace;
