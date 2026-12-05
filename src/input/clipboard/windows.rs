//! Native clipboard PNG, with Windows' synthesized bitmap as the fallback.

use std::sync::OnceLock;

use anyhow::{Context, Result, ensure};
use windows::Win32::Foundation::{HGLOBAL, RPC_E_CHANGED_MODE};
use windows::Win32::Graphics::Gdi::{BITMAP, GetObjectW, HBITMAP, HGDIOBJ, HPALETTE};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_ContainerFormatPng, GUID_WICPixelFormat24bppBGR, IWICBitmap,
    IWICBitmapSource, IWICImagingFactory, WICBitmapEncoderNoCache, WICBitmapIgnoreAlpha,
    WICConvertBitmapSource,
};
use windows::Win32::System::Com::StructuredStorage::CreateStreamOnHGlobal;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
    STREAM_SEEK_END, STREAM_SEEK_SET,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, GetClipboardData, GetClipboardSequenceNumber, IsClipboardFormatAvailable,
    OpenClipboard, RegisterClipboardFormatW,
};
use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
use windows::Win32::System::Ole::{CF_BITMAP, CF_HDROP, CF_PALETTE, CF_UNICODETEXT};
use windows::core::{IUnknown, w};

use super::{Formats, MAX_IMAGE_BYTES};

pub(super) fn sequence() -> u32 {
    // SAFETY: this query has no preconditions.
    unsafe { GetClipboardSequenceNumber() }
}

pub(super) fn formats() -> Formats {
    [
        available(CF_UNICODETEXT.0 as u32),
        available(CF_HDROP.0 as u32),
        available(png_format()) || available(CF_BITMAP.0 as u32),
    ]
}

pub(super) fn read_png() -> Result<Option<Vec<u8>>> {
    let format = png_format();
    let bitmap = CF_BITMAP.0 as u32;
    if !available(format) && !available(bitmap) {
        return Ok(None);
    }
    // SAFETY: this guard closes the thread's clipboard on all exit paths.
    unsafe { OpenClipboard(None)? };
    let clipboard = OpenedClipboard;
    if available(format) {
        if let Ok(image) = clipboard.png_bytes(format) {
            return Ok(Some(image));
        }
        if !available(bitmap) {
            anyhow::bail!("invalid or oversized clipboard PNG");
        }
    }
    // Windows synthesizes CF_BITMAP from CF_DIB and CF_DIBV5, so there is
    // no need to parse packed DIB headers or invent a BMP file header.
    let (_com, factory) = wic_factory()?;
    let source = clipboard.bitmap(&factory)?;
    encode_png(&factory, &source).map(Some)
}

fn encode_png(factory: &IWICImagingFactory, source: &IWICBitmapSource) -> Result<Vec<u8>> {
    // SAFETY: all interfaces are live on this COM apartment.
    unsafe {
        let mut pixel_format = GUID_WICPixelFormat24bppBGR;
        let stream = CreateStreamOnHGlobal(HGLOBAL::default(), true)?;
        let encoder = factory.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())?;
        encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;
        let (mut frame, mut options) = (None, None);
        encoder.CreateNewFrame(&mut frame, &mut options)?;
        let frame = frame.context("WIC did not provide a PNG frame")?;
        frame.Initialize(options.as_ref())?;
        frame.SetPixelFormat(&mut pixel_format)?;
        let source = WICConvertBitmapSource(&pixel_format, source)?;
        frame.WriteSource(&source, std::ptr::null())?;
        frame.Commit()?;
        encoder.Commit()?;

        let mut len = 0;
        stream.Seek(0, STREAM_SEEK_END, Some(&mut len))?;
        ensure!(
            len > 0 && len <= MAX_IMAGE_BYTES as u64,
            "encoded image exceeds paste limit"
        );
        stream.Seek(0, STREAM_SEEK_SET, None)?;
        let mut png = vec![0; len as usize];
        let mut read = 0;
        stream
            .Read(png.as_mut_ptr().cast(), len as u32, Some(&mut read))
            .ok()?;
        ensure!(u64::from(read) == len, "incomplete WIC PNG");
        Ok(png)
    }
}

fn png_format() -> u32 {
    static FORMAT: OnceLock<u32> = OnceLock::new();
    // SAFETY: static NUL-terminated format name.
    *FORMAT.get_or_init(|| unsafe { RegisterClipboardFormatW(w!("PNG")) })
}

fn available(format: u32) -> bool {
    // SAFETY: format IDs are integer identifiers.
    format != 0 && unsafe { IsClipboardFormatAvailable(format).is_ok() }
}

struct OpenedClipboard;

