//! DECRQCRA (Request Checksum of Rectangular Area) and XTCHECKSUM
//! (select the checksum variant DECRQCRA computes).
//!
//! The checksum follows xterm's `xtermCheckRect`. No real VT420 was
//! available to compare against while this was written, so xterm is the
//! reference:
//!
//! - `xtermCheckRect`: <https://github.com/ThomasDickey/xterm-snapshots/blob/xterm-411/screen.c#L3162-L3290>
//! - `xtermCharSetDec`: <https://github.com/ThomasDickey/xterm-snapshots/blob/xterm-411/charsets.c#L608>
//!
//! This is a port of `src/terminal/xt_checksum.zig`.
//!
//! # Divergence from Ghostty
//!
//! Zig's `Flags` is a `packed struct(u5)`. Rust has no bit-packed structs
//! with the same field syntax, so [`Flags`] is a plain struct and
//! [`Flags::from_bits`] / [`Flags::bits`] convert to and from the five-bit
//! XTCHECKSUM value.
//!
//! Ghostty's `Request.selection` takes a `Terminal.ScrollingRegion` because
//! `Terminal` owns the scrolling region. `Terminal` is not part of this port
//! yet, so [`ScrollingRegion`] is defined here. It has the same fields and is
//! used only when DECOM (origin mode) is active.
//!
//! [`compute`] takes a `&Screen` like Ghostty's `*const Screen`. The Rust
//! page list needs a mutable borrow to restore compressed pages before it can
//! hand out cell pointers. `compute` only reads cell content; restoring a page
//! changes its in-memory representation, not the logical cells. The mutable
//! borrow is created for the duration of this call only.
//!
//! [`encode`] appends to a [`String`] instead of writing to a
//! `std.Io.Writer`. Writing to a `String` cannot fail, so `encode` is
//! infallible.

use crate::terminal::page::{Cell, Wide};
use crate::terminal::pagelist::{Direction, PageList};
use crate::terminal::screen::Screen;
use crate::terminal::selection::Selection;
use crate::terminal::sgr;
use crate::terminal::style;

/// The XTCHECKSUM (CSI Ps # y) bits. The zero value is the DEC checksum,
/// which is also what a full reset restores.
///
/// These are xterm's `CSBITS`, which it also takes from the
/// `checksumExtension` resource:
///
/// - `CSBITS`: <https://github.com/ThomasDickey/xterm-snapshots/blob/xterm-411/ptyx.h#L488-L496>
/// - XTCHECKSUM: <https://github.com/ThomasDickey/xterm-snapshots/blob/xterm-411/charproc.c#L6044-L6050>
/// - Reset to `checksumExtension`: <https://github.com/ThomasDickey/xterm-snapshots/blob/xterm-411/charproc.c#L14424-L14426>
/// - `checksumExtension` docs: <https://github.com/ThomasDickey/xterm-snapshots/blob/xterm-411/xterm.man#L2870-L2896>
/// - XTCHECKSUM docs: <https://github.com/ThomasDickey/xterm-snapshots/blob/xterm-411/ctlseqs.ms#L2562-L2569>
///
/// xterm's documentation disagrees with its code in two places, and we
/// follow the code. The docs describe bit 3 as "omit checksum for cells
/// not explicitly initialized", but `csDRAWN` does the opposite: without
/// it those cells are skipped, and with it they count as spaces. The man
/// page also lists a bit 5, "do not mask cell value to 7 bits", which
/// `xtermCheckRect` never looks at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Flags {
    /// Don't negate the result.
    pub positive: bool,

    /// Don't add the VT100 video attributes to each cell.
    pub no_attributes: bool,

    /// Don't omit blanks. The DEC checksum only counts a plain space if it
    /// is the first cell of the rectangle.
    pub no_trim: bool,

    /// Count cells that were never written to as spaces instead of
    /// skipping them.
    pub undrawn: bool,

    /// Use the full codepoint rather than the DEC 8-bit value. Wide
    /// spacers are skipped and, as in xterm, combining marks are not
    /// counted in this mode.
    pub full: bool,
}

