//! Minimal OpenType `glyf` simple-glyph decoder used by the Glyph Protocol.
//!
//! This is a port of the subset of `src/font/opentype/glyf.zig` that the glyph
//! protocol needs. Composite glyphs and hinting instructions are rejected, and
//! coordinate data is decoded into an owned [`Outline`].
//!
//! References:
//! - <https://learn.microsoft.com/en-us/typography/opentype/spec/glyf>
//! - <https://learn.microsoft.com/en-us/typography/opentype/spec/glyf#simple-glyph-description>

use std::mem::size_of;

/// The number of bytes in an OpenType glyph header.
const HEADER_SIZE: usize = 10;

/// Errors that can occur while decoding a simple glyph.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeError {
    /// A read went past the end of the glyph data.
    EndOfStream,

    /// The reader failed for a reason other than end-of-stream.
    ///
    /// The in-memory reader only produces [`DecodeError::EndOfStream`], but
    /// this mirrors the upstream decoder error set.
    #[allow(dead_code)]
    ReadFailed,

    /// The elements of the end points array must strictly monotonically
    /// increase; the provided entry violated that.
    EndPointsOutOfOrder,

    /// This entry defines points past the index determined by the final
    /// element of the `endPtsOfContours` array.
    TooManyPoints,

    /// Coordinate delta accumulation overflowed.
    CoordinateOverflow,

    /// The entry is a composite glyph, which the protocol forbids.
    CompositeNotSupported,

    /// The entry contains hinting instructions, which the protocol forbids.
    InstructionsNotSupported,

    /// A decoder allocation would exceed the configured per-allocation limit.
    AllocationLimitExceeded,
}

/// A single decoded point in a simple glyph contour.
///
/// `repr(C)` keeps the layout stable at 12 bytes. The glyph protocol limits
/// individual decoder allocations to 64 KiB, and up to 5,461 points fit in that
/// limit (5,461 * 12 = 65,532 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct Point {
    pub x: i32,
    pub y: i32,
    pub on_curve: bool,
}

/// A decoded glyph outline.
///
/// `contours` is the list of end point indices and `points` owns all points.
/// Contour points are stored sequentially, so a contour is
/// `points[prev_end + 1 ..= this_end]`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Outline {
    /// List of contour end points (inclusive point indices).
    pub contours: Vec<u16>,

    /// The backing storage of all points in the outline.
    pub points: Vec<Point>,
}

impl Outline {
    /// Return an outline with no contours or points.
    pub fn empty() -> Self {
        Self::default()
    }

    /// Return the point slice for the contour at `index`.
    ///
    /// The returned slice references `points` and is invalidated when this
    /// outline is deinitialized.
    pub fn contour(&self, index: usize) -> &[Point] {
        let start = if index == 0 {
            0
        } else {
            usize::from(self.contours[index - 1]) + 1
        };
        let end = usize::from(self.contours[index]) + 1;
        &self.points[start..end]
    }
}

/// A `glyf` entry borrowing the raw glyph bytes.
///
/// `Entry::new` DOES NOT COPY the data, it only stores a reference to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry<'a> {
    /// Number of contours. Negative values identify composite glyphs.
    pub number_of_contours: i16,

    /// The glyph data immediately after the header.
    data: &'a [u8],
}

impl<'a> Entry<'a> {
    /// Initialize an entry from the provided data.
    ///
    /// This only reads the fixed-size header; the data is borrowed from
    /// `data` for the lifetime of the entry.
    pub fn new(data: &'a [u8]) -> Result<Self, DecodeError> {
        if data.len() < HEADER_SIZE {
            return Err(DecodeError::EndOfStream);
        }

        let number_of_contours = i16::from_be_bytes([data[0], data[1]]);
        Ok(Self {
            number_of_contours,
            data: &data[HEADER_SIZE..],
        })
    }

