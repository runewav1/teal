//! System clipboard access for the winit host.
//!
//! Native clipboard transport for text, copied files, and raster images.
//!
//! # Platform notes
//!
//! - **Windows:** each read opens the clipboard for the duration of the call.
//!   Another process holding the clipboard open makes the read fail with an
//!   error instead of blocking or panicking.
//! - **Linux:** arboard uses native Wayland data control where available and
//!   X11 otherwise.
//! - **macOS:** arboard reads the general pasteboard.
//!
//! Clipboard errors are returned to the caller. The host logs them and keeps
//! running; a missing or locked clipboard must never terminate the terminal.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use crate::terminal::clipboard::Content;

#[cfg(windows)]
mod windows;

pub(crate) const PNG: &str = "image/png";
pub(crate) const URI_LIST: &str = "text/uri-list";
pub(crate) const TEXT: &str = "text/plain";
const MIME_TYPES: [&str; 3] = [TEXT, URI_LIST, PNG];
const MAX_IMAGE_BYTES: usize = 64 * 1024 * 1024;

/// Clipboard representations to read or advertise, in MIME_TYPES order.
pub(crate) type Formats = [bool; 3];

pub(crate) fn mimes(formats: Formats) -> impl Iterator<Item = &'static str> {
    MIME_TYPES
        .into_iter()
        .zip(formats)
        .filter_map(|(mime, present)| present.then_some(mime))
}

pub(crate) fn inventory(data_allowed: bool) -> anyhow::Result<Formats> {
    #[cfg(windows)]
    {
        let _ = data_allowed;
        Ok(windows::formats())
    }
    #[cfg(not(windows))]
    {
        let mut formats = PasteData::read([true, data_allowed, false])?.formats();
        if data_allowed {
            formats[2] = optional(arboard::Clipboard::new()?.get_image())?.is_some();
        }
        Ok(formats)
    }
}

pub(crate) struct PasteData {
    text: Option<String>,
    uris: String,
    png: Option<Vec<u8>>,
}

impl PasteData {
    pub(crate) fn read([text, files, image]: Formats) -> anyhow::Result<Self> {
        Ok(Self {
            text: if text { optional(read_text())? } else { None },
            uris: if files {
                file_uris(&read_files()?)
            } else {
                String::new()
            },
            png: if image { read_png()? } else { None },
        })
    }

    #[cfg(not(windows))]
    fn formats(&self) -> Formats {
        [
            self.text.is_some(),
            !self.uris.is_empty(),
            self.png.is_some(),
        ]
    }

    pub(crate) fn representation<'a>(&'a self, mime: &'a str) -> Option<Content<'a>> {
        let data = match mime {
            PNG => self.png.as_deref()?,
            URI_LIST if !self.uris.is_empty() => self.uris.as_bytes(),
            mime if crate::terminal::clipboard::is_text_mime(mime) => {
                self.text.as_ref()?.as_bytes()
            }
            _ => return None,
        };
        Some(Content { mime, data })
    }
}

/// A paste password must never authorize a read from a later clipboard.
pub(crate) struct PasteOffer {
    pub(crate) formats: Formats,
    #[cfg(windows)]
    sequence: u32,
    #[cfg(not(windows))]
    data: PasteData,
    #[cfg(not(windows))]
    image: Option<arboard::ImageData<'static>>,
}

impl PasteOffer {
    #[cfg(all(test, windows))]
    pub(crate) fn stale_for_test() -> Self {
        Self {
            formats: [false, false, true],
            sequence: windows::sequence().wrapping_sub(1),
        }
    }

    pub(crate) fn capture() -> anyhow::Result<Option<Self>> {
        #[cfg(windows)]
        {
            let sequence = windows::sequence();
            let formats = windows::formats();
            Ok((sequence != 0 && windows::sequence() == sequence)
                .then_some(Self { formats, sequence }))
        }
        #[cfg(not(windows))]
        {
            // arboard does not expose a portable clipboard generation or
            // format inventory. Capture the value, deferring PNG encoding.
            let data = PasteData::read([true, true, false])?;
            let image = match optional(arboard::Clipboard::new()?.get_image()) {
                Ok(image) => image.filter(|image| image.bytes.len() <= MAX_IMAGE_BYTES),
                Err(error) => {
                    eprintln!("teal: could not read clipboard image: {error}");
                    None
                }
            };
            let [text, files, _] = data.formats();
            Ok(Some(Self {
                formats: [text, files, image.is_some()],
                data,
                image,
            }))
        }
    }

