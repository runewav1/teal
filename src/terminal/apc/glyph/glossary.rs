//! Per-terminal storage for Glyph Protocol codepoints.
//!
//! We use the word Glossary to match up with the spec, which also uses this
//! word. This is a port of `src/terminal/apc/glyph/Glossary.zig`.

use super::font::{Align as ConstraintAlign, Constraint, DesignMetrics, Size as ConstraintSize};
use super::glyf::Outline;
use super::request::{DecodeError, Format, Horizontal, Register, Size, Vertical, Width};

/// Maximum entries allowed in the glossary before eviction.
/// Defined by the specification.
pub const MAX_ENTRIES: usize = 1024;

/// Maximum size of any allocation made while decoding a glyf registration.
/// This is limited by the individual allocations, not the struct size, so the
/// actual size allowed is slightly larger, but worst case only by about 10 KiB.
pub const MAX_GLYF_ALLOCATION: usize = 64 * 1024; // 64 KiB

/// Errors that can occur while registering a glossary entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegisterError {
    /// The codepoint is not in one of the Unicode Private Use Areas.
    OutOfNamespace,
}

/// Errors that can occur while clearing glossary entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClearError {
    /// The codepoint is not in one of the Unicode Private Use Areas.
    OutOfNamespace,
}

/// Errors that can occur while constructing a glossary entry from a register
/// request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InitError {
    /// The register request is missing a required option or has an invalid
    /// explicitly-provided option value.
    InvalidOptions,

    /// The requested payload format is not supported by this glossary.
    UnsupportedFormat,

    /// The glyph payload could not be decoded.
    Decode(DecodeError),
}

impl From<DecodeError> for InitError {
    fn from(value: DecodeError) -> Self {
        Self::Decode(value)
    }
}

/// The set of entries in the glossary keyed by the codepoint.
///
/// The `Vec` preserves insertion order and has O(N) ordered removal, so we use
/// it as a FIFO too for eviction when the glossary is full. Since the
/// specification limits the protocol to 1024 maximum entries, ordered removal
/// should never be that expensive.
///
/// Full glossaries for a session are expected to be rare, so the eviction cost
/// shouldn't happen regularly.
#[derive(Debug, Default)]
pub struct Glossary {
    entries: Vec<(u32, Entry)>,
}

impl Glossary {
    /// Create an empty glossary with no registered glyphs.
    pub const fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    /// Register the given glyph entry.
    ///
    /// This will act according to the glyph specification: the codepoint must
    /// be in a Private Use Area, re-registering a codepoint replaces the
    /// existing entry and moves it to the newest position, and registering
    /// beyond the maximum entry count evicts the oldest entry.
    pub fn register(&mut self, cp: u32, entry: Entry) -> Result<(), RegisterError> {
        // Validate codepoint according to spec.
        if !is_private_use(cp) {
            return Err(RegisterError::OutOfNamespace);
        }

        if let Some(index) = self.position(cp) {
            // Found an existing entry. Remove it so that this is now the most
            // recent (at the end). This is O(N) but N is usually small and max
            // N is bounded by the spec.
            self.entries.remove(index);
            self.entries.push((cp, entry));
            return Ok(());
        }

        // Preserve insertion order so always immediately insert.
        self.entries.push((cp, entry));

        // Fast, typical path: we fit within the glossary, just return.
        if self.entries.len() <= MAX_ENTRIES {
            return Ok(());
        }

        // Slow path: we need to evict.
        self.entries.remove(0);
        Ok(())
    }

    /// Delete a single entry from the glossary.
    ///
    /// If the entry doesn't exist, this does nothing and is safe.
    pub fn delete(&mut self, cp: u32) -> Result<(), ClearError> {
        if !is_private_use(cp) {
            return Err(ClearError::OutOfNamespace);
        }
        if let Some(index) = self.position(cp) {
            self.entries.remove(index);
        }
        Ok(())
    }

    /// Clear all entries from the glossary and free up any underlying storage.
    pub fn clear_and_free(&mut self) {
        self.entries = Vec::new();
    }

    /// Returns true if the codepoint is covered by the glossary.
    pub fn contains(&self, cp: u32) -> bool {
        self.position(cp).is_some()
    }

    /// Return the number of registered entries.
    pub const fn len(&self) -> usize {
        self.entries.len()
    }

    /// Return true if the glossary has no registered entries.
    pub const fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Return the registered entries in FIFO order.
    pub fn entries(&self) -> &[(u32, Entry)] {
        &self.entries
    }

