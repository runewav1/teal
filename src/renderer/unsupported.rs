//! Placeholder backend for platforms whose renderer has not been ported yet.
//!
//! Keeping this module compilable lets the host and terminal layers build on
//! Linux and macOS while their real backends are pending.

use anyhow::{Result, bail};
use winit::window::Window;

use crate::terminal::render::RenderState;

pub struct Renderer;

impl Renderer {
    pub fn new(_window: &Window) -> Result<Self> {
        bail!("mina: no renderer backend for this platform yet")
    }

    pub fn cell_size(&self) -> (u32, u32) {
        (8, 16)
    }

    pub fn padding(&self) -> u32 {
        0
    }

    pub fn grid_size(&self, width: u32, height: u32) -> (u16, u16) {
        let cols = (width / 8).max(1);
        let rows = (height / 16).max(1);
        (
            cols.clamp(1, u32::from(u16::MAX)) as u16,
            rows.clamp(1, u32::from(u16::MAX)) as u16,
        )
    }

    pub fn resize(&mut self, _width: u32, _height: u32) -> Result<()> {
        bail!("mina: no renderer backend for this platform yet")
    }

    pub fn render(&mut self, _state: &RenderState) -> Result<()> {
        bail!("mina: no renderer backend for this platform yet")
    }
}
