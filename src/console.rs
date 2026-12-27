//! Windows process console, independent of the terminals hosted by Teal.

use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::Console::{
    CONSOLE_MODE, DISABLE_NEWLINE_AUTO_RETURN, ENABLE_PROCESSED_OUTPUT, FreeConsole,
    GetConsoleMode, GetConsoleProcessList, GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE,
    SetConsoleCtrlHandler, SetConsoleMode,
};

pub(super) struct Output(Vec<(HANDLE, CONSOLE_MODE)>);

impl Output {
    pub(super) fn prepare() -> Self {
        let mut saved = Vec::new();
        // SAFETY: borrow standard handles; GetConsoleMode excludes pipes and files.
        unsafe {
            let _ = SetConsoleCtrlHandler(None, false);
            for slot in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
                let Ok(handle) = GetStdHandle(slot) else {
                    continue;
                };
                let mut mode = CONSOLE_MODE::default();
                if GetConsoleMode(handle, &mut mode).is_ok() {
                    let text = (mode | ENABLE_PROCESSED_OUTPUT) & !DISABLE_NEWLINE_AUTO_RETURN;
                    if SetConsoleMode(handle, text).is_ok() {
                        saved.push((handle, mode));
                    }
                }
            }
        }
        Self(saved)
    }

    pub(super) fn release_desktop(&mut self) {
        // SAFETY: only detach an automatically allocated, unshared console.
        // Handles become invalid, so never restore their modes afterward.
        unsafe {
            if GetConsoleProcessList(&mut [0; 2]) == 1 && FreeConsole().is_ok() {
                self.0.clear();
            }
        }
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        // SAFETY: restore in reverse order in case both slots share a console.
        for &(handle, mode) in self.0.iter().rev() {
            unsafe {
                let _ = SetConsoleMode(handle, mode);
            }
        }
    }
}
