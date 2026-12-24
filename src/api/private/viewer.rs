//! Local renderer requests. A terminal is only needed to resolve a relative path.
use super::Owner;
use anyhow::{Context, Result, ensure};
use std::path::PathBuf;

pub(crate) enum ImageSource {
    File(PathBuf),
    Bytes(Vec<u8>),
    Clipboard,
}

pub(crate) enum ViewerChange {
    Open(ImageSource),
    Close,
    Transform { zoom: Option<f32>, pan: [f32; 2] },
}

#[derive(Default)]
pub(crate) struct ViewerState {
    pub loading: bool,
    pub error: Option<String>,
    pub image: Option<(u32, u32, f32, [f32; 2])>,
}

impl Owner<'_> {
    pub(crate) fn image_path(
        &self,
        token: Option<u64>,
        id: &str,
        text: &str,
    ) -> Result<ImageSource> {
        ensure!(
            !text.is_empty() && !text.contains('\0'),
            "bad_request: invalid image path"
        );
        let path = if text.starts_with("file://") || text.starts_with("FILE://") {
            crate::terminal::pwd::path_from_report_str(text)
                .context("bad_request: invalid file URI")?
        } else if let Some(rest) = text.strip_prefix("~/") {
            crate::config::path::home_dir()
                .context("no home directory")?
                .join(rest)
        } else {
            PathBuf::from(text)
        };
        let path = if path.is_absolute() {
            path
        } else {
            let terminal = self.selected(token, id)?;
            ensure!(
                !terminal.is_remote(),
                "bad_request: relative image paths require a local terminal"
            );
            let cwd = terminal
                .cwd()
                .context("terminal working directory unavailable; supply an absolute image path")?;
            cwd.join(path)
        };
        ensure!(path.is_absolute(), "bad_request: expected a local path");
        #[cfg(windows)]
        ensure!(
            !path.to_string_lossy().starts_with(r"\\"),
            "bad_request: network and device paths are unsupported"
        );
        Ok(ImageSource::File(path))
    }
}