impl Flags {
    /// Build the flags from the low five bits of the XTCHECKSUM parameter.
    /// Bits beyond the ones we know are ignored, as in xterm.
    pub const fn from_bits(bits: u16) -> Self {
        let bits = (bits & 0x1F) as u8;
        Self {
            positive: bits & 0b00001 != 0,
            no_attributes: bits & 0b00010 != 0,
            no_trim: bits & 0b00100 != 0,
            undrawn: bits & 0b01000 != 0,
            full: bits & 0b10000 != 0,
        }
    }

    /// The low five bits of the corresponding XTCHECKSUM parameter.
    pub const fn bits(self) -> u8 {
        (self.positive as u8)
            | ((self.no_attributes as u8) << 1)
            | ((self.no_trim as u8) << 2)
            | ((self.undrawn as u8) << 3)
            | ((self.full as u8) << 4)
    }
}

/// A scrolling region, used as the origin for DECRQCRA coordinates when
/// DECOM is active.
///
/// This mirrors `Terminal.ScrollingRegion`. It lives here until `Terminal`
/// is ported.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ScrollingRegion {
    /// The top margin (1-based).
    pub top: u16,
    /// The bottom margin (1-based).
    pub bottom: u16,
    /// The left margin (1-based).
    pub left: u16,
    /// The right margin (1-based).
    pub right: u16,
}

/// A DECRQCRA request as it arrives in `CSI Pi ; Pg ; Pt ; Pl ; Pb ; Pr * y`.
/// The coordinates are 1-based and zero means the parameter was omitted.
/// The page number (Pg) is ignored since we only have one page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Request {
    pub id: u16,
    pub top: u16,
    pub left: u16,
    pub bottom: u16,
    pub right: u16,
}

impl Request {
    /// Resolve the request to a rectangle selection of the active area.
    /// If `origin` is set (DECOM), coordinates are relative to its
    /// top-left, as in xterm. Coordinates are clamped to the screen.
    /// Returns `None` if the rectangle is empty.
    pub fn selection(self, pages: &PageList, origin: Option<ScrollingRegion>) -> Option<Selection> {
        let rows = pages.rows;
        let cols = pages.cols;
        if rows == 0 || cols == 0 {
            return None;
        }

        let (top_margin, left_margin) = match origin {
            Some(region) => (region.top, region.left),
            None => (0, 0),
        };

        let top = limit(self.top, 1, top_margin, rows);
        let left = limit(self.left, 1, left_margin, cols);
        let bottom = limit(self.bottom, rows, top_margin, rows);
        let right = limit(self.right, cols, left_margin, cols);
        if top > bottom || left > right {
            return None;
        }

        let start = pages.pin(crate::terminal::point::Point::Active(
            crate::terminal::point::Coordinate {
                x: left - 1,
                y: u32::from(top - 1),
            },
        ))?;
        let end = pages.pin(crate::terminal::point::Point::Active(
            crate::terminal::point::Coordinate {
                x: right - 1,
                y: u32::from(bottom - 1),
            },
        ))?;
        Some(Selection::init(start, end, true))
    }
}

fn limit(v: u16, default: u16, margin: u16, max: u16) -> u16 {
    let n = if v == 0 { default } else { v };
    n.saturating_add(margin).clamp(1, max)
}

