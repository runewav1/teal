//! Mina terminal emulator.
//!
//! The terminal VT core lives in [`terminal`]. The application, renderer,
//! font, PTY, and windowing layers will be added on top of it.

pub mod app;
pub mod font;
pub mod input;
pub mod pty;
pub mod renderer;
pub mod session;
pub mod terminal;