impl OpenedClipboard {
    fn png_bytes(&self, format: u32) -> Result<Vec<u8>> {
        // SAFETY: the clipboard is open. The HGLOBAL stays owned by the
        // clipboard and the byte slice is used only while the handle is locked.
        unsafe {
            let block = HGLOBAL(GetClipboardData(format)?.0);
            let len = GlobalSize(block);
            ensure!(len <= MAX_IMAGE_BYTES, "clipboard PNG exceeds paste limit");
            let ptr = GlobalLock(block).cast::<u8>();
            ensure!(!ptr.is_null(), "could not lock clipboard PNG");
            let bytes = std::slice::from_raw_parts(ptr, len);
            let image = png_payload(bytes).map(<[u8]>::to_vec);
            let _ = GlobalUnlock(block);
            image.context("invalid clipboard PNG")
        }
    }

    fn bitmap(&self, factory: &IWICImagingFactory) -> Result<IWICBitmap> {
        // SAFETY: the clipboard owns the GDI handles until this guard drops,
        // after WIC finishes consuming the image.
        unsafe {
            let bitmap = GetClipboardData(CF_BITMAP.0 as u32)?;
            let palette = GetClipboardData(CF_PALETTE.0 as u32).unwrap_or_default();
            let mut info = BITMAP::default();
            let size = std::mem::size_of::<BITMAP>() as i32;
            ensure!(
                GetObjectW(
                    HGDIOBJ(bitmap.0),
                    size,
                    Some((&mut info as *mut BITMAP).cast())
                ) == size,
                "could not determine clipboard bitmap size"
            );
            let pixels = i64::from(info.bmWidth) * i64::from(info.bmHeight);
            ensure!(
                pixels > 0 && pixels <= (MAX_IMAGE_BYTES / 4) as i64,
                "clipboard bitmap exceeds paste limit"
            );
            Ok(factory.CreateBitmapFromHBITMAP(
                HBITMAP(bitmap.0),
                HPALETTE(palette.0),
                WICBitmapIgnoreAlpha,
            )?)
        }
    }
}

impl Drop for OpenedClipboard {
    fn drop(&mut self) {
        // SAFETY: this guard owns the open clipboard.
        let _ = unsafe { CloseClipboard() };
    }
}

/// Exclude HGLOBAL padding after IEND before passing bytes to an application.
fn png_payload(bytes: &[u8]) -> Option<&[u8]> {
    let mut chunks = bytes.strip_prefix(b"\x89PNG\r\n\x1a\n")?;
    if chunks.get(4..8)? != b"IHDR" || chunks.get(..4)? != [0, 0, 0, 13] {
        return None;
    }
    let width = u32::from_be_bytes(chunks.get(8..12)?.try_into().ok()?);
    let height = u32::from_be_bytes(chunks.get(12..16)?.try_into().ok()?);
    if width == 0
        || height == 0
        || u64::from(width) * u64::from(height) > (MAX_IMAGE_BYTES / 4) as u64
    {
        return None;
    }
    loop {
        let len = u32::from_be_bytes(chunks.get(..4)?.try_into().ok()?) as usize;
        let kind = chunks.get(4..8)?;
        chunks = chunks.get(len.checked_add(12)?..)?;
        if kind == b"IEND" && len == 0 {
            return Some(&bytes[..bytes.len() - chunks.len()]);
        }
    }
}

struct ComGuard(bool);

fn wic_factory() -> Result<(ComGuard, IWICImagingFactory)> {
    // SAFETY: this balances any successful COM initialization on this thread.
    let result = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let guard = ComGuard(if result == RPC_E_CHANGED_MODE {
        false // The thread already has a different COM apartment.
    } else {
        result.ok()?;
        true
    });
    // SAFETY: COM is initialized and this is an in-process WIC factory.
    let factory = unsafe {
        CoCreateInstance(
            &CLSID_WICImagingFactory,
            None::<&IUnknown>,
            CLSCTX_INPROC_SERVER,
        )?
    };
    Ok((guard, factory))
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: balances this thread's successful initialization.
            unsafe { CoUninitialize() };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wic_encodes_and_png_payload_ignores_clipboard_padding() {
        let (_com, factory) = wic_factory().unwrap();
        // SAFETY: the one-row source uses the specified 24-bit format and stride.
        let source = unsafe {
            factory.CreateBitmapFromMemory(1, 1, &GUID_WICPixelFormat24bppBGR, 3, &[20, 35, 50])
        }
        .unwrap();
        let mut png = encode_png(&factory, &source).unwrap();
        let len = png.len();
        png.extend_from_slice(&[0; 16]);
        assert_eq!(png_payload(&png), Some(&png[..len]));
        assert!(png_payload(&png[..len - 1]).is_none());
    }
}