    fn position(&self, cp: u32) -> Option<usize> {
        self.entries
            .iter()
            .position(|(entry_cp, _)| *entry_cp == cp)
    }
}

/// A single glyph registration entry.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    /// The glyph itself. The enum only has glyf right now but will eventually
    /// expand to support COLR and maybe other formats. These are stored as raw
    /// outlines; rasterization is delayed to renderers. The outlines have been
    /// validated.
    pub glyph: Glyph,

    /// Authored metrics for the glyph's design coordinate space.
    pub design: DesignMetrics,

    /// Unicode cell width requested by the registration.
    pub width: Width,

    /// Normalized scale, alignment, and padding behavior for rasterization.
    pub constraint: Constraint,
}

/// Stored glyph payload variants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Glyph {
    /// A TrueType simple glyph outline.
    Glyf(Outline),
}

impl Entry {
    /// Initialize a glossary entry from a register request.
    ///
    /// This validates the request fields needed to construct the entry,
    /// decodes the base64 glyph payload, and stores the decoded outline. The
    /// returned entry owns decoded glyph memory.
    pub fn new(req: &Register) -> Result<Self, InitError> {
        // Validate format.
        let fmt = req.fmt().ok_or(InitError::InvalidOptions)?;
        let design = DesignMetrics {
            units_per_em: req.upm().ok_or(InitError::InvalidOptions)?,
            advance_width: req.advance_width().ok_or(InitError::InvalidOptions)?,
            line_height: req.line_height().ok_or(InitError::InvalidOptions)?,
        };
        if design.units_per_em == 0 || design.advance_width == 0 || design.line_height == 0 {
            return Err(InitError::InvalidOptions);
        }
        let width = req.width().ok_or(InitError::InvalidOptions)?;

        // Get our constraints.
        let constraint = constraint_from_register(req)?;

        // Decode the payload into some usable glyph format for future
        // rasterization.
        let glyph = match fmt {
            Format::Glyf => Glyph::Glyf(req.decode_glyf_payload(MAX_GLYF_ALLOCATION)?),
            Format::Colrv0 | Format::Colrv1 => {
                return Err(InitError::UnsupportedFormat);
            }
        };

        Ok(Self {
            glyph,
            design,
            width,
            constraint,
        })
    }
}

/// Return the renderer constraint for a register request.
///
/// Glyph Protocol §8.5 defines sizing, alignment, and padding in terms of the
/// authored extent and render span. This function is the single normalization
/// point for how protocol sizing choices map to the renderer-neutral
/// constraint stored here.
fn constraint_from_register(req: &Register) -> Result<Constraint, InitError> {
    // Register.get applies the Glyph Protocol §6.1 defaults when options are
    // omitted: size=height, align=center,center, and pad=0,0,0,0.
    let size = req.size().ok_or(InitError::InvalidOptions)?;
    let alignment = req.align().ok_or(InitError::InvalidOptions)?;
    let pad = req.pad().ok_or(InitError::InvalidOptions)?;

    Ok(Constraint {
        size: match size {
            // The rasterizer's base transform already maps the design em to
            // the cell height. That is the closest existing behavior to the
            // protocol's default height-driven mode.
            Size::Height => ConstraintSize::None,
            // There is no width-driven, aspect-preserving constraint mode
            // today. Leave the base transform intact rather than forcing a
            // fit/contain policy that would unexpectedly prevent overflow.
            Size::Advance => ConstraintSize::None,
            // Constraint::Cover currently scales preserving aspect ratio to
            // the available bounds, which is the best existing match for the
            // protocol's contain mode.
            Size::Contain => ConstraintSize::Cover,
            // There is no true protocol-cover equivalent that chooses the
            // larger axis scale, so use the nearest named renderer policy.
            Size::Cover => ConstraintSize::Cover,
            Size::Stretch => ConstraintSize::Stretch,
        },
        align_horizontal: match alignment.horizontal {
            Horizontal::Start => ConstraintAlign::Start,
            Horizontal::Center => ConstraintAlign::Center,
            Horizontal::End => ConstraintAlign::End,
        },
        align_vertical: match alignment.vertical {
            Vertical::Start => ConstraintAlign::Start,
            Vertical::Center => ConstraintAlign::Center,
            Vertical::End => ConstraintAlign::End,
            // The current constraint API has no baseline alignment mode.
            // Start is the closest stable default because the glyf
            // rasterizer's coordinate model already treats y=0 as the
            // baseline/bottom before constraints are applied.
            Vertical::Baseline => ConstraintAlign::Start,
        },
        pad_top: pad.top,
        pad_right: pad.right,
        pad_bottom: pad.bottom,
        pad_left: pad.left,
    })
}

