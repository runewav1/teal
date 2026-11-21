//! Mouse protocol encoding.
//!
//! This is a port of `src/input/mouse_encode.zig`.
//!
//! # Divergence from Ghostty
//!
//! [`encode`] appends to a [`Vec<u8>`] instead of writing to a `std.Io.Writer`,
//! matching the [`crate::terminal::focus`] port. Appending to a vector cannot
//! fail, so the encoder is infallible. The SGR-style formats are formatted via
//! [`std::io::Write`] for `Vec<u8>`, which also cannot fail.
//!
//! Upstream depends on `src/renderer/size.zig`, which has not been ported yet.
//! This module defines a minimal [`Size`] model with the same surface-to-grid
//! and surface-to-terminal conversions used by the encoder. It is intended to
//! be replaced by `renderer::size::Size` once that module exists. Only the
//! conversion paths needed here are implemented; the general tagged-union
//! `Coordinate` type and the padding-balancing helpers are not.
//!
//! The X10 out-of-range `log.info` diagnostic is dropped because this crate
//! does not have a logging facility at this layer.
//!
//! Keyboard modifiers come from [`crate::input::key_mods::Mods`]. This port
//! assumes `Mods` exposes public `shift`, `ctrl`, and `alt` boolean fields and
//! implements `Default`, mirroring the upstream packed struct. If the
//! concurrent port uses accessor methods instead, only [`Mods`] field accesses
//! in [`button_code`] and the tests need to change.
//!
//! [`Options::from_terminal`] takes `&Terminal` rather than a raw pointer.

use std::io::Write as _;

use crate::input::key_mods::Mods;
use crate::input::mouse::{Action, Button};
use crate::terminal::mouse::{Event as MouseEvent, Format, event_sends_motion};
use crate::terminal::point::Coordinate;
use crate::terminal::terminal::Terminal;

/// Options that affect mouse encoding behavior and provide runtime context.
#[derive(Debug)]
pub struct Options<'a> {
    /// Terminal mouse reporting mode (X10, normal, button, any).
    pub event: MouseEvent,

    /// Terminal mouse reporting format.
    pub format: Format,

    /// Full renderer size used to convert surface-space pixel positions
    /// into grid cell coordinates (for most formats) and terminal-space
    /// pixel coordinates (for SGR-Pixels), as well as to determine
    /// whether a position falls outside the visible viewport.
    pub size: Size,

    /// Whether any mouse button is currently pressed. When a motion
    /// event occurs outside the viewport, it is only reported if a
    /// button is held down and the event mode supports motion tracking.
    /// Without this, out-of-viewport motions are silently dropped.
    ///
    /// This should reflect the state of the current event as well, so
    /// if the encoded event is a button press, this should be true.
    pub any_button_pressed: bool,

    /// Last reported viewport cell for motion deduplication.
    /// If `None`, motion deduplication state is not tracked.
    pub last_cell: Option<&'a mut Option<Coordinate>>,
}

impl<'a> Default for Options<'a> {
    fn default() -> Self {
        Self {
            event: MouseEvent::None,
            format: Format::X10,
            size: Size::default(),
            any_button_pressed: false,
            last_cell: None,
        }
    }
}

impl<'a> Options<'a> {
    /// Initialize from terminal and renderer state. The caller may still
    /// set `any_button_pressed` and `last_cell` on the returned value.
    pub fn from_terminal(t: &Terminal, size: Size) -> Self {
        Self {
            event: t.flags.mouse_event,
            format: t.flags.mouse_format,
            size,
            ..Self::default()
        }
    }
}

/// A normalized mouse event for protocol encoding.
#[derive(Debug, Clone, Copy, Default)]
pub struct Event {
    /// The action of this mouse event.
    pub action: Action,

    /// The button involved in this event. This can be `None` in the
    /// case of a motion action with no pressed buttons.
    pub button: Option<Button>,

    /// Keyboard modifiers held during this event.
    pub mods: Mods,