    pub(crate) fn read(self, requested: Formats) -> anyhow::Result<Option<PasteData>> {
        #[cfg(windows)]
        {
            if windows::sequence() != self.sequence {
                return Ok(None);
            }
            let data = PasteData::read(std::array::from_fn(|i| requested[i] && self.formats[i]))?;
            Ok((windows::sequence() == self.sequence).then_some(data))
        }
        #[cfg(not(windows))]
        {
            let mut data = self.data;
            if requested[2] {
                data.png = self.image.map(encode_png).transpose()?;
            }
            Ok(Some(data))
        }
    }
}

pub(crate) fn read_files() -> Result<Vec<PathBuf>, arboard::Error> {
    Ok(optional(arboard::Clipboard::new()?.get().file_list())?.unwrap_or_default())
}

pub(crate) fn paste_text() -> Result<Option<String>, arboard::Error> {
    Ok(optional(read_text())?.filter(|text| !text.is_empty()))
}

pub(crate) fn paste_selection() -> Result<Option<String>, arboard::Error> {
    #[cfg(all(
        unix,
        not(any(target_os = "macos", target_os = "android", target_os = "emscripten"))
    ))]
    {
        use arboard::{GetExtLinux, LinuxClipboardKind};

        optional(
            arboard::Clipboard::new()?
                .get()
                .clipboard(LinuxClipboardKind::Primary)
                .text(),
        )
    }
    #[cfg(not(all(
        unix,
        not(any(target_os = "macos", target_os = "android", target_os = "emscripten"))
    )))]
    paste_text()
}

pub(crate) fn read_png() -> anyhow::Result<Option<Vec<u8>>> {
    #[cfg(windows)]
    return windows::read_png();
    #[cfg(not(windows))]
    optional(arboard::Clipboard::new()?.get_image())?
        .map(encode_png)
        .transpose()
}

fn optional<T>(result: Result<T, arboard::Error>) -> Result<Option<T>, arboard::Error> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(arboard::Error::ContentNotAvailable) => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(not(windows))]
fn encode_png(image: arboard::ImageData<'_>) -> anyhow::Result<Vec<u8>> {
    let bytes = image
        .width
        .checked_mul(image.height)
        .and_then(|pixels| pixels.checked_mul(4));
    anyhow::ensure!(
        image.width > 0
            && image.height > 0
            && bytes == Some(image.bytes.len())
            && image.bytes.len() <= MAX_IMAGE_BYTES,
        "clipboard image exceeds the paste limit or has invalid dimensions"
    );
    let mut output = Vec::new();
    let mut encoder = png::Encoder::new(&mut output, image.width as u32, image.height as u32);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(&image.bytes)?;
    writer.finish()?;
    anyhow::ensure!(
        output.len() <= MAX_IMAGE_BYTES,
        "clipboard PNG exceeds the paste limit"
    );
    Ok(output)
}

/// Keep pasted screenshots available to commands for the life of their pane.
#[derive(Default)]
pub(crate) struct ImagePastes {
    files: Vec<tempfile::TempPath>,
    bytes: usize,
}

impl ImagePastes {
    pub(crate) fn save(&mut self, png: &[u8]) -> anyhow::Result<&Path> {
        use std::io::Write as _;

        anyhow::ensure!(
            self.files.len() < 64 && self.bytes + png.len() <= 4 * MAX_IMAGE_BYTES,
            "this pane has reached its temporary image paste limit"
        );
        let mut file = tempfile::Builder::new()
            .prefix("teal-paste-")
            .suffix(".png")
            .tempfile()?;
        file.write_all(png)?;
        self.bytes += png.len();
        self.files.push(file.into_temp_path());
        Ok(self.files.last().expect("just pushed").as_ref())
    }
}

