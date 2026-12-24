//! The terminal VT action stream.
//!
//! This turns raw PTY bytes into [`Action`] values for a terminal
//! implementation. It handles the VT parser state machine, UTF-8 decoding,
//! and the mapping from CSI, ESC, OSC, DCS, and APC sequences to semantic
//! actions.
//!
//! This is a port of `src/terminal/stream.zig`.
//!
//! # Divergence from Ghostty
//!
//! - Ghostty uses Zig `comptime` tags so a handler only implements the
//!   actions it cares about. Rust uses a [`Handler`] trait. Every method has a
//!   default implementation, so a handler can override only the callbacks it
//!   needs. The default [`Handler::vt`] is empty; the typed callbacks default
//!   to forwarding to [`Handler::vt`] with an owned [`Action`]. Handlers that
//!   only implement `vt` therefore still observe every action, while handlers
//!   that override a typed callback avoid building the corresponding action.
//! - Ghostty's optional `vtRaw` hook and `vtPrintAscii` hook are represented
//!   by [`Handler::vt_raw`] (default: not intercepted) and
//!   [`Handler::print_ascii`] (default: per-codepoint prints). Rust cannot
//!   detect whether a handler overrides `vt_raw` at compile time, so the bulk
//!   APC, DCS, and OSC paths are always used; a raw-action handler sees scalar
//!   actions for everything the bulk paths do not dispatch directly. The
//!   default `dcs_put_slice` still offers every `DcsPut` to `vt_raw` before
//!   `dcs_put`, but APC payloads arrive through `apc_put_slice` and OSC
//!   payloads through the OSC parser rather than as raw
//!   `apc_put`/`osc_put` parser actions.
//! - Actions own their variable-length payloads so handlers can retain them.
//!   Handlers can opt in to borrowing CSI parameters for the duration of
//!   dispatch.
//! - ASCII, APC, and OSC runs use shared SIMD byte scanners. Mixed UTF-8
//!   runs use Rust's bulk validation and decoding; malformed or split
//!   codepoints and CSI parameters still use the scalar state machine.
//! - Continuation output goes to a `Vec<u8>` because partial UTF-8 bytes
//!   cannot be stored in a Rust `String`.
//! - Ghostty's "log unsupported once" counters are omitted; unsupported input
//!   is simply ignored.

use crate::terminal::ansi;
use crate::terminal::charsets;
use crate::terminal::csi;
use crate::terminal::device_attributes;
use crate::terminal::device_status;
use crate::terminal::kitty;
use crate::terminal::modes;
use crate::terminal::mouse;
use crate::terminal::osc;
use crate::terminal::parser;
use crate::terminal::sgr;
use crate::terminal::stream_continuation::{Pending, Tracker};
use crate::terminal::utf8_decoder::Utf8Decoder;
use crate::terminal::xt_checksum;

use parser::State;

/// The possible actions emitted by [`Stream`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Print(u32),
    PrintSlice(PrintSlice),
    PrintRepeat(usize),
    Bell,
    Backspace,
    HorizontalTab(u16),
    HorizontalTabBack(u16),
    Linefeed,
    CarriageReturn,
    Enquiry,
    InvokeCharset(InvokeCharset),
    CursorUp(CursorMovement),
    CursorDown(CursorMovement),
    CursorLeft(CursorMovement),
    CursorRight(CursorMovement),
    CursorCol(CursorMovement),
    CursorRow(CursorMovement),
    CursorColRelative(CursorMovement),
    CursorRowRelative(CursorMovement),
    CursorPos(CursorPos),
    CursorStyle(ansi::CursorStyle),
    EraseDisplayBelow(bool),
    EraseDisplayAbove(bool),
    EraseDisplayComplete(bool),
    EraseDisplayScrollback(bool),
    EraseDisplayScrollComplete(bool),
    EraseLineRight(bool),
    EraseLineLeft(bool),
    EraseLineComplete(bool),
    EraseLineRightUnlessPendingWrap(bool),
    DeleteChars(usize),
    EraseChars(usize),
    InsertLines(usize),
    InsertBlanks(usize),
    DeleteLines(usize),
    ScrollUp(usize),
    ScrollDown(usize),
    TabClearCurrent,
    TabClearAll,
    TabSet,
    TabReset,
    Index,
    NextLine,
    ReverseIndex,
    FullReset,
    SetMode(modes::Mode),
    ResetMode(modes::Mode),
    SaveMode(modes::Mode),
    RestoreMode(modes::Mode),
    RequestMode(modes::Mode),
    RequestModeUnknown(RawMode),
    TopAndBottomMargin(Margin),
    LeftAndRightMargin(Margin),
    LeftAndRightMarginAmbiguous,
    SaveCursor,
    RestoreCursor,
    ModifyKeyFormat(ansi::ModifyKeyFormat),
    MouseShiftCapture(bool),
    ProtectedModeOff,
    ProtectedModeIso,
    ProtectedModeDec,
    SizeReport(csi::SizeReportStyle),
    TitlePush(u16),
    TitlePushIcon(u16),
    TitlePop(u16),
    TitlePopIcon(u16),
    Xtversion,
    DeviceAttributes(device_attributes::Req),
    DeviceStatus(device_status::Request),
    KittyKeyboardQuery,
    KittyKeyboardPush(KittyKeyboardFlags),
    KittyKeyboardPop(u16),
    KittyKeyboardSet(KittyKeyboardFlags),
    KittyKeyboardSetOr(KittyKeyboardFlags),
    KittyKeyboardSetNot(KittyKeyboardFlags),
    DcsHook(parser::DCS),
    DcsPut(u8),
    /// The DCS string ended. `true` means a complete ST completed it and its
    /// command may be dispatched; `false` means it was aborted.
    DcsUnhook(bool),
    ApcStart,
    ApcEnd(ApcEnd),
    ApcPut(u8),
    ApcPutSlice(ApcPutSlice),
    EndHyperlink,
    ActiveStatusDisplay(ansi::StatusDisplay),
    Decaln,
    WindowTitle(WindowTitle),
    ReportPwd(ReportPwd),
    ShowDesktopNotification(ShowDesktopNotification),
    ProgressReport(osc::ProgressReport),
    StartHyperlink(StartHyperlink),
    ClipboardContents(ClipboardContents),
    MouseShape(mouse::Shape),
    ConfigureCharset(ConfigureCharset),
    SetAttributes(SetAttributes),
    PushRendition(super::style::RenditionMask),
    PopRendition,
    KittyColorReport(kitty::color::OSC),
    ColorOperation(ColorOperation),
    SemanticPrompt(SemanticPrompt),
    KittyTextSizing(KittyTextSizing),
    KittyClipboard(KittyClipboard),
    KittyDnd(KittyDnd),
    ResizeWindow(ResizeWindow),
    OscUnknown(osc::Unknown),
    MouseShapeReset,
    RequestXtChecksum(xt_checksum::Request),
    XtChecksumExtension(XtChecksumExtension),
    ProgramStatus(ProgramStatus),
    SoftReset,
    BackIndex,
    ForwardIndex,
    InsertColumns(usize),
    DeleteColumns(usize),
}

impl Action {
    /// The tag identifying this action's variant.
    pub const fn key(&self) -> ActionKey {
        match self {
            Self::Print(_) => ActionKey::Print,
            Self::PrintSlice(_) => ActionKey::PrintSlice,
            Self::PrintRepeat(_) => ActionKey::PrintRepeat,
            Self::Bell => ActionKey::Bell,
            Self::Backspace => ActionKey::Backspace,
            Self::HorizontalTab(_) => ActionKey::HorizontalTab,
            Self::HorizontalTabBack(_) => ActionKey::HorizontalTabBack,
            Self::Linefeed => ActionKey::Linefeed,
            Self::CarriageReturn => ActionKey::CarriageReturn,
            Self::Enquiry => ActionKey::Enquiry,
            Self::InvokeCharset(_) => ActionKey::InvokeCharset,
            Self::CursorUp(_) => ActionKey::CursorUp,
            Self::CursorDown(_) => ActionKey::CursorDown,
            Self::CursorLeft(_) => ActionKey::CursorLeft,
            Self::CursorRight(_) => ActionKey::CursorRight,
            Self::CursorCol(_) => ActionKey::CursorCol,
            Self::CursorRow(_) => ActionKey::CursorRow,
            Self::CursorColRelative(_) => ActionKey::CursorColRelative,
            Self::CursorRowRelative(_) => ActionKey::CursorRowRelative,
            Self::CursorPos(_) => ActionKey::CursorPos,
            Self::CursorStyle(_) => ActionKey::CursorStyle,
            Self::EraseDisplayBelow(_) => ActionKey::EraseDisplayBelow,
            Self::EraseDisplayAbove(_) => ActionKey::EraseDisplayAbove,
            Self::EraseDisplayComplete(_) => ActionKey::EraseDisplayComplete,
            Self::EraseDisplayScrollback(_) => ActionKey::EraseDisplayScrollback,
            Self::EraseDisplayScrollComplete(_) => ActionKey::EraseDisplayScrollComplete,
            Self::EraseLineRight(_) => ActionKey::EraseLineRight,
            Self::EraseLineLeft(_) => ActionKey::EraseLineLeft,
            Self::EraseLineComplete(_) => ActionKey::EraseLineComplete,
            Self::EraseLineRightUnlessPendingWrap(_) => ActionKey::EraseLineRightUnlessPendingWrap,
            Self::DeleteChars(_) => ActionKey::DeleteChars,
            Self::EraseChars(_) => ActionKey::EraseChars,
            Self::InsertLines(_) => ActionKey::InsertLines,
            Self::InsertBlanks(_) => ActionKey::InsertBlanks,
            Self::DeleteLines(_) => ActionKey::DeleteLines,
            Self::ScrollUp(_) => ActionKey::ScrollUp,
            Self::ScrollDown(_) => ActionKey::ScrollDown,
            Self::TabClearCurrent => ActionKey::TabClearCurrent,
            Self::TabClearAll => ActionKey::TabClearAll,
            Self::TabSet => ActionKey::TabSet,
            Self::TabReset => ActionKey::TabReset,
            Self::Index => ActionKey::Index,
            Self::NextLine => ActionKey::NextLine,
            Self::ReverseIndex => ActionKey::ReverseIndex,
            Self::FullReset => ActionKey::FullReset,
            Self::SetMode(_) => ActionKey::SetMode,
            Self::ResetMode(_) => ActionKey::ResetMode,
            Self::SaveMode(_) => ActionKey::SaveMode,
            Self::RestoreMode(_) => ActionKey::RestoreMode,
            Self::RequestMode(_) => ActionKey::RequestMode,
            Self::RequestModeUnknown(_) => ActionKey::RequestModeUnknown,
            Self::TopAndBottomMargin(_) => ActionKey::TopAndBottomMargin,
            Self::LeftAndRightMargin(_) => ActionKey::LeftAndRightMargin,
            Self::LeftAndRightMarginAmbiguous => ActionKey::LeftAndRightMarginAmbiguous,
            Self::SaveCursor => ActionKey::SaveCursor,
            Self::RestoreCursor => ActionKey::RestoreCursor,
            Self::ModifyKeyFormat(_) => ActionKey::ModifyKeyFormat,
            Self::MouseShiftCapture(_) => ActionKey::MouseShiftCapture,
            Self::ProtectedModeOff => ActionKey::ProtectedModeOff,
            Self::ProtectedModeIso => ActionKey::ProtectedModeIso,
            Self::ProtectedModeDec => ActionKey::ProtectedModeDec,
            Self::SizeReport(_) => ActionKey::SizeReport,
            Self::TitlePush(_) => ActionKey::TitlePush,
            Self::TitlePushIcon(_) => ActionKey::TitlePushIcon,
            Self::TitlePop(_) => ActionKey::TitlePop,
            Self::TitlePopIcon(_) => ActionKey::TitlePopIcon,
            Self::Xtversion => ActionKey::Xtversion,
            Self::DeviceAttributes(_) => ActionKey::DeviceAttributes,
            Self::DeviceStatus(_) => ActionKey::DeviceStatus,
            Self::KittyKeyboardQuery => ActionKey::KittyKeyboardQuery,
            Self::KittyKeyboardPush(_) => ActionKey::KittyKeyboardPush,
            Self::KittyKeyboardPop(_) => ActionKey::KittyKeyboardPop,
            Self::KittyKeyboardSet(_) => ActionKey::KittyKeyboardSet,
            Self::KittyKeyboardSetOr(_) => ActionKey::KittyKeyboardSetOr,
            Self::KittyKeyboardSetNot(_) => ActionKey::KittyKeyboardSetNot,
            Self::DcsHook(_) => ActionKey::DcsHook,
            Self::DcsPut(_) => ActionKey::DcsPut,
            Self::DcsUnhook(_) => ActionKey::DcsUnhook,
            Self::ApcStart => ActionKey::ApcStart,
            Self::ApcEnd(_) => ActionKey::ApcEnd,
            Self::ApcPut(_) => ActionKey::ApcPut,
            Self::ApcPutSlice(_) => ActionKey::ApcPutSlice,
            Self::EndHyperlink => ActionKey::EndHyperlink,
            Self::ActiveStatusDisplay(_) => ActionKey::ActiveStatusDisplay,
            Self::Decaln => ActionKey::Decaln,
            Self::WindowTitle(_) => ActionKey::WindowTitle,
            Self::ReportPwd(_) => ActionKey::ReportPwd,
            Self::ShowDesktopNotification(_) => ActionKey::ShowDesktopNotification,
            Self::ProgressReport(_) => ActionKey::ProgressReport,
            Self::StartHyperlink(_) => ActionKey::StartHyperlink,
            Self::ClipboardContents(_) => ActionKey::ClipboardContents,
            Self::MouseShape(_) => ActionKey::MouseShape,
            Self::ConfigureCharset(_) => ActionKey::ConfigureCharset,
            Self::SetAttributes(_) => ActionKey::SetAttributes,
            Self::PushRendition(_) => ActionKey::PushRendition,
            Self::PopRendition => ActionKey::PopRendition,
            Self::KittyColorReport(_) => ActionKey::KittyColorReport,
            Self::ColorOperation(_) => ActionKey::ColorOperation,
            Self::SemanticPrompt(_) => ActionKey::SemanticPrompt,
            Self::KittyTextSizing(_) => ActionKey::KittyTextSizing,
            Self::KittyClipboard(_) => ActionKey::KittyClipboard,
            Self::KittyDnd(_) => ActionKey::KittyDnd,
            Self::ResizeWindow(_) => ActionKey::ResizeWindow,
            Self::OscUnknown(_) => ActionKey::OscUnknown,
            Self::MouseShapeReset => ActionKey::MouseShapeReset,
            Self::RequestXtChecksum(_) => ActionKey::RequestXtChecksum,
            Self::XtChecksumExtension(_) => ActionKey::XtChecksumExtension,
            Self::ProgramStatus(_) => ActionKey::ProgramStatus,
            Self::SoftReset => ActionKey::SoftReset,
            Self::BackIndex => ActionKey::BackIndex,
            Self::ForwardIndex => ActionKey::ForwardIndex,
            Self::InsertColumns(_) => ActionKey::InsertColumns,
            Self::DeleteColumns(_) => ActionKey::DeleteColumns,
        }
    }
}

/// The tag of an [`Action`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ActionKey {
    Print,
    PrintSlice,
    PrintRepeat,
    Bell,
    Backspace,
    HorizontalTab,
    HorizontalTabBack,
    Linefeed,
    CarriageReturn,
    Enquiry,
    InvokeCharset,
    CursorUp,
    CursorDown,
    CursorLeft,
    CursorRight,
    CursorCol,
    CursorRow,
    CursorColRelative,
    CursorRowRelative,
    CursorPos,
    CursorStyle,
    EraseDisplayBelow,
    EraseDisplayAbove,
    EraseDisplayComplete,
    EraseDisplayScrollback,
    EraseDisplayScrollComplete,
    EraseLineRight,
    EraseLineLeft,
    EraseLineComplete,
    EraseLineRightUnlessPendingWrap,
    DeleteChars,
    EraseChars,
    InsertLines,
    InsertBlanks,
    DeleteLines,
    ScrollUp,
    ScrollDown,
    TabClearCurrent,
    TabClearAll,
    TabSet,
    TabReset,
    Index,
    NextLine,
    ReverseIndex,
    FullReset,
    SetMode,
    ResetMode,
    SaveMode,
    RestoreMode,
    RequestMode,
    RequestModeUnknown,
    TopAndBottomMargin,
    LeftAndRightMargin,
    LeftAndRightMarginAmbiguous,
    SaveCursor,
    RestoreCursor,
    ModifyKeyFormat,
    MouseShiftCapture,
    ProtectedModeOff,
    ProtectedModeIso,
    ProtectedModeDec,
    SizeReport,
    TitlePush,
    TitlePushIcon,
    TitlePop,
    TitlePopIcon,
    Xtversion,
    DeviceAttributes,
    DeviceStatus,
    KittyKeyboardQuery,
    KittyKeyboardPush,
    KittyKeyboardPop,
    KittyKeyboardSet,
    KittyKeyboardSetOr,
    KittyKeyboardSetNot,
    DcsHook,
    DcsPut,
    DcsUnhook,
    ApcStart,
    ApcEnd,
    ApcPut,
    ApcPutSlice,
    EndHyperlink,
    ActiveStatusDisplay,
    Decaln,
    WindowTitle,
    ReportPwd,
    ShowDesktopNotification,
    ProgressReport,
    StartHyperlink,
    ClipboardContents,
    MouseShape,
    ConfigureCharset,
    SetAttributes,
    PushRendition,
    PopRendition,
    KittyColorReport,
    ColorOperation,
    SemanticPrompt,
    KittyTextSizing,
    KittyClipboard,
    KittyDnd,
    ResizeWindow,
    OscUnknown,
    MouseShapeReset,
    RequestXtChecksum,
    XtChecksumExtension,
    ProgramStatus,
    SoftReset,
    BackIndex,
    ForwardIndex,
    InsertColumns,
    DeleteColumns,
}

/// A run of printable codepoints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrintSlice {
    pub cps: Vec<u32>,
}

/// All the attributes of one SGR sequence, as its raw parameters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetAttributes {
    pub params: Vec<u16>,
    pub params_sep: parser::SepList,
}

impl SetAttributes {
    /// A parser over the attributes of this sequence.
    pub fn parser(&self) -> sgr::Parser<'_> {
        sgr::Parser {
            params: &self.params,
            params_sep: self.params_sep,
            idx: 0,
        }
    }
}

/// A run of APC payload bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApcPutSlice {
    pub bytes: Vec<u8>,
}

/// Sent when an APC string ends, for any reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ApcEnd {
    /// True when a complete terminator ended the APC: `ESC \` or a raw 0x9C
    /// during the payload. False when the APC was cancelled or aborted, in
    /// which case its contents should be discarded.
    pub terminated: bool,
}

/// A request to switch a charset slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvokeCharset {
    pub bank: charsets::ActiveSlot,
    pub charset: charsets::Slots,
    pub locking: bool,
}

/// A cursor movement amount.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorMovement {
    pub value: u16,
}

/// An absolute cursor position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorPos {
    pub row: u16,
    pub col: u16,
}

/// A raw mode number and whether it is an ANSI mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RawMode {
    pub mode: u16,
    pub ansi: bool,
}

/// A two-value margin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Margin {
    pub top_left: u16,
    pub bottom_right: u16,
}

/// A request to resize the window's text area (CSI 8 t).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResizeWindow {
    pub rows: u16,
    pub columns: u16,
}

/// The XTCHECKSUM extension bits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct XtChecksumExtension {
    pub flags: xt_checksum::Flags,
}

/// Kitty keyboard protocol flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KittyKeyboardFlags {
    pub flags: kitty::key::Flags,
}

/// A window title.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowTitle {
    pub title: Vec<u8>,
}

/// A reported working directory URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportPwd {
    pub url: Vec<u8>,
}

/// A desktop notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShowDesktopNotification {
    pub title: Vec<u8>,
    pub body: Vec<u8>,
}

/// A hyperlink start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartHyperlink {
    pub uri: Vec<u8>,
    pub id: Option<Vec<u8>>,
}

/// Clipboard contents from OSC 52.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardContents {
    pub kind: u8,
    pub data: Vec<u8>,
    pub terminator: osc::Terminator,
}

/// A charset configuration from ESC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfigureCharset {
    pub slot: charsets::Slots,
    pub charset: charsets::Charset,
}

/// A color operation from OSC 4/5/10-19/104/105/110-119.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColorOperation {
    pub op: osc::color::Operation,
    pub requests: osc::color::List,
    pub terminator: osc::Terminator,
}

pub type SemanticPrompt = osc::semantic_prompt::Command;
pub type KittyTextSizing = osc::parsers::kitty_text_sizing::OSC;
pub type KittyClipboard = osc::parsers::kitty_clipboard_protocol::OSC;
pub type KittyDnd = osc::parsers::kitty_dnd_protocol::OSC;
pub type ProgramStatus = osc::program_status::Command;

/// The callbacks a [`Stream`] dispatches to.
///
/// Every method has a default implementation. Override the typed methods for
/// efficiency, or only [`Handler::vt`] to receive every action as an owned
/// value.
pub trait Handler {
    /// Release handler resources.
    fn deinit(&mut self) {}

    /// Receive an action as an owned value. The default is a no-op.
    fn vt(&mut self, _action: Action) {}

    /// Return `true` to suppress the stream's normal handling of a parsed
    /// action. The default does not intercept anything.
    fn vt_raw(&mut self, _action: &parser::Action) -> bool {
        false
    }

