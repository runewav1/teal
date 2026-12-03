//! Acrylic/transparent window backdrop for the Direct3D 12 renderer.
//!
//! The reference is Windows Terminal's `TermControl`
//! (`_InitializeBackgroundBrush`, `_changeBackgroundColor`,
//! `_changeBackgroundOpacity`): the terminal background becomes the tint color,
//! the configured opacity becomes the tint opacity, and a solid brush is the
//! fallback when the compositor cannot provide acrylic.
//!
//! # Chosen Windows APIs
//!
//! A swap chain created with `CreateSwapChainForHwnd` must use
//! `DXGI_ALPHA_MODE_IGNORE`; DWM then treats the surface as opaque. Teal
//! therefore switches to a composition swap chain
//! (`CreateSwapChainForComposition`, `DXGI_ALPHA_MODE_PREMULTIPLIED`) hosted by
//! a DirectComposition visual on the same HWND whenever acrylic is enabled.
//! The opaque path keeps the simpler HWND swap chain.
//!
//! The blurred material is the Windows 11 system backdrop
//! (`DwmSetWindowAttribute(DWMWA_SYSTEMBACKDROP_TYPE, DWMSBT_TRANSIENTWINDOW)`,
//! the acrylic variant of `IslandWindow::UseMica`). `DWMWA_SYSTEMBACKDROP_TYPE`
//! paints behind the whole window, including the client area, so the frame is
//! deliberately not extended: `DwmExtendFrameIntoClientArea` with `-1` margins
//! makes DWM draw the native caption buttons over a borderless client area,
//! which Teal has no titlebar to host.
//!
//! Windows 10 (and Windows 11 before 22H2) reject that attribute; there the
//! undocumented acrylic accent (`SetWindowCompositionAttribute` with
//! `ACCENT_ENABLE_ACRYLICBLURBEHIND`) is used instead. The accent is only a
//! fallback: on current Windows 11 builds it renders an opaque black material
//! under a DirectComposition window.
//!
//! If neither material is available the composition surface is kept without
//! blur, which is Windows Terminal's plain "opacity" mode. Only a failure of
//! DirectComposition itself makes the caller fall back to the opaque HWND swap
//! chain.
//!
//! # Tint
//!
//! Both materials only provide the blur; the terminal tint is written by the
//! renderer itself. The clear color is
//! `background * opacity` with alpha `opacity`, which is already premultiplied
//! for the composition swap chain. Default-background cells are skipped by the
//! text pipeline, so only non-default cell backgrounds, glyphs, decorations,
//! and cursors are drawn at full opacity over the tint.

use std::ffi::c_void;
use std::mem::size_of;