/// Return true if `cp` is in one of the Unicode Private Use Areas.
fn is_private_use(cp: u32) -> bool {
    (0xE000..=0xF8FF).contains(&cp)
        || (0xF0000..=0xFFFFD).contains(&cp)
        || (0x100000..=0x10FFFD).contains(&cp)
}

#[cfg(test)]
mod tests {
    use super::super::request::Request;
    use super::*;

    // Base64-encoded glyf payload from the "glyf: decode triangle" test in
    // font/opentype/glyf.zig. This is a real simple-glyph record with one
    // contour and three on-curve points.
    const TEST_TRIANGLE_GLYF_PAYLOAD: &str = "AAEAZABkA4QDhAACAAABAQEB9P5wAyADhPzgAAA=";

    fn test_parse_register(data: &str) -> Register {
        match Request::parse(data.as_bytes().to_vec()).unwrap() {
            Request::Register(register) => register,
            other => panic!("expected register request, got {other:?}"),
        }
    }

    fn test_register_req(cp: u32) -> Register {
        let data = format!(
            "r;cp={cp:x};upm=2048;aw=1024;lh=1536;width=2;size=stretch;align=end,start;pad=0.1,0.2,0.3,0.4;{TEST_TRIANGLE_GLYF_PAYLOAD}"
        );
        test_parse_register(&data)
    }

    fn test_register_entry(cp: u32) -> Entry {
        Entry::new(&test_register_req(cp)).unwrap()
    }

    fn base64_encode(data: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

        let mut result = String::new();
        for chunk in data.chunks(3) {
            let b0 = chunk[0];
            let b1 = chunk.get(1).copied().unwrap_or(0);
            let b2 = chunk.get(2).copied().unwrap_or(0);

            result.push(TABLE[usize::from(b0 >> 2)] as char);
            result.push(TABLE[usize::from((b0 & 0x03) << 4 | b1 >> 4)] as char);
            if chunk.len() > 1 {
                result.push(TABLE[usize::from((b1 & 0x0f) << 2 | b2 >> 6)] as char);
            } else {
                result.push('=');
            }
            if chunk.len() > 2 {
                result.push(TABLE[usize::from(b2 & 0x3f)] as char);
            } else {
                result.push('=');
            }
        }
        result
    }

    fn test_repeated_point_register_req(end_points: &[u16]) -> Register {
        assert!(!end_points.is_empty());

        let mut decoded: Vec<u8> = Vec::new();

        // Simple glyph header with zero bounds.
        let contour_count = end_points.len() as u16;
        decoded.extend_from_slice(&contour_count.to_be_bytes());
        decoded.extend_from_slice(&[0; 8]);
        for end_point in end_points {
            decoded.extend_from_slice(&end_point.to_be_bytes());
        }
        decoded.extend_from_slice(&[0, 0]); // No instructions.

        // Maximum-length runs describe on-curve, zero-delta points compactly.
        let mut remaining = usize::from(*end_points.last().unwrap()) + 1;
        while remaining > 0 {
            let run = remaining.min(256);
            if run == 1 {
                decoded.push(0x31);
            } else {
                decoded.push(0x39);
                decoded.push((run - 1) as u8);
            }
            remaining -= run;
        }

        let encoded = base64_encode(&decoded);
        test_parse_register(&format!("r;cp=e000;{encoded}"))
    }

    #[test]
    fn entry_init_decodes_glyf_payload_and_applies_register_fields() {
        let req = test_register_req(0xE000);
        let entry = Entry::new(&req).unwrap();

        assert_eq!(2048, entry.design.units_per_em);
        assert_eq!(1024, entry.design.advance_width);
        assert_eq!(1536, entry.design.line_height);
        assert_eq!(Width::Wide, entry.width);
        assert_eq!(ConstraintSize::Stretch, entry.constraint.size);
        assert_eq!(ConstraintAlign::End, entry.constraint.align_horizontal);
        assert_eq!(ConstraintAlign::Start, entry.constraint.align_vertical);
        assert_eq!(0.1, entry.constraint.pad_top);
        assert_eq!(0.2, entry.constraint.pad_right);
        assert_eq!(0.3, entry.constraint.pad_bottom);
        assert_eq!(0.4, entry.constraint.pad_left);

        let Glyph::Glyf(outline) = &entry.glyph;
        assert_eq!(3, outline.points.len());
        assert_eq!(1, outline.contours.len());
    }