    /// Mouse position in terminal-space pixels, with (0, 0) at the top-left
    /// of the terminal. Negative values are allowed and indicate positions
    /// above or to the left of the terminal. Values larger than the terminal
    /// size are also allowed and indicate right or below the terminal.
    pub pos: Pos,
}

/// Mouse position in surface-space pixels.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Pos {
    pub x: f32,
    pub y: f32,
}

/// The full set of sizes needed to convert between surface and terminal/grid
/// coordinates.
///
/// This is a minimal stand-in for `src/renderer/size.zig`. Pixel values are
/// expected to already be scaled for the current DPI, matching upstream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Size {
    pub screen: ScreenSize,
    pub cell: CellSize,
    pub padding: Padding,
}

/// The dimensions of the screen that the grid is rendered to, in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ScreenSize {
    pub width: u32,
    pub height: u32,
}

impl ScreenSize {
    /// Subtract padding from the screen size, saturating at zero.
    pub fn sub_padding(self, padding: Padding) -> ScreenSize {
        ScreenSize {
            width: self
                .width
                .saturating_sub(padding.left.saturating_add(padding.right)),
            height: self
                .height
                .saturating_sub(padding.top.saturating_add(padding.bottom)),
        }
    }
}

/// The dimensions of a single cell in the terminal grid, in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CellSize {
    pub width: u32,
    pub height: u32,
}

/// Padding around the terminal grid, in pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Padding {
    pub top: u32,
    pub right: u32,
    pub bottom: u32,
    pub left: u32,
}

/// The dimensions of the grid itself, in rows/columns units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GridSize {
    columns: u32,
    rows: u32,
}

impl GridSize {
    /// Initialize a grid size based on a screen and cell size.
    fn new(screen: ScreenSize, cell: CellSize) -> GridSize {
        let cell_width = cell.width as f32;
        let cell_height = cell.height as f32;
        let screen_width = screen.width as f32;
        let screen_height = screen.height as f32;
        let columns = (screen_width / cell_width) as u32;
        let rows = (screen_height / cell_height) as u32;
        GridSize {
            columns: columns.max(1),
            rows: rows.max(1),
        }
    }
}

impl Size {
    /// The size of the terminal: the screen without padding.
    pub fn terminal(self) -> ScreenSize {
        self.screen.sub_padding(self.padding)
    }

    /// The grid size for this size: the terminal size divided by the cell
    /// dimensions, with at least one row and column.
    fn grid(self) -> GridSize {
        GridSize::new(self.terminal(), self.cell)
    }

    /// Convert surface-space pixels to terminal-space pixels by removing the
    /// top-left padding. Unlike grid conversion this is not clamped and may
    /// produce negative values.
    pub fn surface_to_terminal(self, x: f64, y: f64) -> (f64, f64) {
        (
            x - f64::from(self.padding.left),
            y - f64::from(self.padding.top),
        )
    }

    /// Convert surface-space pixels to a zero-based grid cell coordinate
    /// (column, row). Out-of-bounds values are clamped to the valid grid range
    /// (0 to columns/rows - 1).
    pub fn surface_to_grid(self, x: f64, y: f64) -> Coordinate {
        let (x, y) = self.surface_to_terminal(x, y);
        let grid = self.grid();
        let cell_width = f64::from(self.cell.width);
        let cell_height = f64::from(self.cell.height);
        let col = (x.max(0.0) / cell_width) as u32;
        let row = (y.max(0.0) / cell_height) as u32;
        let clamped_col = col.min(grid.columns - 1);
        let clamped_row = row.min(grid.rows - 1);
        Coordinate::new(clamped_col as u16, clamped_row)
    }
}