use anyhow::{Context, Result};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::DirectComposition::{
    DCompositionCreateDevice2, IDCompositionDesktopDevice, IDCompositionTarget,
    IDCompositionVisual2,
};
use windows::Win32::Graphics::Dwm::{
    DWM_SYSTEMBACKDROP_TYPE, DWMSBT_NONE, DWMSBT_TRANSIENTWINDOW, DWMWA_SYSTEMBACKDROP_TYPE,
    DwmExtendFrameIntoClientArea, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Dxgi::IDXGISwapChain3;
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::WM_NCACTIVATE;
use windows::core::{IUnknown, s, w};

use crate::renderer::BackdropOptions;

pub(in crate::renderer) fn apply_env_overrides(options: &mut BackdropOptions) {
    let enabled = |value: &std::ffi::OsStr| {
        matches!(
            value.to_string_lossy().trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    };
    if let Some(value) = std::env::var_os("TEAL_ACRYLIC") {
        options.enabled = enabled(&value);
    }
    if let Some(value) = std::env::var_os("TEAL_ACRYLIC_KEEP_UNFOCUSED") {
        options.keep_unfocused = enabled(&value);
    }
    if let Some(value) = std::env::var_os("TEAL_BACKGROUND_OPACITY") {
        let value = value.to_string_lossy();
        match value.trim().parse::<f32>() {
            Ok(opacity) if opacity.is_finite() => {
                options.opacity = opacity.clamp(0.0, 1.0);
            }
            _ => eprintln!(
                "teal: ignoring invalid TEAL_BACKGROUND_OPACITY={value:?} \
                 (expected 0.0..=1.0); using {}",
                options.opacity
            ),
        }
    }
    if let Some(value) = std::env::var_os("TEAL_ACRYLIC_TINT") {
        let value = value.to_string_lossy();
        match parse_hex_color(value.trim()) {
            Some(tint) => options.tint = Some(tint),
            None => eprintln!(
                "teal: ignoring invalid TEAL_ACRYLIC_TINT={value:?} \
                 (expected RRGGBB); using the configured background"
            ),
        }
    }
}

fn parse_hex_color(value: &str) -> Option<[u8; 3]> {
    let value = value.strip_prefix('#').unwrap_or(value);
    if value.len() != 6 || !value.is_ascii() {
        return None;
    }
    let r = u8::from_str_radix(&value[0..2], 16).ok()?;
    let g = u8::from_str_radix(&value[2..4], 16).ok()?;
    let b = u8::from_str_radix(&value[4..6], 16).ok()?;
    Some([r, g, b])
}

#[test]
fn parses_hex_colors() {
    assert_eq!(parse_hex_color("ff8000"), Some([0xff, 0x80, 0x00]));
    assert_eq!(parse_hex_color("#00FF10"), Some([0x00, 0xff, 0x10]));
    assert_eq!(parse_hex_color("12345"), None);
    assert_eq!(parse_hex_color("gg0000"), None);
    assert_eq!(parse_hex_color(""), None);
}

const BACKDROP_SUBCLASS_ID: usize = 0x4d49;

const WCA_ACCENT_POLICY: i32 = 19;
const ACCENT_STATE_NORMAL: i32 = 0;
const ACCENT_ENABLE_ACRYLICBLURBEHIND: i32 = 4;
/// `ACCENT_FLAG_DRAW_*` are not needed; 2 is the value used by the original
/// acrylic samples to request a gradient-compatible blur.
const ACCENT_DEFAULT_FLAGS: u32 = 2;
/// The blur is untinted; the renderer draws the terminal background tint into
/// the swap chain so it tracks `RenderState` colors and `TEAL_ACRYLIC_TINT`.
const ACCENT_TRANSPARENT_TINT: u32 = 0x0000_0000;

/// Which Windows composition path ended up providing the blur.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackdropKind {
    /// Windows 11 22H2+ `DWMSBT_TRANSIENTWINDOW` acrylic.
    SystemBackdrop,
    /// Windows 10 `ACCENT_ENABLE_ACRYLICBLURBEHIND`.
    AcrylicAccent,
    /// No blur material; the surface is only translucent.
    Transparent,
}

impl BackdropKind {
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::SystemBackdrop => "acrylic (DWMWA_SYSTEMBACKDROP_TYPE)",
            Self::AcrylicAccent => "acrylic (SetWindowCompositionAttribute)",
            Self::Transparent => "translucent (no blur material available)",
        }
    }
}

#[repr(C)]
struct AccentPolicy {
    state: i32,
    flags: u32,
    gradient_color: u32,
    animation_id: u32,
}

#[repr(C)]
struct WindowCompositionAttributeData {
    attribute: i32,
    data: *mut c_void,
    size: usize,
}

type SetWindowCompositionAttributeFn =
    unsafe extern "system" fn(HWND, *mut WindowCompositionAttributeData) -> i32;

/// A DirectComposition visual hosting the composition swap chain, plus the
/// compositor blur behind it.
///
/// Dropping this detaches the swap chain from the visual and asks Windows to
/// stop compositing the blur, so the renderer can fall back to the opaque HWND
/// swap chain at runtime.
pub struct Backdrop {
    hwnd: HWND,
    device: IDCompositionDesktopDevice,
    /// Held to keep the composition target (and its root visual) alive.
    _target: IDCompositionTarget,
    visual: IDCompositionVisual2,
    kind: BackdropKind,
    /// Whether the system-backdrop subclass that keeps the material active
    /// while the window is unfocused is installed.
    keep_unfocused: bool,
}