    fn print(&mut self, cp: u32) {
        self.vt(Action::Print(cp));
    }

    fn print_slice(&mut self, cps: &[u32]) {
        for &cp in cps {
            self.print(cp);
        }
    }

    /// Receive a run the stream knows is printable ASCII. The bytes are the
    /// original input bytes.
    fn print_ascii(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.print(u32::from(b));
        }
    }

    /// Execute a C0 control. C1 controls are converted to their ESC form by
    /// the stream before this is called.
    fn execute(&mut self, c: u8) {
        match ansi::C0(c) {
            ansi::C0::NUL | ansi::C0::SOH | ansi::C0::STX => {}
            ansi::C0::ENQ => self.vt(Action::Enquiry),
            ansi::C0::BEL => self.vt(Action::Bell),
            ansi::C0::BS => self.vt(Action::Backspace),
            ansi::C0::HT => self.vt(Action::HorizontalTab(1)),
            ansi::C0::LF | ansi::C0::VT | ansi::C0::FF => self.linefeed(),
            ansi::C0::CR => self.carriage_return(),
            ansi::C0::SO => self.vt(Action::InvokeCharset(InvokeCharset {
                bank: charsets::ActiveSlot::GL,
                charset: charsets::Slots::G1,
                locking: false,
            })),
            ansi::C0::SI => self.vt(Action::InvokeCharset(InvokeCharset {
                bank: charsets::ActiveSlot::GL,
                charset: charsets::Slots::G0,
                locking: false,
            })),
            _ => {}
        }
    }

    fn linefeed(&mut self) {
        self.vt(Action::Linefeed);
    }

    fn carriage_return(&mut self) {
        self.vt(Action::CarriageReturn);
    }

    fn csi_dispatch(&mut self, csi: &parser::CSI) {
        dispatch_csi(self, csi.as_ref());
    }

    /// Return `true` after consuming a CSI directly from the parser's buffers.
    /// Returning `false` preserves the owned raw-action and CSI dispatch hooks.
    fn csi_dispatch_borrowed(&mut self, _csi: parser::CsiRef<'_>) -> bool {
        false
    }

    /// Dispatch SGR using the raw parameters and separator positions.
    fn sgr_dispatch(&mut self, params: &[u16], params_sep: parser::SepList) {
        self.vt(Action::SetAttributes(SetAttributes {
            params: params.to_vec(),
            params_sep,
        }));
    }

    fn esc_dispatch(&mut self, esc: &parser::ESC) {
        if let Some(action) = esc_action(esc) {
            self.vt(action);
        }
    }

    fn osc_dispatch(&mut self, cmd: &osc::Command) {
        if let Some(action) = osc_action(cmd) {
            self.vt(action);
        }
    }

    fn dcs_hook(&mut self, dcs: &parser::DCS) {
        self.vt(Action::DcsHook(dcs.clone()));
    }

    fn dcs_put(&mut self, byte: u8) {
        self.vt(Action::DcsPut(byte));
    }

    /// Receive a run of DCS payload bytes.
    ///
    /// The default preserves the byte-at-a-time path: it offers each
    /// [`parser::Action::DcsPut`] to [`Handler::vt_raw`] first and only then
    /// forwards non-intercepted bytes to [`Handler::dcs_put`]. Handlers that
    /// collect payloads can override this to process the run in bulk.
    fn dcs_put_slice(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            let action = parser::Action::DcsPut(byte);
            if self.vt_raw(&action) {
                continue;
            }
            self.dcs_put(byte);
        }
    }

    fn dcs_unhook(&mut self, completed: bool) {
        self.vt(Action::DcsUnhook(completed));
    }

    fn apc_start(&mut self) {
        self.vt(Action::ApcStart);
    }

    fn apc_put(&mut self, byte: u8) {
        self.vt(Action::ApcPut(byte));
    }

    fn apc_put_slice(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.apc_put(byte);
        }
    }

    fn apc_end(&mut self, terminated: bool) {
        self.vt(Action::ApcEnd(ApcEnd { terminated }));
    }
}

/// A point in the byte stream where [`Stream::next_slice_until`] can stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Boundary {
    /// The stream is not inside any escape sequence or partial UTF-8
    /// character. Ground is a state, not an event.
    Ground,
    /// The byte that started an APC, SOS, or PM string. Only APC strings
    /// dispatch APC actions; this boundary also reports the shared SOS/PM
    /// parser state.
    ApcStart,
    /// The byte that ended an APC, SOS, or PM string. Only APC strings
    /// dispatch APC actions.
    ApcEnd,
    /// The byte that started a DCS string.
    DcsStart,
    /// The byte that ended a DCS string.
    DcsEnd,
    /// The byte that started an OSC string.
    OscStart,
    /// The byte that ended an OSC string.
    OscEnd,
}

impl Boundary {
    const fn bit(self) -> u8 {
        1 << (self as u8)
    }
}

/// A set of boundaries to stop at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BoundarySet(u8);

impl BoundarySet {
    pub const EMPTY: Self = Self(0);

    pub const fn single(boundary: Boundary) -> Self {
        Self(boundary.bit())
    }

    pub fn many(boundaries: &[Boundary]) -> Self {
        let mut set = Self::EMPTY;
        for &boundary in boundaries {
            set.insert(boundary);
        }
        set
    }

    pub const fn insert(&mut self, boundary: Boundary) {
        self.0 |= boundary.bit();
    }

    pub const fn remove(&mut self, boundary: Boundary) {
        self.0 &= !boundary.bit();
    }

    pub const fn contains(self, boundary: Boundary) -> bool {
        self.0 & boundary.bit() != 0
    }

    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub fn eql(self, other: Self) -> bool {
        self == other
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

/// The kind of control string that started or ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StringKind {
    /// Covers SOS and PM too.
    Apc,
    Dcs,
    Osc,
}

/// How a control string started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Introducer {
    /// ESC followed by the final byte.
    Esc,
    /// A single 8-bit byte.
    C1,
}

/// How a control string ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndReason {
    /// ESC, the first byte of `ESC \`.
    StEsc,
    /// 0x9C.
    StC1,
    /// CAN (0x18) or SUB (0x1A).
    Cancelled,
    /// Any other aborting 8-bit control byte.
    Aborted,
    /// BEL (0x07); only an OSC ends this way.
    Bel,
}

/// Where [`Stream::next_slice_until`] stopped and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stop {
    /// The number of input bytes consumed, including the boundary byte.
    pub consumed: usize,
    /// Every requested boundary that the stopping byte reached.
    pub reached: BoundarySet,
    /// Set when `reached` contains a string start.
    pub start: Option<Start>,
    /// Set when `reached` contains a string end.
    pub end: Option<End>,
}

/// A string start reported by [`Stop`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Start {
    pub kind: StringKind,
    pub introducer: Introducer,
    pub byte: u8,
}

/// A string end reported by [`Stop`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct End {
    pub kind: StringKind,
    pub reason: EndReason,
    pub byte: u8,
}

/// Stream creation options.
pub struct Options<H> {
    /// The handler initial value.
    pub handler: H,

    /// If true, OSC captures that require allocation are enabled, matching
    /// Ghostty's non-null allocator. Rust can always allocate, but this keeps
    /// the upstream behavior for OSC 52 and the unknown-OSC capture limit.
    pub allocator: bool,

    /// Maximum continuation suffix size. `None` or zero disables tracking.
    /// Tracking is also disabled without `allocator`.
    pub continuation_max_bytes: Option<usize>,

    /// The most bytes to keep from each unknown OSC sequence. Zero discards
    /// them.
    pub osc_unknown_max_bytes: usize,
}

impl<H> Options<H> {
    /// Options for a handler with allocation-free defaults.
    pub const fn new(handler: H) -> Self {
        Self {
            handler,
            allocator: false,
            continuation_max_bytes: None,
            osc_unknown_max_bytes: 0,
        }
    }
}

/// Errors returned when exporting a continuation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContinuationError {
    /// Continuation tracking was not enabled.
    Disabled,
    /// The tracker lost its suffix (cap exceeded) and cannot replay.
    Unavailable,
}

/// Codepoints decoded into one stack buffer before a bulk print dispatch.
const UTF8_BATCH: usize = 256;

/// A stream of terminal control characters.
pub struct Stream<H: Handler> {
    pub handler: H,
    pub parser: parser::Parser,
    pub utf8decoder: Utf8Decoder,
    utf8_pending: bool,
    continuation: Option<Tracker>,
}

impl<H: Handler> Stream<H> {
    /// A string family represented by a parser state.
    const fn family(state: State) -> Option<StringKind> {
        match state {
            State::SosPmApcString => Some(StringKind::Apc),
            State::DcsEntry
            | State::DcsParam
            | State::DcsIntermediate
            | State::DcsPassthrough
            | State::DcsIgnore => Some(StringKind::Dcs),
            State::OscString => Some(StringKind::Osc),
            _ => None,
        }
    }

    /// Initialize a stream.
    pub fn new(options: Options<H>) -> Self {
        let mut parser = parser::Parser::new();
        parser.osc_parser.has_allocator = options.allocator;
        parser.osc_parser.unknown_max_bytes = options.osc_unknown_max_bytes;

        let continuation = if options.allocator {
            options
                .continuation_max_bytes
                .filter(|&max| max > 0)
                .map(Tracker::new)
        } else {
            None
        };

        Self {
            handler: options.handler,
            parser,
            utf8decoder: Utf8Decoder::default(),
            utf8_pending: false,
            continuation,
        }
    }

    /// Initialize a stream. This mirrors Zig's `Stream.init`.
    pub fn init(options: Options<H>) -> Self {
        Self::new(options)
    }

    /// Release the handler, parser, and continuation tracker.
    pub fn deinit(&mut self) {
        if let Some(tracker) = &mut self.continuation {
            tracker.deinit();
        }
        self.parser.deinit();
        self.handler.deinit();
    }

    /// Mutably borrow the handler.
    pub fn handler_mut(&mut self) -> &mut H {
        &mut self.handler
    }

    /// True when no continuation suffix is needed to reproduce the stream's
    /// parsing state.
    pub fn ground(&self) -> bool {
        self.parser.state == State::Ground && !self.utf8_pending
    }

    /// True when the UTF-8 decoder is in the middle of a codepoint.
    pub const fn utf8_pending(&self) -> bool {
        self.utf8_pending
    }

    /// Write the current continuation suffix to `out`.
    pub fn write_continuation(&self, out: &mut Vec<u8>) -> Result<(), ContinuationError> {
        let tracker = self
            .continuation
            .as_ref()
            .ok_or(ContinuationError::Disabled)?;
        if tracker.is_broken() {
            return Err(ContinuationError::Unavailable);
        }
        tracker.write(out);
        Ok(())
    }

    /// Update the continuation suffix after one complete feed.
    fn track_continuation(&mut self, input: &[u8]) {
        if self.continuation.is_none() {
            return;
        }
        let ground = self.ground();
        let pending = match self.parser.state {
            State::DcsEscape | State::OscEscape | State::ApcEscape => Pending::StringTerminator,
            State::Ground => Pending::Utf8,
            _ => Pending::Vt,
        };
        let tracker = self.continuation.as_mut().expect("checked above");
        if ground {
            tracker.reset();
        } else {
            tracker.append(pending, input);
        }
    }

    /// Process a string of characters.
    pub fn next_slice(&mut self, input: &[u8]) {
        let mut offset = 0;
        while offset < input.len() {
            if self.parser.state != State::Ground {
                offset += self.consume_escape(&input[offset..]);
            } else {
                offset += self.consume_ground(&input[offset..]);
            }
        }
        self.track_continuation(input);
    }

    /// Process input until the first byte that reaches one of `boundaries`,
    /// and stop right after that byte.
    pub fn next_slice_until(&mut self, input: &[u8], boundaries: BoundarySet) -> Option<Stop> {
        if boundaries.contains(Boundary::Ground) && self.ground() {
            let mut reached = BoundarySet::EMPTY;
            reached.insert(Boundary::Ground);
            return Some(Stop {
                consumed: 0,
                reached,
                start: None,
                end: None,
            });
        }

        let mut stop: Option<Stop> = None;

        for (i, &c) in input.iter().enumerate() {
            let before = self.parser.state;
            self.next_byte(c);
            let after = self.parser.state;

            if before != after {
                let from = Self::family(before);
                let to = Self::family(after);
                if let Some(kind) = from
                    && to != Some(kind)
                {
                    record_string_end(&mut stop, kind, c, boundaries);
                }
                if let Some(kind) = to
                    && from != Some(kind)
                {
                    record_string_start(&mut stop, kind, c, boundaries);
                }
            }

            if boundaries.contains(Boundary::Ground) && self.ground() {
                let stop = stop.get_or_insert(Stop {
                    consumed: 0,
                    reached: BoundarySet::EMPTY,
                    start: None,
                    end: None,
                });
                stop.reached.insert(Boundary::Ground);
            }

            if let Some(current) = &mut stop
                && !current.reached.is_empty()
            {
                current.consumed = i + 1;
                self.track_continuation(&input[..i + 1]);
                return Some(*current);
            }
        }

        self.track_continuation(input);
        None
    }

    /// Process a single byte.
    pub fn next(&mut self, c: u8) {
        self.next_byte(c);
        self.track_continuation(&[c]);
    }

    fn next_byte(&mut self, c: u8) {
        if self.parser.state == State::Ground {
            self.next_utf8(c);
        } else {
            self.next_non_utf8(c);
        }
    }

    fn decode(&mut self, c: u8) -> (Option<u32>, bool) {
        let result = self.utf8decoder.next(c);
        self.utf8_pending = result.0.is_none();
        result
    }

    /// Process the next byte and print as necessary, assuming ground.
    fn next_utf8(&mut self, c: u8) {
        debug_assert_eq!(self.parser.state, State::Ground);

        let (cp, consumed) = self.decode(c);
        if let Some(cp) = cp {
            self.handle_codepoint(cp);
        }
        if !consumed {
            let (cp, consumed) = self.decode(c);
            debug_assert!(consumed);
            if let Some(cp) = cp {
                self.handle_codepoint(cp);
            }
        }
    }

    /// Handle a codepoint from the UTF-8 decoder.
    fn handle_codepoint(&mut self, c: u32) {
        // C0 or a C1 control decoded from UTF-8: exactly the codepoints with
        // no bit set outside 0x9F.
        if (c & !0x9Fu32) == 0 {
            // ESC
            if c == 0x1B {
                self.parser.state = State::Escape;
                self.parser.clear();
                return;
            }

            // Ignore C1 that came via UTF-8 decoding, matching xterm.
            if c > 0x1F {
                return;
            }

            self.execute(c as u8);
            return;
        }
        self.print(c);
    }

    /// Process the next byte, assuming we are not at ground.
    fn next_non_utf8(&mut self, c: u8) {
        debug_assert_ne!(self.parser.state, State::Ground);

        // Fast path for CSI entry.
        if self.parser.state == State::Escape && c == b'[' {
            self.parser.state = State::CsiEntry;
            return;
        }

        let handler = &mut self.handler;
        let actions = self
            .parser
            .next_with_csi(c, |csi| handler.csi_dispatch_borrowed(csi));
        for action in actions.into_iter().flatten() {
            if self.handler.vt_raw(&action) {
                continue;
            }
            self.dispatch(action);
        }
    }

    fn dispatch(&mut self, action: parser::Action) {
        match action {
            parser::Action::Print(p) => self.print(p),
            parser::Action::Execute(code) => self.execute(code),
            parser::Action::CsiDispatch(csi) => self.handler.csi_dispatch(&csi),
            parser::Action::EscDispatch(esc) => self.handler.esc_dispatch(&esc),
            parser::Action::OscDispatch(cmd) => self.handler.osc_dispatch(&cmd),
            parser::Action::DcsHook(dcs) => self.handler.dcs_hook(&dcs),
            parser::Action::DcsPut(code) => self.handler.dcs_put(code),
            parser::Action::DcsUnhook(completed) => self.handler.dcs_unhook(completed),
            parser::Action::ApcStart => self.handler.apc_start(),
            parser::Action::ApcPut(code) => self.handler.apc_put(code),
            parser::Action::ApcEnd(terminated) => self.handler.apc_end(terminated),
        }
    }

    /// Process ground-state input, batching printable runs.
    fn consume_ground(&mut self, input: &[u8]) -> usize {
        let mut offset = 0;
        let mut text_end = 0;
        while offset < input.len() {
            // SIMD fast path: print a leading run of printable ASCII without
            // touching the UTF-8 decoder. Skip it while a codepoint is split
            // across feeds.
            if !self.utf8_pending {
                // Avoid starting a vector scan for an empty run (e.g. LF
                // immediately after CR). DEL prints like the scalar path.
                if (0x20..=0x7F).contains(&input[offset]) {
                    let run = crate::simd::printable_ascii_run(&input[offset..]);
                    self.handler.print_ascii(&input[offset..offset + run]);
                    offset += run;
                    if offset >= input.len() {
                        break;
                    }
                }

                match input[offset] {
                    0x1B => {
                        self.parser.state = State::Escape;
                        self.parser.clear();
                        offset += 1;
                        break;
                    }
                    byte if byte < 0x20 => {
                        self.execute(byte);
                        offset += 1;
                        continue;
                    }
                    0xC2..=0xF4 if input.len() - offset >= 16 && crate::simd::simd_enabled() => {
                        // A malformed sequence can end the valid prefix early.
                        // Reuse the C0 boundary across retries rather than
                        // rescanning the remaining input for every error.
                        if offset >= text_end {
                            text_end = offset + crate::simd::osc_payload_run(&input[offset..]);
                        }
                        let run = self.consume_utf8_run(&input[offset..text_end]);
                        if run > 0 {
                            offset += run;
                            continue;
                        }
                    }
                    _ => {}
                }
            }

            // Decode exactly one codepoint. The decoder can ask us to retry
            // the same byte after replacing an ill-formed sequence, so only
            // advance when it reports the byte as consumed.
            let mut completed = false;
            while offset < input.len() {
                let (cp, consumed) = self.decode(input[offset]);
                if consumed {
                    offset += 1;
                }
                if let Some(cp) = cp {
                    self.handle_codepoint(cp);
                    completed = true;
                    if self.parser.state != State::Ground {
                        return offset;
                    }
                    break;
                }
                if !consumed {
                    // The replacement character consumed the decoder state but
                    // not this byte; retry it as the start of a new sequence.
                    continue;
                }
            }

            if !completed {
                // Input ended in the middle of a codepoint; the pending state
                // is retained for the next feed.
                break;
            }
        }
        offset
    }

    /// Decode complete UTF-8 text up to a C0 byte. Leave any invalid or
    /// incomplete suffix to the streaming decoder so error recovery and
    /// continuation tracking are identical to byte-at-a-time input.
    ///
    /// Decoded codepoints are handed to the handler in runs. That keeps the
    /// per-codepoint parser dispatch out of mixed text and lets terminal
    /// handlers write narrow runs in bulk. C1 controls decoded from UTF-8 are
    /// dropped here, matching [`Self::handle_codepoint`].
    fn consume_utf8_run(&mut self, run: &[u8]) -> usize {
        let text = match std::str::from_utf8(run) {
            Ok(text) => text,
            Err(error) => std::str::from_utf8(&run[..error.valid_up_to()])
                .expect("valid_up_to always ends on a UTF-8 boundary"),
        };
        if text.is_empty() {
            return 0;
        }

        // Printable ASCII stays in byte form and goes through the dedicated
        // ASCII printer; non-ASCII codepoints are accumulated into runs. This
        // keeps sparse text (an accent in an ASCII line) on the cheap ASCII
        // path while still batching runs of CJK, emoji, or Cyrillic.
        let bytes = text.as_bytes();
        let mut cps = [0u32; UTF8_BATCH];
        let mut len = 0;
        let mut offset = 0;
        while offset < bytes.len() {
            if bytes[offset] < 0x80 {
                if len > 0 {
                    self.handler.print_slice(&cps[..len]);
                    len = 0;
                }
                let run = crate::simd::printable_ascii_run(&bytes[offset..]);
                debug_assert!(run > 0, "text run contains an ASCII C0 control");
                self.handler.print_ascii(&bytes[offset..offset + run]);
                offset += run;
                continue;
            }

            let ch = text[offset..].chars().next().expect("valid UTF-8");
            offset += ch.len_utf8();
            let cp = u32::from(ch);
            // C1 controls decoded from UTF-8 are ignored, matching xterm.
            // C0 cannot appear here because the byte scan stopped before it.
            if (0x80..=0x9F).contains(&cp) {
                continue;
            }
            cps[len] = cp;
            len += 1;
            if len == cps.len() {
                self.handler.print_slice(&cps);
                len = 0;
            }
        }
        if len > 0 {
            self.handler.print_slice(&cps[..len]);
        }
        text.len()
    }