/// URI list for protocol-aware clients. These are local references, not file
/// contents; a remote client cannot open them without an explicit transfer.
pub(crate) fn file_uris(paths: &[PathBuf]) -> String {
    let mut output = String::new();
    for path in paths {
        let Some(path) = path.to_str().filter(|_| path.is_absolute()) else {
            continue;
        };
        let normalized;
        let url_path = if cfg!(windows) {
            normalized = path.replace('\\', "/");
            if normalized.starts_with("//./") {
                continue;
            }
            output.push_str("file://");
            if let Some(unc) = normalized.strip_prefix("//?/UNC/") {
                unc
            } else if let Some(drive) = normalized.strip_prefix("//?/") {
                output.push('/');
                drive
            } else if let Some(unc) = normalized.strip_prefix("//") {
                unc
            } else {
                output.push('/');
                &normalized
            }
        } else {
            output.push_str("file://");
            path
        };
        for byte in url_path.bytes() {
            if byte.is_ascii_alphanumeric() || b"-._~/:".contains(&byte) {
                output.push(char::from(byte));
            } else {
                write!(output, "%{byte:02X}").expect("writing to a String");
            }
        }
        output.push_str("\r\n");
    }
    output
}

/// Adapt file arguments to the shell that was launched in the pane.
pub(crate) enum PathSyntax {
    Posix,
    PowerShell,
    Cmd,
    #[cfg(windows)]
    Wsl(Vec<std::ffi::OsString>),
}

impl PathSyntax {
    pub(crate) fn for_command(argv: &[std::ffi::OsString]) -> Self {
        if cfg!(windows) {
            let program = argv
                .first()
                .and_then(|program| Path::new(program).file_stem())
                .and_then(|stem| stem.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            match program.as_str() {
                "cmd" => return Self::Cmd,
                "bash" | "sh" | "zsh" | "fish" => return Self::Posix,
                #[cfg(windows)]
                "wsl" => {
                    let distribution = argv[1..]
                        .windows(2)
                        .take_while(|args| {
                            !matches!(args[0].to_str(), Some("--" | "--exec" | "-e"))
                        })
                        .find(|args| args[0] == "-d" || args[0] == "--distribution");
                    return Self::Wsl(distribution.map_or_else(Vec::new, |args| {
                        vec!["--distribution".into(), args[1].clone()]
                    }));
                }
                _ => return Self::PowerShell,
            }
        }
        Self::Posix
    }

    pub(crate) fn quote_paths(&self, paths: &[impl AsRef<Path>]) -> anyhow::Result<String> {
        let mut arguments = Vec::with_capacity(paths.len());
        for path in paths {
            let path = path.as_ref();
            #[cfg(windows)]
            let translated;
            #[cfg(windows)]
            let path = if let Self::Wsl(flags) = self {
                use ::windows::Win32::System::Threading::CREATE_NO_WINDOW;
                use std::os::windows::process::CommandExt as _;

                let system_root = std::env::var_os("SystemRoot")
                    .ok_or_else(|| anyhow::anyhow!("could not locate wsl.exe"))?;
                let output = std::process::Command::new(
                    PathBuf::from(system_root).join("System32").join("wsl.exe"),
                )
                .creation_flags(CREATE_NO_WINDOW.0)
                .args(flags)
                .args(["--exec", "wslpath", "-a", "-u"])
                .arg(path)
                .output()?;
                anyhow::ensure!(
                    output.status.success(),
                    "could not translate the path for WSL"
                );
                translated = PathBuf::from(
                    std::str::from_utf8(&output.stdout)?.trim_end_matches(['\r', '\n']),
                );
                &translated
            } else {
                path
            };
            arguments.push(self.quote(path)?);
        }
        Ok(arguments.join(" "))
    }

    fn quote(&self, path: &Path) -> anyhow::Result<String> {
        let path = path
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("path is not UTF-8"))?;
        anyhow::ensure!(
            !path.is_empty() && !path.chars().any(char::is_control),
            "cannot paste an empty path or a path containing control characters"
        );
        Ok(match self {
            Self::Posix => format!("'{}'", path.replace('\'', "'\\''")),
            #[cfg(windows)]
            Self::Wsl(_) => format!("'{}'", path.replace('\'', "'\\''")),
            Self::PowerShell => {
                let mut quoted = String::from("'");
                for ch in path.chars() {
                    if matches!(ch, '\'' | '\u{2018}' | '\u{2019}' | '\u{201a}' | '\u{201b}') {
                        quoted.push(ch);
                    }
                    quoted.push(ch);
                }
                quoted.push('\'');
                quoted
            }
            Self::Cmd => {
                anyhow::ensure!(
                    !path.contains(['%', '!', '"']),
                    "path contains characters that cmd.exe may expand"
                );
                format!("\"{path}\"")
            }
        })
    }
}