impl Backdrop {
    /// Attach `swap_chain` to `hwnd` and enable the best available blur
    /// material.
    ///
    /// Returns an error only when DirectComposition is unavailable. The caller
    /// is expected to destroy the composition swap chain and create an opaque
    /// HWND swap chain in that case. A missing blur material is not an error;
    /// see [`BackdropKind::Transparent`].
    pub(crate) fn attach(
        hwnd: HWND,
        swap_chain: &IDXGISwapChain3,
        keep_unfocused: bool,
    ) -> Result<Self> {
        // The host is responsible for creating the window with
        // `WS_EX_NOREDIRECTIONBITMAP` (winit `with_no_redirection_bitmap`).
        // Without it DWM keeps a redirection surface next to the composition
        // visual, and newly exposed window pixels after a resize can stay
        // black until something repaints that region. Windows Terminal creates
        // its island window with the same style. The style cannot be applied
        // after creation: `SetWindowLongPtrW` rejects it with
        // `ERROR_INVALID_PARAMETER`.
        let attached = (|| -> Result<(IDCompositionDesktopDevice, IDCompositionTarget, IDCompositionVisual2, BackdropKind, bool)> {
            let device: IDCompositionDesktopDevice =
                unsafe { DCompositionCreateDevice2(None::<&IUnknown>) }
                    .context("DCompositionCreateDevice2 is unavailable")?;
            let target = unsafe { device.CreateTargetForHwnd(hwnd, true) }
                .context("failed to create a DirectComposition target for the window")?;
            let visual = unsafe { device.CreateVisual() }
                .context("failed to create a DirectComposition visual")?;

            unsafe {
                target
                    .SetRoot(&visual)
                    .context("failed to set the DirectComposition root visual")?;
                visual
                    .SetContent(swap_chain)
                    .context("failed to attach the swap chain to DirectComposition")?;
                device
                    .Commit()
                    .context("failed to commit the DirectComposition tree")?;
            }

            let kind = enable_material(hwnd);
            let keep_unfocused = kind == BackdropKind::SystemBackdrop && keep_unfocused;
            if keep_unfocused {
                unsafe {
                    let _ = SetWindowSubclass(
                        hwnd,
                        Some(backdrop_subclass_proc),
                        BACKDROP_SUBCLASS_ID,
                        0,
                    );
                }
            }
            Ok((device, target, visual, kind, keep_unfocused))
        })();

        match attached {
            Ok((device, target, visual, kind, keep_unfocused)) => Ok(Self {
                hwnd,
                device,
                _target: target,
                visual,
                kind,
                keep_unfocused,
            }),
            Err(err) => Err(err),
        }
    }

    pub(crate) const fn kind(&self) -> BackdropKind {
        self.kind
    }

    /// Install or remove the subclass that keeps the system backdrop active
    /// while the window is unfocused.
    ///
    /// This applies on config reload without recreating the composition
    /// surface. It is a no-op for the accent and translucent fallbacks, which
    /// do not use the system backdrop.
    pub(crate) fn set_keep_unfocused(&mut self, keep: bool) {
        if self.kind != BackdropKind::SystemBackdrop || self.keep_unfocused == keep {
            return;
        }
        unsafe {
            if keep {
                let _ = SetWindowSubclass(
                    self.hwnd,
                    Some(backdrop_subclass_proc),
                    BACKDROP_SUBCLASS_ID,
                    0,
                );
            } else {
                let _ = RemoveWindowSubclass(
                    self.hwnd,
                    Some(backdrop_subclass_proc),
                    BACKDROP_SUBCLASS_ID,
                );
            }
        }
        self.keep_unfocused = keep;
    }

    /// Commit pending DirectComposition changes.
    ///
    /// `Present` and `Commit` are asynchronous relative to each other; keeping
    /// them paired avoids the compositor showing a stale surface geometry
    /// after a resize.
    pub(crate) fn commit(&self) -> Result<()> {
        unsafe { self.device.Commit() }.context("failed to commit the DirectComposition tree")
    }
}

impl Drop for Backdrop {
    fn drop(&mut self) {
        // Release the swap chain from the visual before the renderer drops its
        // last reference.
        unsafe {
            let _ = self.visual.SetContent(None::<&IUnknown>);
            let _ = self.device.Commit();
        }
        if self.keep_unfocused {
            unsafe {
                let _ = RemoveWindowSubclass(
                    self.hwnd,
                    Some(backdrop_subclass_proc),
                    BACKDROP_SUBCLASS_ID,
                );
            }
        }
        disable_backdrop(self.hwnd, self.kind);
    }
}