    #[test]
    fn entry_init_rejects_invalid_register_payload() {
        let req = test_parse_register("r;cp=e000;%%%not-base64%%%");
        assert_eq!(
            Err(InitError::Decode(DecodeError::MalformedPayload)),
            Entry::new(&req)
        );
    }

    #[test]
    fn entry_init_rejects_glyf_allocation_over_limit() {
        // 5,462 points require a 65,544-byte points allocation.
        let req = test_repeated_point_register_req(&[5461]);
        assert_eq!(
            Err(InitError::Decode(DecodeError::PayloadTooLarge)),
            Entry::new(&req)
        );
    }

    #[test]
    fn entry_init_accepts_largest_glyf_points_allocation_under_limit() {
        // 5,461 points require a 65,532-byte points allocation.
        let req = test_repeated_point_register_req(&[0, 5460]);
        let entry = Entry::new(&req).unwrap();
        let Glyph::Glyf(outline) = &entry.glyph;
        assert_eq!(5461, outline.points.len());
        assert_eq!(2, outline.contours.len());
    }

    #[test]
    fn glossary_register_overwrites_and_moves_entry_to_newest_position() {
        let mut glossary = Glossary::new();

        glossary
            .register(0xE000, test_register_entry(0xE000))
            .unwrap();
        glossary
            .register(0xE001, test_register_entry(0xE001))
            .unwrap();
        glossary
            .register(0xE000, test_register_entry(0xE000))
            .unwrap();

        assert_eq!(2, glossary.len());
        assert_eq!(0xE001, glossary.entries()[0].0);
        assert_eq!(0xE000, glossary.entries()[1].0);
    }

    #[test]
    fn glossary_register_evicts_oldest_entry() {
        let mut glossary = Glossary::new();

        for i in 0..MAX_ENTRIES + 1 {
            let cp = 0xE000 + i as u32;
            glossary.register(cp, test_register_entry(cp)).unwrap();
        }

        assert_eq!(MAX_ENTRIES, glossary.len());
        assert!(!glossary.contains(0xE000));
        assert!(glossary.contains(0xE001));
        assert!(glossary.contains(0xE000 + MAX_ENTRIES as u32));
    }

    #[test]
    fn glossary_register_rejects_non_pua_codepoint() {
        let mut glossary = Glossary::new();
        let entry = test_register_entry(0xE000);
        assert_eq!(
            Err(RegisterError::OutOfNamespace),
            glossary.register(u32::from(b'A'), entry)
        );
    }

    #[test]
    fn glossary_delete_removes_one_pua_slot_and_ignores_empty_pua_slot() {
        let mut glossary = Glossary::new();
        glossary
            .register(0xE000, test_register_entry(0xE000))
            .unwrap();
        glossary
            .register(0xE001, test_register_entry(0xE001))
            .unwrap();

        glossary.delete(0xE000).unwrap();
        assert_eq!(1, glossary.len());
        assert!(!glossary.contains(0xE000));
        assert!(glossary.contains(0xE001));

        glossary.delete(0xE000).unwrap();
        assert_eq!(1, glossary.len());
        assert!(glossary.contains(0xE001));
    }

    #[test]
    fn glossary_delete_rejects_non_pua_codepoint() {
        let mut glossary = Glossary::new();
        glossary
            .register(0xE000, test_register_entry(0xE000))
            .unwrap();

        assert_eq!(
            Err(ClearError::OutOfNamespace),
            glossary.delete(u32::from(b'A'))
        );
        assert_eq!(1, glossary.len());
        assert!(glossary.contains(0xE000));
    }

    #[test]
    fn glossary_clear_and_free_removes_all_slots_and_remains_reusable() {
        let mut glossary = Glossary::new();
        glossary
            .register(0xE000, test_register_entry(0xE000))
            .unwrap();
        glossary
            .register(0xE001, test_register_entry(0xE001))
            .unwrap();

        glossary.clear_and_free();
        assert_eq!(0, glossary.len());
        assert!(!glossary.contains(0xE000));
        assert!(!glossary.contains(0xE001));

        glossary
            .register(0xE002, test_register_entry(0xE002))
            .unwrap();
        assert_eq!(1, glossary.len());
        assert!(glossary.contains(0xE002));
    }

    #[test]
    fn glossary_contains_reports_registered_slots() {
        let mut glossary = Glossary::new();
        assert!(!glossary.contains(0xE000));

        glossary
            .register(0xE000, test_register_entry(0xE000))
            .unwrap();
        assert!(glossary.contains(0xE000));
        assert!(!glossary.contains(0xE001));
    }
}
