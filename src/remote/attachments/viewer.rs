//! Terminal replica restored from the service's snapshot and live updates.

use crate::session::TerminalUpdate;
use crate::terminal::terminal::Terminal;
use crate::terminal::{snapshot, stream, stream_terminal};

/// Read-only replica of the service's terminal for presentation and input
/// encoding. Only the service's parser has a PTY reply hook.
pub struct ViewerTerminal {
    // The handler points into the boxed terminal, so the stream drops first.
    stream: stream_terminal::Stream,
    terminal: Box<Terminal>,
}

fn snapshot_decode_options() -> snapshot::DecodeOptions {
    snapshot::DecodeOptions {
        max_continuation_bytes: crate::termio::ATTACH_CONTINUATION_LIMIT,
        compress_history: true,
        ..Default::default()
    }
}

impl ViewerTerminal {
    fn from_decoded(mut decoded: snapshot::Decoded) -> Self {
        let continuation = decoded.continuation.bytes().to_vec();
        let mut terminal = Box::new(decoded.to_owned());
        // SAFETY: the terminal is boxed and outlives the stream.
        let handler = unsafe { terminal.vt_handler() };
        let mut options = stream::Options::new(handler);
        options.allocator = true;
        let mut stream = stream_terminal::Stream::new(options);
        stream.next_slice_with(&continuation, &mut terminal);
        Self { stream, terminal }
    }

    /// Restore the complete snapshot and replay its unfinished parser sequence.
    pub fn restore(bytes: &[u8]) -> anyhow::Result<Self> {
        let decoded = snapshot::decode_exact(bytes, snapshot_decode_options())
            .map_err(|error| anyhow::anyhow!("invalid terminal attachment snapshot: {error:?}"))?;
        Ok(Self::from_decoded(decoded))
    }

    /// Restore the renderable prefix through READY before scrollback arrives.
    pub fn restore_ready(bytes: &[u8]) -> anyhow::Result<Self> {
        let mut decoder = snapshot::Decoder::init(bytes);
        let decoded = decoder
            .ready(snapshot_decode_options())
            .map_err(|error| anyhow::anyhow!("invalid terminal attachment snapshot: {error:?}"))?;
        Ok(Self::from_decoded(decoded))
    }

    /// Apply the history payload that follows the READY prefix.
    pub fn apply_history(&mut self, bytes: &[u8]) -> anyhow::Result<()> {
        snapshot::decode_history(bytes, &mut self.terminal, snapshot_decode_options())
            .map_err(|error| anyhow::anyhow!("invalid terminal attachment history: {error:?}"))
    }

    /// Apply an update in the order it arrived from the owner.
    pub fn apply(&mut self, update: TerminalUpdate) -> anyhow::Result<()> {
        match update {
            TerminalUpdate::Theme(theme) => theme.apply(&mut self.terminal),
            TerminalUpdate::Output(bytes) => {
                self.stream.next_slice_with(&bytes, &mut self.terminal);
            }
            TerminalUpdate::Resize(size) => {
                self.stream
                    .handler_mut()
                    .rebind_terminal(&mut self.terminal);
                self.stream.handler.resize(size).map_err(|error| {
                    anyhow::anyhow!("invalid terminal attachment resize: {error:?}")
                })?;
            }
        }
        Ok(())
    }

    /// Terminal state used to encode viewer input.
    pub fn terminal(&self) -> &Terminal {
        &self.terminal
    }

    /// Refresh a renderer's viewport from the replica.
    pub fn update_render_state(&mut self, state: &mut crate::terminal::render::RenderState) {
        state.update(&mut self.terminal);
    }

    pub(crate) fn into_parts(self) -> (stream_terminal::Stream, Box<Terminal>) {
        (self.stream, self.terminal)
    }
}