/// Encode the mouse event to the output buffer according to the options.
///
/// Not all events result in output.
pub fn encode(event: Event, mut opts: Options<'_>, out: &mut Vec<u8>) {
    if !should_report(event, &opts) {
        return;
    }

    // Handle scenarios where the mouse position is outside the viewport.
    // We always report release events no matter where they happen.
    if event.action != Action::Release && pos_out_of_viewport(event.pos, opts.size) {
        // If we don't have a motion-tracking event mode, do nothing,
        // because events outside the viewport are never reported in
        // such cases.
        if !event_sends_motion(opts.event) {
            return;
        }

        // For motion modes, we only report if a button is currently pressed.
        // This lets a TUI detect a click over the surface + drag out
        // of the surface.
        if !opts.any_button_pressed {
            return;
        }
    }

    let cell = pos_to_cell(event.pos, opts.size);

    // We only send motion events when the cell changed unless
    // we're tracking raw pixels.
    if event.action == Action::Motion
        && opts.format != Format::SgrPixels
        && is_duplicate_motion(&opts, cell)
    {
        return;
    }

    let Some(button_code) = button_code(event, &opts) else {
        return;
    };

    match opts.format {
        Format::X10 => {
            if cell.x > 222 || cell.y > 222 {
                // Upstream logs an info message here; see the module docs.
                return;
            }

            // + 1 because our x/y are zero-indexed and the protocol uses
            // 1-indexing.
            out.extend_from_slice(b"\x1B[M");
            out.push(32 + button_code);
            out.push(32 + cell.x as u8 + 1);
            out.push(32 + cell.y as u8 + 1);
        }

        Format::Utf8 => {
            out.extend_from_slice(b"\x1B[M");
            push_codepoint_utf8(out, 32 + u32::from(button_code));
            push_codepoint_utf8(out, u32::from(cell.x) + 33);
            push_codepoint_utf8(out, cell.y + 33);
        }

        Format::Sgr => write!(
            out,
            "\x1B[<{};{};{}{}",
            button_code,
            cell.x + 1,
            cell.y + 1,
            if event.action == Action::Release {
                'm'
            } else {
                'M'
            },
        )
        .expect("writing to a Vec<u8> cannot fail"),

        Format::Urxvt => write!(
            out,
            "\x1B[{};{};{}M",
            32 + u16::from(button_code),
            cell.x + 1,
            cell.y + 1,
        )
        .expect("writing to a Vec<u8> cannot fail"),

        Format::SgrPixels => {
            let pixels = pos_to_pixels(event.pos, opts.size);
            write!(
                out,
                "\x1B[<{};{};{}{}",
                button_code,
                pixels.x,
                pixels.y,
                if event.action == Action::Release {
                    'm'
                } else {
                    'M'
                },
            )
            .expect("writing to a Vec<u8> cannot fail");
        }
    }

    // Only an emitted report can suppress a subsequent motion event.
    if let Some(last) = opts.last_cell.as_deref_mut() {
        *last = Some(cell);
    }
}

/// Returns true if this motion event resolves to the same cell that was last
/// reported, so it can be deduplicated. There is nothing to compare against
/// when `last_cell` is not being tracked.
fn is_duplicate_motion(opts: &Options<'_>, cell: Coordinate) -> bool {
    match opts.last_cell.as_deref() {
        Some(Some(last_cell)) => last_cell.eql(cell),
        _ => false,
    }
}

/// Returns true if this event should be reported for the given mouse
/// event mode.
fn should_report(event: Event, opts: &Options<'_>) -> bool {
    match opts.event {
        MouseEvent::None => false,

        // X10 only reports button presses of left, middle, and right.
        MouseEvent::X10 => {
            event.action == Action::Press
                && matches!(
                    event.button,
                    Some(Button::Left | Button::Middle | Button::Right)
                )
        }

        // Normal mode does not report motion.
        MouseEvent::Normal => event.action != Action::Motion,

        // Button mode requires an active button for motion events.
        MouseEvent::Button => event.button.is_some(),

        // Any mode reports everything.
        MouseEvent::Any => true,
    }
}