    /// Process escape-sequence input. Returns the number of bytes consumed.
    fn consume_escape(&mut self, input: &[u8]) -> usize {
        let mut offset = 0;
        while self.parser.state != State::Ground && offset < input.len() {
            // Bulk-parse a plain CSI sequence. Private markers, intermediate
            // bytes, colon subparameters, and split sequences fall through to
            // the general byte-at-a-time state machine.
            if self.parser.state == State::CsiEntry {
                let fast = {
                    let handler = &mut self.handler;
                    self.parser
                        .next_plain_csi(&input[offset..], |csi| handler.csi_dispatch_borrowed(csi))
                };
                if let Some((consumed, action)) = fast {
                    offset += consumed;
                    if let Some(action) = action
                        && !self.handler.vt_raw(&action)
                    {
                        self.dispatch(action);
                    }
                    continue;
                }
            }

            let c = input[offset];

            // Fast path for CSI entry.
            if self.parser.state == State::Escape && c == b'[' {
                self.parser.state = State::CsiEntry;
                offset += 1;
                continue;
            }

            // Bulk APC payload. SOS and PM share this parser state but their
            // contents are ignored rather than fed to the APC handler. ESC,
            // CAN, SUB, and C1 bytes are left to the parser so they can wait
            // for a complete ST or abort the string.
            if self.parser.state == State::SosPmApcString {
                let apc = self.parser.in_apc_string();
                let end = offset + crate::simd::apc_payload_run(&input[offset..]);
                if end > offset {
                    if apc {
                        self.handler.apc_put_slice(&input[offset..end]);
                    }
                    offset = end;
                    continue;
                }
            }

            // Bulk OSC payload.
            if self.parser.state == State::OscString {
                let end = offset + crate::simd::osc_payload_run(&input[offset..]);
                if end > offset {
                    self.parser.osc_parser.next_slice(&input[offset..end]);
                    offset = end;
                    continue;
                }

                // BEL terminates the string directly. ESC is left to the
                // parser below so it can hold the command until the next byte
                // completes or replaces ST.
                if c == 0x07 {
                    if let Some(cmd) = self.parser.osc_parser.finish(0x07) {
                        self.handler.osc_dispatch(&cmd);
                    }
                    self.parser.state = State::Ground;
                    offset += 1;
                    continue;
                }
            }

            if self.parser.state == State::DcsPassthrough {
                offset += self.consume_dcs_payload(&input[offset..]);
                if offset == input.len() {
                    break;
                }
            }

            self.next_non_utf8(input[offset]);
            offset += 1;
        }
        offset
    }

    /// Consume payload only, leaving DEL and string boundaries to the parser.
    #[cold]
    fn consume_dcs_payload(&mut self, input: &[u8]) -> usize {
        let end = crate::simd::dcs_payload_run(input);
        if end != 0 {
            self.handler.dcs_put_slice(&input[..end]);
        }
        end
    }

    fn print(&mut self, c: u32) {
        self.handler.print(c);
    }

    fn execute(&mut self, c: u8) {
        // If the character is > 0x7F, it's a C1 (8-bit) control, which is
        // strictly equivalent to `ESC` plus `c - 0x40`.
        if c > 0x7F {
            self.handler.esc_dispatch(&parser::ESC {
                intermediates: Vec::new(),
                final_: c - 0x40,
            });
            return;
        }

        self.handler.execute(c);
    }
}
fn record_string_start(stop: &mut Option<Stop>, kind: StringKind, c: u8, boundaries: BoundarySet) {
    let boundary = match kind {
        StringKind::Apc => Boundary::ApcStart,
        StringKind::Dcs => Boundary::DcsStart,
        StringKind::Osc => Boundary::OscStart,
    };
    if !boundaries.contains(boundary) {
        return;
    }
    let stop = stop.get_or_insert(Stop {
        consumed: 0,
        reached: BoundarySet::EMPTY,
        start: None,
        end: None,
    });
    stop.reached.insert(boundary);
    stop.start = Some(Start {
        kind,
        introducer: if c >= 0x80 {
            Introducer::C1
        } else {
            Introducer::Esc
        },
        byte: c,
    });
}

fn record_string_end(stop: &mut Option<Stop>, kind: StringKind, c: u8, boundaries: BoundarySet) {
    let boundary = match kind {
        StringKind::Apc => Boundary::ApcEnd,
        StringKind::Dcs => Boundary::DcsEnd,
        StringKind::Osc => Boundary::OscEnd,
    };
    if !boundaries.contains(boundary) {
        return;
    }
    let stop = stop.get_or_insert(Stop {
        consumed: 0,
        reached: BoundarySet::EMPTY,
        start: None,
        end: None,
    });
    stop.reached.insert(boundary);
    stop.end = Some(End {
        kind,
        reason: match c {
            0x07 => EndReason::Bel,
            0x18 | 0x1A => EndReason::Cancelled,
            0x1B => EndReason::StEsc,
            0x9C => EndReason::StC1,
            _ => EndReason::Aborted,
        },
        byte: c,
    });
}

const fn erase_display_from_int(value: u16) -> Option<csi::EraseDisplay> {
    Some(match value {
        0 => csi::EraseDisplay::Below,
        1 => csi::EraseDisplay::Above,
        2 => csi::EraseDisplay::Complete,
        3 => csi::EraseDisplay::Scrollback,
        22 => csi::EraseDisplay::ScrollComplete,
        _ => return None,
    })
}

const fn tab_clear_from_int(value: u16) -> csi::TabClear {
    match value {
        0 => csi::TabClear::Current,
        3 => csi::TabClear::All,
        _ => csi::TabClear::Other,
    }
}

const fn kitty_flags(bits: u16) -> Option<kitty::key::Flags> {
    if bits > 0x1F {
        return None;
    }
    let bits = bits as u8;
    Some(kitty::key::Flags {
        disambiguate: bits & 0b00001 != 0,
        report_events: bits & 0b00010 != 0,
        report_alternates: bits & 0b00100 != 0,
        report_all: bits & 0b01000 != 0,
        report_associated: bits & 0b10000 != 0,
    })
}

fn osc_action(cmd: &osc::Command) -> Option<Action> {
    Some(match cmd {
        osc::Command::SemanticPrompt(sp) => Action::SemanticPrompt(sp.clone()),
        osc::Command::ChangeWindowTitle { title } => {
            if std::str::from_utf8(title).is_err() {
                return None;
            }
            Action::WindowTitle(WindowTitle {
                title: title.clone(),
            })
        }
        osc::Command::ClipboardContents {
            kind,
            data,
            terminator,
        } => Action::ClipboardContents(ClipboardContents {
            kind: *kind,
            data: data.clone(),
            terminator: *terminator,
        }),
        osc::Command::ReportPwd { value } => Action::ReportPwd(ReportPwd { url: value.clone() }),
        osc::Command::MouseShape { value } => {
            if value.is_empty() {
                Action::MouseShapeReset
            } else {
                Action::MouseShape(mouse::Shape::from_string(std::str::from_utf8(value).ok()?)?)
            }
        }
        osc::Command::ColorOperation {
            op,
            requests,
            terminator,
        } => Action::ColorOperation(ColorOperation {
            op: *op,
            requests: requests.clone(),
            terminator: *terminator,
        }),
        osc::Command::KittyColorProtocol(v) => Action::KittyColorReport(v.clone()),
        osc::Command::KittyTextSizing(v) => Action::KittyTextSizing(v.clone()),
        osc::Command::ShowDesktopNotification { title, body } => {
            Action::ShowDesktopNotification(ShowDesktopNotification {
                title: title.clone(),
                body: body.clone(),
            })
        }
        osc::Command::HyperlinkStart { id, uri } => Action::StartHyperlink(StartHyperlink {
            uri: uri.clone(),
            id: id.clone(),
        }),
        osc::Command::HyperlinkEnd => Action::EndHyperlink,
        osc::Command::ConemuProgressReport(v) => Action::ProgressReport(*v),
        osc::Command::KittyClipboardProtocol(v) => Action::KittyClipboard(v.clone()),
        osc::Command::KittyDndProtocol(v) => Action::KittyDnd(v.clone()),
        osc::Command::ProgramStatus(v) => Action::ProgramStatus(v.clone()),
        osc::Command::Unknown(v) => Action::OscUnknown(v.clone()),
        _ => return None,
    })
}

const fn configure_charset_action(intermediates: &[u8], set: charsets::Charset) -> Option<Action> {
    let slot = match intermediates {
        [b'('] => charsets::Slots::G0,
        [b')'] => charsets::Slots::G1,
        [b'*'] => charsets::Slots::G2,
        [b'+'] => charsets::Slots::G3,
        _ => return None,
    };
    Some(Action::ConfigureCharset(ConfigureCharset {
        slot,
        charset: set,
    }))
}

pub(super) fn dispatch_csi(handler: &mut (impl Handler + ?Sized), input: parser::CsiRef<'_>) {
    let params = input.params;
    let inter = input.intermediates;
    let one = |default: u16| -> Option<u16> {
        match params.len() {
            0 => Some(default),
            1 => Some(params[0]),
            _ => None,
        }
    };

    match input.final_ {
        b'{' | b'p' if inter == b"#" => {
            handler.vt(Action::PushRendition(
                super::style::RenditionMask::from_params(params),
            ));
        }
        b'}' | b'q' if inter == b"#" => handler.vt(Action::PopRendition),
        b'A' | b'k' => {
            if inter.is_empty()
                && let Some(value) = one(1)
            {
                handler.vt(Action::CursorUp(CursorMovement { value }));
            }
        }
        b'B' => {
            if inter.is_empty()
                && let Some(value) = one(1)
            {
                handler.vt(Action::CursorDown(CursorMovement { value }));
            }
        }
        b'C' => {
            if inter.is_empty()
                && let Some(value) = one(1)
            {
                handler.vt(Action::CursorRight(CursorMovement { value }));
            }
        }
        b'D' | b'j' => {
            if inter.is_empty()
                && let Some(value) = one(1)
            {
                handler.vt(Action::CursorLeft(CursorMovement { value }));
            }
        }
        b'E' => {
            if inter.is_empty()
                && let Some(value) = one(1)
            {
                handler.vt(Action::CursorDown(CursorMovement { value }));
                handler.vt(Action::CarriageReturn);
            }
        }
        b'F' => {
            if inter.is_empty()
                && let Some(value) = one(1)
            {
                handler.vt(Action::CursorUp(CursorMovement { value }));
                handler.vt(Action::CarriageReturn);
            }
        }
        b'G' | b'`' => {
            if inter.is_empty()
                && let Some(value) = one(1)
            {
                handler.vt(Action::CursorCol(CursorMovement { value }));
            }
        }
        b'H' | b'f' => {
            if inter.is_empty() {
                let pos = match params.len() {
                    0 => Some(CursorPos { row: 1, col: 1 }),
                    1 => Some(CursorPos {
                        row: params[0],
                        col: 1,
                    }),
                    2 => Some(CursorPos {
                        row: params[0],
                        col: params[1],
                    }),
                    _ => None,
                };
                if let Some(pos) = pos {
                    handler.vt(Action::CursorPos(pos));
                }
            }
        }
        b'I' => {
            if inter.is_empty()
                && let Some(value) = one(1)
            {
                handler.vt(Action::HorizontalTab(value));
            }
        }
        b'J' => {
            let protected = match inter.len() {
                0 => Some(false),
                1 if inter[0] == b'?' => Some(true),
                _ => None,
            };
            let Some(protected) = protected else {
                return;
            };
            let mode = match params.len() {
                0 => Some(csi::EraseDisplay::Below),
                1 => erase_display_from_int(params[0]),
                _ => None,
            };
            let Some(mode) = mode else {
                return;
            };
            match mode {
                csi::EraseDisplay::Below => handler.vt(Action::EraseDisplayBelow(protected)),
                csi::EraseDisplay::Above => handler.vt(Action::EraseDisplayAbove(protected)),
                csi::EraseDisplay::Complete => handler.vt(Action::EraseDisplayComplete(protected)),
                csi::EraseDisplay::Scrollback => {
                    handler.vt(Action::EraseDisplayScrollback(protected))
                }
                csi::EraseDisplay::ScrollComplete => {
                    handler.vt(Action::EraseDisplayScrollComplete(protected))
                }
            }
        }
        b'K' => {
            let protected = match inter.len() {
                0 => Some(false),
                1 if inter[0] == b'?' => Some(true),
                _ => None,
            };
            let Some(protected) = protected else {
                return;
            };
            let mode = match params.len() {
                0 => Some(csi::EraseLine::Right),
                1 if params[0] < 3 => match params[0] {
                    0 => Some(csi::EraseLine::Right),
                    1 => Some(csi::EraseLine::Left),
                    2 => Some(csi::EraseLine::Complete),
                    _ => None,
                },
                _ => None,
            };
            let Some(mode) = mode else {
                return;
            };
            match mode {
                csi::EraseLine::Right => handler.vt(Action::EraseLineRight(protected)),
                csi::EraseLine::Left => handler.vt(Action::EraseLineLeft(protected)),
                csi::EraseLine::Complete => handler.vt(Action::EraseLineComplete(protected)),
                csi::EraseLine::RightUnlessPendingWrap => {
                    handler.vt(Action::EraseLineRightUnlessPendingWrap(protected))
                }
                csi::EraseLine::Other => {}
            }
        }
        b'L' => {
            if inter.is_empty()
                && let Some(value) = one(1)
            {
                handler.vt(Action::InsertLines(usize::from(value)));
            }
        }
        b'M' => {
            if inter.is_empty()
                && let Some(value) = one(1)
            {
                handler.vt(Action::DeleteLines(usize::from(value)));
            }
        }
        b'P' => {
            if inter.is_empty()
                && let Some(value) = one(1)
            {
                handler.vt(Action::DeleteChars(usize::from(value)));
            }
        }
        b'S' => {
            if inter.is_empty()
                && let Some(value) = one(1)
            {
                handler.vt(Action::ScrollUp(usize::from(value)));
            }
        }
        b'T' => {
            if inter.is_empty()
                && let Some(value) = one(1)
            {
                handler.vt(Action::ScrollDown(usize::from(value)));
            }
        }
        b'W' => {
            if inter.is_empty() {
                if params.is_empty() || (params.len() == 1 && params[0] == 0) {
                    handler.vt(Action::TabSet);
                    return;
                }
                if params.len() == 1 {
                    match params[0] {
                        2 => handler.vt(Action::TabClearCurrent),
                        5 => handler.vt(Action::TabClearAll),
                        _ => {}
                    }
                }
            } else if inter.len() == 1 && inter[0] == b'?' && params.len() == 1 && params[0] == 5 {
                handler.vt(Action::TabReset);
            }
        }
        b'X' => {
            if inter.is_empty()
                && let Some(value) = one(1)
            {
                handler.vt(Action::EraseChars(usize::from(value)));
            }
        }
        b'Z' => {
            if inter.is_empty()
                && let Some(value) = one(1)
            {
                handler.vt(Action::HorizontalTabBack(value));
            }
        }
        b'a' => {
            if inter.is_empty()
                && let Some(value) = one(1)
            {
                handler.vt(Action::CursorColRelative(CursorMovement { value }));
            }
        }
        b'b' => {
            if inter.is_empty()
                && let Some(value) = one(1)
            {
                handler.vt(Action::PrintRepeat(usize::from(value)));
            }
        }
        b'c' => {
            let req = match inter.len() {
                0 if matches!(params, [] | [0]) => Some(device_attributes::Req::Primary),
                1 if inter[0] == b'>' => Some(device_attributes::Req::Secondary),
                1 if inter[0] == b'=' => Some(device_attributes::Req::Tertiary),
                _ => None,
            };
            if let Some(req) = req {
                handler.vt(Action::DeviceAttributes(req));
            }
        }
        b'd' => {
            if inter.is_empty()
                && let Some(value) = one(1)
            {
                handler.vt(Action::CursorRow(CursorMovement { value }));
            }
        }
        b'e' => {
            if inter.is_empty()
                && let Some(value) = one(1)
            {
                handler.vt(Action::CursorRowRelative(CursorMovement { value }));
            }
        }
        b'g' => {
            if inter.is_empty() {
                let mode = match params.len() {
                    0 => Some(csi::TabClear::Current),
                    1 => Some(tab_clear_from_int(params[0])),
                    _ => None,
                };
                match mode {
                    Some(csi::TabClear::Current) => handler.vt(Action::TabClearCurrent),
                    Some(csi::TabClear::All) => handler.vt(Action::TabClearAll),
                    Some(csi::TabClear::Other) | None => {}
                }
            }
        }
        b'h' => {
            let ansi_mode = match inter.len() {
                0 => Some(true),
                1 if inter[0] == b'?' => Some(false),
                _ => None,
            };
            let Some(ansi_mode) = ansi_mode else {
                return;
            };
            for &mode_int in params {
                if let Some(mode) = modes::mode_from_int(mode_int, ansi_mode) {
                    handler.vt(Action::SetMode(mode));
                }
            }
        }
        b'l' => {
            let ansi_mode = match inter.len() {
                0 => Some(true),
                1 if inter[0] == b'?' => Some(false),
                _ => None,
            };
            let Some(ansi_mode) = ansi_mode else {
                return;
            };
            for &mode_int in params {
                if let Some(mode) = modes::mode_from_int(mode_int, ansi_mode) {
                    handler.vt(Action::ResetMode(mode));
                }
            }
        }
        b'm' => match inter.len() {
            0 => handler.sgr_dispatch(params, input.params_sep),
            1 if inter[0] == b'>' => {
                if params.is_empty() {
                    handler.vt(Action::ModifyKeyFormat(ansi::ModifyKeyFormat::Legacy));
                    return;
                }

                let mut format = match params[0] {
                    0 => Some(ansi::ModifyKeyFormat::Legacy),
                    1 => Some(ansi::ModifyKeyFormat::CursorKeys),
                    2 => Some(ansi::ModifyKeyFormat::FunctionKeys),
                    4 => Some(ansi::ModifyKeyFormat::OtherKeysNone),
                    _ => None,
                };
                let Some(mut format_value) = format.take() else {
                    return;
                };

                if params.len() > 2 {
                    return;
                }

                if params.len() == 2 {
                    match format_value {
                        ansi::ModifyKeyFormat::Legacy
                        | ansi::ModifyKeyFormat::CursorKeys
                        | ansi::ModifyKeyFormat::FunctionKeys => {}
                        ansi::ModifyKeyFormat::OtherKeysNone => {
                            if params[1] == 2 {
                                format_value = ansi::ModifyKeyFormat::OtherKeysNumeric;
                            }
                        }
                        ansi::ModifyKeyFormat::OtherKeysNumericExcept
                        | ansi::ModifyKeyFormat::OtherKeysNumeric => {}
                    }
                }

                handler.vt(Action::ModifyKeyFormat(format_value));
            }
            _ => {}
        },
        b'n' => {
            if inter.is_empty() || (inter.len() == 1 && inter[0] == b'?') {
                if params.len() != 1 {
                    return;
                }
                let question = !inter.is_empty();
                let Some(req) = device_status::req_from_int(params[0], question) else {
                    return;
                };
                handler.vt(Action::DeviceStatus(req));
                return;
            }

            if inter.len() == 1 && inter[0] == b'>' {
                handler.vt(Action::ModifyKeyFormat(
                    ansi::ModifyKeyFormat::OtherKeysNumericExcept,
                ));
            }
        }
        b'p' => {
            // DECSTR
            if inter.len() == 1 && inter[0] == b'!' {
                if params.is_empty() {
                    handler.vt(Action::SoftReset);
                }
                return;
            }

            let ansi_mode = match inter.len() {
                1 if inter[0] == b'$' => Some(true),
                2 if inter[0] == b'?' && inter[1] == b'$' => Some(false),
                _ => None,
            };
            let Some(ansi_mode) = ansi_mode else {
                return;
            };
            if params.len() != 1 {
                return;
            }
            let mode_raw = params[0];
            if let Some(mode) = modes::mode_from_int(mode_raw, ansi_mode) {
                handler.vt(Action::RequestMode(mode));
            } else {
                handler.vt(Action::RequestModeUnknown(RawMode {
                    mode: mode_raw,
                    ansi: ansi_mode,
                }));
            }
        }
        b'q' => {
            if inter.len() != 1 {
                return;
            }
            match inter[0] {
                // DECSCUSR
                b' ' => {
                    let style = match params.len() {
                        0 => Some(ansi::CursorStyle::Default),
                        1 => match params[0] {
                            0 => Some(ansi::CursorStyle::Default),
                            1 => Some(ansi::CursorStyle::BlinkingBlock),
                            2 => Some(ansi::CursorStyle::SteadyBlock),
                            3 => Some(ansi::CursorStyle::BlinkingUnderline),
                            4 => Some(ansi::CursorStyle::SteadyUnderline),
                            5 => Some(ansi::CursorStyle::BlinkingBar),
                            6 => Some(ansi::CursorStyle::SteadyBar),
                            _ => None,
                        },
                        _ => None,
                    };
                    if let Some(style) = style {
                        handler.vt(Action::CursorStyle(style));
                    }
                }
                // DECSCA
                b'"' => {
                    let mode = match params.len() {
                        0 => Some(ansi::ProtectedMode::Off),
                        1 => match params[0] {
                            0 | 2 => Some(ansi::ProtectedMode::Off),
                            1 => Some(ansi::ProtectedMode::Dec),
                            _ => None,
                        },
                        _ => None,
                    };
                    match mode {
                        Some(ansi::ProtectedMode::Off) => handler.vt(Action::ProtectedModeOff),
                        Some(ansi::ProtectedMode::Iso) => handler.vt(Action::ProtectedModeIso),
                        Some(ansi::ProtectedMode::Dec) => handler.vt(Action::ProtectedModeDec),
                        None => {}
                    }
                }
                // XTVERSION
                b'>' => handler.vt(Action::Xtversion),
                _ => {}
            }
        }
        b'r' => {
            if inter.is_empty() {
                match params.len() {
                    0 => handler.vt(Action::TopAndBottomMargin(Margin {
                        top_left: 0,
                        bottom_right: 0,
                    })),
                    1 => handler.vt(Action::TopAndBottomMargin(Margin {
                        top_left: params[0],
                        bottom_right: 0,
                    })),
                    2 => handler.vt(Action::TopAndBottomMargin(Margin {
                        top_left: params[0],
                        bottom_right: params[1],
                    })),
                    _ => {}
                }
            } else if inter.len() == 1 && inter[0] == b'?' {
                for &mode_int in params {
                    if let Some(mode) = modes::mode_from_int(mode_int, false) {
                        handler.vt(Action::RestoreMode(mode));
                    }
                }
            }
        }
        b's' => {
            if inter.is_empty() {
                match params.len() {
                    0 => handler.vt(Action::LeftAndRightMarginAmbiguous),
                    1 => handler.vt(Action::LeftAndRightMargin(Margin {
                        top_left: params[0],
                        bottom_right: 0,
                    })),
                    2 => handler.vt(Action::LeftAndRightMargin(Margin {
                        top_left: params[0],
                        bottom_right: params[1],
                    })),
                    _ => {}
                }
            } else if inter.len() == 1 {
                match inter[0] {
                    b'?' => {
                        for &mode_int in params {
                            if let Some(mode) = modes::mode_from_int(mode_int, false) {
                                handler.vt(Action::SaveMode(mode));
                            }
                        }
                    }
                    // XTSHIFTESCAPE
                    b'>' => {
                        let capture = match params.len() {
                            0 => Some(false),
                            1 => match params[0] {
                                0 => Some(false),
                                1 => Some(true),
                                _ => None,
                            },
                            _ => None,
                        };
                        if let Some(capture) = capture {
                            handler.vt(Action::MouseShiftCapture(capture));
                        }
                    }
                    _ => {}
                }
            }
        }
        b't' => {
            if !inter.is_empty() {
                return;
            }
            if params.is_empty() {
                return;
            }
            match params[0] {
                8 => {
                    if params.len() <= 3 {
                        handler.vt(Action::ResizeWindow(ResizeWindow {
                            rows: if params.len() > 1 { params[1] } else { 0 },
                            columns: if params.len() > 2 { params[2] } else { 0 },
                        }));
                    }
                }
                14 if params.len() == 1 => {
                    handler.vt(Action::SizeReport(csi::SizeReportStyle::Csi14T))
                }
                16 if params.len() == 1 => {
                    handler.vt(Action::SizeReport(csi::SizeReportStyle::Csi16T))
                }
                18 if params.len() == 1 => {
                    handler.vt(Action::SizeReport(csi::SizeReportStyle::Csi18T))
                }
                19 if params.len() == 1 => {
                    handler.vt(Action::SizeReport(csi::SizeReportStyle::Csi19T))
                }
                21 if params.len() == 1 => {
                    handler.vt(Action::SizeReport(csi::SizeReportStyle::Csi21T))
                }
                22 | 23
                    if params.len() == 1
                        || ((params.len() == 2 || params.len() == 3) && params[1] <= 2) =>
                {
                    let selector = if params.len() >= 2 { params[1] } else { 0 };
                    let index = if params.len() == 3 { params[2] } else { 0 };
                    match (params[0], selector) {
                        (22, 1) => handler.vt(Action::TitlePushIcon(index)),
                        (22, _) => handler.vt(Action::TitlePush(index)),
                        (23, 1) => handler.vt(Action::TitlePopIcon(index)),
                        (23, _) => handler.vt(Action::TitlePop(index)),
                        _ => {}
                    }
                }
                _ => {}
            }
        }
        b'u' => {
            if inter.is_empty() {
                handler.vt(Action::RestoreCursor);
            } else if inter.len() == 1 {
                match inter[0] {
                    b'?' => handler.vt(Action::KittyKeyboardQuery),
                    b'>' => {
                        let flags = if params.len() == 1 {
                            match kitty_flags(params[0]) {
                                Some(flags) => flags,
                                None => return,
                            }
                        } else {
                            kitty::key::Flags::DISABLED
                        };
                        handler.vt(Action::KittyKeyboardPush(KittyKeyboardFlags { flags }));
                    }
                    b'<' => {
                        let number = if params.len() == 1 { params[0] } else { 1 };
                        handler.vt(Action::KittyKeyboardPop(number));
                    }
                    b'=' => {
                        let flags = if !params.is_empty() {
                            match kitty_flags(params[0]) {
                                Some(flags) => flags,
                                None => return,
                            }
                        } else {
                            kitty::key::Flags::DISABLED
                        };
                        let number = if params.len() >= 2 { params[1] } else { 1 };
                        let action = match number {
                            1 => Action::KittyKeyboardSet(KittyKeyboardFlags { flags }),
                            2 => Action::KittyKeyboardSetOr(KittyKeyboardFlags { flags }),
                            3 => Action::KittyKeyboardSetNot(KittyKeyboardFlags { flags }),
                            _ => return,
                        };
                        handler.vt(action);
                    }
                    _ => {}
                }
            }
        }
        b'@' => {
            if inter.is_empty() {
                let value = match params.len() {
                    0 => Some(1),
                    1 => Some(params[0].max(1)),
                    _ => None,
                };
                if let Some(value) = value {
                    handler.vt(Action::InsertBlanks(usize::from(value)));
                }
            }
        }
        b'y' => {
            if inter.len() == 1 {
                match inter[0] {
                    // DECRQCRA
                    b'*' => {
                        if params.len() > 6 {
                            return;
                        }
                        let mut p = [0u16; 6];
                        p[..params.len()].copy_from_slice(params);
                        handler.vt(Action::RequestXtChecksum(xt_checksum::Request {
                            id: p[0],
                            top: p[2],
                            left: p[3],
                            bottom: p[4],
                            right: p[5],
                        }));
                    }
                    // XTCHECKSUM
                    b'#' => {
                        if params.len() > 1 {
                            return;
                        }
                        let bits = if params.len() == 1 { params[0] } else { 0 };
                        handler.vt(Action::XtChecksumExtension(XtChecksumExtension {
                            flags: xt_checksum::Flags::from_bits(bits),
                        }));
                    }
                    _ => {}
                }
            }
        }
        b'}' => {
            if inter.len() != 1 {
                return;
            }
            match inter[0] {
                // DECSASD
                b'$' => {
                    if params.len() != 1 {
                        return;
                    }
                    let display = match params[0] {
                        0 => Some(ansi::StatusDisplay::Main),
                        1 => Some(ansi::StatusDisplay::StatusLine),
                        _ => None,
                    };
                    if let Some(display) = display {
                        handler.vt(Action::ActiveStatusDisplay(display));
                    }
                }
                // DECIC
                b'\'' => {
                    let value = match params.len() {
                        0 => Some(1),
                        1 => Some(params[0].max(1)),
                        _ => None,
                    };
                    if let Some(value) = value {
                        handler.vt(Action::InsertColumns(usize::from(value)));
                    }
                }
                _ => {}
            }
        }
        b'~' if inter.len() == 1 && inter[0] == b'\'' => {
            let value = match params.len() {
                0 => Some(1),
                1 => Some(params[0].max(1)),
                _ => None,
            };
            if let Some(value) = value {
                handler.vt(Action::DeleteColumns(usize::from(value)));
            }
        }
        _ => {}
    }
}