/// Compute the checksum of a rectangle selection.
#[allow(invalid_reference_casting)]
pub fn compute(screen: &Screen, sel: Option<Selection>, flags: Flags) -> u16 {
    // An empty rectangle still gets a reply, with a sum of zero.
    let Some(sel) = sel else { return 0 };

    // SAFETY: this borrow is confined to `compute`, no reference into the
    // page list is retained after it returns, and it is only used to read
    // cells. The `&mut` is required because `pin_row_and_cell` restores a
    // compressed page in place before handing out its cell pointers.
    let pages: &mut PageList = unsafe { &mut *(std::ptr::addr_of!(screen.pages) as *mut PageList) };

    let tl = sel.top_left(pages);
    let br = sel.bottom_right(pages);

    // Everything is summed modulo 2^16 since only 16 bits are reported.
    let mut sum: u16 = 0;

    // The DEC checksum omits plain spaces except for the very first cell
    // counted in the rectangle.
    let mut first = true;

    let mut it = pages.pin_row_iterator(tl, Direction::RightDown, Some(br));
    while let Some(row) = it.next(pages) {
        // Pages may be narrower than the rectangle, as in xterm, where
        // a line may be shorter than the screen.
        let len = pages.node_cols(row.node);
        let left = usize::from(tl.x).min(len);
        let right = (usize::from(br.x) + 1).min(len);

        for x in left..right {
            let pin = crate::terminal::pagelist::Pin::at(row.node, x as u16, row.y);
            let rac = pages.pin_row_and_cell(pin);
            // SAFETY: `rac.cell` belongs to the page we just borrowed.
            let cell: Cell = unsafe { *rac.cell };
            // SAFETY: `rac.cell` belongs to this pin's page.
            let s = unsafe { pages.pin_style(pin, rac.cell) };

            let mut ch: u16 = match value(cell, flags) {
                CellValue::Skip => continue,
                CellValue::Undrawn => {
                    if flags.no_trim || flags.undrawn {
                        u16::from(b' ')
                    } else {
                        continue;
                    }
                }
                CellValue::Value(v) => v,
            };

            if !flags.no_attributes {
                ch = ch.wrapping_add(attributes(cell, s));
            }

            if flags.no_trim {
                sum = sum.wrapping_add(ch);

                // xterm adds combining marks only in the DEC mode, and
                // only to the untrimmed sum.
                if !flags.full && cell.has_grapheme() {
                    // SAFETY: `rac.cell` belongs to this pin's page.
                    if let Some(cps) = unsafe { pages.pin_grapheme(pin, rac.cell) } {
                        for &cp in cps {
                            sum = sum.wrapping_add(cp as u16);
                        }
                    }
                }
            } else if first || ch != u16::from(b' ') || extended(s) {
                sum = sum.wrapping_add(ch);
            }

            first = flags.no_trim;
        }

        if !flags.no_trim {
            first = false;
        }
    }

    if flags.positive {
        sum
    } else {
        0u16.wrapping_sub(sum)
    }
}

enum CellValue {
    /// Not counted at all.
    Skip,

    /// Never written to.
    Undrawn,

    /// The value of the character, before attributes.
    Value(u16),
}

fn value(cell: Cell, flags: Flags) -> CellValue {
    // The right half of a wide character. xterm stores a placeholder
    // outside of 8 bits there, so the DEC checksum counts it as ESC.
    if cell.wide() == Wide::SpacerTail {
        return if flags.full {
            CellValue::Skip
        } else {
            CellValue::Value(0x1B)
        };
    }

    if !cell.has_text() {
        return CellValue::Undrawn;
    }

    let cp = cell.codepoint();
    if flags.full {
        return CellValue::Value(cp as u16);
    }

    // The DEC 8-bit value, as xterm's `xtermCharSetDec` produces it for
    // the ASCII character set. xterm works from the byte as it was
    // received, before character set translation, so it counts DEC line
    // drawing as the letter that was sent. We only have the translated
    // codepoint, so those count as characters outside of 8 bits.
    CellValue::Value(match cp {
        0x7F | 0xFF => 0,
        0x20..=0x7E | 0x80..=0x9F | 0xA1..=0xFE => (cp & 0x7F) as u16,
        _ => 0x1B,
    })
}