fn button_code(event: Event, opts: &Options<'_>) -> Option<u8> {
    let mut acc: u8 = match event.button {
        // Null button means motion with no pressed button.
        None => 3,

        Some(_)
            if event.action == Action::Release
                && opts.format != Format::Sgr
                && opts.format != Format::SgrPixels =>
        {
            // Legacy releases are always encoded as button 3.
            3
        }

        Some(button) => match button {
            Button::Left => 0,
            Button::Middle => 1,
            Button::Right => 2,
            Button::Four => 64,
            Button::Five => 65,
            Button::Six => 66,
            Button::Seven => 67,
            Button::Eight => 128,
            Button::Nine => 129,
            _ => return None,
        },
    };

    // X10 does not include modifiers.
    if opts.event != MouseEvent::X10 {
        if event.mods.shift {
            acc += 4;
        }
        if event.mods.alt {
            acc += 8;
        }
        if event.mods.ctrl {
            acc += 16;
        }
    }

    // Motion adds another bit.
    if event.action == Action::Motion {
        acc += 32;
    }

    Some(acc)
}

/// Terminal-space pixel position for SGR pixel reporting.
struct PixelPoint {
    x: i32,
    y: i32,
}

/// Returns true if the surface-space pixel position is outside the
/// visible viewport bounds (negative or beyond screen dimensions).
fn pos_out_of_viewport(pos: Pos, size: Size) -> bool {
    let max_x = size.screen.width as f32;
    let max_y = size.screen.height as f32;
    pos.x < 0.0 || pos.y < 0.0 || pos.x > max_x || pos.y > max_y
}

/// Converts a surface-space pixel position to a zero-based grid cell
/// coordinate (column, row) within the terminal viewport. Out-of-bounds
/// values are clamped to the valid grid range (0 to columns/rows - 1).
fn pos_to_cell(pos: Pos, size: Size) -> Coordinate {
    size.surface_to_grid(f64::from(pos.x), f64::from(pos.y))
}

/// Converts a surface-space pixel position to terminal-space pixel
/// coordinates (accounting for padding/scaling) used by SGR-Pixels mode.
/// Unlike grid conversion, terminal-space coordinates are not clamped
/// and may be negative or exceed the terminal dimensions.
fn pos_to_pixels(pos: Pos, size: Size) -> PixelPoint {
    let (x, y) = size.surface_to_terminal(f64::from(pos.x), f64::from(pos.y));
    PixelPoint {
        x: x.round() as i32,
        y: y.round() as i32,
    }
}

