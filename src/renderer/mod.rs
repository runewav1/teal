//! Platform renderer backends.
//!
//! The host and terminal layers are platform-neutral. Only the Direct3D 12
//! backend exists today; Linux and macOS will get backends alongside the
//! Ghostty OpenGL/Metal ports.

#[cfg(windows)]
mod dx12;

#[cfg(windows)]
pub use dx12::Renderer;

#[cfg(not(windows))]
mod unsupported;

#[cfg(not(windows))]
pub use unsupported::Renderer;