/// The VT100 video attributes xterm adds to each cell.
fn attributes(cell: Cell, s: style::Style) -> u16 {
    let mut result: u16 = 0;
    if cell.is_protected() {
        result += 0x04;
    }
    if s.invisible() {
        result += 0x08;
    }
    if s.underline() != sgr::Underline::None {
        result += 0x10;
    }
    if s.inverse() {
        result += 0x20;
    }
    if s.blink() {
        result += 0x40;
    }
    if s.bold() {
        result += 0x80;
    }
    result
}

/// Attributes that xterm doesn't add to the sum but that still keep a
/// space from being trimmed.
fn extended(s: style::Style) -> bool {
    s.faint() || s.italic() || s.strikethrough() || s.underline() == sgr::Underline::Double
}

/// The largest reply [`encode`] writes.
pub const MAX_ENCODE_SIZE: usize = "\x1bP65535!~FFFF\x1b\\".len();

/// Encode the DECRQCRA reply, `DCS Pi ! ~ XXXX ST`.
pub fn encode(out: &mut String, id: u16, sum: u16) {
    out.push_str("\x1bP");
    out.push_str(&id.to_string());
    out.push_str("!~");
    // Four uppercase hexadecimal digits, zero padded.
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for shift in [12, 8, 4, 0] {
        out.push(HEX[((sum >> shift) & 0xF) as usize] as char);
    }
    out.push_str("\x1b\\");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::ansi::ProtectedMode;
    use crate::terminal::modes::Mode;
    use crate::terminal::point::{Coordinate, Point, Tag};
    use crate::terminal::sgr;
    use crate::terminal::terminal::{Options, Terminal};

    fn term() -> Terminal {
        Terminal::init(Options {
            cols: 10,
            rows: 5,
            ..Options::default()
        })
        .unwrap()
    }

    fn print(t: &mut Terminal, text: &str) {
        t.print_string(text.as_bytes()).unwrap();
    }

    fn compute_with(t: &Terminal, sel: Option<Selection>, flags: Flags) -> u16 {
        compute(t.screens.active(), sel, flags)
    }

    fn positive(flags: Flags) -> Flags {
        Flags {
            positive: true,
            ..flags
        }
    }

    #[test]
    fn encode_reply() {
        let mut buf = String::with_capacity(MAX_ENCODE_SIZE);
        encode(&mut buf, 65535, 0xFFFF);
        assert_eq!("\x1bP65535!~FFFF\x1b\\", buf);

        buf.clear();
        encode(&mut buf, 1, 0x1A);
        assert_eq!("\x1bP1!~001A\x1b\\", buf);
    }

    #[test]
    fn selection_defaults_and_clamping() {
        let t = term();
        let pages = &t.screens.active().pages;

        {
            let sel = Request::default().selection(pages, None).unwrap();
            assert!(sel.rectangle);
            assert_eq!(
                Point::Active(Coordinate { x: 0, y: 0 }),
                pages.point_from_pin(Tag::Active, sel.start(pages)).unwrap()
            );
            assert_eq!(
                Point::Active(Coordinate { x: 9, y: 4 }),
                pages.point_from_pin(Tag::Active, sel.end(pages)).unwrap()
            );
        }

        {
            let req = Request {
                top: 2,
                left: 3,
                bottom: 99,
                right: 99,
                ..Request::default()
            };
            let sel = req.selection(pages, None).unwrap();
            assert_eq!(
                Point::Active(Coordinate { x: 2, y: 1 }),
                pages.point_from_pin(Tag::Active, sel.start(pages)).unwrap()
            );
            assert_eq!(
                Point::Active(Coordinate { x: 9, y: 4 }),
                pages.point_from_pin(Tag::Active, sel.end(pages)).unwrap()
            );
        }

        assert!(
            Request {
                top: 3,
                bottom: 2,
                ..Request::default()
            }
            .selection(pages, None)
            .is_none()
        );
        assert!(
            Request {
                left: 3,
                right: 2,
                ..Request::default()
            }
            .selection(pages, None)
            .is_none()
        );
    }

    #[test]
    fn selection_origin_mode() {
        let t = term();
        let pages = &t.screens.active().pages;
        let region = ScrollingRegion {
            top: 1,
            bottom: 3,
            left: 2,
            right: 8,
        };

        {
            let sel = Request::default().selection(pages, Some(region)).unwrap();
            assert_eq!(
                Point::Active(Coordinate { x: 2, y: 1 }),
                pages.point_from_pin(Tag::Active, sel.start(pages)).unwrap()
            );
            assert_eq!(
                Point::Active(Coordinate { x: 9, y: 4 }),
                pages.point_from_pin(Tag::Active, sel.end(pages)).unwrap()
            );
        }

        {
            let req = Request {
                top: 1,
                left: 1,
                bottom: 1,
                right: 1,
                ..Request::default()
            };
            let sel = req.selection(pages, Some(region)).unwrap();
            assert_eq!(
                Point::Active(Coordinate { x: 2, y: 1 }),
                pages.point_from_pin(Tag::Active, sel.start(pages)).unwrap()
            );
            assert_eq!(
                Point::Active(Coordinate { x: 2, y: 1 }),
                pages.point_from_pin(Tag::Active, sel.end(pages)).unwrap()
            );
        }
    }

    #[test]
    fn dec_trims_blanks_and_skips_undrawn_cells() {
        let mut t = term();
        print(&mut t, "a b");

        // Only the first row, the whole width. The space is omitted and the
        // unwritten cells are skipped.
        let req = Request {
            top: 1,
            bottom: 1,
            ..Request::default()
        };
        let sel = req.selection(&t.screens.active().pages, None);
        assert_eq!(
            0u16.wrapping_sub(u16::from(b'a') + u16::from(b'b')),
            compute_with(&t, sel, Flags::default())
        );
        assert_eq!(
            u16::from(b'a') + u16::from(b'b'),
            compute_with(&t, sel, positive(Flags::default()))
        );

        // Untrimmed counts the space and the undrawn cells as spaces.
        assert_eq!(
            u16::from(b'a') + u16::from(b'b') + u16::from(b' ') * 8,
            compute_with(
                &t,
                sel,
                positive(Flags {
                    no_trim: true,
                    ..Flags::default()
                })
            )
        );

        // Undrawn cells are spaces, which are then trimmed.
        assert_eq!(
            u16::from(b'a') + u16::from(b'b'),
            compute_with(
                &t,
                sel,
                positive(Flags {
                    undrawn: true,
                    ..Flags::default()
                })
            )
        );
    }

    #[test]
    fn dec_counts_a_leading_space() {
        let mut t = term();
        print(&mut t, " a\n b");

        // The very first counted cell is kept even if it's a space, but not
        // the first cell of later rows.
        let req = Request::default();
        let sel = req.selection(&t.screens.active().pages, None);
        assert_eq!(
            u16::from(b' ') + u16::from(b'a') + u16::from(b'b'),
            compute_with(&t, sel, positive(Flags::default()))
        );
    }

    #[test]
    fn empty_rectangle() {
        let mut t = term();
        print(&mut t, "abc");
        let req = Request {
            left: 3,
            right: 2,
            ..Request::default()
        };
        assert_eq!(
            0,
            compute_with(
                &t,
                req.selection(&t.screens.active().pages, None),
                Flags::default()
            )
        );
    }

    #[test]
    fn rectangle_bounds() {
        let mut t = term();
        print(&mut t, "abc\ndef\nghi");
        let req = Request {
            top: 2,
            left: 2,
            bottom: 3,
            right: 3,
            ..Request::default()
        };
        let sel = req.selection(&t.screens.active().pages, None);
        assert_eq!(
            u16::from(b'e') + u16::from(b'f') + u16::from(b'h') + u16::from(b'i'),
            compute_with(&t, sel, positive(Flags::default()))
        );
    }

    #[test]
    fn attributes() {
        let mut t = term();
        t.set_attribute(sgr::Attribute::Bold).unwrap();
        t.set_attribute(sgr::Attribute::Underline(sgr::Underline::Single))
            .unwrap();
        print(&mut t, "a");
        t.set_attribute(sgr::Attribute::Unset).unwrap();
        t.set_attribute(sgr::Attribute::Inverse).unwrap();
        t.set_attribute(sgr::Attribute::Blink).unwrap();
        print(&mut t, " ");
        t.set_attribute(sgr::Attribute::Unset).unwrap();
        t.set_attribute(sgr::Attribute::Invisible).unwrap();
        t.set_protected_mode(ProtectedMode::Dec);
        print(&mut t, "b");

        let req = Request {
            top: 1,
            bottom: 1,
            ..Request::default()
        };
        let sel = req.selection(&t.screens.active().pages, None);
        assert_eq!(
            u16::from(b'a')
                + 0x80
                + 0x10
                + u16::from(b' ')
                + 0x20
                + 0x40
                + u16::from(b'b')
                + 0x08
                + 0x04,
            compute_with(&t, sel, positive(Flags::default()))
        );
        assert_eq!(
            u16::from(b'a') + u16::from(b'b'),
            compute_with(
                &t,
                sel,
                positive(Flags {
                    no_attributes: true,
                    ..Flags::default()
                })
            )
        );
    }

    #[test]
    fn extended_attributes_keep_a_space() {
        let mut t = term();
        print(&mut t, "a");
        t.set_attribute(sgr::Attribute::Italic).unwrap();
        print(&mut t, " ");

        let req = Request {
            top: 1,
            bottom: 1,
            ..Request::default()
        };
        let sel = req.selection(&t.screens.active().pages, None);
        assert_eq!(
            u16::from(b'a') + u16::from(b' '),
            compute_with(&t, sel, positive(Flags::default()))
        );
    }

    #[test]
    fn dec_8_bit_values() {
        let mut t = term();

        // é is 0xE9, masked to 7 bits; the euro sign is outside of 8 bits.
        print(&mut t, "é€");
        let req = Request {
            top: 1,
            bottom: 1,
            ..Request::default()
        };
        let sel = req.selection(&t.screens.active().pages, None);
        assert_eq!(
            0x69 + 0x1B,
            compute_with(&t, sel, positive(Flags::default()))
        );
        assert_eq!(
            0xE9 + 0x20AC,
            compute_with(
                &t,
                sel,
                positive(Flags {
                    full: true,
                    ..Flags::default()
                })
            )
        );
    }

    #[test]
    fn wide_characters() {
        let mut t = term();
        print(&mut t, "橋");

        let req = Request {
            top: 1,
            bottom: 1,
            ..Request::default()
        };
        let sel = req.selection(&t.screens.active().pages, None);
        assert_eq!(
            0x1B + 0x1B,
            compute_with(&t, sel, positive(Flags::default()))
        );
        assert_eq!(
            0x6A4B,
            compute_with(
                &t,
                sel,
                positive(Flags {
                    full: true,
                    ..Flags::default()
                })
            )
        );
    }

    #[test]
    fn combining_marks() {
        let mut t = term();
        t.modes.set(Mode::GraphemeCluster, true);
        print(&mut t, "e\u{301}");

        let req = Request {
            top: 1,
            bottom: 1,
            right: 1,
            ..Request::default()
        };
        let sel = req.selection(&t.screens.active().pages, None);
        assert_eq!(
            u16::from(b'e'),
            compute_with(&t, sel, positive(Flags::default()))
        );
        assert_eq!(
            u16::from(b'e') + 0x301,
            compute_with(
                &t,
                sel,
                positive(Flags {
                    no_trim: true,
                    ..Flags::default()
                })
            )
        );
        assert_eq!(
            u16::from(b'e'),
            compute_with(
                &t,
                sel,
                positive(Flags {
                    no_trim: true,
                    full: true,
                    ..Flags::default()
                })
            )
        );
    }
}
