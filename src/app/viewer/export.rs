//! Export the retained frame, independent of the current zoom or crop.
use super::ImagePixels;
use crate::terminal::kitty::graphics_pixel::rgba_from_format;
use anyhow::{Context, Result};
use std::path::Path;

pub(super) enum Export {
    Copy,
    Save,
}

impl Export {
    pub(super) fn run(self, pixels: ImagePixels) -> Result<String> {
        let rgba = rgba_from_format(pixels.format, &pixels.data);
        match self {
            Self::Copy => {
                let mut clipboard = arboard::Clipboard::new()?;
                clipboard.set_image(arboard::ImageData {
                    width: pixels.width as usize,
                    height: pixels.height as usize,
                    bytes: rgba.into(),
                })?;
                // X11 and Wayland need a live owner after the viewer closes.
                #[cfg(target_os = "linux")]
                {
                    static OWNER: std::sync::Mutex<Option<arboard::Clipboard>> =
                        std::sync::Mutex::new(None);
                    *OWNER.lock().unwrap_or_else(|e| e.into_inner()) = Some(clipboard);
                }
                Ok("Copied image".into())
            }
            Self::Save => {
                let home = crate::config::path::home_dir().context("no home directory")?;
                let dir = home.join("Pictures");
                std::fs::create_dir_all(&dir)?;
                let name = save_png(&dir, pixels.width, pixels.height, &rgba)?;
                Ok(format!("Saved ~/Pictures/{name}"))
            }
        }
    }
}

fn save_png(dir: &Path, width: u32, height: u32, rgba: &[u8]) -> Result<String> {
    let mut file = tempfile::Builder::new()
        .prefix("teal-")
        .suffix(".png")
        .tempfile_in(dir)?;
    let mut encoder = png::Encoder::new(&mut file, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(rgba)?;
    writer.finish()?;
    let (_, path) = file.keep()?;
    Ok(path.file_name().unwrap().to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saves_distinct_pngs_with_source_alpha() {
        let directory = tempfile::tempdir().unwrap();
        let rgba = [10, 20, 30, 128, 255, 40, 80, 0];
        let save = || save_png(directory.path(), 2, 1, &rgba).unwrap();
        let first = save();
        assert_ne!(first, save());
        let file = std::fs::File::open(directory.path().join(first)).unwrap();
        let mut decoder = png::Decoder::new(std::io::BufReader::new(file))
            .read_info()
            .unwrap();
        let mut data = [0; 8];
        let info = decoder.next_frame(&mut data).unwrap();
        assert_eq!((info.width, info.height), (2, 1));
        assert_eq!(data, rgba);
    }
}
