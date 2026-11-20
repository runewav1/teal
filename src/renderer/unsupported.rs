//! Placeholder backend for platforms whose renderer has not been ported yet.
//!
//! Keeping this module compilable lets the host and terminal layers build on
//! Linux and macOS while their real backends are pending.

use anyhow::{Result, bail};
use winit::window::Window;

pub struct Renderer;

impl Renderer {
    pub fn new(_window: &Window) -> Result<Self> {
        bail!("mina: no renderer backend for this platform yet")
    }

    pub fn resize(&mut self, _width: u32, _height: u32) -> Result<()> {
        bail!("mina: no renderer backend for this platform yet")
    }

    pub fn render(&mut self) -> Result<()> {
        bail!("mina: no renderer backend for this platform yet")
    }
}