    /// Decode this simple glyph entry into an owned outline.
    ///
    /// `max_allocation_bytes` limits each individual allocation made by the
    /// decoder, matching the per-allocation limit used by the glyph protocol.
    pub fn decode(&self, max_allocation_bytes: usize) -> Result<Outline, DecodeError> {
        // We only support simple glyphs.
        if self.number_of_contours < 0 {
            return Err(DecodeError::CompositeNotSupported);
        }

        let num_contours = self.number_of_contours as usize;
        let mut reader = Reader::new(self.data);

        // A zero-contour glyph may be header-only.
        if num_contours == 0 && self.data.len() < 2 {
            return Ok(Outline::empty());
        }

        // Allocate our contour end points.
        let contours_bytes = num_contours
            .checked_mul(size_of::<u16>())
            .ok_or(DecodeError::AllocationLimitExceeded)?;
        check_allocation(contours_bytes, max_allocation_bytes)?;
        let mut end_points = Vec::with_capacity(num_contours);

        // If we have no contours, then the only possible remaining field is
        // instructionLength. Instructions are not supported.
        if num_contours == 0 {
            let instructions_length = reader.u16()?;
            if instructions_length > 0 {
                return Err(DecodeError::InstructionsNotSupported);
            }
            return Ok(Outline {
                points: Vec::new(),
                contours: end_points,
            });
        }

        // The number of points is determined by the final end point entry since
        // the entries have to be monotonic (something we verify below).
        let mut prev_end_point: i32 = -1;
        for _ in 0..num_contours {
            let index = reader.u16()?;
            if i32::from(index) <= prev_end_point {
                return Err(DecodeError::EndPointsOutOfOrder);
            }
            prev_end_point = i32::from(index);
            end_points.push(index);
        }

        // The final point tells us our point count, since endpoints are stored
        // as inclusive point indices.
        let point_count = usize::from(*end_points.last().unwrap()) + 1;

        // Instructions are not supported.
        let instructions_length = reader.u16()?;
        if instructions_length > 0 {
            return Err(DecodeError::InstructionsNotSupported);
        }

        // Allocate our points right away even though the next entries are
        // flags. We want to do this so the dominant allocation is checked
        // before any extensive parsing work.
        let points_bytes = point_count
            .checked_mul(size_of::<Point>())
            .ok_or(DecodeError::AllocationLimitExceeded)?;
        check_allocation(points_bytes, max_allocation_bytes)?;
        let mut points = vec![
            Point {
                x: 0,
                y: 0,
                on_curve: false,
            };
            point_count
        ];

        // All the flags are separate from the points, so we save them for the
        // coordinate passes.
        check_allocation(point_count, max_allocation_bytes)?;
        let mut flags = vec![0u8; point_count];
        {
            let mut point_i = 0;
            while point_i < point_count {
                let flag = reader.u8()?;
                flags[point_i] = flag;
                point_i += 1;

                // 0x08 REPEAT_FLAG: the next byte specifies the number of
                // additional times this flag byte is repeated in the logical
                // flags array.
                if flag & 0x08 != 0 {
                    let repeat_count = usize::from(reader.u8()?);
                    if point_i + repeat_count > point_count {
                        return Err(DecodeError::TooManyPoints);
                    }

                    for _ in 0..repeat_count {
                        flags[point_i] = flag;
                        point_i += 1;
                    }
                }
            }
        }

        // Go through x coordinate deltas.
        let mut x: i32 = 0;
        for (flag, point) in flags.iter().zip(points.iter_mut()) {
            let x_short = flag & 0x02 != 0;
            let x_repeat_or_sign = flag & 0x10 != 0;
            let dx: i32 = if x_short {
                let value = i32::from(reader.u8()?);
                if x_repeat_or_sign { value } else { -value }
            } else if !x_repeat_or_sign {
                i32::from(reader.i16()?)
            } else {
                0
            };

            x = x.checked_add(dx).ok_or(DecodeError::CoordinateOverflow)?;
            point.x = x;
        }

        // Go through y coordinate deltas.
        let mut y: i32 = 0;
        for (flag, point) in flags.iter().zip(points.iter_mut()) {
            let y_short = flag & 0x04 != 0;
            let y_repeat_or_sign = flag & 0x20 != 0;
            let dy: i32 = if y_short {
                let value = i32::from(reader.u8()?);
                if y_repeat_or_sign { value } else { -value }
            } else if !y_repeat_or_sign {
                i32::from(reader.i16()?)
            } else {
                0
            };

            y = y.checked_add(dy).ok_or(DecodeError::CoordinateOverflow)?;
            point.y = y;
            point.on_curve = flag & 0x01 != 0;
        }

        Ok(Outline {
            points,
            contours: end_points,
        })
    }
}

