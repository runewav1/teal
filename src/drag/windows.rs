//! OLE runs on the winit STA. The shell owns the modal pointer loop and
//! negotiates copy/move with the target; no system clipboard is modified.
use super::{Context, Offer, Operation, Outcome, Result, paths};
use windows::Win32::{
    Foundation::{GlobalFree, HWND},
    System::{
        Com::{DVASPECT_CONTENT, FORMATETC, IDataObject, STGMEDIUM, STGMEDIUM_0, TYMED_HGLOBAL},
        DataExchange::RegisterClipboardFormatW,
        Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock},
        Ole::{CF_HDROP, CF_UNICODETEXT, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_MOVE},
    },
    UI::{
        Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON},
        Shell::{SHCreateDataObject, SHDoDragDrop},
    },
};
use windows::core::HSTRING;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

fn set(object: &IDataObject, format: u16, data: &[u8]) -> Result<()> {
    let spec = FORMATETC {
        cfFormat: format,
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
        ..Default::default()
    };
    // SAFETY: The handle is owned here until SetData succeeds. The allocation
    // is locked for exactly the copy, and released on every failure path.
    unsafe {
        let memory = GlobalAlloc(GMEM_MOVEABLE, data.len().max(1))?;
        let dst = GlobalLock(memory).cast::<u8>();
        if dst.is_null() {
            let _ = GlobalFree(Some(memory));
            anyhow::bail!("cannot lock drag data");
        }
        if data.is_empty() {
            dst.write(0);
        } else {
            dst.copy_from_nonoverlapping(data.as_ptr(), data.len());
        }
        let _ = GlobalUnlock(memory);
        let medium = STGMEDIUM {
            tymed: TYMED_HGLOBAL.0 as u32,
            u: STGMEDIUM_0 { hGlobal: memory },
            ..Default::default()
        };
        if let Err(err) = object.SetData(&spec, &medium, true) {
            let _ = GlobalFree(Some(memory));
            return Err(err.into());
        }
    }
    Ok(())
}

fn wide(out: &mut Vec<u8>, text: &str) {
    out.extend(text.encode_utf16().chain([0]).flat_map(u16::to_le_bytes));
}

fn object(offer: &Offer) -> Result<IDataObject> {
    let object: IDataObject = unsafe { SHCreateDataObject(None, None, None)? };
    for item in &offer.items {
        let mime = std::str::from_utf8(&item.mime)?;
        if mime.eq_ignore_ascii_case("text/uri-list") {
            // DROPFILES, followed by a double-NUL-terminated UTF-16 list.
            let mut data = vec![0; 20];
            data[0] = 20;
            data[16] = 1;
            for path in paths(&item.data)? {
                wide(&mut data, path.to_str().context("invalid filename")?);
            }
            wide(&mut data, "");
            set(&object, CF_HDROP.0, &data)?;
        } else if mime.split(';').next() == Some("text/plain") {
            let mut data = Vec::new();
            wide(&mut data, std::str::from_utf8(&item.data)?);
            set(&object, CF_UNICODETEXT.0, &data)?;
        }
        let name = if mime == "image/png" { "PNG" } else { mime };
        let format = unsafe { RegisterClipboardFormatW(&HSTRING::from(name)) };
        anyhow::ensure!(format != 0, "could not register drag format");
        set(&object, format as u16, &item.data)?;
    }
    Ok(object)
}

pub(super) fn run(window: &winit::window::Window, offer: &Offer) -> Result<Outcome> {
    let RawWindowHandle::Win32(handle) = window.window_handle()?.as_raw() else {
        anyhow::bail!("missing HWND")
    };
    let object = object(offer)?;
    let hwnd = HWND(handle.hwnd.get() as *mut _);
    // SAFETY: winit owns this HWND and initialized OLE on this thread.
    let effect = unsafe {
        anyhow::ensure!(GetAsyncKeyState(VK_LBUTTON.0.into()) < 0, "drag released");
        SHDoDragDrop(
            Some(hwnd),
            &object,
            None,
            DROPEFFECT(offer.operations.protocol_value().into()),
        )?
    };
    Ok(Outcome::confirmed(
        match effect {
            DROPEFFECT_COPY => Operation::Copy,
            DROPEFFECT_MOVE => Operation::Move,
            _ => Operation::None,
        },
        0,
    ))
}

#[test]
fn shell_accepts_files_text_and_binary_formats() -> Result<()> {
    use crate::terminal::kitty::dnd::OwnedItem;
    use windows::Win32::System::Ole::{OleInitialize, OleUninitialize};
    unsafe {
        OleInitialize(None)?;
    }
    let result = object(&Offer {
        operations: Default::default(),
        items: vec![
            OwnedItem {
                mime: b"text/plain".to_vec(),
                data: b"test".to_vec(),
            },
            OwnedItem {
                mime: b"text/uri-list".to_vec(),
                data: b"file:///C:/a%20b\r\n".to_vec(),
            },
            OwnedItem {
                mime: b"application/octet-stream".to_vec(),
                data: vec![0, 255],
            },
        ],
    })
    .map(drop);
    unsafe {
        OleUninitialize();
    }
    result
}