fn esc_action(esc: &parser::ESC) -> Option<Action> {
    let inter = esc.intermediates.as_slice();
    Some(match (inter, esc.final_) {
        (_, b'B') => return configure_charset_action(inter, charsets::Charset::Ascii),
        (_, b'A') => return configure_charset_action(inter, charsets::Charset::British),
        (_, b'0') => return configure_charset_action(inter, charsets::Charset::DecSpecial),
        ([], b'7') => Action::SaveCursor,
        ([], b'8') => Action::RestoreCursor,
        ([b'#'], b'8') => Action::Decaln,
        ([], b'6') => Action::BackIndex,
        ([], b'9') => Action::ForwardIndex,
        ([], b'D') => Action::Index,
        ([], b'E') => Action::NextLine,
        ([], b'H') => Action::TabSet,
        ([], b'M') => Action::ReverseIndex,
        ([], b'N') => Action::InvokeCharset(InvokeCharset {
            bank: charsets::ActiveSlot::GL,
            charset: charsets::Slots::G2,
            locking: true,
        }),
        ([], b'O') => Action::InvokeCharset(InvokeCharset {
            bank: charsets::ActiveSlot::GL,
            charset: charsets::Slots::G3,
            locking: true,
        }),
        ([], b'V') => Action::ProtectedModeIso,
        ([], b'W') => Action::ProtectedModeOff,
        ([], b'Z') => Action::DeviceAttributes(device_attributes::Req::Primary),
        ([], b'c') => Action::FullReset,
        ([], b'n') => Action::InvokeCharset(InvokeCharset {
            bank: charsets::ActiveSlot::GL,
            charset: charsets::Slots::G2,
            locking: false,
        }),
        ([], b'o') => Action::InvokeCharset(InvokeCharset {
            bank: charsets::ActiveSlot::GL,
            charset: charsets::Slots::G3,
            locking: false,
        }),
        ([], b'~') => Action::InvokeCharset(InvokeCharset {
            bank: charsets::ActiveSlot::GR,
            charset: charsets::Slots::G1,
            locking: false,
        }),
        ([], b'}') => Action::InvokeCharset(InvokeCharset {
            bank: charsets::ActiveSlot::GR,
            charset: charsets::Slots::G2,
            locking: false,
        }),
        ([], b'|') => Action::InvokeCharset(InvokeCharset {
            bank: charsets::ActiveSlot::GR,
            charset: charsets::Slots::G3,
            locking: false,
        }),
        ([], b'=') => Action::SetMode(modes::Mode::KeypadKeys),
        ([], b'>') => Action::ResetMode(modes::Mode::KeypadKeys),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Default)]
    pub struct Recorder {
        actions: Vec<Action>,
    }

    impl Handler for Recorder {
        fn vt(&mut self, action: Action) {
            self.actions.push(action);
        }
    }

    #[test]
    fn bulk_dcs_payload_matches_bytewise_actions() {
        // Every payload byte that does not exit DCS: C0 (except CAN/SUB),
        // DEL (ignored by the parser), printable ASCII, and high bytes.
        let mut payload = Vec::new();
        for byte in 0u8..=u8::MAX {
            if !matches!(byte, 0x18 | 0x1A | 0x1B) {
                payload.push(byte);
            }
        }

        let mut input = Vec::new();
        input.extend_from_slice(b"\x1bP+q");
        input.extend_from_slice(&payload);
        input.extend_from_slice(b"\x1b\\");
        input.extend_from_slice(b"X");

        let make_stream = || Stream::init(Options::new(Recorder::default()));
        let mut scalar = make_stream();
        for &byte in &input {
            scalar.next(byte);
        }

        for width in [1, 2, 15, 16, 17, 31, 32, 33, 64, input.len()] {
            let mut bulk = make_stream();
            for chunk in input.chunks(width) {
                bulk.next_slice(chunk);
            }
            assert_eq!(
                bulk.handler.actions, scalar.handler.actions,
                "width {width}"
            );
            assert_eq!(bulk.ground(), scalar.ground(), "width {width}");
        }
    }

    #[test]
    fn bulk_dcs_payload_stops_at_every_exit() {
        for exit in [b"\x18x".as_slice(), b"\x1ax", b"\x1b[1mX", b"\x1b\\X"] {
            let mut input = Vec::new();
            input.extend_from_slice(b"\x1bP+q");
            input.extend(std::iter::repeat_n(b'a', 64));
            input.extend_from_slice(exit);

            let make_stream = || Stream::init(Options::new(Recorder::default()));
            let mut scalar = make_stream();
            for &byte in &input {
                scalar.next(byte);
            }
            let mut bulk = make_stream();
            bulk.next_slice(&input);

            assert_eq!(bulk.handler.actions, scalar.handler.actions, "{exit:?}");
            assert_eq!(bulk.ground(), scalar.ground(), "{exit:?}");
        }
    }

    #[test]
    fn bulk_utf8_matches_bytewise_actions_and_continuation() {
        let mut input = "é你好😀abc\u{009b}שלום".repeat(23).into_bytes();
        input.extend_from_slice(&[0xff; 64]);
        input.extend_from_slice(&b"\xc2\xe2\x82\xf0\x9f\x92".repeat(32));
        input.extend_from_slice("中\x7f\r\né\u{009b}😀".as_bytes());
        input.extend_from_slice(b"\xe0\x80\xed\xa0\x80\xf4\x90\x80\x80\xc2\x1b[31m");
        input.extend_from_slice("éx😀\n中".repeat(18).as_bytes());
        input.extend_from_slice(b"\xf0\x9f");
        let make_stream = || {
            Stream::new(Options {
                allocator: true,
                continuation_max_bytes: Some(4096),
                ..Options::new(Recorder::default())
            })
        };
        let mut scalar = make_stream();
        for &byte in &input {
            scalar.next(byte);
        }
        for width in [1, 15, 16, 17, 255, 256, 257, input.len()] {
            let mut bulk = make_stream();
            for chunk in input.chunks(width) {
                bulk.next_slice(chunk);
            }
            assert_eq!(
                bulk.handler.actions, scalar.handler.actions,
                "width {width}"
            );
            assert_eq!(bulk.utf8_pending, scalar.utf8_pending, "width {width}");
            bulk.next_slice(b"\x98\x80");
            assert_eq!(
                bulk.handler.actions.last(),
                Some(&Action::Print('😀' as u32))
            );
        }
    }

    impl Recorder {
        fn count(&self, key: ActionKey) -> usize {
            self.actions.iter().filter(|a| a.key() == key).count()
        }

        pub fn has(&self, key: ActionKey) -> bool {
            self.count(key) > 0
        }

        fn last(&self) -> Option<&Action> {
            self.actions.last()
        }

        fn last_of(&self, key: ActionKey) -> Option<&Action> {
            self.actions.iter().rev().find(|a| a.key() == key)
        }

        fn prints(&self) -> Vec<u32> {
            let mut out = Vec::new();
            for action in &self.actions {
                match action {
                    Action::Print(cp) => out.push(*cp),
                    Action::PrintSlice(slice) => out.extend_from_slice(&slice.cps),
                    _ => {}
                }
            }
            out
        }
    }

    fn stream() -> Stream<Recorder> {
        Stream::init(Options::new(Recorder::default()))
    }

    pub fn run(input: &[u8]) -> Stream<Recorder> {
        let mut s = stream();
        s.next_slice(input);
        s
    }

    fn run_alloc(input: &[u8]) -> Stream<Recorder> {
        let mut s = Stream::init(Options {
            handler: Recorder::default(),
            allocator: true,
            continuation_max_bytes: None,
            osc_unknown_max_bytes: 0,
        });
        s.next_slice(input);
        s
    }

    #[test]
    fn action_is_a_union() {
        // Forces every payload type to be reified.
        let action = Action::ApcEnd(ApcEnd { terminated: true });
        assert_eq!(ActionKey::ApcEnd, action.key());
    }

    #[test]
    fn print_one() {
        let s = run(b"x");
        assert_eq!(vec![u32::from(b'x')], s.handler.prints());
    }

    #[test]
    fn print_invalid_utf8() {
        let s = run(&[0xFF]);
        assert_eq!(vec![0xFFFD], s.handler.prints());
    }

    #[test]
    fn complete_incomplete_utf8() {
        let mut s = stream();
        s.next_slice(&[0xE0]);
        assert!(!s.handler.has(ActionKey::Print));
        s.next_slice(&[0xA0]);
        assert!(!s.handler.has(ActionKey::Print));
        s.next_slice(&[0x80]);
        assert_eq!(vec![0x800], s.handler.prints());
    }

    #[test]
    fn ground_c0_controls_are_executed_not_printed() {
        for c in 0u8..0x20 {
            if c == 0x1B {
                continue;
            }

            // Scalar path.
            {
                let mut s = stream();
                s.next(b'A');
                s.next(c);
                s.next(b'B');
                assert_eq!(vec![u32::from(b'A'), u32::from(b'B')], s.handler.prints());
            }

            // Batched path.
            {
                let s = run(&[b'A', b'B', c, b'C', b'D']);
                assert_eq!(
                    vec![
                        u32::from(b'A'),
                        u32::from(b'B'),
                        u32::from(b'C'),
                        u32::from(b'D')
                    ],
                    s.handler.prints()
                );
            }

            // A run long enough to exercise a printable-run scan on both
            // sides of the control.
            {
                let mut input = [b'A'; 65];
                input[32] = c;
                let s = run(&input);
                assert_eq!(64, s.handler.prints().len());
                assert!(s.handler.prints().iter().all(|&cp| cp == u32::from(b'A')));
            }
        }
    }

    #[test]
    fn ground_utf8_decoded_c1_controls_are_ignored() {
        for c in 0x80u8..0xA0 {
            let enc = [0xC2, c];

            {
                let mut s = stream();
                s.next(b'A');
                s.next(enc[0]);
                s.next(enc[1]);
                s.next(b'B');
                assert_eq!(vec![u32::from(b'A'), u32::from(b'B')], s.handler.prints());
            }

            {
                let s = run(&[b'A', b'B', enc[0], enc[1], b'C', b'D']);
                assert_eq!(
                    vec![
                        u32::from(b'A'),
                        u32::from(b'B'),
                        u32::from(b'C'),
                        u32::from(b'D')
                    ],
                    s.handler.prints()
                );
            }
        }

        // NBSP, just past the C1 range, still prints.
        assert_eq!(vec![0xA0], run(&[0xC2, 0xA0]).handler.prints());

        // A continuation byte in the C1 range still prints.
        assert_eq!(vec![0xDC], run("Ü".as_bytes()).handler.prints());

        // A raw C1 byte is ill-formed UTF-8, not a decoded C1.
        assert_eq!(vec![0xFFFD], run(&[0x9B]).handler.prints());
    }

    #[test]
    fn cursor_right() {
        let mut s = stream();
        s.next_slice(b"\x1B[C");
        assert!(matches!(
            s.handler.last_of(ActionKey::CursorRight),
            Some(Action::CursorRight(CursorMovement { value: 1 }))
        ));
        s.next_slice(b"\x1B[5C");
        assert!(matches!(
            s.handler.last_of(ActionKey::CursorRight),
            Some(Action::CursorRight(CursorMovement { value: 5 }))
        ));
        let before = s.handler.count(ActionKey::CursorRight);
        s.next_slice(b"\x1B[5;4C");
        assert_eq!(before, s.handler.count(ActionKey::CursorRight));
        s.next_slice(b"\x1b[?3C");
        assert_eq!(before, s.handler.count(ActionKey::CursorRight));
    }

    #[test]
    fn raw_csi_hook_can_still_suppress_dispatch() {
        struct Intercepted(bool);

        impl Handler for Intercepted {
            fn vt_raw(&mut self, action: &parser::Action) -> bool {
                let parser::Action::CsiDispatch(csi) = action else {
                    return false;
                };
                assert_eq!(csi.params, [4, 3, 31]);
                assert!(csi.params_sep.is_set(0));
                assert!(!csi.params_sep.is_set(1));
                self.0 = true;
                true
            }

            fn csi_dispatch(&mut self, _: &parser::CSI) {
                panic!("raw CSI hook did not suppress dispatch");
            }
        }

        let mut stream = Stream::new(Options::new(Intercepted(false)));
        stream.next_slice(b"\x1b[4:3;");
        stream.next_slice(b"31m");
        assert!(stream.handler.0);
    }

    #[test]
    fn bulk_dcs_default_slice_preserves_raw_suppression_and_order() {
        #[derive(Default)]
        struct RawDcs {
            raw: Vec<u8>,
            put: Vec<u8>,
        }

        impl Handler for RawDcs {
            fn vt_raw(&mut self, action: &parser::Action) -> bool {
                let parser::Action::DcsPut(byte) = action else {
                    return false;
                };
                self.raw.push(*byte);
                byte % 3 == 0
            }

            fn dcs_put(&mut self, byte: u8) {
                self.put.push(byte);
            }
        }

        let mut payload = Vec::new();
        for byte in 0u8..=u8::MAX {
            if !matches!(byte, 0x18 | 0x1A | 0x1B) {
                payload.push(byte);
            }
        }
        let mut input = b"\x1bP+q".to_vec();
        input.extend_from_slice(&payload);
        input.extend_from_slice(b"\x1b\\");

        let make_stream = || Stream::new(Options::new(RawDcs::default()));
        let mut scalar = make_stream();
        for &byte in &input {
            scalar.next(byte);
        }
        let mut bulk = make_stream();
        bulk.next_slice(&input);

        assert_eq!(scalar.handler.raw, bulk.handler.raw);
        assert_eq!(scalar.handler.put, bulk.handler.put);
        let expected_raw: Vec<u8> = payload.iter().copied().filter(|&b| b != 0x7F).collect();
        assert_eq!(expected_raw, bulk.handler.raw);
        let expected_put: Vec<u8> = expected_raw
            .iter()
            .copied()
            .filter(|b| b % 3 != 0)
            .collect();
        assert_eq!(expected_put, bulk.handler.put);
    }

    #[test]
    fn csi_dispatch_preserves_action_order() {
        let mut s = stream();
        s.next_slice(b"\x1b[2E\x1b[?7;2027;6h");
        assert_eq!(
            s.handler.actions,
            [
                Action::CursorDown(CursorMovement { value: 2 }),
                Action::CarriageReturn,
                Action::SetMode(modes::Mode::Wraparound),
                Action::SetMode(modes::Mode::GraphemeCluster),
                Action::SetMode(modes::Mode::Origin),
            ]
        );
    }

    #[test]
    fn plain_csi_matches_bytewise_parsing() {
        let mut cases: Vec<Vec<u8>> = [
            &b"\x1b[m"[..],
            b"\x1b[0m",
            b"\x1b[1;31m",
            b"\x1b[4;8H",
            b"\x1b[K",
            b"\x1b[;m",
            b"\x1b[1;;2m",
            b"\x1b[1;m",
            b"\x1b[65535m",
            b"\x1b[655350m",
            b"\x1b[999999999999m",
            b"\x1b[1:2m",
            b"\x1b[?25h",
            b"\x1b[1 q",
            b"\x1b[1\x07m",
            b"\x1b[123",
        ]
        .into_iter()
        .map(<[u8]>::to_vec)
        .collect();
        let mut long_digits = b"\x1b[".to_vec();
        long_digits.extend(std::iter::repeat_n(b'1', 256));
        long_digits.push(b'm');
        cases.push(long_digits);
        let mut many_params = b"\x1b[".to_vec();
        for _ in 0..25 {
            many_params.extend_from_slice(b"1;");
        }
        many_params.push(b'm');
        cases.push(many_params);

        for case in cases {
            let mut scalar = stream();
            for &byte in &case {
                scalar.next(byte);
            }
            for width in [case.len(), 1, 2, 3, 5, 8] {
                let mut bulk = stream();
                for chunk in case.chunks(width) {
                    bulk.next_slice(chunk);
                }
                assert_eq!(
                    bulk.handler.actions, scalar.handler.actions,
                    "case {case:?} width {width}"
                );
                assert_eq!(
                    bulk.ground(),
                    scalar.ground(),
                    "case {case:?} width {width}"
                );
            }
        }
    }

    #[test]
    fn dec_set_and_reset_mode() {
        let mut s = stream();
        s.next_slice(b"\x1B[?6h");
        assert!(matches!(
            s.handler.last_of(ActionKey::SetMode),
            Some(Action::SetMode(modes::Mode::Origin))
        ));
        s.next_slice(b"\x1B[?6l");
        assert!(matches!(
            s.handler.last_of(ActionKey::ResetMode),
            Some(Action::ResetMode(modes::Mode::Origin))
        ));
        let before = s.handler.actions.len();
        s.next_slice(b"\x1B[6 h");
        assert_eq!(before, s.handler.actions.len());
    }

    #[test]
    fn ansi_set_and_reset_mode() {
        let mut s = stream();
        s.next_slice(b"\x1B[4h");
        assert!(matches!(
            s.handler.last_of(ActionKey::SetMode),
            Some(Action::SetMode(modes::Mode::Insert))
        ));
        s.next_slice(b"\x1B[4l");
        assert!(matches!(
            s.handler.last_of(ActionKey::ResetMode),
            Some(Action::ResetMode(modes::Mode::Insert))
        ));
        let before = s.handler.actions.len();
        s.next_slice(b"\x1B[>5h");
        assert_eq!(before, s.handler.actions.len());
    }

    #[test]
    fn decstr_dispatch() {
        let cases: &[(&[u8], usize)] = &[
            (b"\x1b[!p", 1),
            (b"\x1b[1!p", 0),
            (b"\x1b[?!p", 0),
            (b"\x1b[$p", 0),
        ];
        for (input, calls) in cases {
            let s = run(input);
            assert_eq!(*calls, s.handler.count(ActionKey::SoftReset));
        }
    }

    #[test]
    fn decrqcra_dispatch() {
        let cases: &[(&[u8], Option<xt_checksum::Request>)] = &[
            (
                b"\x1b[7;1;2;3;4;5*y",
                Some(xt_checksum::Request {
                    id: 7,
                    top: 2,
                    left: 3,
                    bottom: 4,
                    right: 5,
                }),
            ),
            (
                b"\x1b[7*y",
                Some(xt_checksum::Request {
                    id: 7,
                    ..xt_checksum::Request::default()
                }),
            ),
            (b"\x1b[*y", Some(xt_checksum::Request::default())),
            (
                b"\x1b[1;1;2;3*y",
                Some(xt_checksum::Request {
                    id: 1,
                    top: 2,
                    left: 3,
                    ..xt_checksum::Request::default()
                }),
            ),
            (b"\x1b[1;1;1;1;1;1;1*y", None),
            (b"\x1b[1;1;1;1;1;1y", None),
            (b"\x1b[1;1;1;1;1;1\"y", None),
        ];
        for (input, req) in cases {
            let s = run(input);
            match req {
                Some(req) => {
                    assert_eq!(1, s.handler.count(ActionKey::RequestXtChecksum));
                    assert!(matches!(
                        s.handler.last_of(ActionKey::RequestXtChecksum),
                        Some(Action::RequestXtChecksum(got)) if got == req
                    ));
                }
                None => assert_eq!(0, s.handler.count(ActionKey::RequestXtChecksum)),
            }
        }
    }

    #[test]
    fn xtchecksum_dispatch() {
        let cases: &[(&[u8], Option<xt_checksum::Flags>)] = &[
            (b"\x1b[#y", Some(xt_checksum::Flags::default())),
            (b"\x1b[0#y", Some(xt_checksum::Flags::default())),
            (
                b"\x1b[5#y",
                Some(xt_checksum::Flags {
                    positive: true,
                    no_trim: true,
                    ..xt_checksum::Flags::default()
                }),
            ),
            (
                b"\x1b[48#y",
                Some(xt_checksum::Flags {
                    full: true,
                    ..xt_checksum::Flags::default()
                }),
            ),
            (b"\x1b[1;2#y", None),
        ];
        for (input, flags) in cases {
            let s = run(input);
            match flags {
                Some(flags) => {
                    assert_eq!(1, s.handler.count(ActionKey::XtChecksumExtension));
                    assert!(matches!(
                        s.handler.last_of(ActionKey::XtChecksumExtension),
                        Some(Action::XtChecksumExtension(XtChecksumExtension { flags: got }))
                            if got == flags
                    ));
                }
                None => assert_eq!(0, s.handler.count(ActionKey::XtChecksumExtension)),
            }
        }
    }

    #[test]
    fn decrqm_dispatch() {
        let cases: &[(&[u8], Option<modes::Mode>, Option<RawMode>)] = &[
            (b"\x1b[4$p", Some(modes::Mode::Insert), None),
            (b"\x1b[?4$p", Some(modes::Mode::SlowScroll), None),
            (
                b"\x1b[9999$p",
                None,
                Some(RawMode {
                    mode: 9999,
                    ansi: true,
                }),
            ),
            (
                b"\x1b[?9999$p",
                None,
                Some(RawMode {
                    mode: 9999,
                    ansi: false,
                }),
            ),
            (b"\x1b[4p", None, None),
            (b"\x1b[?4p", None, None),
            (b"\x1b[4!p", None, None),
            (b"\x1b[4 p", None, None),
            (b"\x1b[>4$p", None, None),
            (b"\x1b[?4!p", None, None),
            (b"\x1b[$p", None, None),
            (b"\x1b[?$p", None, None),
            (b"\x1b[4;20$p", None, None),
            (b"\x1b[?4;7$p", None, None),
            (b"\x1b[4:20$p", None, None),
        ];
        for (input, mode, raw) in cases {
            for split in 0..=input.len() {
                let mut s = stream();
                s.next_slice(&input[..split]);
                if split < input.len() {
                    assert_eq!(0, s.handler.count(ActionKey::RequestMode));
                    assert_eq!(0, s.handler.count(ActionKey::RequestModeUnknown));
                }
                s.next_slice(&input[split..]);
                let expected = usize::from(mode.is_some() || raw.is_some());
                assert_eq!(
                    expected,
                    s.handler.count(ActionKey::RequestMode)
                        + s.handler.count(ActionKey::RequestModeUnknown)
                );
                match (mode, raw) {
                    (Some(mode), _) => assert!(matches!(
                        s.handler.last_of(ActionKey::RequestMode),
                        Some(Action::RequestMode(got)) if got == mode
                    )),
                    (_, Some(raw)) => assert!(matches!(
                        s.handler.last_of(ActionKey::RequestModeUnknown),
                        Some(Action::RequestModeUnknown(got)) if got == raw
                    )),
                    _ => {}
                }
            }
        }
    }

    #[test]
    fn restore_mode_ignores_bad_intermediate() {
        let s = run(b"\x1B[?42r");
        assert!(!s.handler.has(ActionKey::TopAndBottomMargin));
    }

    #[test]
    fn pop_kitty_keyboard_with_no_params_defaults_to_one() {
        let s = run(b"\x1B[<u");
        assert!(matches!(
            s.handler.last_of(ActionKey::KittyKeyboardPop),
            Some(Action::KittyKeyboardPop(1))
        ));
    }

    #[test]
    fn decsca() {
        let mut s = stream();
        for (input, expected) in [
            (&b"\x1B[\"q"[..], ansi::ProtectedMode::Off),
            (&b"\x1B[0\"q"[..], ansi::ProtectedMode::Off),
            (&b"\x1B[2\"q"[..], ansi::ProtectedMode::Off),
            (&b"\x1B[1\"q"[..], ansi::ProtectedMode::Dec),
        ] {
            for &c in input {
                s.next(c);
            }
            let got = match s.handler.last() {
                Some(Action::ProtectedModeOff) => ansi::ProtectedMode::Off,
                Some(Action::ProtectedModeIso) => ansi::ProtectedMode::Iso,
                Some(Action::ProtectedModeDec) => ansi::ProtectedMode::Dec,
                other => panic!("unexpected {other:?}"),
            };
            assert_eq!(expected, got);
        }
    }

    fn erase_display_cases() -> Vec<(&'static [u8], csi::EraseDisplay, bool)> {
        vec![
            (b"\x1B[?J", csi::EraseDisplay::Below, true),
            (b"\x1B[?0J", csi::EraseDisplay::Below, true),
            (b"\x1B[?1J", csi::EraseDisplay::Above, true),
            (b"\x1B[?2J", csi::EraseDisplay::Complete, true),
            (b"\x1B[?3J", csi::EraseDisplay::Scrollback, true),
            (b"\x1B[J", csi::EraseDisplay::Below, false),
            (b"\x1B[0J", csi::EraseDisplay::Below, false),
            (b"\x1B[1J", csi::EraseDisplay::Above, false),
            (b"\x1B[2J", csi::EraseDisplay::Complete, false),
            (b"\x1B[3J", csi::EraseDisplay::Scrollback, false),
        ]
    }

    #[test]
    fn deced_decsed() {
        let mut s = stream();
        for (input, mode, protected) in erase_display_cases() {
            for &c in input {
                s.next(c);
            }
            let got = match s.handler.last() {
                Some(Action::EraseDisplayBelow(p)) => (csi::EraseDisplay::Below, *p),
                Some(Action::EraseDisplayAbove(p)) => (csi::EraseDisplay::Above, *p),
                Some(Action::EraseDisplayComplete(p)) => (csi::EraseDisplay::Complete, *p),
                Some(Action::EraseDisplayScrollback(p)) => (csi::EraseDisplay::Scrollback, *p),
                Some(Action::EraseDisplayScrollComplete(p)) => {
                    (csi::EraseDisplay::ScrollComplete, *p)
                }
                other => panic!("unexpected {other:?}"),
            };
            assert_eq!((mode, protected), got);
        }

        // Invalid and ignored by the handler.
        for &c in b"\x1B[>0J" {
            s.next(c);
        }
        assert!(matches!(
            s.handler.last(),
            Some(Action::EraseDisplayScrollback(false))
        ));
    }

    #[test]
    fn decel_decsel() {
        let mut s = stream();
        for (input, mode, protected) in [
            (b"\x1B[?K" as &[u8], csi::EraseLine::Right, true),
            (b"\x1B[?0K", csi::EraseLine::Right, true),
            (b"\x1B[?1K", csi::EraseLine::Left, true),
            (b"\x1B[?2K", csi::EraseLine::Complete, true),
            (b"\x1B[K", csi::EraseLine::Right, false),
            (b"\x1B[0K", csi::EraseLine::Right, false),
            (b"\x1B[1K", csi::EraseLine::Left, false),
            (b"\x1B[2K", csi::EraseLine::Complete, false),
        ] {
            for &c in input {
                s.next(c);
            }
            let got = match s.handler.last() {
                Some(Action::EraseLineRight(p)) => (csi::EraseLine::Right, *p),
                Some(Action::EraseLineLeft(p)) => (csi::EraseLine::Left, *p),
                Some(Action::EraseLineComplete(p)) => (csi::EraseLine::Complete, *p),
                Some(Action::EraseLineRightUnlessPendingWrap(p)) => {
                    (csi::EraseLine::RightUnlessPendingWrap, *p)
                }
                other => panic!("unexpected {other:?}"),
            };
            assert_eq!((mode, protected), got);
        }

        for &c in b"\x1B[<1K" {
            s.next(c);
        }
        assert!(matches!(
            s.handler.last(),
            Some(Action::EraseLineComplete(false))
        ));
    }

    #[test]
    fn decscusr() {
        let mut s = stream();
        s.next_slice(b"\x1B[ q");
        assert!(matches!(
            s.handler.last_of(ActionKey::CursorStyle),
            Some(Action::CursorStyle(ansi::CursorStyle::Default))
        ));
        s.next_slice(b"\x1B[1 q");
        assert!(matches!(
            s.handler.last_of(ActionKey::CursorStyle),
            Some(Action::CursorStyle(ansi::CursorStyle::BlinkingBlock))
        ));
        s.next_slice(b"\x1B[?0 q");
        assert!(matches!(
            s.handler.last_of(ActionKey::CursorStyle),
            Some(Action::CursorStyle(ansi::CursorStyle::BlinkingBlock))
        ));
    }

    #[test]
    fn decscusr_without_space() {
        let mut s = stream();
        s.next_slice(b"\x1B[q");
        assert!(!s.handler.has(ActionKey::CursorStyle));
        s.next_slice(b"\x1B[1q");
        assert!(!s.handler.has(ActionKey::CursorStyle));
    }

    #[test]
    fn xtshiftescape() {
        let mut s = stream();
        s.next_slice(b"\x1B[>2s");
        assert!(!s.handler.has(ActionKey::MouseShiftCapture));
        s.next_slice(b"\x1B[>s");
        assert!(matches!(
            s.handler.last_of(ActionKey::MouseShiftCapture),
            Some(Action::MouseShiftCapture(false))
        ));
        s.next_slice(b"\x1B[>0s");
        assert!(matches!(
            s.handler.last_of(ActionKey::MouseShiftCapture),
            Some(Action::MouseShiftCapture(false))
        ));
        s.next_slice(b"\x1B[>1s");
        assert!(matches!(
            s.handler.last_of(ActionKey::MouseShiftCapture),
            Some(Action::MouseShiftCapture(true))
        ));
        s.next_slice(b"\x1B[1 s");
        assert!(matches!(
            s.handler.last_of(ActionKey::MouseShiftCapture),
            Some(Action::MouseShiftCapture(true))
        ));
    }

    #[test]
    fn change_window_title_with_invalid_utf8() {
        assert!(run(b"\x1b]2;abc\x1b\\").handler.has(ActionKey::WindowTitle));
        assert!(
            !run(b"\x1b]2;abc\xc0\x1b\\")
                .handler
                .has(ActionKey::WindowTitle)
        );
    }

    #[test]
    fn osc52_large_payload_in_chunks() {
        let prefix = b"\x1b]52;c;";
        let payload_len = 150_000;
        let mut input = Vec::new();
        input.extend_from_slice(prefix);
        for i in 0..payload_len {
            input.push(b'A' + (i % 26) as u8);
        }
        input.extend_from_slice(b"\x1b\\");

        let mut s = Stream::init(Options {
            handler: Recorder::default(),
            allocator: true,
            continuation_max_bytes: None,
            osc_unknown_max_bytes: 0,
        });
        let mut i = 0;
        while i < input.len() {
            let end = (i + 4093).min(input.len());
            s.next_slice(&input[i..end]);
            i = end;
        }

        assert_eq!(1, s.handler.count(ActionKey::ClipboardContents));
        match s.handler.last_of(ActionKey::ClipboardContents) {
            Some(Action::ClipboardContents(clip)) => {
                assert_eq!(b'c', clip.kind);
                assert_eq!(osc::Terminator::St, clip.terminator);
                assert_eq!(&input[prefix.len()..prefix.len() + payload_len], clip.data);
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn osc_bulk_path_matches_per_byte_path() {
        let ys = vec![b'y'; 3000];
        let xs = vec![b'x'; 3000];
        let mut cases: Vec<Vec<u8>> = vec![
            b"\x1b]52;c;aGVsbG8=\x1b\\".to_vec(),
            b"\x1b]52;c;aGVsbG8=\x07".to_vec(),
            b"\x1b]52;;aGVsbG8=\x07".to_vec(),
            b"\x1b]52;c;aGVs\x01bG8=\x07".to_vec(),
            b"\x1b]52;c;aGVsbG8=\x18".to_vec(),
            b"\x1b]52;c;aGVsbG8=\x1a".to_vec(),
            b"\x1b]0;ab\x9ccd\x07".to_vec(),
            b"\x1b]0;a title\x07x".to_vec(),
            b"\x1b]0;pending\x1b".to_vec(),
            b"\x1b]0;replaced\x1b[1mX".to_vec(),
            b"\x1b]0;replaced\x1b\x1b[1mX".to_vec(),
            b"\x1b]2;another title\x1b\\\x1b]0;t2\x07".to_vec(),
            b"\x1b]5522;type=write;aGVsbG8=\x1b\\".to_vec(),
            b"\x1b]999;junk\x07".to_vec(),
        ];
        let mut big = b"\x1b]52;c;".to_vec();
        big.extend_from_slice(&ys);
        big.extend_from_slice(b"\x1b\\");
        cases.push(big);
        let mut overflow = b"\x1b]0;".to_vec();
        overflow.extend_from_slice(&xs);
        overflow.push(0x07);
        cases.push(overflow);

        for case in cases {
            let reference = run_alloc(&case).handler.actions;

            let whole = run_alloc(&case);
            assert_eq!(reference, whole.handler.actions, "case {case:?}");

            let mut scalar = Stream::init(Options {
                handler: Recorder::default(),
                allocator: true,
                continuation_max_bytes: None,
                osc_unknown_max_bytes: 0,
            });
            for &byte in &case {
                scalar.next(byte);
            }
            assert_eq!(reference, scalar.handler.actions, "case {case:?} scalar");

            for split in 0..=case.len() {
                let mut s = Stream::init(Options {
                    handler: Recorder::default(),
                    allocator: true,
                    continuation_max_bytes: None,
                    osc_unknown_max_bytes: 0,
                });
                s.next_slice(&case[..split]);
                s.next_slice(&case[split..]);
                assert_eq!(reference, s.handler.actions, "case {case:?} split {split}");
            }
        }
    }

    #[test]
    fn insert_characters() {
        let s = run(b"\x1B[42@");
        assert!(matches!(
            s.handler.last_of(ActionKey::InsertBlanks),
            Some(Action::InsertBlanks(42))
        ));
        let s = run(b"\x1B[?42@");
        assert!(!s.handler.has(ActionKey::InsertBlanks));
    }

    #[test]
    fn insert_characters_explicit_zero_clamps_to_one() {
        let s = run(b"\x1B[0@");
        assert!(matches!(
            s.handler.last_of(ActionKey::InsertBlanks),
            Some(Action::InsertBlanks(1))
        ));
    }

    #[test]
    fn decic_and_decdc() {
        let mut s = stream();
        for &c in b"\x1B['}" {
            s.next(c);
        }
        assert!(matches!(
            s.handler.last_of(ActionKey::InsertColumns),
            Some(Action::InsertColumns(1))
        ));
        for &c in b"\x1B[3'}" {
            s.next(c);
        }
        assert!(matches!(
            s.handler.last_of(ActionKey::InsertColumns),
            Some(Action::InsertColumns(3))
        ));
        for &c in b"\x1B[0'~" {
            s.next(c);
        }
        assert!(matches!(
            s.handler.last_of(ActionKey::DeleteColumns),
            Some(Action::DeleteColumns(1))
        ));
        for &c in b"\x1B[5'~" {
            s.next(c);
        }
        assert!(matches!(
            s.handler.last_of(ActionKey::DeleteColumns),
            Some(Action::DeleteColumns(5))
        ));

        let mut s = stream();
        s.next_slice(b"\x1B[3}\x1B[3~");
        assert!(!s.handler.has(ActionKey::InsertColumns));
        assert!(!s.handler.has(ActionKey::DeleteColumns));
    }

    #[test]
    fn decbi_and_decfi() {
        let s = run(b"\x1B6\x1B9\x1B9");
        assert_eq!(1, s.handler.count(ActionKey::BackIndex));
        assert_eq!(2, s.handler.count(ActionKey::ForwardIndex));
    }

    #[test]
    fn scosc_and_scorc() {
        let s = run(b"\x1B[s");
        assert_eq!(1, s.handler.count(ActionKey::LeftAndRightMarginAmbiguous));
        let s = run(b"\x1B[u");
        assert_eq!(1, s.handler.count(ActionKey::RestoreCursor));
    }

    #[test]
    fn too_many_csi_params() {
        let s = run(b"\x1B[1;1;1;1;1;1;1;1;1;1;1;1;1;1;1;1;1C");
        assert!(!s.handler.has(ActionKey::CursorRight));
    }

    #[test]
    fn csi_param_too_long() {
        let mut input = b"\x1B[".to_vec();
        input.extend_from_slice(&[b'1'; 300]);
        input.push(b'C');
        let _ = run(&input);
    }

    #[test]
    fn send_report_with_csi_t() {
        let mut s = stream();
        for (input, style) in [
            (b"\x1b[14t" as &[u8], csi::SizeReportStyle::Csi14T),
            (b"\x1b[16t", csi::SizeReportStyle::Csi16T),
            (b"\x1b[18t", csi::SizeReportStyle::Csi18T),
            (b"\x1b[19t", csi::SizeReportStyle::Csi19T),
            (b"\x1b[21t", csi::SizeReportStyle::Csi21T),
        ] {
            s.next_slice(input);
            assert!(matches!(
                s.handler.last_of(ActionKey::SizeReport),
                Some(Action::SizeReport(got)) if *got == style
            ));
        }
    }

    #[test]
    fn csi_8_t_resize_window() {
        let mut s = stream();
        s.next_slice(b"\x1b[8;40;120t");
        assert!(matches!(
            s.handler.last_of(ActionKey::ResizeWindow),
            Some(Action::ResizeWindow(ResizeWindow {
                rows: 40,
                columns: 120
            }))
        ));
        s.next_slice(b"\x1b[8;;100t");
        assert!(matches!(
            s.handler.last_of(ActionKey::ResizeWindow),
            Some(Action::ResizeWindow(ResizeWindow {
                rows: 0,
                columns: 100
            }))
        ));
        s.next_slice(b"\x1b[8;30t");
        assert!(matches!(
            s.handler.last_of(ActionKey::ResizeWindow),
            Some(Action::ResizeWindow(ResizeWindow {
                rows: 30,
                columns: 0
            }))
        ));
        s.next_slice(b"\x1b[8t");
        assert!(matches!(
            s.handler.last_of(ActionKey::ResizeWindow),
            Some(Action::ResizeWindow(ResizeWindow {
                rows: 0,
                columns: 0
            }))
        ));
        s.handler.actions.clear();
        s.next_slice(b"\x1b[8;30;100;1t");
        assert!(!s.handler.has(ActionKey::ResizeWindow));
    }

    #[test]
    fn csi_19_t_size_report() {
        let s = run(b"\x1b[19t");
        assert!(s.handler.has(ActionKey::SizeReport));
    }

    fn title_cases(key: ActionKey, inputs: &[(&[u8], Option<u16>)]) {
        for (input, index) in inputs {
            let mut s = stream();
            s.next_slice(input);
            match index {
                Some(index) => assert!(matches!(
                    s.handler.last_of(key),
                    Some(Action::TitlePush(got) | Action::TitlePop(got)) if got == index
                )),
                None => assert!(!s.handler.has(key)),
            }
        }
    }

    #[test]
    fn csi_t_push_and_pop_title() {
        title_cases(
            ActionKey::TitlePush,
            &[
                (b"\x1b[22t", Some(0)),
                (b"\x1b[22;0t", Some(0)),
                (b"\x1b[22;2t", Some(0)),
                (b"\x1b[22;1t", None),
                (b"\x1b[22;0;5t", Some(5)),
                (b"\x1b[22;2;11t", Some(11)),
            ],
        );
        title_cases(
            ActionKey::TitlePop,
            &[
                (b"\x1b[23t", Some(0)),
                (b"\x1b[23;0t", Some(0)),
                (b"\x1b[23;2t", Some(0)),
                (b"\x1b[23;1t", None),
                (b"\x1b[23;0;5t", Some(5)),
                (b"\x1b[23;2;11t", Some(11)),
            ],
        );
    }

    #[test]
    fn csi_t_push_and_pop_icon_title() {
        for (input, index) in [
            (b"\x1b[22;1t".as_slice(), 0u16),
            (b"\x1b[22;1;5t".as_slice(), 5u16),
        ] {
            let s = run(input);
            assert!(matches!(
                s.handler.last_of(ActionKey::TitlePushIcon),
                Some(Action::TitlePushIcon(got)) if *got == index
            ));
            assert!(!s.handler.has(ActionKey::TitlePush));
        }
        for (input, index) in [
            (b"\x1b[23;1t".as_slice(), 0u16),
            (b"\x1b[23;1;5t".as_slice(), 5u16),
        ] {
            let s = run(input);
            assert!(matches!(
                s.handler.last_of(ActionKey::TitlePopIcon),
                Some(Action::TitlePopIcon(got)) if *got == index
            ));
            assert!(!s.handler.has(ActionKey::TitlePop));
        }
    }

    #[test]
    fn csi_w_tab_controls() {
        let s = run(b"\x1b[2W");
        assert_eq!(
            1,
            s.handler.count(ActionKey::TabClearCurrent),
            "{:?}",
            s.handler.actions
        );
        let s = run(b"\x1b[5W");
        assert_eq!(1, s.handler.count(ActionKey::TabClearAll));
        let s = run(b"\x1b[W");
        assert_eq!(1, s.handler.count(ActionKey::TabSet));
        let s = run(b"\x1b[0W");
        assert_eq!(1, s.handler.count(ActionKey::TabSet));
        let s = run(b"\x1b[>W");
        assert!(!s.handler.has(ActionKey::TabSet));
        let s = run(b"\x1b[99W");
        assert!(!s.handler.has(ActionKey::TabSet));
        let s = run(b"\x1b[?2W");
        assert!(!s.handler.has(ActionKey::TabReset));
        let s = run(b"\x1b[?5W");
        assert_eq!(1, s.handler.count(ActionKey::TabReset));
        let s = run(b"\x1b[?1;2;3W");
        assert!(!s.handler.has(ActionKey::TabReset));
    }

    #[test]
    fn sgr_with_17_plus_parameters_for_underline_color() {
        let s = run(b"\x1b[4:3;38;2;51;51;51;48;2;170;170;170;58;2;255;97;136;0m");
        assert_eq!(1, s.handler.count(ActionKey::SetAttributes));
        match s.handler.last_of(ActionKey::SetAttributes) {
            Some(Action::SetAttributes(attrs)) => {
                let mut parser = attrs.parser();
                let mut attrs_count = 0;
                let mut last = None;
                for attr in parser.by_ref() {
                    attrs_count += 1;
                    last = Some(attr);
                }
                assert_eq!(5, attrs_count);
                assert!(matches!(last, Some(sgr::Attribute::Unset)));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn tab_clear_with_no_param_and_overflow() {
        let s = run(b"\x1b[g");
        assert_eq!(1, s.handler.count(ActionKey::TabClearCurrent));
        let s = run(b"\x1b[0g");
        assert_eq!(1, s.handler.count(ActionKey::TabClearCurrent));
        let s = run(b"\x1b[3g");
        assert_eq!(1, s.handler.count(ActionKey::TabClearAll));
        let s = run(b"\x1b[388888888888888888888888888888888888g\x1b[0m");
        assert!(!s.handler.has(ActionKey::TabClearCurrent));
        assert!(!s.handler.has(ActionKey::TabClearAll));
    }

    #[derive(Debug, Default)]
    struct ApcRecorder {
        buf: Vec<u8>,
        slices: usize,
        puts: usize,
        started: usize,
        ended: usize,
    }

    impl Handler for ApcRecorder {
        fn apc_start(&mut self) {
            self.started += 1;
        }

        fn apc_end(&mut self, _terminated: bool) {
            self.ended += 1;
        }

        fn apc_put(&mut self, byte: u8) {
            self.buf.push(byte);
            self.puts += 1;
        }

        fn apc_put_slice(&mut self, bytes: &[u8]) {
            self.buf.extend_from_slice(bytes);
            self.slices += 1;
        }
    }

    fn apc_stream() -> Stream<ApcRecorder> {
        Stream::init(Options::new(ApcRecorder::default()))
    }

    #[test]
    fn apc_bulk_slice() {
        let mut s = apc_stream();
        s.next_slice(b"\x1b_Gf=24,s=10,v=20;aGVsbG8=\x1b\\");
        assert_eq!(1, s.handler.started);
        assert_eq!(1, s.handler.ended);
        assert_eq!(b"Gf=24,s=10,v=20;aGVsbG8=", s.handler.buf.as_slice());
        assert_eq!(1, s.handler.slices);
        assert_eq!(0, s.handler.puts);
    }

    #[test]
    fn apc_bulk_slice_c1_st() {
        let mut s = apc_stream();
        s.next_slice(b"\x1b_Gpayload\x9c");
        assert_eq!(1, s.handler.ended);
        assert_eq!(b"Gpayload", s.handler.buf.as_slice());
    }

    #[test]
    fn apc_bulk_slice_split_across_inputs() {
        let mut s = apc_stream();
        s.next_slice(b"\x1b_Gf=24,s=10");
        s.next_slice(b",v=20;aGVs");
        s.next_slice(b"bG8=\x1b\\");
        assert_eq!(1, s.handler.ended);
        assert_eq!(b"Gf=24,s=10,v=20;aGVsbG8=", s.handler.buf.as_slice());
    }

    #[test]
    fn apc_bulk_slice_keeps_c0_bytes_as_data() {
        let mut s = apc_stream();
        s.next_slice(b"\x1b_Gx\x07y\x1b\\");
        assert_eq!(1, s.handler.ended);
        assert_eq!(b"Gx\x07y", s.handler.buf.as_slice());
    }

    #[test]
    fn apc_aborted_by_can() {
        let mut s = apc_stream();
        s.next_slice(b"\x1b_Gabcdefghijklmnopqrstuvwxyz0123456789\x18def");
        assert_eq!(1, s.handler.started);
        assert_eq!(1, s.handler.ended);
        assert_eq!(
            b"Gabcdefghijklmnopqrstuvwxyz0123456789",
            s.handler.buf.as_slice()
        );
    }

    #[test]
    fn apc_scalar_path_matches() {
        let mut s = apc_stream();
        for &c in b"\x1b_Gf=24;aGVsbG8=\x1b\\" {
            s.next(c);
        }
        assert_eq!(1, s.handler.ended);
        assert_eq!(b"Gf=24;aGVsbG8=", s.handler.buf.as_slice());
    }

    #[test]
    fn apc_vector_boundaries_match_scalar_path() {
        for position in [15usize, 16, 17, 31, 32, 33, 63, 64, 65] {
            for control in [0x18u8, 0x1A, 0x1B, 0x80, 0xFF] {
                let mut input = Vec::new();
                input.extend_from_slice(b"\x1b_G");
                input.extend(std::iter::repeat_n(b'a', position));
                input.push(control);
                input.push(b'\\');

                let mut bulk = apc_stream();
                bulk.next_slice(&input);
                let mut scalar = apc_stream();
                for &byte in &input {
                    scalar.next(byte);
                }

                assert_eq!(scalar.handler.started, bulk.handler.started);
                assert_eq!(scalar.handler.ended, bulk.handler.ended);
                assert_eq!(scalar.handler.buf, bulk.handler.buf);
            }
        }
    }

    #[derive(Debug, Default)]
    struct ContinuationHandler {
        committed: usize,
        apc_active: bool,
        apc_buf: Vec<u8>,
        dcs_active: bool,
    }

    impl Handler for ContinuationHandler {
        fn vt(&mut self, action: Action) {
            match action {
                Action::ApcStart => self.apc_active = true,
                Action::ApcPut(b) => self.apc_buf.push(b),
                Action::ApcPutSlice(s) => self.apc_buf.extend_from_slice(&s.bytes),
                Action::DcsHook(_) => self.dcs_active = true,
                Action::DcsPut(_) => {}
                Action::ApcEnd(_) => {
                    self.apc_active = false;
                    self.apc_buf.clear();
                    self.committed += 1;
                }
                Action::DcsUnhook(_) => {
                    self.dcs_active = false;
                    self.committed += 1;
                }
                Action::Print(_) => self.committed += 1,
                Action::PrintSlice(s) => self.committed += s.cps.len(),
                Action::PrintRepeat(n) => self.committed += n,
                _ => self.committed += 1,
            }
        }
    }

    fn continuation_stream(max_bytes: usize) -> Stream<ContinuationHandler> {
        Stream::init(Options {
            handler: ContinuationHandler::default(),
            allocator: true,
            continuation_max_bytes: Some(max_bytes),
            osc_unknown_max_bytes: 0,
        })
    }

    #[test]
    fn continuation_suffixes_are_replay_safe() {
        let cases: &[(&[u8], &[u8])] = &[
            (b"text\x1b", b"\x1b"),
            (b"text\x1b[12;", b"\x1b[12;"),
            (b"text\x1b[1\x07;2", b"\x1b[1;2"),
            (b"text\x1b]2;hello", b"\x1b]2;hello"),
            (b"text\x1b]2;pending\x1b", b"\x1b]2;pending\x1b"),
            (b"text\x1b[1\x9d2;pending\x1b", b"\x1b]2;pending\x1b"),
            (b"text\x1b_Gabc", b"\x1b_Gabc"),
            (b"text\x1b_Gabc\x1b", b"\x1b_Gabc\x1b"),
            (b"text\x1b[1\x9fGabc\x1b", b"\x1b_Gabc\x1b"),
            (b"text\x1bXabc", b"\x1bXabc"),
            (b"text\x1b^abc", b"\x1b^abc"),
            (b"text\x1b[1\x98abc", b"\x1bXabc"),
            (b"text\x1b[1\x9Eabc", b"\x1b^abc"),
            (b"text\x1bP+qabc", b"\x1bP+qabc"),
            (b"text\xE0\xA0\xF0", b"\xF0"),
            (b"text\x1b[12\x1b", b"\x1b"),
            (b"text\x1b[12\x9D2;title", b"\x1b]2;title"),
            (b"text\x1b_Gabc\x9B1", b"\x1b[1"),
        ];

        for (input, expected) in cases {
            let mut stream = continuation_stream(1024);
            stream.next_slice(input);
            let mut out = Vec::new();
            stream.write_continuation(&mut out).unwrap();
            assert_eq!(*expected, out.as_slice(), "input {input:?}");
        }
    }

    #[test]
    fn continuation_reconstructs_every_unfinished_vt_state() {
        let cases: &[(&[u8], State)] = &[
            (b"\x1b", State::Escape),
            (b"\x1b(", State::EscapeIntermediate),
            (b"\x1b[", State::CsiEntry),
            (b"\x1b[1", State::CsiParam),
            (b"\x1b[1$", State::CsiIntermediate),
            (b"\x1b[:", State::CsiIgnore),
            (b"\x1bP", State::DcsEntry),
            (b"\x1bP1", State::DcsParam),
            (b"\x1bP1$", State::DcsIntermediate),
            (b"\x1bP1q", State::DcsPassthrough),
            (b"\x1bP:", State::DcsIgnore),
            (b"\x1b]2;title", State::OscString),
            (b"\x1b_Gpayload", State::SosPmApcString),
            (b"\x1b_Gpayload\x1b", State::ApcEscape),
            (b"\x1bXpayload", State::SosPmApcString),
            (b"\x1b^payload", State::SosPmApcString),
        ];

        for (input, state) in cases {
            let mut source = continuation_stream(1024);
            source.next_slice(input);
            assert_eq!(*state, source.parser.state);

            let mut out = Vec::new();
            source.write_continuation(&mut out).unwrap();

            let mut restored = continuation_stream(1024);
            restored.next_slice(&out);
            assert_eq!(0, restored.handler.committed);
            assert_eq!(source.parser.state, restored.parser.state);
            assert_eq!(source.utf8_pending(), restored.utf8_pending());
        }

        let mut utf8 = continuation_stream(4);
        utf8.next(0xF0);
        assert_eq!(State::Ground, utf8.parser.state);
        assert!(utf8.utf8_pending());
        let mut out = Vec::new();
        utf8.write_continuation(&mut out).unwrap();
        assert_eq!(&[0xF0], out.as_slice());
    }

    #[test]
    fn continuation_is_chunking_independent_and_idempotent() {
        let input = b"committed\x1b[1\x07;2";
        let mut bulk = continuation_stream(1024);
        bulk.next_slice(input);
        let mut scalar = continuation_stream(1024);
        for &c in input {
            scalar.next(c);
        }

        let mut bulk_out = Vec::new();
        bulk.write_continuation(&mut bulk_out).unwrap();
        let mut scalar_out = Vec::new();
        scalar.write_continuation(&mut scalar_out).unwrap();
        assert_eq!(bulk_out, scalar_out);

        let mut restored = continuation_stream(1024);
        restored.next_slice(&bulk_out);
        assert_eq!(0, restored.handler.committed);
        let mut reexport = Vec::new();
        restored.write_continuation(&mut reexport).unwrap();
        assert_eq!(bulk_out, reexport);

        bulk.handler.committed = 0;
        restored.handler.committed = 0;
        bulk.next_slice(b"mZ");
        restored.next(b'm');
        restored.next(b'Z');
        assert_eq!(bulk.handler.committed, restored.handler.committed);
    }

    #[test]
    fn continuation_rebuilds_apc_handler_input() {
        let mut source = continuation_stream(1024);
        source.next_slice(b"committed\x1b_Gabc");
        let mut continuation = Vec::new();
        source.write_continuation(&mut continuation).unwrap();

        let mut restored = continuation_stream(1024);
        restored.next_slice(&continuation);
        assert_eq!(0, restored.handler.committed);
        assert!(restored.handler.apc_active);
        assert_eq!(source.handler.apc_buf, restored.handler.apc_buf);

        source.handler.committed = 0;
        restored.handler.committed = 0;
        source.next_slice(b"\x1b\\");
        restored.next_slice(b"\x1b\\");
        assert_eq!(source.handler.committed, restored.handler.committed);
        assert!(!source.handler.apc_active);
        assert!(!restored.handler.apc_active);
    }

    #[test]
    fn completed_and_cancelled_osc_release_capture() {
        for end in [b"\x07".as_slice(), b"\x1b\\", b"\x18", b"\x1a"] {
            let mut stream = continuation_stream(8192);
            stream.parser.osc_parser.has_allocator = true;
            stream.next_slice(b"\x1b]52;c;");
            stream.next_slice(&[b'A'; 4096]);
            assert!(stream.parser.osc_parser.capture.is_some());
            stream.next_slice(end);
            assert!(stream.parser.osc_parser.capture.is_none());
            assert!(matches!(
                stream.parser.osc_parser.command,
                osc::Command::Invalid
            ));
        }
    }

    #[test]
    fn continuation_after_osc_end_boundary_keeps_string() {
        // Stopping on the ESC of ST must retain the whole OSC so the command
        // can still complete after continuation replay.
        let mut source = continuation_stream(1024);
        let input = b"\x1b]2;title\x1b";
        let stop = source
            .next_slice_until(input, BoundarySet::single(Boundary::OscEnd))
            .unwrap();
        assert_eq!(input.len(), stop.consumed);

        let mut continuation = Vec::new();
        source.write_continuation(&mut continuation).unwrap();
        assert_eq!(input, continuation.as_slice());
        crate::terminal::stream_continuation::validate(&continuation).unwrap();

        let mut restored = continuation_stream(1024);
        restored.next_slice(&continuation);
        assert_eq!(0, restored.handler.committed);
        restored.next_slice(b"\\");
        assert_eq!(1, restored.handler.committed);
        assert!(restored.ground());
    }

    #[test]
    fn continuation_after_pending_string_esc_replaced_by_c0_is_bare_esc() {
        // A feed can end at the ESC of a pending DCS, OSC, or APC. If the next
        // feed only executes a C0 in Escape, the pending string must be
        // replaced by a canonical bare ESC, not replayed.
        for (pending, cap) in [
            (b"\x1bP$qm\x1b".as_slice(), 1024),
            (b"\x1b]2;title\x1b", 1024),
            (b"\x1b_Gabc\x1b", 1024),
            (b"\x1b_Gabc\x1b", 4),
        ] {
            let mut source = continuation_stream(cap);
            source.next_slice(pending);
            let mut continuation = Vec::new();
            let saved = source.write_continuation(&mut continuation);
            if pending.len() > cap {
                assert_eq!(Err(ContinuationError::Unavailable), saved);
            } else {
                saved.unwrap();
                assert_eq!(pending, continuation);
                continuation.clear();
            }
            source.next_slice(b"\x07");
            assert_eq!(State::Escape, source.parser.state);

            source.write_continuation(&mut continuation).unwrap();
            assert_eq!(b"\x1b", continuation.as_slice(), "pending {pending:?}");
            crate::terminal::stream_continuation::validate(&continuation).unwrap();
        }
    }

    #[test]
    fn continuation_cap_and_recovery() {
        let mut seeded = continuation_stream(4);
        seeded.next_slice(b"committed text\x1b[1");
        let mut out = Vec::new();
        seeded.write_continuation(&mut out).unwrap();
        assert_eq!(b"\x1b[1", out.as_slice());

        let mut exceeded = continuation_stream(4);
        exceeded.next_slice(b"\x1b[123");
        let mut out = Vec::new();
        assert_eq!(
            Err(ContinuationError::Unavailable),
            exceeded.write_continuation(&mut out)
        );

        exceeded.next_slice(b"mtext\x1b[");
        let mut out = Vec::new();
        exceeded.write_continuation(&mut out).unwrap();
        assert_eq!(b"\x1b[", out.as_slice());

        exceeded.next_slice(b"\x1b[123");
        let mut out = Vec::new();
        assert_eq!(
            Err(ContinuationError::Unavailable),
            exceeded.write_continuation(&mut out)
        );
        exceeded.next_slice(b"\x1b]0;");
        let mut out = Vec::new();
        exceeded.write_continuation(&mut out).unwrap();
        assert_eq!(b"\x1b]0;", out.as_slice());
    }

    #[test]
    fn continuation_lifecycle() {
        let disabled = Stream::init(Options::new(ContinuationHandler::default()));
        let mut out = Vec::new();
        assert_eq!(
            Err(ContinuationError::Disabled),
            disabled.write_continuation(&mut out)
        );

        let mut tracked = continuation_stream(64);
        tracked.next_slice(b"complete input");
        let mut out = Vec::new();
        tracked.write_continuation(&mut out).unwrap();
        assert!(out.is_empty());

        tracked.next_slice(b"\x1b[");
        let mut out = Vec::new();
        tracked.write_continuation(&mut out).unwrap();
        assert_eq!(b"\x1b[", out.as_slice());
    }

    #[test]
    fn continuation_spans_multiple_bulk_feeds() {
        let mut apc = continuation_stream(1024);
        apc.next_slice(b"text\x1b_Gab");
        apc.next_slice(b"cd");
        apc.next_slice(b"ef");
        let mut out = Vec::new();
        apc.write_continuation(&mut out).unwrap();
        assert_eq!(b"\x1b_Gabcdef", out.as_slice());

        let mut utf8 = continuation_stream(1024);
        utf8.next_slice(b"text\xF0");
        utf8.next_slice(b"\x9F");
        let mut out = Vec::new();
        utf8.write_continuation(&mut out).unwrap();
        assert_eq!(&[0xF0u8, 0x9F], out.as_slice());

        utf8.next_slice(b"\x98\x84 done \x1b[38;5");
        let mut out = Vec::new();
        utf8.write_continuation(&mut out).unwrap();
        assert_eq!(b"\x1b[38;5", out.as_slice());
    }

    #[test]
    fn continuation_exact_cap_and_large_unfinished_string() {
        let mut exact = continuation_stream(5);
        exact.next_slice(b"\x1b[123");
        let mut out = Vec::new();
        exact.write_continuation(&mut out).unwrap();
        assert_eq!(b"\x1b[123", out.as_slice());

        let payload_len = 12 * 1024;
        let mut input = vec![b'A'; payload_len];
        input[..3].copy_from_slice(b"\x1b_G");

        let mut large = continuation_stream(payload_len);
        large.next_slice(&input);
        let mut out = Vec::new();
        large.write_continuation(&mut out).unwrap();
        assert_eq!(input, out);
    }

    #[test]
    fn continuation_every_byte_cut_preserves_future_behavior() {
        let corpora: &[&[u8]] = &[
            b"plain \xF0\x9F\x98\x84 utf8",
            b"bad \xE0\xA0\xF0\x9F\x98\x84 utf8",
            b"\x1b[1\x07;2mstyled\x1b[0m",
            b"\x1b]2;window title\x1b\\text",
            b"\x1b]2;replaced\x1b[1mtext",
            b"\x1b]2;cancel\x18text",
            b"\x1b]2;sub\x1atext",
            b"\x1bP$qm\x1b\\text",
            b"\x1b_Ga=q;payload\x1b\\text",
            b"\x1b_25a1;s\x1b\\text",
            b"\x1bX25a1;s\x1b\\text",
            b"\x1b^25a1;s\x1b\\text",
            b"\x1b[1\x9825a1;s\x9c\x1b[31m",
            b"\x1b[1\x9e25a1;s\x9c\x1b[31m",
            b"\x1b]2;first\x1b\\\x1b_Gsecond",
            b"\x1b[12\x9D2;title\x1b\\text",
            b"\x1b[12\x18text\x1b[1\x1Atext",
        ];

        for corpus in corpora {
            for cut in 0..=corpus.len() {
                let mut source = continuation_stream(64 * 1024);
                source.next_slice(&corpus[..cut]);

                let mut continuation = Vec::new();
                source.write_continuation(&mut continuation).unwrap();

                let mut restored = continuation_stream(64 * 1024);
                restored.next_slice(&continuation);
                assert_eq!(
                    0, restored.handler.committed,
                    "corpus {corpus:?} cut {cut} continuation {continuation:?}"
                );
                assert_eq!(source.handler.apc_active, restored.handler.apc_active);
                assert_eq!(source.handler.dcs_active, restored.handler.dcs_active);
                if source.handler.apc_active {
                    assert_eq!(source.handler.apc_buf, restored.handler.apc_buf);
                }

                let mut reexport = Vec::new();
                restored.write_continuation(&mut reexport).unwrap();
                assert_eq!(continuation, reexport);

                source.handler.committed = 0;
                restored.handler.committed = 0;
                source.next_slice(&corpus[cut..]);
                let mut offset = cut;
                let mut partition = cut.wrapping_add(corpus.len()).wrapping_add(1);
                while offset < corpus.len() {
                    partition = partition.wrapping_mul(1664525).wrapping_add(1013904223);
                    let len = (1 + partition % 7).min(corpus.len() - offset);
                    restored.next_slice(&corpus[offset..offset + len]);
                    offset += len;
                }
                assert_eq!(source.handler.committed, restored.handler.committed);
                assert_eq!(source.handler.apc_active, restored.handler.apc_active);
                assert_eq!(source.handler.dcs_active, restored.handler.dcs_active);
            }
        }
    }

    #[test]
    fn next_slice_until_ground_stops_at_the_earliest_boundary() {
        let mut stream = continuation_stream(64);
        stream.next_slice(b"\x1b[31");
        assert!(!stream.ground());
        stream.handler.committed = 0;

        let input = b"mABC\x1b[";
        let stop = stream
            .next_slice_until(input, BoundarySet::single(Boundary::Ground))
            .unwrap();
        assert_eq!(1, stop.consumed);
        assert!(stop.reached.eql(BoundarySet::single(Boundary::Ground)));
        assert!(stop.start.is_none());
        assert!(stop.end.is_none());
        assert!(stream.ground());
        assert_eq!(1, stream.handler.committed);

        stream.next_slice(&input[stop.consumed..]);
        assert!(!stream.ground());
        assert_eq!(State::CsiEntry, stream.parser.state);
        assert_eq!(4, stream.handler.committed);
    }

    #[test]
    fn next_slice_until_ground_consumes_all_input_without_a_boundary() {
        let mut stream = continuation_stream(64);
        assert_eq!(
            Some(0),
            stream
                .next_slice_until(b"unprocessed", BoundarySet::single(Boundary::Ground))
                .map(|s| s.consumed)
        );
        assert!(stream.ground());

        stream.next_slice(b"\x1b[");
        assert_eq!(
            None,
            stream.next_slice_until(b"123", BoundarySet::single(Boundary::Ground))
        );
        assert!(!stream.ground());

        assert_eq!(
            Some(1),
            stream
                .next_slice_until(b"m", BoundarySet::single(Boundary::Ground))
                .map(|s| s.consumed)
        );
        assert!(stream.ground());
    }

    #[test]
    fn next_slice_until_ground_handles_utf8_boundaries() {
        let mut valid = continuation_stream(64);
        valid.next_slice(&[0xF0]);
        assert_eq!(
            Some(3),
            valid
                .next_slice_until(
                    &[0x9F, 0x98, 0x84, b'X'],
                    BoundarySet::single(Boundary::Ground)
                )
                .map(|s| s.consumed)
        );
        assert!(valid.ground());
        assert_eq!(1, valid.handler.committed);

        let mut malformed = continuation_stream(64);
        malformed.next_slice(&[0xE0, 0xA0]);
        assert_eq!(
            Some(1),
            malformed
                .next_slice_until(b"A!", BoundarySet::single(Boundary::Ground))
                .map(|s| s.consumed)
        );
        assert!(malformed.ground());
        assert_eq!(2, malformed.handler.committed);

        let mut retry_escape = continuation_stream(64);
        retry_escape.next_slice(&[0xE0, 0xA0]);
        assert_eq!(
            Some(3),
            retry_escape
                .next_slice_until(b"\x1b[mX", BoundarySet::single(Boundary::Ground))
                .map(|s| s.consumed)
        );
        assert!(retry_escape.ground());
    }

    #[test]
    fn next_slice_until_ground_handles_aborts_and_bulk_strings() {
        let mut aborted = continuation_stream(64);
        aborted.next_slice(b"\x1b[123");
        assert_eq!(
            Some(1),
            aborted
                .next_slice_until(&[0x18, b'X'], BoundarySet::single(Boundary::Ground))
                .map(|s| s.consumed)
        );
        assert!(aborted.ground());

        let mut apc = continuation_stream(64);
        apc.next_slice(b"\x1b_Gseed");
        let mut input = vec![b'a'; 128];
        input.extend_from_slice(b"\x1b\\");
        input.push(b'X');
        assert_eq!(
            Some(130),
            apc.next_slice_until(&input, BoundarySet::single(Boundary::Ground))
                .map(|s| s.consumed)
        );
        assert!(apc.ground());
    }
}

#[cfg(test)]
mod boundary_tests {
    use super::*;

    #[derive(Debug, Default)]
    struct BoundaryRecorder {
        started: usize,
        ended: usize,
        last_terminated: Option<bool>,
        buf: Vec<u8>,
        prints: usize,
        dcs_hooks: usize,
        dcs_unhooks: usize,
        titles: usize,
        clipboards: usize,
    }

    impl Handler for BoundaryRecorder {
        fn vt(&mut self, action: Action) {
            match action {
                Action::ApcStart => self.started += 1,
                Action::ApcEnd(end) => {
                    self.ended += 1;
                    self.last_terminated = Some(end.terminated);
                }
                Action::ApcPut(b) => self.buf.push(b),
                Action::ApcPutSlice(s) => self.buf.extend_from_slice(&s.bytes),
                Action::Print(_) => self.prints += 1,
                Action::PrintSlice(s) => self.prints += s.cps.len(),
                Action::DcsHook(_) => self.dcs_hooks += 1,
                Action::DcsUnhook(_) => self.dcs_unhooks += 1,
                Action::WindowTitle(_) => self.titles += 1,
                Action::ClipboardContents(_) => self.clipboards += 1,
                _ => {}
            }
        }
    }

    fn bs() -> Stream<BoundaryRecorder> {
        Stream::init(Options::new(BoundaryRecorder::default()))
    }

    fn set(boundaries: &[Boundary]) -> BoundarySet {
        BoundarySet::many(boundaries)
    }

    fn apc_end_set() -> BoundarySet {
        BoundarySet::single(Boundary::ApcEnd)
    }
    fn apc_start_set() -> BoundarySet {
        BoundarySet::single(Boundary::ApcStart)
    }
    fn osc_end_set() -> BoundarySet {
        BoundarySet::single(Boundary::OscEnd)
    }
    fn dcs_end_set() -> BoundarySet {
        BoundarySet::single(Boundary::DcsEnd)
    }
    fn apc_set() -> BoundarySet {
        set(&[Boundary::ApcStart, Boundary::ApcEnd])
    }
    fn dcs_set() -> BoundarySet {
        set(&[Boundary::DcsStart, Boundary::DcsEnd])
    }
    fn osc_set() -> BoundarySet {
        set(&[Boundary::OscStart, Boundary::OscEnd])
    }
    fn strings_set() -> BoundarySet {
        apc_set().union(dcs_set()).union(osc_set())
    }
    fn all_set() -> BoundarySet {
        strings_set().union(BoundarySet::single(Boundary::Ground))
    }

    struct StringExit {
        reason: Option<EndReason>,
        state: State,
    }

    fn expected_apc_exit(c: u8) -> StringExit {
        match c {
            0x18 | 0x1A => StringExit {
                reason: Some(EndReason::Cancelled),
                state: State::Ground,
            },
            0x1B => StringExit {
                reason: Some(EndReason::StEsc),
                state: State::ApcEscape,
            },
            0x9C => StringExit {
                reason: Some(EndReason::StC1),
                state: State::Ground,
            },
            0x90 => StringExit {
                reason: Some(EndReason::Aborted),
                state: State::DcsEntry,
            },
            0x9B => StringExit {
                reason: Some(EndReason::Aborted),
                state: State::CsiEntry,
            },
            0x9D => StringExit {
                reason: Some(EndReason::Aborted),
                state: State::OscString,
            },
            0x98 | 0x9E | 0x9F => StringExit {
                reason: None,
                state: State::SosPmApcString,
            },
            0x80..=0x8F | 0x91..=0x97 | 0x99 | 0x9A => StringExit {
                reason: Some(EndReason::Aborted),
                state: State::Ground,
            },
            0xA0..=0xFF => StringExit {
                reason: None,
                state: State::SosPmApcString,
            },
            _ => StringExit {
                reason: None,
                state: State::SosPmApcString,
            },
        }
    }

    #[test]
    fn next_slice_until_every_apc_exit() {
        for c in 0u8..=0xFF {
            let expected = expected_apc_exit(c);
            let mut s = bs();
            s.next_slice(b"\x1b_Gab");
            assert_eq!(State::SosPmApcString, s.parser.state);
            assert_eq!(1, s.handler.started);
            assert_eq!(b"Gab", s.handler.buf.as_slice());

            let stop = s.next_slice_until(&[c], apc_end_set());
            assert_eq!(expected.state, s.parser.state, "byte {c:#x}");

            if let Some(reason) = expected.reason {
                let stop = stop.expect("expected stop");
                assert_eq!(1, stop.consumed);
                assert!(stop.reached.eql(apc_end_set()));
                assert!(stop.start.is_none());
                let end = stop.end.expect("expected end");
                assert_eq!(StringKind::Apc, end.kind);
                assert_eq!(reason, end.reason);
                assert_eq!(c, end.byte);
                match reason {
                    // ESC only starts ST; the following byte decides whether
                    // the APC completes or is replaced.
                    EndReason::StEsc => {
                        assert_eq!(0, s.handler.ended);
                        assert_eq!(None, s.handler.last_terminated);
                    }
                    EndReason::StC1 => {
                        assert_eq!(1, s.handler.ended);
                        assert_eq!(Some(true), s.handler.last_terminated);
                    }
                    _ => {
                        assert_eq!(1, s.handler.ended);
                        assert_eq!(Some(false), s.handler.last_terminated);
                    }
                }
            } else {
                assert!(stop.is_none(), "byte {c:#x}");
                assert_eq!(0, s.handler.ended);
                let data = matches!(c, 0x00..=0x17 | 0x19 | 0x1C..=0x7F);
                let mut expected_buf = b"Gab".to_vec();
                if data {
                    expected_buf.push(c);
                }
                assert_eq!(expected_buf, s.handler.buf, "byte {c:#x}");
            }
        }
    }

    #[test]
    fn next_slice_until_apc_st_esc_leaves_next_byte() {
        // Complete ST: the boundary stops on ESC and dispatch waits for `\`.
        let mut s = bs();
        s.next_slice(b"\x1b_Gab");
        let stop = s.next_slice_until(b"\x1b\\x", apc_end_set()).unwrap();
        assert_eq!(1, stop.consumed);
        assert_eq!(EndReason::StEsc, stop.end.unwrap().reason);
        assert_eq!(State::ApcEscape, s.parser.state);
        assert_eq!(0, s.handler.ended);
        assert!(s.next_slice_until(b"\\x", apc_end_set()).is_none());
        assert!(s.ground());
        assert_eq!(1, s.handler.ended);
        assert_eq!(Some(true), s.handler.last_terminated);
        assert_eq!(1, s.handler.prints);
        assert_eq!(b"Gab", s.handler.buf.as_slice());

        // A replacement ESC sequence cancels the pending APC and starts a
        // new CSI in the next feed.
        let mut s = bs();
        s.next_slice(b"\x1b_Gab");
        let stop = s.next_slice_until(b"\x1b[1mx", apc_end_set()).unwrap();
        assert_eq!(1, stop.consumed);
        assert_eq!(EndReason::StEsc, stop.end.unwrap().reason);
        assert_eq!(State::ApcEscape, s.parser.state);
        assert_eq!(0, s.handler.ended);
        assert!(s.next_slice_until(b"[1mx", apc_end_set()).is_none());
        assert!(s.ground());
        assert_eq!(1, s.handler.ended);
        assert_eq!(Some(false), s.handler.last_terminated);
        assert_eq!(1, s.handler.prints);
    }

    #[test]
    fn next_slice_until_apc_introducers() {
        for final_ in *b"_X^" {
            let mut s = bs();
            let input = [0x1B, final_, b'G'];
            let stop = s.next_slice_until(&input, apc_start_set()).unwrap();
            assert_eq!(2, stop.consumed);
            assert!(stop.reached.eql(apc_start_set()));
            assert!(stop.end.is_none());
            let start = stop.start.unwrap();
            assert_eq!(StringKind::Apc, start.kind);
            assert_eq!(Introducer::Esc, start.introducer);
            assert_eq!(final_, start.byte);
            assert_eq!(State::SosPmApcString, s.parser.state);
            // The boundary API covers SOS and PM, but only APC reaches handlers.
            assert_eq!(usize::from(final_ == b'_'), s.handler.started);
            assert!(s.handler.buf.is_empty());
        }

        // ESC consumed by an earlier call.
        {
            let mut s = bs();
            assert!(s.next_slice_until(b"\x1b", apc_start_set()).is_none());
            let stop = s.next_slice_until(b"_G", apc_start_set()).unwrap();
            assert_eq!(1, stop.consumed);
            assert_eq!(Introducer::Esc, stop.start.unwrap().introducer);
            assert_eq!(b'_', stop.start.unwrap().byte);
        }

        for c1 in [0x98u8, 0x9E, 0x9F] {
            for prime in [&b"\x1b[1"[..], &b"\x1b"[..]] {
                let mut s = bs();
                s.next_slice(prime);
                assert!(!s.ground());
                let stop = s.next_slice_until(&[c1, b'G'], apc_start_set()).unwrap();
                assert_eq!(1, stop.consumed);
                let start = stop.start.unwrap();
                assert_eq!(StringKind::Apc, start.kind);
                assert_eq!(Introducer::C1, start.introducer);
                assert_eq!(c1, start.byte);
                assert_eq!(State::SosPmApcString, s.parser.state);
                assert_eq!(usize::from(c1 == 0x9F), s.handler.started);
            }
        }
    }

    fn expected_osc_exit(c: u8) -> StringExit {
        match c {
            0x07 => StringExit {
                reason: Some(EndReason::Bel),
                state: State::Ground,
            },
            0x18 | 0x1A => StringExit {
                reason: Some(EndReason::Cancelled),
                state: State::Ground,
            },
            0x1B => StringExit {
                reason: Some(EndReason::StEsc),
                state: State::OscEscape,
            },
            _ => StringExit {
                reason: None,
                state: State::OscString,
            },
        }
    }

    #[test]
    fn next_slice_until_every_osc_exit() {
        for c in 0u8..=0xFF {
            let expected = expected_osc_exit(c);
            let mut s = bs();
            s.next_slice(b"\x1b]2;ab");
            assert_eq!(State::OscString, s.parser.state);

            let stop = s.next_slice_until(&[c], osc_end_set());
            assert_eq!(expected.state, s.parser.state, "byte {c:#x}");

            if let Some(reason) = expected.reason {
                let stop = stop.expect("expected stop");
                assert_eq!(1, stop.consumed);
                assert!(stop.reached.eql(osc_end_set()));
                assert!(stop.start.is_none());
                let end = stop.end.unwrap();
                assert_eq!(StringKind::Osc, end.kind);
                assert_eq!(reason, end.reason);
                assert_eq!(c, end.byte);
                if matches!(reason, EndReason::Bel) {
                    assert_eq!(1, s.handler.titles);
                } else {
                    // ESC only starts ST; the next byte decides whether the
                    // command completes or is replaced.
                    assert_eq!(0, s.handler.titles);
                }
            } else {
                assert!(stop.is_none());
                assert_eq!(0, s.handler.titles);
            }
        }
    }

    #[test]
    fn next_slice_until_osc_end_without_dispatch() {
        let mut s = bs();
        let stop = s
            .next_slice_until(b"\x1b]9999;ab\x07x", osc_end_set())
            .unwrap();
        assert_eq!(10, stop.consumed);
        assert!(stop.reached.eql(osc_end_set()));
        assert_eq!(StringKind::Osc, stop.end.unwrap().kind);
        assert_eq!(EndReason::Bel, stop.end.unwrap().reason);
        assert!(s.ground());
        assert_eq!(0, s.handler.titles);
        assert_eq!(0, s.handler.prints);
    }

    #[test]
    fn next_slice_until_osc_st_esc_leaves_next_byte() {
        // Complete ST: the boundary stops on ESC and dispatch waits for `\`.
        let mut s = bs();
        s.next_slice(b"\x1b]2;ab");
        let stop = s.next_slice_until(b"\x1b\\x", osc_end_set()).unwrap();
        assert_eq!(1, stop.consumed);
        assert_eq!(EndReason::StEsc, stop.end.unwrap().reason);
        assert_eq!(State::OscEscape, s.parser.state);
        assert_eq!(0, s.handler.titles);
        assert!(s.next_slice_until(b"\\x", osc_end_set()).is_none());
        assert!(s.ground());
        assert_eq!(1, s.handler.titles);
        assert_eq!(1, s.handler.prints);

        // A replacement ESC sequence cancels the pending title and starts a
        // new CSI in the next feed.
        let mut s = bs();
        s.next_slice(b"\x1b]2;ab");
        let stop = s.next_slice_until(b"\x1b[1mx", osc_end_set()).unwrap();
        assert_eq!(1, stop.consumed);
        assert_eq!(EndReason::StEsc, stop.end.unwrap().reason);
        assert_eq!(State::OscEscape, s.parser.state);
        assert_eq!(0, s.handler.titles);
        assert!(s.next_slice_until(b"[1mx", osc_end_set()).is_none());
        assert!(s.ground());
        assert_eq!(0, s.handler.titles);
        assert_eq!(1, s.handler.prints);
    }

    struct DcsExit {
        reason: Option<EndReason>,
        state: Option<State>,
    }

    fn expected_dcs_exit(state: State, c: u8) -> DcsExit {
        let header = matches!(
            state,
            State::DcsEntry | State::DcsParam | State::DcsIntermediate
        );
        let data = DcsExit {
            reason: None,
            state: Some(state),
        };
        match c {
            0x18 | 0x1A => DcsExit {
                reason: Some(EndReason::Cancelled),
                state: Some(State::Ground),
            },
            0x1B => DcsExit {
                reason: Some(EndReason::StEsc),
                state: Some(if state == State::DcsPassthrough {
                    State::DcsEscape
                } else {
                    State::Escape
                }),
            },
            0x9C => {
                if header {
                    DcsExit {
                        reason: Some(EndReason::StC1),
                        state: Some(State::Ground),
                    }
                } else {
                    data
                }
            }
            0x9B => {
                if header {
                    DcsExit {
                        reason: Some(EndReason::Aborted),
                        state: Some(State::CsiEntry),
                    }
                } else {
                    data
                }
            }
            0x9D => {
                if header {
                    DcsExit {
                        reason: Some(EndReason::Aborted),
                        state: Some(State::OscString),
                    }
                } else {
                    data
                }
            }
            0x98 | 0x9E | 0x9F => {
                if header {
                    DcsExit {
                        reason: Some(EndReason::Aborted),
                        state: Some(State::SosPmApcString),
                    }
                } else {
                    data
                }
            }
            0x90 => {
                if header {
                    DcsExit {
                        reason: None,
                        state: Some(State::DcsEntry),
                    }
                } else {
                    data
                }
            }
            0x80..=0x8F | 0x91..=0x97 | 0x99 | 0x9A => {
                if header {
                    DcsExit {
                        reason: Some(EndReason::Aborted),
                        state: Some(State::Ground),
                    }
                } else {
                    data
                }
            }
            _ => DcsExit {
                reason: None,
                state: None,
            },
        }
    }

    #[test]
    fn next_slice_until_every_dcs_exit() {
        let entries: &[(&[u8], State)] = &[
            (b"\x1bP", State::DcsEntry),
            (b"\x1bP1", State::DcsParam),
            (b"\x1bP ", State::DcsIntermediate),
            (b"\x1bP1q", State::DcsPassthrough),
            (b"\x1bP:", State::DcsIgnore),
        ];

        for (input, entry_state) in entries {
            for c in 0u8..=0xFF {
                let expected = expected_dcs_exit(*entry_state, c);
                let mut s = bs();
                s.next_slice(input);
                assert_eq!(*entry_state, s.parser.state);

                let stop = s.next_slice_until(&[c], dcs_end_set());
                match expected.state {
                    Some(state) => assert_eq!(state, s.parser.state, "byte {c:#x}"),
                    None => assert_eq!(
                        Some(StringKind::Dcs),
                        Stream::<BoundaryRecorder>::family(s.parser.state)
                    ),
                }

                if let Some(reason) = expected.reason {
                    let stop = stop.expect("expected stop");
                    assert_eq!(1, stop.consumed);
                    assert!(stop.reached.eql(dcs_end_set()));
                    assert!(stop.start.is_none());
                    let end = stop.end.unwrap();
                    assert_eq!(StringKind::Dcs, end.kind);
                    assert_eq!(reason, end.reason);
                    assert_eq!(c, end.byte);
                    let hooked = usize::from(*entry_state == State::DcsPassthrough);
                    assert_eq!(hooked, s.handler.dcs_hooks);
                    // ESC only starts ST here; the following byte decides.
                    // CAN and SUB abort immediately and discard the command.
                    let aborted = usize::from(
                        *entry_state == State::DcsPassthrough && matches!(c, 0x18 | 0x1A),
                    );
                    assert_eq!(aborted, s.handler.dcs_unhooks);
                } else {
                    assert!(stop.is_none());
                    assert_eq!(0, s.handler.dcs_unhooks);
                }
            }
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct AbsoluteStop {
        end: usize,
        reached: BoundarySet,
        start: Option<Start>,
        end_info: Option<End>,
    }

    fn collect_stops(
        stream: &mut Stream<BoundaryRecorder>,
        input: &[u8],
        base: usize,
        boundaries: BoundarySet,
        out: &mut Vec<AbsoluteStop>,
    ) {
        let mut offset = 0;
        while offset < input.len() {
            let mut call_set = boundaries;
            if stream.ground() {
                call_set.remove(Boundary::Ground);
            }
            let Some(stop) = stream.next_slice_until(&input[offset..], call_set) else {
                break;
            };
            assert!(stop.consumed > 0);
            assert!(stop.consumed <= input.len() - offset);
            offset += stop.consumed;
            out.push(AbsoluteStop {
                end: base + offset,
                reached: stop.reached,
                start: stop.start,
                end_info: stop.end,
            });
        }
    }

    #[test]
    fn next_slice_until_stops_do_not_depend_on_split() {
        let input = b"\x1b_Gf=100\x1b\\";
        let mut reference = Vec::new();
        {
            let mut s = bs();
            collect_stops(&mut s, input, 0, apc_set(), &mut reference);
            assert!(s.ground());
        }
        assert_eq!(2, reference.len());
        assert_eq!(2, reference[0].end);
        assert!(reference[0].reached.eql(apc_start_set()));
        assert_eq!(b'_', reference[0].start.unwrap().byte);
        assert_eq!(9, reference[1].end);
        assert!(reference[1].reached.eql(apc_end_set()));
        assert_eq!(EndReason::StEsc, reference[1].end_info.unwrap().reason);

        for split in 0..=input.len() {
            let mut stops = Vec::new();
            let mut s = bs();
            collect_stops(&mut s, &input[..split], 0, apc_set(), &mut stops);
            collect_stops(&mut s, &input[split..], split, apc_set(), &mut stops);
            assert!(s.ground());
            assert_eq!(reference, stops, "split {split}");
            assert_eq!(1, s.handler.started);
            assert_eq!(1, s.handler.ended);
            assert_eq!(b"Gf=100", s.handler.buf.as_slice());
        }
    }

    #[test]
    fn next_slice_until_c1_inside_apc_is_dropped() {
        let mut s = bs();
        let input = b"\x1b_a\x9fb\x1b\\";
        let mut stops = Vec::new();
        collect_stops(&mut s, input, 0, apc_set(), &mut stops);
        assert_eq!(2, stops.len());
        assert_eq!(2, stops[0].end);
        assert!(stops[0].reached.eql(apc_start_set()));
        assert_eq!(6, stops[1].end);
        assert!(stops[1].reached.eql(apc_end_set()));
        assert_eq!(1, s.handler.started);
        assert_eq!(1, s.handler.ended);
        assert_eq!(b"ab", s.handler.buf.as_slice());
    }

    #[test]
    fn next_slice_until_combined_ground_and_string_end() {
        // APC + CAN
        let both = set(&[Boundary::Ground, Boundary::ApcEnd]);
        let mut s = bs();
        s.next_slice(b"\x1b_Gab");
        let stop = s.next_slice_until(b"\x18x", both).unwrap();
        assert_eq!(1, stop.consumed);
        assert!(stop.reached.eql(both));
        assert_eq!(EndReason::Cancelled, stop.end.unwrap().reason);
        assert!(s.ground());

        // APC + 0x9C
        let mut s = bs();
        s.next_slice(b"\x1b_Gab");
        let stop = s.next_slice_until(b"\x9cx", both).unwrap();
        assert_eq!(1, stop.consumed);
        assert_eq!(EndReason::StC1, stop.end.unwrap().reason);
        assert!(s.ground());

        // APC + ESC: end only, ground comes on the next byte.
        let mut s = bs();
        s.next_slice(b"\x1b_Gab");
        let stop = s.next_slice_until(b"\x1b\\x", both).unwrap();
        assert_eq!(1, stop.consumed);
        assert!(stop.reached.eql(apc_end_set()));
        assert!(!s.ground());
        let ground = s.next_slice_until(b"\\x", both).unwrap();
        assert_eq!(1, ground.consumed);
        assert!(ground.reached.eql(BoundarySet::single(Boundary::Ground)));

        // OSC + BEL
        let both = set(&[Boundary::Ground, Boundary::OscEnd]);
        let mut s = bs();
        s.next_slice(b"\x1b]2;ab");
        let stop = s.next_slice_until(b"\x07x", both).unwrap();
        assert_eq!(1, stop.consumed);
        assert!(stop.reached.eql(both));
        assert_eq!(EndReason::Bel, stop.end.unwrap().reason);
        assert!(s.ground());
        assert_eq!(0, s.handler.prints);
    }

    #[test]
    fn next_slice_until_string_end_also_start() {
        // 0x9D inside an APC ends it and starts an OSC.
        {
            let mut s = bs();
            let input = b"\x1b_a\x9d0;x\x07";
            let mut stops = Vec::new();
            collect_stops(&mut s, input, 0, strings_set(), &mut stops);
            assert_eq!(3, stops.len());
            assert!(stops[0].reached.eql(apc_start_set()));
            let both = &stops[1];
            assert_eq!(4, both.end);
            assert!(
                both.reached
                    .eql(set(&[Boundary::ApcEnd, Boundary::OscStart]))
            );
            assert_eq!(StringKind::Apc, both.end_info.unwrap().kind);
            assert_eq!(EndReason::Aborted, both.end_info.unwrap().reason);
            assert_eq!(StringKind::Osc, both.start.unwrap().kind);
            assert_eq!(Introducer::C1, both.start.unwrap().introducer);
            assert_eq!(input.len(), stops[2].end);
            assert_eq!(EndReason::Bel, stops[2].end_info.unwrap().reason);
            assert!(s.ground());
            assert_eq!(1, s.handler.ended);
            assert_eq!(Some(false), s.handler.last_terminated);
        }

        // 0x9F inside a DCS header ends it and starts an APC.
        {
            let mut s = bs();
            let input = b"\x1bP1\x9fb\x1b\\";
            let mut stops = Vec::new();
            collect_stops(&mut s, input, 0, strings_set(), &mut stops);
            assert_eq!(3, stops.len());
            assert!(
                stops[0]
                    .reached
                    .eql(BoundarySet::single(Boundary::DcsStart))
            );
            let both = &stops[1];
            assert_eq!(4, both.end);
            assert!(
                both.reached
                    .eql(set(&[Boundary::DcsEnd, Boundary::ApcStart]))
            );
            assert_eq!(StringKind::Dcs, both.end_info.unwrap().kind);
            assert_eq!(EndReason::Aborted, both.end_info.unwrap().reason);
            assert_eq!(StringKind::Apc, both.start.unwrap().kind);
            assert_eq!(input.len() - 1, stops[2].end);
            assert!(s.ground());
            assert_eq!(0, s.handler.dcs_hooks);
            assert_eq!(0, s.handler.dcs_unhooks);
            assert_eq!(1, s.handler.started);
            assert_eq!(b"b", s.handler.buf.as_slice());
        }

        // 0x90 inside an APC ends it and starts a DCS.
        {
            let mut s = bs();
            let input = b"\x1b_a\x90q\x1b\\";
            let mut stops = Vec::new();
            collect_stops(&mut s, input, 0, strings_set(), &mut stops);
            assert_eq!(3, stops.len());
            let both = &stops[1];
            assert_eq!(4, both.end);
            assert!(
                both.reached
                    .eql(set(&[Boundary::ApcEnd, Boundary::DcsStart]))
            );
            assert_eq!(StringKind::Apc, both.end_info.unwrap().kind);
            assert_eq!(EndReason::Aborted, both.end_info.unwrap().reason);
            assert_eq!(StringKind::Dcs, both.start.unwrap().kind);
            assert_eq!(input.len() - 1, stops[2].end);
            assert_eq!(EndReason::StEsc, stops[2].end_info.unwrap().reason);
            assert!(s.ground());
            assert_eq!(1, s.handler.dcs_hooks);
            assert_eq!(1, s.handler.dcs_unhooks);
        }
    }

    #[test]
    fn next_slice_until_dcs_header_restart_is_not_a_boundary() {
        let mut s = bs();
        let input = b"\x1bP1\x902qx\x1b\\";
        let mut stops = Vec::new();
        collect_stops(&mut s, input, 0, dcs_set(), &mut stops);
        assert_eq!(2, stops.len());
        assert_eq!(2, stops[0].end);
        assert_eq!(BoundarySet::single(Boundary::DcsStart), stops[0].reached);
        assert_eq!(b'P', stops[0].start.unwrap().byte);
        assert_eq!(input.len() - 1, stops[1].end);
        assert!(stops[1].reached.eql(dcs_end_set()));
        assert_eq!(EndReason::StEsc, stops[1].end_info.unwrap().reason);
        assert!(s.ground());
        assert_eq!(1, s.handler.dcs_hooks);
        assert_eq!(1, s.handler.dcs_unhooks);
    }

    struct StartCase {
        input: &'static [u8],
        kind: StringKind,
        introducer: Introducer,
        byte: u8,
        consumed: usize,
        state: State,
    }

    #[test]
    fn next_slice_until_dcs_and_osc_introducers() {
        let cases = [
            StartCase {
                input: b"\x1bP1q",
                kind: StringKind::Dcs,
                introducer: Introducer::Esc,
                byte: b'P',
                consumed: 2,
                state: State::DcsEntry,
            },
            StartCase {
                input: b"\x1b]2;ab",
                kind: StringKind::Osc,
                introducer: Introducer::Esc,
                byte: b']',
                consumed: 2,
                state: State::OscString,
            },
            StartCase {
                input: b"\x1b[1\x1bP1q",
                kind: StringKind::Dcs,
                introducer: Introducer::Esc,
                byte: b'P',
                consumed: 5,
                state: State::DcsEntry,
            },
            StartCase {
                input: b"\x1b[1\x1b]2;ab",
                kind: StringKind::Osc,
                introducer: Introducer::Esc,
                byte: b']',
                consumed: 5,
                state: State::OscString,
            },
            StartCase {
                input: b"\x1b[1\x901q",
                kind: StringKind::Dcs,
                introducer: Introducer::C1,
                byte: 0x90,
                consumed: 4,
                state: State::DcsEntry,
            },
            StartCase {
                input: b"\x1b[1\x9d2;ab",
                kind: StringKind::Osc,
                introducer: Introducer::C1,
                byte: 0x9D,
                consumed: 4,
                state: State::OscString,
            },
        ];

        for case in cases {
            let mut s = bs();
            let stop = s.next_slice_until(case.input, strings_set()).unwrap();
            assert_eq!(case.consumed, stop.consumed);
            let start_boundary = match case.kind {
                StringKind::Apc => Boundary::ApcStart,
                StringKind::Dcs => Boundary::DcsStart,
                StringKind::Osc => Boundary::OscStart,
            };
            assert!(stop.reached.eql(BoundarySet::single(start_boundary)));
            assert!(stop.end.is_none());
            let start = stop.start.unwrap();
            assert_eq!(case.kind, start.kind);
            assert_eq!(case.introducer, start.introducer);
            assert_eq!(case.byte, start.byte);
            assert_eq!(case.state, s.parser.state);
        }
    }

    #[test]
    fn next_slice_until_osc_and_dcs_stops_do_not_depend_on_split() {
        let osc_input = b"\x1b]52;c;QUJD\x07";
        for split in 0..=osc_input.len() {
            let mut stops = Vec::new();
            let mut s = bs();
            collect_stops(&mut s, &osc_input[..split], 0, strings_set(), &mut stops);
            collect_stops(
                &mut s,
                &osc_input[split..],
                split,
                strings_set(),
                &mut stops,
            );
            assert!(s.ground());
            assert_eq!(2, stops.len());
            assert_eq!(2, stops[0].end);
            assert!(
                stops[0]
                    .reached
                    .eql(BoundarySet::single(Boundary::OscStart))
            );
            assert_eq!(osc_input.len(), stops[1].end);
            assert!(stops[1].reached.eql(osc_end_set()));
            assert_eq!(1, s.handler.clipboards);
        }

        for input in [&b"\x1bP$qm\x1b\\"[..], &b"\x1bP1;2|data\x1b\\"[..]] {
            for split in 0..=input.len() {
                let mut stops = Vec::new();
                let mut s = bs();
                collect_stops(&mut s, &input[..split], 0, strings_set(), &mut stops);
                collect_stops(&mut s, &input[split..], split, strings_set(), &mut stops);
                assert!(s.ground());
                assert_eq!(2, stops.len());
                assert_eq!(2, stops[0].end);
                assert!(
                    stops[0]
                        .reached
                        .eql(BoundarySet::single(Boundary::DcsStart))
                );
                assert_eq!(input.len() - 1, stops[1].end);
                assert!(stops[1].reached.eql(dcs_end_set()));
                assert_eq!(1, s.handler.dcs_hooks);
                assert_eq!(1, s.handler.dcs_unhooks);
            }
        }
    }

    #[test]
    fn next_slice_until_apc_start_with_ground_requested() {
        let mut s = bs();
        let stop = s.next_slice_until(b"\x1b_Gab\x1b\\", apc_set()).unwrap();
        assert_eq!(2, stop.consumed);
        assert!(stop.reached.eql(apc_start_set()));

        let end = s.next_slice_until(b"Gab\x1b\\\x1b_x", all_set()).unwrap();
        assert_eq!(4, end.consumed);
        assert!(end.reached.eql(apc_end_set()));
        let ground = s.next_slice_until(b"\\\x1b_x", all_set()).unwrap();
        assert_eq!(1, ground.consumed);
        assert!(ground.reached.eql(BoundarySet::single(Boundary::Ground)));
    }
}

#[cfg(test)]
mod extra_tests {
    use super::*;

    fn tracked_stream() -> Stream<tests::Recorder> {
        Stream::init(Options {
            handler: tests::Recorder::default(),
            allocator: true,
            continuation_max_bytes: Some(64),
            osc_unknown_max_bytes: 0,
        })
    }

    #[test]
    fn next_slice_until_ground_tracks_only_the_consumed_prefix() {
        let mut stream = tracked_stream();
        stream.next_slice(b"\x1b[31");
        let stop = stream
            .next_slice_until(b"mX\x1b[", BoundarySet::single(Boundary::Ground))
            .unwrap();
        assert_eq!(1, stop.consumed);

        let mut out = Vec::new();
        stream.write_continuation(&mut out).unwrap();
        assert!(out.is_empty());

        stream.next_slice(b"\x1b[");
        assert!(
            stream
                .next_slice_until(b"123", BoundarySet::single(Boundary::Ground))
                .is_none()
        );
        let mut out = Vec::new();
        stream.write_continuation(&mut out).unwrap();
        assert_eq!(b"\x1b[123", out.as_slice());
    }

    #[test]
    fn ansi_set_mode_unknown_value_is_ignored() {
        let s = tests::run(b"\x1B[6h");
        assert!(!s.handler.has(ActionKey::SetMode));
        let s = tests::run(b"\x1B[6l");
        assert!(!s.handler.has(ActionKey::ResetMode));
    }
    // Upstream's "nextSliceUntil differential on generated streams" and
    // "nextSliceUntil differential on the fuzz corpus" tests are omitted:
    // they need a random generator and the fuzz corpus directory, and this
    // port has no external crates. The boundary parity tests above cover the
    // same chunking-independent invariants for hand-written inputs.
    //
    // The "continuation allocation failure recovers" test is omitted because
    // Rust has no test-only failing allocator.
}

#[cfg(test)]
mod ascii_tests {
    use super::*;

    #[derive(Debug, Default)]
    struct AsciiRecorder {
        prints: Vec<u32>,
        controls: Vec<ActionKey>,
        ascii_slices: usize,
        wrong_hint: bool,
    }

    impl Handler for AsciiRecorder {
        fn vt(&mut self, action: Action) {
            match action {
                Action::Print(cp) => self.prints.push(cp),
                Action::PrintSlice(slice) => self.prints.extend_from_slice(&slice.cps),
                other => self.controls.push(other.key()),
            }
        }

        fn print_ascii(&mut self, bytes: &[u8]) {
            self.ascii_slices += 1;
            for &b in bytes {
                if !(0x20..=0x7F).contains(&b) {
                    self.wrong_hint = true;
                }
                self.prints.push(u32::from(b));
            }
        }
    }

    fn input() -> Vec<u8> {
        let mut input: Vec<u8> = (0..4096 * 2 + 64)
            .map(|i| 0x20 + (i % 0x60) as u8)
            .collect();
        let controls: &[(usize, &[u8])] = &[
            (0, b"\x07"),
            (1, b"\x08"),
            (15, b"\t"),
            (16, b"\r\n"),
            (31, b"\n"),
            (33, b"\r"),
            (63, b"\x07"),
            (64, b"\x08"),
            (100, b"\r\x1b[m"),
            (200, b"\n\xc3\xa9"),
            (4094, b"\r\n"),
            (4096, b"\t"),
            (4097, b"\n"),
            (4096 * 2 - 1, b"\r"),
        ];
        for (at, bytes) in controls {
            let end = (*at + bytes.len()).min(input.len());
            input[*at..end].copy_from_slice(&bytes[..end - *at]);
        }
        input
    }

    fn run(input: &[u8], scalar: bool) -> AsciiRecorder {
        let mut stream = Stream::init(Options::new(AsciiRecorder::default()));
        if scalar {
            for &c in input {
                stream.next(c);
            }
        } else {
            stream.next_slice(input);
        }
        stream.handler
    }

    #[test]
    fn printable_ascii_with_c0_controls_matches_per_byte_path() {
        let input = input();
        let reference = run(&input, true);

        let whole = run(&input, false);
        assert!(whole.ascii_slices > 0);
        assert!(!whole.wrong_hint);
        assert_eq!(reference.prints, whole.prints);
        assert_eq!(reference.controls, whole.controls);

        for split in [1usize, 15, 16, 32, 64, 100, 200, 4094, 4096, 4097, 8191] {
            let mut stream = Stream::init(Options::new(AsciiRecorder::default()));
            stream.next_slice(&input[..split]);
            stream.next_slice(&input[split..]);
            assert!(stream.handler.ascii_slices > 0);
            assert!(!stream.handler.wrong_hint);
            assert_eq!(reference.prints, stream.handler.prints, "split {split}");
            assert_eq!(reference.controls, stream.handler.controls, "split {split}");
        }
    }
}