/// Read UTF-8 text from the system clipboard.
///
/// Non-text clipboard contents are reported as an arboard error. Callers that
/// paste must still check the returned text with
/// [`crate::input::paste::is_safe_with`] before writing it to the PTY.
pub fn read_text() -> Result<String, arboard::Error> {
    let mut clipboard = arboard::Clipboard::new()?;
    clipboard.get_text()
}

/// Replace the system clipboard with UTF-8 text. An empty string clears it.
pub fn write_text(text: &str) -> Result<(), arboard::Error> {
    let mut clipboard = arboard::Clipboard::new()?;
    if text.is_empty() {
        clipboard.clear()
    } else {
        clipboard.set_text(text)
    }
}

/// Replace the X11 primary selection with UTF-8 text.
#[cfg(all(
    unix,
    not(any(target_os = "macos", target_os = "android", target_os = "emscripten"))
))]
pub fn write_primary_text(text: &str) -> Result<(), arboard::Error> {
    use arboard::{LinuxClipboardKind, SetExtLinux};
    arboard::Clipboard::new()?
        .set()
        .clipboard(LinuxClipboardKind::Primary)
        .text(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_paste_quotes_each_argument_and_rejects_control_characters() {
        let paths = [
            PathBuf::from("/tmp/a b.png"),
            PathBuf::from("/tmp/it's.txt"),
        ];
        assert_eq!(
            PathSyntax::Posix.quote_paths(&paths).unwrap(),
            "'/tmp/a b.png' '/tmp/it'\\''s.txt'"
        );
        assert_eq!(
            PathSyntax::PowerShell.quote_paths(&paths).unwrap(),
            "'/tmp/a b.png' '/tmp/it''s.txt'"
        );
        assert!(PathSyntax::Cmd.quote(Path::new(r"C:\%PATH%.png")).is_err());
        assert!(PathSyntax::Posix.quote(Path::new("/tmp/a\nb")).is_err());
        assert!(PathSyntax::Posix.quote(Path::new("/tmp/a\u{1b}b")).is_err());

        let mut data = PathSyntax::Posix.quote_paths(&paths).unwrap().into_bytes();
        let bytes = crate::input::winit_bridge::encode_paste(
            &mut data,
            crate::input::paste::Options { bracketed: true },
        );
        assert_eq!(
            bytes,
            b"\x1b[200~'/tmp/a b.png' '/tmp/it'\\''s.txt'\x1b[201~"
        );
    }

    #[test]
    fn clipboard_without_text_signals_only_a_bracketed_application() {
        use crate::input::{paste::Options, winit_bridge::encode_paste};

        assert!(encode_paste(&mut [], Options { bracketed: false }).is_empty());
        assert_eq!(
            encode_paste(&mut [], Options { bracketed: true }),
            b"\x1b[200~\x1b[201~"
        );
    }

    #[test]
    fn file_uri_list_encodes_path_separators_and_reserved_bytes() {
        let (path, expected) = if cfg!(windows) {
            (
                r"C:\My files\é#1.png",
                "file:///C:/My%20files/%C3%A9%231.png\r\n",
            )
        } else {
            ("/tmp/é#1.png", "file:///tmp/%C3%A9%231.png\r\n")
        };
        assert_eq!(
            file_uris(&[PathBuf::from("relative"), PathBuf::from(path)]),
            expected
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn clipboard_image_encodes_as_png_and_lasts_until_pane_cleanup() {
        let png = encode_png(arboard::ImageData {
            width: 1,
            height: 1,
            bytes: [8, 16, 32, 255].as_slice().into(),
        })
        .unwrap();
        let mut reader = png::Decoder::new(std::io::Cursor::new(&png))
            .read_info()
            .unwrap();
        let mut pixel = [0; 4];
        reader.next_frame(&mut pixel).unwrap();
        assert_eq!(pixel, [8, 16, 32, 255]);

        let mut files = ImagePastes::default();
        let path = files.save(&png).unwrap().to_owned();
        assert_eq!(std::fs::read(&path).unwrap(), png);
        drop(files);
        assert!(!path.exists());
    }
}