/// Turn the acrylic accent on or off. `SetWindowCompositionAttribute` is not
/// part of the public `windows` metadata, so it is resolved dynamically and a
/// missing export simply reports failure.
fn set_accent(hwnd: HWND, state: i32) -> bool {
    let Ok(user32) = (unsafe { GetModuleHandleW(w!("user32.dll")) }) else {
        return false;
    };
    let proc = unsafe { GetProcAddress(user32, s!("SetWindowCompositionAttribute")) };
    let Some(proc) = proc else {
        return false;
    };
    // SAFETY: `user32.dll` exports this function with the documented
    // `SetWindowCompositionAttribute(HWND, WINDOWCOMPOSITIONATTRIBDATA*)`
    // signature used by Windows Terminal and other Win32 apps.
    let set_window_composition_attribute: SetWindowCompositionAttributeFn =
        unsafe { std::mem::transmute(proc) };

    let mut policy = AccentPolicy {
        state,
        flags: if state == ACCENT_STATE_NORMAL {
            0
        } else {
            ACCENT_DEFAULT_FLAGS
        },
        gradient_color: ACCENT_TRANSPARENT_TINT,
        animation_id: 0,
    };
    let mut data = WindowCompositionAttributeData {
        attribute: WCA_ACCENT_POLICY,
        data: &mut policy as *mut AccentPolicy as *mut c_void,
        size: size_of::<AccentPolicy>(),
    };

    unsafe { set_window_composition_attribute(hwnd, &mut data) != 0 }
}

/// Enable the best available blur material behind the composition visual.
fn enable_material(hwnd: HWND) -> BackdropKind {
    if enable_system_backdrop(hwnd).is_ok() {
        BackdropKind::SystemBackdrop
    } else if set_accent(hwnd, ACCENT_ENABLE_ACRYLICBLURBEHIND) {
        BackdropKind::AcrylicAccent
    } else {
        BackdropKind::Transparent
    }
}

fn enable_system_backdrop(hwnd: HWND) -> Result<()> {
    set_system_backdrop(hwnd, DWMSBT_TRANSIENTWINDOW)
        .context("DwmSetWindowAttribute(DWMWA_SYSTEMBACKDROP_TYPE) failed")?;
    // The system backdrop covers the client area without a frame extension.
    // Clearing the margins (rather than extending the frame with -1) keeps DWM
    // from drawing the native caption buttons over the terminal.
    if let Err(err) = extend_frame(hwnd, 0) {
        let _ = set_system_backdrop(hwnd, DWMSBT_NONE);
        return Err(err).context("DwmExtendFrameIntoClientArea failed");
    }
    Ok(())
}

fn set_system_backdrop(hwnd: HWND, kind: DWM_SYSTEMBACKDROP_TYPE) -> windows::core::Result<()> {
    unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE,
            &kind as *const _ as *const c_void,
            size_of::<DWM_SYSTEMBACKDROP_TYPE>() as u32,
        )
    }
}

fn extend_frame(hwnd: HWND, margin: i32) -> windows::core::Result<()> {
    let margins = MARGINS {
        cxLeftWidth: margin,
        cxRightWidth: margin,
        cyTopHeight: margin,
        cyBottomHeight: margin,
    };
    unsafe { DwmExtendFrameIntoClientArea(hwnd, &margins) }
}

/// Best-effort teardown. Failure is expected on unsupported systems and on
/// shutdown races with DWM, and is not actionable.
fn disable_backdrop(hwnd: HWND, kind: BackdropKind) {
    match kind {
        BackdropKind::SystemBackdrop => {
            let _ = set_system_backdrop(hwnd, DWMSBT_NONE);
            let _ = extend_frame(hwnd, 0);
        }
        BackdropKind::AcrylicAccent => {
            let _ = set_accent(hwnd, ACCENT_STATE_NORMAL);
        }
        BackdropKind::Transparent => {}
    }
}

/// Keep the system backdrop active when the window loses activation.
///
/// DWM replaces a system backdrop with a solid fallback for an inactive
/// window. Returning `TRUE` from `WM_NCACTIVATE` tells Windows the active
/// non-client state is handled, so DWM keeps the material. The subclass is
/// only installed when `background-blur-unfocused` is enabled.
unsafe extern "system" fn backdrop_subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    if msg == WM_NCACTIVATE && wparam.0 == 0 {
        let _ = set_system_backdrop(hwnd, DWMSBT_TRANSIENTWINDOW);
        return LRESULT(1);
    }
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}