const fn check_allocation(size: usize, limit: usize) -> Result<(), DecodeError> {
    if size > limit {
        return Err(DecodeError::AllocationLimitExceeded);
    }
    Ok(())
}

/// A bounds-checked big-endian reader over glyph data.
struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    const fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn u8(&mut self) -> Result<u8, DecodeError> {
        let byte = *self.data.get(self.pos).ok_or(DecodeError::EndOfStream)?;
        self.pos += 1;
        Ok(byte)
    }

    fn u16(&mut self) -> Result<u16, DecodeError> {
        let end = self.pos.checked_add(2).ok_or(DecodeError::EndOfStream)?;
        let bytes = self
            .data
            .get(self.pos..end)
            .ok_or(DecodeError::EndOfStream)?;
        self.pos = end;
        Ok(u16::from_be_bytes([bytes[0], bytes[1]]))
    }

    fn i16(&mut self) -> Result<i16, DecodeError> {
        let end = self.pos.checked_add(2).ok_or(DecodeError::EndOfStream)?;
        let bytes = self
            .data
            .get(self.pos..end)
            .ok_or(DecodeError::EndOfStream)?;
        self.pos = end;
        Ok(i16::from_be_bytes([bytes[0], bytes[1]]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(number_of_contours: i16) -> Vec<u8> {
        let mut data = Vec::new();
        data.extend_from_slice(&number_of_contours.to_be_bytes());
        data.extend_from_slice(&[0; 8]);
        data
    }

    #[test]
    fn header_only_zero_contour_glyph_is_empty() {
        let data = header(0);
        let entry = Entry::new(&data).unwrap();
        let outline = entry.decode(64 * 1024).unwrap();
        assert!(outline.points.is_empty());
        assert!(outline.contours.is_empty());
    }

    #[test]
    fn composite_glyphs_are_rejected() {
        let data = header(-1);
        let entry = Entry::new(&data).unwrap();
        assert_eq!(
            Err(DecodeError::CompositeNotSupported),
            entry.decode(64 * 1024)
        );
    }

    #[test]
    fn instructions_are_rejected() {
        let mut data = header(0);
        data.extend_from_slice(&[0, 1]); // instructionLength = 1
        let entry = Entry::new(&data).unwrap();
        assert_eq!(
            Err(DecodeError::InstructionsNotSupported),
            entry.decode(64 * 1024)
        );
    }

    #[test]
    fn truncated_headers_are_rejected() {
        assert_eq!(Err(DecodeError::EndOfStream), Entry::new(&[0; 9]));
    }

    #[test]
    fn point_allocation_limit_is_enforced() {
        // One contour ending at point index 1 => two points (24 bytes).
        let mut data = header(1);
        data.extend_from_slice(&[0, 1]); // endPtsOfContours[0] = 1
        data.extend_from_slice(&[0, 0]); // instructionLength = 0

        let entry = Entry::new(&data).unwrap();
        assert_eq!(Err(DecodeError::AllocationLimitExceeded), entry.decode(23));
    }

    #[test]
    fn end_points_must_increase() {
        let mut data = header(2);
        data.extend_from_slice(&[0, 5]);
        data.extend_from_slice(&[0, 5]);
        data.extend_from_slice(&[0, 0]);

        let entry = Entry::new(&data).unwrap();
        assert_eq!(
            Err(DecodeError::EndPointsOutOfOrder),
            entry.decode(64 * 1024)
        );
    }
}