fn push_codepoint_utf8(out: &mut Vec<u8>, codepoint: u32) {
    let ch = char::from_u32(codepoint).expect("mouse encoder produced an invalid codepoint");
    let mut buf = [0u8; 4];
    out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_size() -> Size {
        Size {
            screen: ScreenSize {
                width: 1_000,
                height: 1_000,
            },
            cell: CellSize {
                width: 1,
                height: 1,
            },
            padding: Padding::default(),
        }
    }

    /// Modifiers used by the upstream tests that exercise modifier bits.
    fn all_mods() -> Mods {
        Mods {
            shift: true,
            ctrl: true,
            alt: true,
            ..Default::default()
        }
    }

    #[test]
    fn should_report_none_mode_never_reports() {
        let size = test_size();
        for action in [Action::Press, Action::Release, Action::Motion] {
            assert!(!should_report(
                Event {
                    button: Some(Button::Left),
                    action,
                    ..Default::default()
                },
                &Options {
                    event: MouseEvent::None,
                    size,
                    ..Default::default()
                }
            ));
        }
    }

    #[test]
    fn should_report_x10_reports_only_left_middle_right_press() {
        let size = test_size();

        // Left, middle, right presses should report.
        for button in [Button::Left, Button::Middle, Button::Right] {
            assert!(should_report(
                Event {
                    button: Some(button),
                    action: Action::Press,
                    ..Default::default()
                },
                &Options {
                    event: MouseEvent::X10,
                    size,
                    ..Default::default()
                }
            ));
        }

        // Release is not reported.
        assert!(!should_report(
            Event {
                button: Some(Button::Left),
                action: Action::Release,
                ..Default::default()
            },
            &Options {
                event: MouseEvent::X10,
                size,
                ..Default::default()
            }
        ));

        // Motion is not reported.
        assert!(!should_report(
            Event {
                button: Some(Button::Left),
                action: Action::Motion,
                ..Default::default()
            },
            &Options {
                event: MouseEvent::X10,
                size,
                ..Default::default()
            }
        ));

        // Other buttons are not reported.
        assert!(!should_report(
            Event {
                button: Some(Button::Four),
                action: Action::Press,
                ..Default::default()
            },
            &Options {
                event: MouseEvent::X10,
                size,
                ..Default::default()
            }
        ));

        // Null button is not reported.
        assert!(!should_report(
            Event {
                button: None,
                action: Action::Press,
                ..Default::default()
            },
            &Options {
                event: MouseEvent::X10,
                size,
                ..Default::default()
            }
        ));
    }

    #[test]
    fn should_report_normal_reports_press_and_release_but_not_motion() {
        let size = test_size();
        assert!(should_report(
            Event {
                button: Some(Button::Left),
                action: Action::Press,
                ..Default::default()
            },
            &Options {
                event: MouseEvent::Normal,
                size,
                ..Default::default()
            }
        ));

        assert!(should_report(
            Event {
                button: Some(Button::Left),
                action: Action::Release,
                ..Default::default()
            },
            &Options {
                event: MouseEvent::Normal,
                size,
                ..Default::default()
            }
        ));

        assert!(!should_report(
            Event {
                button: Some(Button::Left),
                action: Action::Motion,
                ..Default::default()
            },
            &Options {
                event: MouseEvent::Normal,
                size,
                ..Default::default()
            }
        ));
    }

    #[test]
    fn should_report_button_mode_requires_a_button() {
        let size = test_size();

        // With a button, all actions report.
        for action in [Action::Press, Action::Release, Action::Motion] {
            assert!(should_report(
                Event {
                    button: Some(Button::Left),
                    action,
                    ..Default::default()
                },
                &Options {
                    event: MouseEvent::Button,
                    size,
                    ..Default::default()
                }
            ));
        }

        // Without a button (null), nothing reports.
        for action in [Action::Press, Action::Release, Action::Motion] {
            assert!(!should_report(
                Event {
                    button: None,
                    action,
                    ..Default::default()
                },
                &Options {
                    event: MouseEvent::Button,
                    size,
                    ..Default::default()
                }
            ));
        }
    }

    #[test]
    fn should_report_any_mode_reports_everything() {
        let size = test_size();
        for action in [Action::Press, Action::Release, Action::Motion] {
            assert!(should_report(
                Event {
                    button: Some(Button::Left),
                    action,
                    ..Default::default()
                },
                &Options {
                    event: MouseEvent::Any,
                    size,
                    ..Default::default()
                }
            ));
        }

        // Even null button + motion reports.
        assert!(should_report(
            Event {
                button: None,
                action: Action::Motion,
                ..Default::default()
            },
            &Options {
                event: MouseEvent::Any,
                size,
                ..Default::default()
            }
        ));
    }

    #[test]
    fn x10_press_left() {
        let mut out = Vec::new();
        let mut last = None;
        encode(
            Event {
                button: Some(Button::Left),
                action: Action::Press,
                mods: all_mods(),
                pos: Pos { x: 0.0, y: 0.0 },
            },
            Options {
                event: MouseEvent::X10,
                format: Format::X10,
                size: test_size(),
                last_cell: Some(&mut last),
                ..Default::default()
            },
            &mut out,
        );

        assert_eq!(&[0x1Bu8, b'[', b'M', 32, 33, 33][..], out.as_slice());
    }

    #[test]
    fn x10_ignores_release() {
        let mut out = Vec::new();
        let mut last = None;
        encode(
            Event {
                button: Some(Button::Left),
                action: Action::Release,
                ..Default::default()
            },
            Options {
                event: MouseEvent::X10,
                format: Format::X10,
                size: test_size(),
                last_cell: Some(&mut last),
                ..Default::default()
            },
            &mut out,
        );

        assert_eq!(0, out.len());
    }

    #[test]
    fn normal_ignores_motion() {
        let mut out = Vec::new();
        let mut last = None;
        encode(
            Event {
                button: Some(Button::Left),
                action: Action::Motion,
                ..Default::default()
            },
            Options {
                event: MouseEvent::Normal,
                format: Format::Sgr,
                size: test_size(),
                last_cell: Some(&mut last),
                ..Default::default()
            },
            &mut out,
        );

        assert_eq!(0, out.len());
    }

    #[test]
    fn button_mode_requires_button() {
        let mut out = Vec::new();
        let mut last = None;
        encode(
            Event {
                button: None,
                action: Action::Motion,
                ..Default::default()
            },
            Options {
                event: MouseEvent::Button,
                format: Format::Sgr,
                size: test_size(),
                last_cell: Some(&mut last),
                ..Default::default()
            },
            &mut out,
        );

        assert_eq!(0, out.len());
    }

    #[test]
    fn sgr_release_keeps_button_identity() {
        let mut out = Vec::new();
        let mut last = None;
        encode(
            Event {
                button: Some(Button::Right),
                action: Action::Release,
                pos: Pos { x: 4.0, y: 5.0 },
                ..Default::default()
            },
            Options {
                event: MouseEvent::Any,
                format: Format::Sgr,
                size: test_size(),
                last_cell: Some(&mut last),
                ..Default::default()
            },
            &mut out,
        );

        assert_eq!(b"\x1B[<2;5;6m".as_slice(), out.as_slice());
    }

    #[test]
    fn sgr_motion_with_no_button() {
        let mut out = Vec::new();
        let mut last = None;
        encode(
            Event {
                button: None,
                action: Action::Motion,
                pos: Pos { x: 1.0, y: 2.0 },
                ..Default::default()
            },
            Options {
                event: MouseEvent::Any,
                format: Format::Sgr,
                size: test_size(),
                last_cell: Some(&mut last),
                ..Default::default()
            },
            &mut out,
        );

        assert_eq!(b"\x1B[<35;2;3M".as_slice(), out.as_slice());
    }

    #[test]
    fn urxvt_with_modifiers() {
        let mut out = Vec::new();
        let mut last = None;
        encode(
            Event {
                button: Some(Button::Left),
                action: Action::Press,
                mods: all_mods(),
                pos: Pos { x: 2.0, y: 3.0 },
            },
            Options {
                event: MouseEvent::Any,
                format: Format::Urxvt,
                size: test_size(),
                last_cell: Some(&mut last),
                ..Default::default()
            },
            &mut out,
        );

        assert_eq!(b"\x1B[60;3;4M".as_slice(), out.as_slice());
    }

    #[test]
    fn utf8_encodes_large_coordinates() {
        let mut out = Vec::new();
        let mut last = None;
        encode(
            Event {
                button: Some(Button::Left),
                action: Action::Press,
                pos: Pos { x: 300.0, y: 400.0 },
                ..Default::default()
            },
            Options {
                event: MouseEvent::Any,
                format: Format::Utf8,
                size: test_size(),
                last_cell: Some(&mut last),
                ..Default::default()
            },
            &mut out,
        );

        assert_eq!(&[0x1Bu8, b'[', b'M', 32][..], &out[0..4]);

        let text = std::str::from_utf8(&out[4..]).unwrap();
        let mut chars = text.chars();
        assert_eq!(Some('\u{14D}'), chars.next());
        assert_eq!(Some('\u{1B1}'), chars.next());
        assert_eq!(None, chars.next());
    }

    #[test]
    fn utf8_encodes_extended_mouse_buttons() {
        let mut out = Vec::new();
        encode(
            Event {
                button: Some(Button::Eight),
                action: Action::Press,
                pos: Pos { x: 2.0, y: 3.0 },
                ..Default::default()
            },
            Options {
                event: MouseEvent::Any,
                format: Format::Utf8,
                size: test_size(),
                ..Default::default()
            },
            &mut out,
        );

        assert_eq!("\x1B[M\u{A0}#$".as_bytes(), out.as_slice());
    }

    #[test]
    fn x10_coordinate_limit() {
        let mut out = Vec::new();
        let mut last = None;
        encode(
            Event {
                button: Some(Button::Left),
                action: Action::Press,
                pos: Pos { x: 223.0, y: 0.0 },
                ..Default::default()
            },
            Options {
                event: MouseEvent::X10,
                format: Format::X10,
                size: test_size(),
                last_cell: Some(&mut last),
                ..Default::default()
            },
            &mut out,
        );

        assert_eq!(0, out.len());
    }

    #[test]
    fn sgr_wheel_button_mappings() {
        let cases = [
            (Button::Four, 64),
            (Button::Five, 65),
            (Button::Six, 66),
            (Button::Seven, 67),
        ];

        for (button, code) in cases {
            let mut out = Vec::new();
            let mut last = None;
            encode(
                Event {
                    button: Some(button),
                    action: Action::Press,
                    pos: Pos { x: 0.0, y: 0.0 },
                    ..Default::default()
                },
                Options {
                    event: MouseEvent::Any,
                    format: Format::Sgr,
                    size: test_size(),
                    last_cell: Some(&mut last),
                    ..Default::default()
                },
                &mut out,
            );

            let expected = format!("\x1B[<{};1;1M", code);
            assert_eq!(expected.as_bytes(), out.as_slice());
        }
    }

    #[test]
    fn urxvt_release_uses_legacy_button_3_encoding() {
        let mut out = Vec::new();
        let mut last = None;
        encode(
            Event {
                button: Some(Button::Right),
                action: Action::Release,
                pos: Pos { x: 2.0, y: 3.0 },
                ..Default::default()
            },
            Options {
                event: MouseEvent::Any,
                format: Format::Urxvt,
                size: test_size(),
                last_cell: Some(&mut last),
                ..Default::default()
            },
            &mut out,
        );

        assert_eq!(b"\x1B[35;3;4M".as_slice(), out.as_slice());
    }

    #[test]
    fn unsupported_button_is_ignored() {
        let mut out = Vec::new();
        let mut last = None;
        encode(
            Event {
                button: Some(Button::Ten),
                action: Action::Press,
                pos: Pos { x: 1.0, y: 1.0 },
                ..Default::default()
            },
            Options {
                event: MouseEvent::Any,
                format: Format::Sgr,
                size: test_size(),
                last_cell: Some(&mut last),
                ..Default::default()
            },
            &mut out,
        );

        assert_eq!(0, out.len());
    }

    #[test]
    fn sgr_pixels_uses_terminal_space_cursor_coordinates() {
        let mut out = Vec::new();
        let mut last = None;
        encode(
            Event {
                button: Some(Button::Left),
                action: Action::Press,
                pos: Pos { x: 10.0, y: 20.0 },
                ..Default::default()
            },
            Options {
                event: MouseEvent::Any,
                format: Format::SgrPixels,
                size: test_size(),
                last_cell: Some(&mut last),
                ..Default::default()
            },
            &mut out,
        );

        assert_eq!(b"\x1B[<0;10;20M".as_slice(), out.as_slice());
    }

    #[test]
    fn sgr_pixels_release_keeps_button_identity() {
        let mut out = Vec::new();
        let mut last = None;
        encode(
            Event {
                button: Some(Button::Right),
                action: Action::Release,
                pos: Pos { x: 10.0, y: 20.0 },
                ..Default::default()
            },
            Options {
                event: MouseEvent::Any,
                format: Format::SgrPixels,
                size: test_size(),
                last_cell: Some(&mut last),
                ..Default::default()
            },
            &mut out,
        );

        assert_eq!(b"\x1B[<2;10;20m".as_slice(), out.as_slice());
    }

    #[test]
    fn position_exactly_at_viewport_boundary_is_encoded_in_final_cell() {
        let size = Size {
            screen: ScreenSize {
                width: 10,
                height: 10,
            },
            cell: CellSize {
                width: 2,
                height: 2,
            },
            padding: Padding::default(),
        };

        let mut out = Vec::new();
        let mut last = None;
        encode(
            Event {
                button: Some(Button::Left),
                action: Action::Press,
                pos: Pos { x: 10.0, y: 10.0 },
                ..Default::default()
            },
            Options {
                event: MouseEvent::Any,
                format: Format::Sgr,
                size,
                last_cell: Some(&mut last),
                ..Default::default()
            },
            &mut out,
        );

        assert_eq!(b"\x1B[<0;5;5M".as_slice(), out.as_slice());
    }

    #[test]
    fn outside_viewport_motion_with_no_pressed_button_is_ignored() {
        let mut out = Vec::new();
        let mut last = None;
        encode(
            Event {
                button: Some(Button::Left),
                action: Action::Motion,
                pos: Pos { x: -1.0, y: -1.0 },
                ..Default::default()
            },
            Options {
                event: MouseEvent::Any,
                format: Format::Sgr,
                size: test_size(),
                any_button_pressed: false,
                last_cell: Some(&mut last),
            },
            &mut out,
        );

        assert_eq!(0, out.len());
    }

    #[test]
    fn outside_viewport_motion_with_pressed_button_is_reported() {
        let mut out = Vec::new();
        let mut last = None;
        encode(
            Event {
                button: Some(Button::Left),
                action: Action::Motion,
                pos: Pos { x: -1.0, y: -1.0 },
                ..Default::default()
            },
            Options {
                event: MouseEvent::Any,
                format: Format::Sgr,
                size: test_size(),
                any_button_pressed: true,
                last_cell: Some(&mut last),
            },
            &mut out,
        );

        assert_eq!(b"\x1B[<32;1;1M".as_slice(), out.as_slice());
    }

    #[test]
    fn motion_is_deduped_by_last_cell_except_sgr_pixels() {
        let mut last = None;

        {
            let mut out = Vec::new();
            encode(
                Event {
                    button: Some(Button::Left),
                    action: Action::Motion,
                    pos: Pos { x: 5.0, y: 6.0 },
                    ..Default::default()
                },
                Options {
                    event: MouseEvent::Any,
                    format: Format::Sgr,
                    size: test_size(),
                    last_cell: Some(&mut last),
                    ..Default::default()
                },
                &mut out,
            );
            assert!(!out.is_empty());
        }

        {
            let mut out = Vec::new();
            encode(
                Event {
                    button: Some(Button::Left),
                    action: Action::Motion,
                    pos: Pos { x: 5.0, y: 6.0 },
                    ..Default::default()
                },
                Options {
                    event: MouseEvent::Any,
                    format: Format::Sgr,
                    size: test_size(),
                    last_cell: Some(&mut last),
                    ..Default::default()
                },
                &mut out,
            );
            assert_eq!(0, out.len());
        }

        {
            let mut out = Vec::new();
            encode(
                Event {
                    button: Some(Button::Left),
                    action: Action::Motion,
                    pos: Pos { x: 5.0, y: 6.0 },
                    ..Default::default()
                },
                Options {
                    event: MouseEvent::Any,
                    format: Format::SgrPixels,
                    size: test_size(),
                    last_cell: Some(&mut last),
                    ..Default::default()
                },
                &mut out,
            );
            assert!(!out.is_empty());
        }
    }
}
