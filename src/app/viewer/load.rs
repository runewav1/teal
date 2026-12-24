//! File I/O and decoding stay off the event thread. Discard stale completions
//! when the user closes the viewer or opens a Kitty image during a load.
use super::*;
use crate::api::private::{ImageSource, ViewerChange, ViewerState};
use image::{ImageDecoder, ImageReader};
use std::sync::mpsc;

type Decoded = (Level, Vec<Level>);

#[derive(Default)]
pub(in crate::app) struct Loader {
    receiver: Option<mpsc::Receiver<Result<Decoded>>>,
    cancelled: bool,
    error: Option<String>,
}

impl Loader {
    pub(super) fn loading(&self) -> bool {
        self.receiver.is_some() && !self.cancelled
    }

    pub(in crate::app) fn cancel(&mut self) {
        self.cancelled = true;
        self.error = None;
    }

    fn start(&mut self, source: ImageSource, window: &Arc<Window>) -> Result<()> {
        anyhow::ensure!(self.receiver.is_none(), "image decoder busy");
        let (tx, rx) = mpsc::channel();
        let window = Arc::downgrade(window);
        std::thread::Builder::new()
            .name("image-decoder".into())
            .spawn(move || {
                let result = decode(source);
                if tx.send(result).is_ok()
                    && let Some(window) = window.upgrade()
                {
                    window.request_redraw();
                }
            })?;
        self.receiver = Some(rx);
        self.error = None;
        self.cancelled = false;
        Ok(())
    }
}

fn decode(source: ImageSource) -> Result<Decoded> {
    let pixels = match source {
        ImageSource::File(path) => {
            anyhow::ensure!(path.is_file(), "image path is not a regular file");
            read(std::io::BufReader::new(std::fs::File::open(path)?))?
        }
        ImageSource::Bytes(data) => read(std::io::Cursor::new(data))?,
        ImageSource::Clipboard => read(std::io::Cursor::new(
            crate::input::clipboard::read_png()?.context("no image on clipboard")?,
        ))?,
    };
    Ok(levels::pyramid(pixels))
}

fn read(input: impl std::io::BufRead + std::io::Seek) -> Result<image::RgbaImage> {
    let mut reader = ImageReader::new(input).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(1024 * 1024 * 1024);
    reader.limits(limits);
    let mut decoder = reader.into_decoder()?;
    let (w, h) = decoder.dimensions();
    anyhow::ensure!(
        w > 0
            && h > 0
            && u64::from(w) * u64::from(h) <= 256 * 1024 * 1024
            && decoder.total_bytes() <= 1024 * 1024 * 1024,
        "image exceeds the 1 GiB decode limit"
    );
    let orientation = decoder.orientation()?;
    let mut image = image::DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    Ok(image.into_rgba8())
}

impl App {
    pub(in crate::app) fn viewer_state(&self) -> ViewerState {
        ViewerState {
            loading: self.viewer_loader.loading(),
            error: self.viewer_loader.error.clone(),
            image: self.viewer.as_ref().map(|view| {
                (
                    view.pixels.width,
                    view.pixels.height,
                    view.scale(),
                    view.pan,
                )
            }),
        }
    }

    pub(in crate::app) fn change_viewer(&mut self, change: ViewerChange) -> Result<()> {
        let window = self.window.as_ref().context("viewer requires a window")?;
        match change {
            ViewerChange::Open(source) => return self.viewer_loader.start(source, window),
            ViewerChange::Close => self.close_viewer(),
            ViewerChange::Transform { zoom, pan } => {
                anyhow::ensure!(!self.viewer_loader.loading(), "image is loading");
                let view = self.viewer.as_mut().context("viewer is closed")?;
                view.motion = None;
                view.zoom = zoom;
                view.pan = pan;
                view.constrain();
            }
        }
        self.request_content_redraw();
        Ok(())
    }

    pub(in crate::app) fn finish_viewer_load(&mut self) {
        let Some(rx) = &self.viewer_loader.receiver else {
            return;
        };
        let result = match rx.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err(anyhow::anyhow!("image decoder stopped")),
        };
        self.viewer_loader.receiver = None;
        if self.viewer_loader.cancelled {
            return;
        }
        match result {
            Ok((pixels, previews))
                if self.pressed_buttons.is_empty()
                    && self.window_resize.is_none()
                    && self.pane_drag.is_none()
                    && self.selection_pane.is_none()
                    && self.link_press.is_none() =>
            {
                self.show_image(Viewer::new(pixels, previews));
            }
            Ok(_) => self.viewer_loader.error = Some("pointer gesture in progress".into()),
            Err(err) => self.viewer_loader.error = Some(format!("{err:#}")),
        }
    }
}
