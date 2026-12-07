//! Terminal colors, palettes, and color parsing.
//!
//! This is a port of `src/terminal/color.zig`.
//!
//! # Divergence from Ghostty
//!
//! `RGB` is a `#[repr(C)]` three-byte struct rather than Zig's packed
//! `u24`-backed struct. The color values are identical and the type is not
//! stored in a terminal page, so the compressed page representation is
//! unaffected.
//!
//! [`DynamicPalette`] owns its custom default palette with a [`Cow`] instead
//! of a raw allocator pointer. The behavior is the same, but allocation
//! failure is no longer observable because Rust's allocator aborts or panics
//! instead of returning an error.

use std::borrow::Cow;

use super::fraction;
use super::x11_color;

/// A 24-bit RGB color.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct RGB {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl RGB {
    /// Create an RGB color.
    pub const fn new(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b }
    }

    /// Return the color as a packed `0xRRGGBB` value.
    pub const fn to_u32(self) -> u32 {
        (self.r as u32) << 16 | (self.g as u32) << 8 | self.b as u32
    }

    /// Build a color from a packed `0xRRGGBB` value.
    pub const fn from_u32(value: u32) -> Self {
        Self {
            r: (value >> 16) as u8,
            g: (value >> 8) as u8,
            b: value as u8,
        }
    }

    /// Encode in the `rgb:RR/GG/BB` XParseColor form.
    pub fn encode_rgb8(&self, out: &mut String) -> std::fmt::Result {
        use std::fmt::Write;
        write!(out, "rgb:{:02x}/{:02x}/{:02x}", self.r, self.g, self.b)
    }

    /// Encode in the 16-bit-per-channel `rgb:RRRR/GGGG/BBBB` form.
    pub fn encode_rgb16(&self, out: &mut String) -> std::fmt::Result {
        use std::fmt::Write;
        write!(
            out,
            "rgb:{:04x}/{:04x}/{:04x}",
            u16::from(self.r) * 257,
            u16::from(self.g) * 257,
            u16::from(self.b) * 257,
        )
    }

    /// Calculate the WCAG contrast ratio between two colors.
    ///
    /// The result is between 1 (lowest contrast) and 21 (highest).
    pub fn contrast(self, other: Self) -> f64 {
        let self_lum = self.luminance();
        let other_lum = other.luminance();
        let (lighter, darker) = if self_lum > other_lum {
            (self_lum, other_lum)
        } else {
            (other_lum, self_lum)
        };

        (lighter + 0.05) / (darker + 0.05)
    }

    /// Calculate relative luminance using the W3C formula.
    ///
    /// The result is normalized between 0 (black) and 1 (white).
    pub fn luminance(self) -> f64 {
        0.0722f64.mul_add(
            component_luminance(self.b),
            0.7152f64.mul_add(
                component_luminance(self.g),
                0.2126 * component_luminance(self.r),
            ),
        )
    }

    /// Calculate "perceived luminance", which is better for deciding whether
    /// a color is light or dark.
    pub fn perceived_luminance(self) -> f64 {
        0.114f64.mul_add(
            f64::from(self.b) / 255.0,
            0.587f64.mul_add(
                f64::from(self.g) / 255.0,
                0.299 * (f64::from(self.r) / 255.0),
            ),
        )
    }

    /// Parse a color specification.
    ///
    /// Leading and trailing spaces and tabs are ignored. Accepted forms:
    ///
    /// 1. `rgb:<red>/<green>/<blue>` where each component is 1 to 4 hex digits.
    /// 2. `rgbi:<red>/<green>/<blue>` where each component is a float in
    ///    `[0, 1]`.
    /// 3. `#rgb`, `#rrggbb`, `#rrrgggbbb`, `#rrrrggggbbbb`, and the same
    ///    without a leading `#`.
    /// 4. X11 color names.
    pub fn parse(value: &str) -> Result<Self, ParseError> {
        let input = value.trim_matches([' ', '\t']);
        if input.is_empty() {
            return Err(ParseError::InvalidFormat);
        }

        let bytes = input.as_bytes();

        if bytes[0] == b'#' {
            return match bytes.len() {
                4 => Ok(Self {
                    r: from_hex(&bytes[1..2])?,
                    g: from_hex(&bytes[2..3])?,
                    b: from_hex(&bytes[3..4])?,
                }),
                7 => Ok(Self {
                    r: from_hex(&bytes[1..3])?,
                    g: from_hex(&bytes[3..5])?,
                    b: from_hex(&bytes[5..7])?,
                }),
                10 => Ok(Self {
                    r: from_hex(&bytes[1..4])?,
                    g: from_hex(&bytes[4..7])?,
                    b: from_hex(&bytes[7..10])?,
                }),
                13 => Ok(Self {
                    r: from_hex(&bytes[1..5])?,
                    g: from_hex(&bytes[5..9])?,
                    b: from_hex(&bytes[9..13])?,
                }),
                _ => Err(ParseError::InvalidFormat),
            };
        }

        // Check for X11 named colors. Whitespace around the edges was
        // already trimmed above.
        if let Some(rgb) = x11_color::get(input) {
            return Ok(rgb);
        }

        match bytes.len() {
            3 => {
                return Ok(Self {
                    r: from_hex(&bytes[0..1])?,
                    g: from_hex(&bytes[1..2])?,
                    b: from_hex(&bytes[2..3])?,
                });
            }
            6 => {
                return Ok(Self {
                    r: from_hex(&bytes[0..2])?,
                    g: from_hex(&bytes[2..4])?,
                    b: from_hex(&bytes[4..6])?,
                });
            }
            _ => {}
        }

        if bytes.len() < b"rgb:a/a/a".len() || &bytes[0..3] != b"rgb" {
            return Err(ParseError::InvalidFormat);
        }

        let mut i = 3;

        let use_intensity = if bytes[i] == b'i' {
            i += 1;
            true
        } else {
            false
        };

        if bytes[i] != b':' {
            return Err(ParseError::InvalidFormat);
        }

        i += 1;

        let r = {
            let end = find_slash(bytes, i).ok_or(ParseError::InvalidFormat)?;
            let slice = &bytes[i..end];
            i += slice.len() + 1;

            if use_intensity {
                from_intensity(slice)?
            } else {
                from_hex(slice)?
            }
        };

        let g = {
            let end = find_slash(bytes, i).ok_or(ParseError::InvalidFormat)?;
            let slice = &bytes[i..end];
            i += slice.len() + 1;

            if use_intensity {
                from_intensity(slice)?
            } else {
                from_hex(slice)?
            }
        };

        let b = if use_intensity {
            from_intensity(&bytes[i..])?
        } else {
            from_hex(&bytes[i..])?
        };

        Ok(Self { r, g, b })
    }
}

/// Errors parsing a color.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseError {
    InvalidFormat,
}

fn component_luminance(c: u8) -> f64 {
    let normalized = f64::from(c) / 255.0;
    if normalized <= 0.03928 {
        return normalized / 12.92;
    }
    ((normalized + 0.055) / 1.055).powf(2.4)
}

const fn hex_digit(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

fn find_slash(bytes: &[u8], from: usize) -> Option<usize> {
    bytes[from..]
        .iter()
        .position(|&c| c == b'/')
        .map(|p| from + p)
}

/// Parse a color from a floating point intensity value.
fn from_intensity(value: &[u8]) -> Result<u8, ParseError> {
    let i = fraction::parse(value).ok_or(ParseError::InvalidFormat)?;
    Ok((i * f64::from(u8::MAX)) as u8)
}

/// Parse a color from 1 to 4 hexadecimal digits.
///
/// The digits represent the value scaled in 4, 8, 12, or 16 bits.
fn from_hex(value: &[u8]) -> Result<u8, ParseError> {
    if value.is_empty() || value.len() > 4 {
        return Err(ParseError::InvalidFormat);
    }

    let mut color: u16 = 0;
    for &c in value {
        let digit = hex_digit(c).ok_or(ParseError::InvalidFormat)?;
        color = color * 16 + u16::from(digit);
    }

    let divisor: usize = match value.len() {
        1 => 0xF,
        2 => 0xFF,
        3 => 0xFFF,
        4 => 0xFFFF,
        _ => unreachable!(),
    };

    Ok((usize::from(color) * usize::from(u8::MAX) / divisor) as u8)
}

/// The default 256-color palette.
pub type Palette = [RGB; 256];

/// The default colors of the named 8/16 palette entries.
pub const NAME_DEFAULTS: [RGB; 16] = [
    RGB::new(0x1D, 0x1F, 0x21), // black
    RGB::new(0xCC, 0x66, 0x66), // red
    RGB::new(0xB5, 0xBD, 0x68), // green
    RGB::new(0xF0, 0xC6, 0x74), // yellow
    RGB::new(0x81, 0xA2, 0xBE), // blue
    RGB::new(0xB2, 0x94, 0xBB), // magenta
    RGB::new(0x8A, 0xBE, 0xB7), // cyan
    RGB::new(0xC5, 0xC8, 0xC6), // white
    RGB::new(0x66, 0x66, 0x66), // bright black
    RGB::new(0xD5, 0x4E, 0x53), // bright red
    RGB::new(0xB9, 0xCA, 0x4A), // bright green
    RGB::new(0xE7, 0xC5, 0x47), // bright yellow
    RGB::new(0x7A, 0xA6, 0xDA), // bright blue
    RGB::new(0xC3, 0x97, 0xD8), // bright magenta
    RGB::new(0x70, 0xC0, 0xB1), // bright cyan
    RGB::new(0xEA, 0xEA, 0xEA), // bright white
];

/// The default palette.
pub const DEFAULT: Palette = default_palette();

const fn default_palette() -> Palette {
    let mut result = [RGB::new(0, 0, 0); 256];

    // Named values.
    let mut i = 0;
    while i < 16 {
        result[i] = NAME_DEFAULTS[i];
        i += 1;
    }

    // Cube.
    let mut r = 0;
    while r < 6 {
        let mut g = 0;
        while g < 6 {
            let mut b = 0;
            while b < 6 {
                result[i] = RGB::new(
                    if r == 0 { 0 } else { (r * 40 + 55) as u8 },
                    if g == 0 { 0 } else { (g * 40 + 55) as u8 },
                    if b == 0 { 0 } else { (b * 40 + 55) as u8 },
                );
                i += 1;
                b += 1;
            }
            g += 1;
        }
        r += 1;
    }

    // Gray ramp.
    while i < 256 {
        let value = ((i - 232) * 10 + 8) as u8;
        result[i] = RGB::new(value, value, value);
        i += 1;
    }

    result
}

/// A parsed palette entry from the config `N=COLOR` syntax.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PaletteEntry {
    pub index: u8,
    pub color: RGB,
}

/// Errors parsing a palette entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaletteEntryError {
    InvalidFormat,
    Overflow,
}

/// Parse a palette entry in the config syntax `N=COLOR`, where `N` is a
/// palette index 0-255 (decimal, or `0x`/`0o`/`0b` prefixed) and `COLOR` is
/// anything [`RGB::parse`] accepts. Spaces and tabs around `N` are ignored.
pub fn parse_palette_entry(value: &str) -> Result<PaletteEntry, PaletteEntryError> {
    let eql_idx = value.find('=').ok_or(PaletteEntryError::InvalidFormat)?;

    let index = parse_int_base0(value[..eql_idx].trim_matches([' ', '\t']))?;
    let color = RGB::parse(&value[eql_idx + 1..]).map_err(|_| PaletteEntryError::InvalidFormat)?;

    Ok(PaletteEntry { index, color })
}

fn parse_int_base0(value: &str) -> Result<u8, PaletteEntryError> {
    let bytes = value.as_bytes();
    if bytes.is_empty() {
        return Err(PaletteEntryError::InvalidFormat);
    }

    let mut i = 0;
    if bytes[i] == b'+' {
        i += 1;
        if i == bytes.len() {
            return Err(PaletteEntryError::InvalidFormat);
        }
    }

    let (base, start) = if bytes.len() >= i + 2 && bytes[i] == b'0' {
        match bytes[i + 1] {
            b'x' | b'X' => (16u32, i + 2),
            b'o' | b'O' => (8, i + 2),
            b'b' | b'B' => (2, i + 2),
            _ => (10, i),
        }
    } else {
        (10, i)
    };

    let digits = &bytes[start..];
    if digits.is_empty() {
        return Err(PaletteEntryError::InvalidFormat);
    }

    let mut result: u32 = 0;
    for &c in digits {
        let digit = hex_digit(c).ok_or(PaletteEntryError::InvalidFormat)?;
        if u32::from(digit) >= base {
            return Err(PaletteEntryError::InvalidFormat);
        }

        result = result * base + u32::from(digit);
        if result > u32::from(u8::MAX) {
            return Err(PaletteEntryError::Overflow);
        }
    }

    Ok(result as u8)
}

/// C-compatible RGB value with no padding.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RgbC {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

/// C-compatible palette.
pub type PaletteC = [RgbC; 256];

/// Convert a palette to its C representation.
pub fn palette_cval(palette: &Palette) -> PaletteC {
    let mut result = [RgbC::default(); 256];
    palette_cval_slice(palette, &mut result);
    result
}

/// Convert a slice of palette entries to their C representation.
///
/// Both slices must have the same length.
pub fn palette_cval_slice(src: &[RGB], dst: &mut [RgbC]) {
    assert_eq!(src.len(), dst.len());

    for (entry, out) in src.iter().zip(dst.iter_mut()) {
        *out = RgbC {
            r: entry.r,
            g: entry.g,
            b: entry.b,
        };
    }
}

/// Convert a C palette to a palette.
pub fn palette_zval(palette: &PaletteC) -> Palette {
    let mut result = DEFAULT;
    for (dst, src) in result.iter_mut().zip(palette.iter()) {
        *dst = RGB::new(src.r, src.g, src.b);
    }
    result
}

/// A set of palette indexes.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct PaletteMask {
    bits: [u64; 4],
}

impl PaletteMask {
    /// An empty mask.
    pub const EMPTY: Self = Self { bits: [0; 4] };

    /// Set the bit for the given palette index.
    pub const fn set(&mut self, idx: u8) {
        let idx = idx as usize;
        self.bits[idx / 64] |= 1u64 << (idx % 64);
    }

    /// Unset the bit for the given palette index.
    pub const fn unset(&mut self, idx: u8) {
        let idx = idx as usize;
        self.bits[idx / 64] &= !(1u64 << (idx % 64));
    }

    /// Return true if the bit for the given palette index is set.
    pub const fn is_set(&self, idx: u8) -> bool {
        let idx = idx as usize;
        self.bits[idx / 64] & (1u64 << (idx % 64)) != 0
    }

    /// Return the number of set bits.
    pub fn count(&self) -> usize {
        self.bits
            .iter()
            .map(|word| word.count_ones() as usize)
            .sum()
    }

    /// Iterate over the set palette indexes in ascending order.
    pub fn iter(&self) -> impl Iterator<Item = u8> + '_ {
        (0..256u16)
            .filter(move |i| self.is_set(*i as u8))
            .map(|i| i as u8)
    }
}

/// Generate the 256-color palette from the user's base16 theme colors,
/// terminal background, and terminal foreground.
///
/// The 216-color cube (indices 16-231) is built via trilinear interpolation
/// in CIELAB space over the 8 base colors. The 24-step grayscale ramp
/// (indices 232-255) linearly interpolates in CIELAB from the background to
/// the foreground.
///
/// Set bits in `skip` identify user-defined indexes that must not be
/// replaced.
pub fn generate_256_color(
    base: Palette,
    skip: PaletteMask,
    bg: RGB,
    fg: RGB,
    harmonious: bool,
) -> Palette {
    // Convert the background, foreground, and 8 base theme colors into
    // CIELAB space so that all interpolation is perceptually uniform.
    let mut base8_lab: [Lab; 8] = [
        Lab::from_rgb(bg),
        Lab::from_rgb(base[1]),
        Lab::from_rgb(base[2]),
        Lab::from_rgb(base[3]),
        Lab::from_rgb(base[4]),
        Lab::from_rgb(base[5]),
        Lab::from_rgb(base[6]),
        Lab::from_rgb(fg),
    ];

    // For light themes (where the foreground is darker than the background),
    // the cube's dark-to-light orientation is inverted relative to the base
    // color mapping. When `harmonious` is false, swap bg and fg so the cube
    // still runs from black (16) to white (231).
    let is_light_theme = base8_lab[7].l < base8_lab[0].l;
    let invert = is_light_theme && !harmonious;
    if invert {
        base8_lab.swap(0, 7);
    }

    // Start from the base palette so indices 0-15 are preserved as-is.
    let mut result = base;

    // Build the 216-color cube (indices 16-231) via trilinear interpolation
    // in CIELAB.
    let mut idx = 16;
    for ri in 0..6 {
        let tr = ri as f32 / 5.0;
        let c0 = Lab::lerp(tr, base8_lab[0], base8_lab[1]);
        let c1 = Lab::lerp(tr, base8_lab[2], base8_lab[3]);
        let c2 = Lab::lerp(tr, base8_lab[4], base8_lab[5]);
        let c3 = Lab::lerp(tr, base8_lab[6], base8_lab[7]);
        for gi in 0..6 {
            let tg = gi as f32 / 5.0;
            let c4 = Lab::lerp(tg, c0, c1);
            let c5 = Lab::lerp(tg, c2, c3);
            for bi in 0..6 {
                if !skip.is_set(idx as u8) {
                    let c6 = Lab::lerp(bi as f32 / 5.0, c4, c5);
                    result[idx] = c6.to_rgb();
                }

                idx += 1;
            }
        }
    }
    debug_assert_eq!(idx, 232);

    // Build the 24-step grayscale ramp (indices 232-255) by linearly
    // interpolating in CIELAB from background to foreground. The parameter
    // runs from 1/25 to 24/25, excluding the endpoints which are already
    // available in the cube at (0,0,0) and (5,5,5).
    for i in 0..24 {
        let t = (i + 1) as f32 / 25.0;
        if !skip.is_set(idx as u8) {
            let c = Lab::lerp(t, base8_lab[0], base8_lab[7]);
            result[idx] = c.to_rgb();
        }
        idx += 1;
    }
    debug_assert_eq!(idx, 256);

    result
}

/// The CIELAB color space.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Lab {
    l: f32,
    a: f32,
    b: f32,
}

impl Lab {
    /// Convert an sRGB color to CIELAB (D65 illuminant).
    fn from_rgb(rgb: RGB) -> Self {
        // Step 1: Normalize sRGB channels from [0, 255] to [0.0, 1.0].
        let mut r = f32::from(rgb.r) / 255.0;
        let mut g = f32::from(rgb.g) / 255.0;
        let mut b = f32::from(rgb.b) / 255.0;

        // Step 2: Apply the inverse sRGB companding (gamma correction) to
        // convert from sRGB to linear RGB. The sRGB transfer function has
        // two segments: a linear portion for small values and a power curve
        // for the rest.
        r = if r > 0.04045 {
            ((r + 0.055) / 1.055).powf(2.4)
        } else {
            r / 12.92
        };
        g = if g > 0.04045 {
            ((g + 0.055) / 1.055).powf(2.4)
        } else {
            g / 12.92
        };
        b = if b > 0.04045 {
            ((b + 0.055) / 1.055).powf(2.4)
        } else {
            b / 12.92
        };

        // Step 3: Convert linear RGB to CIE XYZ using the sRGB to XYZ
        // transformation matrix (D65 illuminant), normalized by the white
        // point reference values.
        let mut x = f32::mul_add(b, 0.1804375, f32::mul_add(g, 0.3575761, r * 0.4124564)) / 0.95047;
        let mut y = f32::mul_add(b, 0.0721750, f32::mul_add(g, 0.7151522, r * 0.2126729));
        let mut z = f32::mul_add(b, 0.9503041, f32::mul_add(g, 0.119192, r * 0.0193339)) / 1.08883;

        // Step 4: Apply the CIE f(t) nonlinear transform to each XYZ
        // component.
        x = if x > 0.008856 {
            x.cbrt()
        } else {
            7.787f32.mul_add(x, 16.0 / 116.0)
        };
        y = if y > 0.008856 {
            y.cbrt()
        } else {
            7.787f32.mul_add(y, 16.0 / 116.0)
        };
        z = if z > 0.008856 {
            z.cbrt()
        } else {
            7.787f32.mul_add(z, 16.0 / 116.0)
        };

        // Step 5: Compute the final CIELAB values from the transformed XYZ.
        Self {
            l: 116.0f32.mul_add(y, -16.0),
            a: 500.0 * (x - y),
            b: 200.0 * (y - z),
        }
    }

    /// Convert CIELAB back to sRGB.
    fn to_rgb(self) -> RGB {
        // Step 1: Recover the intermediate f(Y), f(X), f(Z) values.
        let y = (self.l + 16.0) / 116.0;
        let x = self.a / 500.0 + y;
        let z = y - self.b / 200.0;

        // Step 2: Apply the inverse CIE f(t) transform to get back to XYZ,
        // scaled by the D65 white point reference values.
        let x3 = x * x * x;
        let y3 = y * y * y;
        let z3 = z * z * z;
        let xf = (if x3 > 0.008856 {
            x3
        } else {
            (x - 16.0 / 116.0) / 7.787
        }) * 0.95047;
        let yf = if y3 > 0.008856 {
            y3
        } else {
            (y - 16.0 / 116.0) / 7.787
        };
        let zf = (if z3 > 0.008856 {
            z3
        } else {
            (z - 16.0 / 116.0) / 7.787
        }) * 1.08883;

        // Step 3: Convert CIE XYZ back to linear RGB.
        let mut r = f32::mul_add(zf, -0.4985314, f32::mul_add(yf, -1.5371385, xf * 3.2404542));
        let mut g = f32::mul_add(zf, 0.0415560, f32::mul_add(yf, 1.8760108, -xf * 0.969266));
        let mut b = f32::mul_add(zf, 1.0572252, f32::mul_add(yf, -0.2040259, xf * 0.0556434));

        // Step 4: Apply sRGB companding (gamma correction).
        r = if r > 0.0031308 {
            1.055f32.mul_add(r.powf(1.0 / 2.4), -0.055)
        } else {
            12.92 * r
        };
        g = if g > 0.0031308 {
            1.055f32.mul_add(g.powf(1.0 / 2.4), -0.055)
        } else {
            12.92 * g
        };
        b = if b > 0.0031308 {
            1.055f32.mul_add(b.powf(1.0 / 2.4), -0.055)
        } else {
            12.92 * b
        };

        // Step 5: Clamp to [0.0, 1.0], scale to [0, 255], and round to the
        // nearest integer.
        RGB {
            r: to_channel(r),
            g: to_channel(g),
            b: to_channel(b),
        }
    }

    /// Linearly interpolate between two LAB colors component-wise.
    fn lerp(t: f32, a: Self, b: Self) -> Self {
        Self {
            l: t.mul_add(b.l - a.l, a.l),
            a: t.mul_add(b.a - a.a, a.a),
            b: t.mul_add(b.b - a.b, a.b),
        }
    }
}

const fn to_channel(value: f32) -> u8 {
    value.clamp(0.0, 1.0).mul_add(255.0, 0.5) as u8
}

/// Color names in the standard 8 or 16 color palette.
///
/// Values 16 through 255 are valid unnamed palette indexes.
#[repr(transparent)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct Name(pub u8);

impl Name {
    pub const BLACK: Self = Self(0);
    pub const RED: Self = Self(1);
    pub const GREEN: Self = Self(2);
    pub const YELLOW: Self = Self(3);
    pub const BLUE: Self = Self(4);
    pub const MAGENTA: Self = Self(5);
    pub const CYAN: Self = Self(6);
    pub const WHITE: Self = Self(7);

    pub const BRIGHT_BLACK: Self = Self(8);
    pub const BRIGHT_RED: Self = Self(9);
    pub const BRIGHT_GREEN: Self = Self(10);
    pub const BRIGHT_YELLOW: Self = Self(11);
    pub const BRIGHT_BLUE: Self = Self(12);
    pub const BRIGHT_MAGENTA: Self = Self(13);
    pub const BRIGHT_CYAN: Self = Self(14);
    pub const BRIGHT_WHITE: Self = Self(15);

    /// Return the palette index for this name.
    pub const fn cval(self) -> u8 {
        self.0
    }

    /// Return the default color for a named palette entry.
    pub fn default_color(self) -> Option<RGB> {
        NAME_DEFAULTS.get(usize::from(self.0)).copied()
    }
}

/// The "special colors" as denoted by xterm. These can be set via OSC 5 or
/// via OSC 4 by adding the palette length to the index.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Special {
    Bold = 0,
    Underline = 1,
    Blink = 2,
    Reverse = 3,
    Italic = 4,
}

impl Special {
    /// Return the OSC 4 index for this special color.
    pub const fn osc4(self) -> u16 {
        // "The special colors can also be set by adding the maximum number
        // of colors (e.g., 88 or 256) to these codes in an OSC 4 control."
        self as u16 + 256
    }
}

/// The "dynamic colors" as denoted by xterm. These can be set via OSC 10
/// through OSC 19.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Dynamic {
    Foreground = 10,
    Background = 11,
    Cursor = 12,
    PointerForeground = 13,
    PointerBackground = 14,
    TektronixForeground = 15,
    TektronixBackground = 16,
    HighlightBackground = 17,
    TektronixCursor = 18,
    HighlightForeground = 19,
}

impl Dynamic {
    /// Build a dynamic color from its OSC code.
    pub const fn from_u8(value: u8) -> Option<Self> {
        Some(match value {
            10 => Self::Foreground,
            11 => Self::Background,
            12 => Self::Cursor,
            13 => Self::PointerForeground,
            14 => Self::PointerBackground,
            15 => Self::TektronixForeground,
            16 => Self::TektronixBackground,
            17 => Self::HighlightBackground,
            18 => Self::TektronixCursor,
            19 => Self::HighlightForeground,
            _ => return None,
        })
    }

    /// Return the next dynamic color in the list.
    ///
    /// "Each successive parameter changes the next color in the list. The
    /// value of Ps tells the starting point in the list."
    pub const fn next(self) -> Option<Self> {
        Self::from_u8(self as u8 + 1)
    }
}

/// A fixed RGB color or a reference to a cell's foreground or background.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalColor {
    Rgb(RGB),
    CellForeground,
    CellBackground,
}

impl TerminalColor {
    /// Return the RGB value if the color is fixed.
    pub const fn to_rgb(self) -> Option<RGB> {
        match self {
            Self::Rgb(color) => Some(color),
            Self::CellForeground | Self::CellBackground => None,
        }
    }
}

/// A runtime override for a color that can depend on the cell being drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CellColorOverride {
    #[default]
    Default,
    Rgb(RGB),
    Dynamic,
}

/// A color changed by OSC, with a possibly cell-relative default.
#[derive(Debug, Clone, Copy, Default)]
pub struct DynamicCellColor {
    pub override_color: CellColorOverride,
    pub default: Option<TerminalColor>,
}

impl DynamicCellColor {
    pub const UNSET: Self = Self {
        override_color: CellColorOverride::Default,
        default: None,
    };

    /// The runtime override or a fixed color from configuration.
    pub fn render_override(self) -> CellColorOverride {
        match self.override_color {
            CellColorOverride::Default => self
                .default
                .and_then(TerminalColor::to_rgb)
                .map_or(CellColorOverride::Default, CellColorOverride::Rgb),
            value => value,
        }
    }

    /// Fixed color to report to Kitty. Cell-relative colors have no RGB value.
    pub fn fixed(self) -> Option<RGB> {
        match self.render_override() {
            CellColorOverride::Rgb(color) => Some(color),
            _ => None,
        }
    }

    /// Resolve a query against a default cell; there is no specific cell in OSC.
    pub(super) fn resolve(
        self,
        fg: Option<RGB>,
        bg: Option<RGB>,
        fallback: Option<RGB>,
    ) -> Option<RGB> {
        match self.render_override() {
            CellColorOverride::Rgb(color) => Some(color),
            CellColorOverride::Dynamic => fallback,
            CellColorOverride::Default => match self.default {
                Some(TerminalColor::CellForeground) => fg,
                Some(TerminalColor::CellBackground) => bg,
                _ => fallback,
            },
        }
    }
}

/// An RGB value that can be changed and reset, or left entirely unset so the
/// caller can choose its own ultimate default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DynamicRGB {
    pub override_color: Option<RGB>,
    pub default: Option<RGB>,
}

impl DynamicRGB {
    /// A dynamic color with no override and no default.
    pub const UNSET: Self = Self {
        override_color: None,
        default: None,
    };

    /// Initialize with a default color and no override.
    pub const fn init(default: RGB) -> Self {
        Self {
            override_color: None,
            default: Some(default),
        }
    }

    /// Return the effective color, if any.
    pub const fn get(&self) -> Option<RGB> {
        match self.override_color {
            Some(color) => Some(color),
            None => self.default,
        }
    }

    /// Set an override color.
    pub const fn set(&mut self, color: RGB) {
        self.override_color = Some(color);
    }

    /// Clear the override color.
    pub const fn reset(&mut self) {
        self.override_color = None;
    }
}

/// A palette that can have its colors changed and reset.
///
/// The original palette is either the shared built-in default or an owned
/// copy of a custom default. Changing back to the built-in default releases
/// the owned copy.
#[derive(Clone)]
pub struct DynamicPalette {
    /// The current palette including any user modifications.
    pub current: Palette,

    /// The original/default palette values.
    original: Cow<'static, Palette>,

    /// A bitset marking which palette indexes have been modified.
    mask: PaletteMask,
}

impl Default for DynamicPalette {
    fn default() -> Self {
        Self::new_builtin()
    }
}

impl DynamicPalette {
    /// A dynamic palette using the built-in default palette.
    pub const fn new_builtin() -> Self {
        Self {
            current: DEFAULT,
            original: Cow::Borrowed(&DEFAULT),
            mask: PaletteMask::EMPTY,
        }
    }

    /// Initialize a dynamic palette with a default palette.
    ///
    /// No allocation happens if `def` is the built-in default palette.
    pub fn new(def: Palette) -> Self {
        let mut result = Self::new_builtin();
        result.change_default(def);
        result
    }

    /// Set a custom color at the given palette index.
    pub fn set(&mut self, idx: u8, color: RGB) {
        self.current[usize::from(idx)] = color;
        self.mask.set(idx);
    }

    /// Reset the color at the given palette index to its original value.
    pub fn reset(&mut self, idx: u8) {
        self.current[usize::from(idx)] = self.original[usize::from(idx)];
        self.mask.unset(idx);
    }

    /// Reset all colors to their original values.
    pub fn reset_all(&mut self) {
        self.current = *self.original;
        self.mask = PaletteMask::EMPTY;
    }

    /// Return the original palette values.
    pub fn original(&self) -> &Palette {
        &self.original
    }

    /// Return true if the original palette is the shared built-in default.
    pub const fn shares_builtin_default(&self) -> bool {
        matches!(self.original, Cow::Borrowed(_))
    }

    /// Return the set of modified palette indexes.
    pub const fn mask(&self) -> &PaletteMask {
        &self.mask
    }

    /// Change the default palette while preserving the changed values.
    ///
    /// The built-in default palette is shared rather than copied. Any other
    /// default is stored in memory owned by this palette, reusing the
    /// allocation on later changes.
    pub fn change_default(&mut self, def: Palette) {
        if def == DEFAULT {
            self.reset_default();
            return;
        }

        match &mut self.original {
            Cow::Owned(existing) => *existing = def,
            Cow::Borrowed(_) => self.original = Cow::Owned(def),
        }
        self.apply_default(def);
    }

    /// Change the default palette back to the built-in default palette while
    /// preserving the changed values. This releases any owned copy.
    pub fn reset_default(&mut self) {
        self.original = Cow::Borrowed(&DEFAULT);
        self.apply_default(DEFAULT);
    }

    /// Rebuild the current palette from a new default while preserving the
    /// changed values.
    fn apply_default(&mut self, def: Palette) {
        // Fast path: the palette is usually not changed.
        if self.mask.count() == 0 {
            self.current = def;
            return;
        }

        // There are usually fewer set than unset entries, so start from the
        // new default and copy back the changed values.
        let mut current = def;
        for idx in self.mask.iter() {
            let idx = usize::from(idx);
            current[idx] = self.current[idx];
        }
        self.current = current;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rgb(r: u8, g: u8, b: u8) -> RGB {
        RGB::new(r, g, b)
    }

    #[test]
    fn palette_default() {
        // Safety check.
        for i in 0..16u8 {
            assert_eq!(Name(i).default_color(), Some(DEFAULT[usize::from(i)]));
        }
    }

    #[test]
    fn rgb_parse() {
        assert_eq!(Ok(rgb(255, 0, 0)), RGB::parse("rgbi:1.0/0/0"));
        assert_eq!(Ok(rgb(127, 160, 0)), RGB::parse("rgb:7f/a0a0/0"));
        assert_eq!(Ok(rgb(255, 255, 255)), RGB::parse("rgb:f/ff/fff"));
        assert_eq!(Ok(rgb(255, 255, 255)), RGB::parse("#ffffff"));
        assert_eq!(Ok(rgb(255, 255, 255)), RGB::parse("#fff"));
        assert_eq!(Ok(rgb(255, 255, 255)), RGB::parse("#fffffffff"));
        assert_eq!(Ok(rgb(255, 255, 255)), RGB::parse("#ffffffffffff"));
        assert_eq!(Ok(rgb(255, 0, 16)), RGB::parse("#ff0010"));
        assert_eq!(Ok(rgb(10, 11, 12)), RGB::parse("0A0B0C"));
        assert_eq!(Ok(rgb(255, 255, 255)), RGB::parse("FFFFFF"));
        assert_eq!(Ok(rgb(255, 255, 255)), RGB::parse("FFF"));
        assert_eq!(Ok(rgb(51, 68, 85)), RGB::parse("#345"));
        assert_eq!(Ok(rgb(170, 187, 204)), RGB::parse(" #AABBCC   "));

        assert_eq!(Ok(rgb(0, 0, 0)), RGB::parse("black"));
        assert_eq!(Ok(rgb(255, 0, 0)), RGB::parse("red"));
        assert_eq!(Ok(rgb(0, 255, 0)), RGB::parse("green"));
        assert_eq!(Ok(rgb(0, 0, 255)), RGB::parse("blue"));
        assert_eq!(Ok(rgb(255, 255, 255)), RGB::parse("white"));

        assert_eq!(Ok(rgb(124, 252, 0)), RGB::parse("LawnGreen"));
        assert_eq!(Ok(rgb(0, 250, 154)), RGB::parse("medium spring green"));
        assert_eq!(Ok(rgb(34, 139, 34)), RGB::parse(" Forest Green "));
        assert_eq!(Ok(rgb(34, 139, 34)), RGB::parse("\tForestGreen\t"));

        // Invalid format.
        for invalid in [
            "",
            "  ",
            "rgb;",
            "rgb:",
            ":a/a/a",
            "a/a/a",
            "rgb:a/a/a/",
            "rgb:00000///",
            "rgb:000/",
            "rgbi:a/a/a",
            "rgb:0.5/0.0/1.0",
            "rgb:not/hex/zz",
            "#",
            "#ff",
            "#ffff",
            "#fffff",
            "#gggggg",
            "#12345",
            "12345",
            "nosuchcolor",
        ] {
            assert_eq!(Err(ParseError::InvalidFormat), RGB::parse(invalid));
        }
    }

    #[test]
    fn rgb_parse_rejects_digit_separators() {
        assert_eq!(Err(ParseError::InvalidFormat), RGB::parse("rgb:f_f/0/0"));
        assert_eq!(Err(ParseError::InvalidFormat), RGB::parse("#f_f000000"));
    }

    #[test]
    fn rgb_encode() {
        let color = rgb(0x01, 0x23, 0xff);

        let mut buf = String::new();
        color.encode_rgb8(&mut buf).unwrap();
        assert_eq!("rgb:01/23/ff", buf);

        buf.clear();
        color.encode_rgb16(&mut buf).unwrap();
        assert_eq!("rgb:0101/2323/ffff", buf);
    }

    #[test]
    fn parse_palette_entry_test() {
        let entry = parse_palette_entry("0=#AABBCC").unwrap();
        assert_eq!(0, entry.index);
        assert_eq!(rgb(170, 187, 204), entry.color);

        let entry = parse_palette_entry("0b1=#014589").unwrap();
        assert_eq!(1, entry.index);
        assert_eq!(rgb(1, 69, 137), entry.color);

        let entry = parse_palette_entry("0o7=#234567").unwrap();
        assert_eq!(7, entry.index);
        assert_eq!(rgb(35, 69, 103), entry.color);

        let entry = parse_palette_entry("0xF=#ABCDEF").unwrap();
        assert_eq!(15, entry.index);
        assert_eq!(rgb(171, 205, 239), entry.color);

        let entry = parse_palette_entry("0 =  #AABBCC").unwrap();
        assert_eq!(0, entry.index);
        assert_eq!(rgb(170, 187, 204), entry.color);

        let entry = parse_palette_entry(" 1= #DDEEFF    ").unwrap();
        assert_eq!(1, entry.index);
        assert_eq!(rgb(221, 238, 255), entry.color);

        let entry = parse_palette_entry("  2  =  #123456 ").unwrap();
        assert_eq!(2, entry.index);
        assert_eq!(rgb(18, 52, 86), entry.color);

        let entry = parse_palette_entry("1=black").unwrap();
        assert_eq!(1, entry.index);
        assert_eq!(rgb(0, 0, 0), entry.color);

        assert_eq!(
            Err(PaletteEntryError::InvalidFormat),
            parse_palette_entry(" ")
        );
        assert_eq!(
            Err(PaletteEntryError::InvalidFormat),
            parse_palette_entry("a")
        );
        assert_eq!(
            Err(PaletteEntryError::Overflow),
            parse_palette_entry("256=#AABBCC")
        );
        assert_eq!(
            Err(PaletteEntryError::InvalidFormat),
            parse_palette_entry("1=notacolor")
        );
    }

    #[test]
    fn special_osc4() {
        assert_eq!(256, Special::Bold.osc4());
        assert_eq!(257, Special::Underline.osc4());
        assert_eq!(258, Special::Blink.osc4());
        assert_eq!(259, Special::Reverse.osc4());
        assert_eq!(260, Special::Italic.osc4());
    }

    #[test]
    fn dynamic_next() {
        assert_eq!(Some(Dynamic::Background), Dynamic::Foreground.next());
        assert_eq!(Some(Dynamic::Cursor), Dynamic::Background.next());
        assert_eq!(Some(Dynamic::PointerForeground), Dynamic::Cursor.next());
        assert_eq!(
            Some(Dynamic::PointerBackground),
            Dynamic::PointerForeground.next()
        );
        assert_eq!(
            Some(Dynamic::TektronixForeground),
            Dynamic::PointerBackground.next()
        );
        assert_eq!(
            Some(Dynamic::TektronixBackground),
            Dynamic::TektronixForeground.next()
        );
        assert_eq!(
            Some(Dynamic::HighlightBackground),
            Dynamic::TektronixBackground.next()
        );
        assert_eq!(
            Some(Dynamic::TektronixCursor),
            Dynamic::HighlightBackground.next()
        );
        assert_eq!(
            Some(Dynamic::HighlightForeground),
            Dynamic::TektronixCursor.next()
        );
        assert_eq!(None, Dynamic::HighlightForeground.next());
    }

    #[test]
    fn dynamic_palette_init() {
        let p = DynamicPalette::default();
        assert_eq!(DEFAULT, p.current);
        assert_eq!(&DEFAULT, p.original());
        assert!(p.shares_builtin_default());
        assert_eq!(0, p.mask().count());
    }

    #[test]
    fn dynamic_palette_set() {
        let mut p = DynamicPalette::default();
        let new_color = rgb(255, 0, 0);

        p.set(0, new_color);
        assert_eq!(new_color, p.current[0]);
        assert!(p.mask().is_set(0));
        assert_eq!(1, p.mask().count());

        assert_eq!(DEFAULT[0], p.original()[0]);
    }

    #[test]
    fn dynamic_palette_reset() {
        let mut p = DynamicPalette::default();
        let new_color = rgb(255, 0, 0);

        p.set(0, new_color);
        assert!(p.mask().is_set(0));

        p.reset(0);
        assert_eq!(DEFAULT[0], p.current[0]);
        assert!(!p.mask().is_set(0));
        assert_eq!(0, p.mask().count());
    }

    #[test]
    fn dynamic_palette_reset_all() {
        let mut p = DynamicPalette::default();
        let new_color = rgb(255, 0, 0);

        p.set(0, new_color);
        p.set(5, new_color);
        p.set(10, new_color);
        assert_eq!(3, p.mask().count());

        p.reset_all();
        assert_eq!(DEFAULT, p.current);
        assert_eq!(&DEFAULT, p.original());
        assert_eq!(0, p.mask().count());
    }

    #[test]
    fn dynamic_palette_change_default_with_no_changes() {
        let mut p = DynamicPalette::default();
        let mut new_palette = DEFAULT;
        new_palette[0] = rgb(100, 100, 100);

        p.change_default(new_palette);
        assert_eq!(&new_palette, p.original());
        assert_eq!(new_palette, p.current);
        assert_eq!(0, p.mask().count());
    }

    #[test]
    fn dynamic_palette_change_default_shares_the_builtin_default() {
        let mut new_palette = DEFAULT;
        new_palette[0] = rgb(100, 100, 100);

        // A custom default is an owned copy.
        let mut p = DynamicPalette::new(new_palette);
        assert!(!p.shares_builtin_default());
        assert_eq!(&new_palette, p.original());

        // Changing the custom default reuses the copy.
        new_palette[1] = rgb(101, 101, 101);
        p.change_default(new_palette);
        assert!(!p.shares_builtin_default());
        assert_eq!(&new_palette, p.original());

        // Changing back to the built-in default releases the copy and shares
        // it again.
        p.change_default(DEFAULT);
        assert!(p.shares_builtin_default());
        assert_eq!(&DEFAULT, p.original());
        assert_eq!(DEFAULT, p.current);

        // reset_default does the same directly while preserving changes.
        p.change_default(new_palette);
        p.set(2, rgb(1, 2, 3));
        p.reset_default();
        assert!(p.shares_builtin_default());
        assert_eq!(DEFAULT[0], p.current[0]);
        assert_eq!(rgb(1, 2, 3), p.current[2]);
        assert!(p.mask().is_set(2));

        // The built-in default never allocates an owned copy.
        let q = DynamicPalette::new(DEFAULT);
        assert!(q.shares_builtin_default());
    }

    #[test]
    fn dynamic_palette_change_default_preserves_changes() {
        let mut p = DynamicPalette::default();
        let custom_color = rgb(255, 0, 0);

        p.set(5, custom_color);
        assert!(p.mask().is_set(5));

        let mut new_palette = DEFAULT;
        new_palette[0] = rgb(100, 100, 100);
        new_palette[5] = rgb(50, 50, 50);

        p.change_default(new_palette);

        assert_eq!(&new_palette, p.original());
        assert_eq!(new_palette[0], p.current[0]);
        assert_eq!(custom_color, p.current[5]);
        assert!(p.mask().is_set(5));
        assert_eq!(1, p.mask().count());
    }

    #[test]
    fn dynamic_palette_change_default_with_multiple_changes() {
        let mut p = DynamicPalette::default();
        let red = rgb(255, 0, 0);
        let green = rgb(0, 255, 0);
        let blue = rgb(0, 0, 255);

        p.set(1, red);
        p.set(2, green);
        p.set(3, blue);

        let mut new_palette = DEFAULT;
        new_palette[0] = rgb(50, 50, 50);
        new_palette[1] = rgb(60, 60, 60);

        p.change_default(new_palette);

        assert_eq!(new_palette[0], p.current[0]);
        assert_eq!(red, p.current[1]);
        assert_eq!(green, p.current[2]);
        assert_eq!(blue, p.current[3]);
        assert_eq!(3, p.mask().count());
    }

    #[test]
    fn lab_from_rgb() {
        let epsilon = 0.5;

        let white = Lab::from_rgb(rgb(255, 255, 255));
        assert!((white.l - 100.0).abs() < epsilon);
        assert!(white.a.abs() < epsilon);
        assert!(white.b.abs() < epsilon);

        let black = Lab::from_rgb(rgb(0, 0, 0));
        assert!(black.l.abs() < epsilon);
        assert!(black.a.abs() < epsilon);
        assert!(black.b.abs() < epsilon);

        let red = Lab::from_rgb(rgb(255, 0, 0));
        assert!((red.l - 53.23).abs() < epsilon);
        assert!((red.a - 80.11).abs() < epsilon);
        assert!((red.b - 67.22).abs() < epsilon);

        let green = Lab::from_rgb(rgb(0, 128, 0));
        assert!((green.l - 46.23).abs() < epsilon);
        assert!((green.a - (-51.70)).abs() < epsilon);
        assert!((green.b - 49.90).abs() < epsilon);

        let blue = Lab::from_rgb(rgb(0, 0, 255));
        assert!((blue.l - 32.30).abs() < epsilon);
        assert!((blue.a - 79.20).abs() < epsilon);
        assert!((blue.b - (-107.86)).abs() < epsilon);
    }

    #[test]
    fn lab_to_rgb() {
        let cases = [
            rgb(255, 255, 255),
            rgb(0, 0, 0),
            rgb(255, 0, 0),
            rgb(0, 128, 0),
            rgb(0, 0, 255),
            rgb(128, 128, 128),
            rgb(64, 224, 208),
        ];

        for expected in cases {
            let lab = Lab::from_rgb(expected);
            assert_eq!(expected, lab.to_rgb());
        }
    }

    #[test]
    fn generate_256_color_base16_preserved() {
        let bg = rgb(0, 0, 0);
        let fg = rgb(255, 255, 255);
        let palette = generate_256_color(DEFAULT, PaletteMask::EMPTY, bg, fg, false);

        for i in 0..16 {
            assert_eq!(DEFAULT[i], palette[i]);
        }
    }

    #[test]
    fn generate_256_color_cube_corners_match_base_colors() {
        let bg = rgb(0, 0, 0);
        let fg = rgb(255, 255, 255);
        let palette = generate_256_color(DEFAULT, PaletteMask::EMPTY, bg, fg, false);

        assert_eq!(bg, palette[16]);
        assert_eq!(fg, palette[231]);
    }

    #[test]
    fn generate_256_color_cube_corners_black_white() {
        let black = rgb(0, 0, 0);
        let white = rgb(255, 255, 255);

        // Dark theme: bg=black, fg=white.
        let dark = generate_256_color(DEFAULT, PaletteMask::EMPTY, black, white, false);
        assert_eq!(black, dark[16]);
        assert_eq!(white, dark[231]);

        // Light theme: bg=white, fg=black. The bg/red swap ensures the cube
        // still runs from black (16) to white (231).
        let light = generate_256_color(DEFAULT, PaletteMask::EMPTY, white, black, false);
        assert_eq!(black, light[16]);
        assert_eq!(white, light[231]);
    }

    #[test]
    fn generate_256_color_light_theme_harmonious_corners() {
        let white = rgb(255, 255, 255);
        let black = rgb(0, 0, 0);

        // harmonious=true skips the bg/fg swap, so the cube preserves the
        // original orientation: (0,0,0)=bg=white, (5,5,5)=fg=black.
        let palette = generate_256_color(DEFAULT, PaletteMask::EMPTY, white, black, true);
        assert_eq!(white, palette[16]);
        assert_eq!(black, palette[231]);
    }

    #[test]
    fn generate_256_color_grayscale_ramp_monotonic() {
        let bg = rgb(0, 0, 0);
        let fg = rgb(255, 255, 255);
        let palette = generate_256_color(DEFAULT, PaletteMask::EMPTY, bg, fg, false);

        let mut prev_lum = 0.0;
        for entry in palette.iter().take(256).skip(232) {
            let lum = entry.luminance();
            assert!(lum >= prev_lum);
            prev_lum = lum;
        }
    }

    #[test]
    fn generate_256_color_skip_mask_preserves_original_colors() {
        let bg = rgb(0, 0, 0);
        let fg = rgb(255, 255, 255);

        let mut skip = PaletteMask::EMPTY;
        skip.set(20);
        skip.set(100);
        skip.set(240);

        let palette = generate_256_color(DEFAULT, skip, bg, fg, false);
        assert_eq!(DEFAULT[20], palette[20]);
        assert_eq!(DEFAULT[100], palette[100]);
        assert_eq!(DEFAULT[240], palette[240]);

        // A non-skipped index in the cube should differ from the default.
        assert_ne!(DEFAULT[21], palette[21]);
    }

    #[test]
    fn generate_256_color_dark_theme_harmonious_has_no_effect() {
        let bg = rgb(0, 0, 0);
        let fg = rgb(255, 255, 255);
        let normal = generate_256_color(DEFAULT, PaletteMask::EMPTY, bg, fg, false);
        let harmonious = generate_256_color(DEFAULT, PaletteMask::EMPTY, bg, fg, true);

        for i in 16..256 {
            assert_eq!(normal[i], harmonious[i]);
        }
    }

    #[test]
    fn generate_256_color_light_theme_harmonious_skips_inversion() {
        let bg = rgb(255, 255, 255);
        let fg = rgb(0, 0, 0);
        let inverted = generate_256_color(DEFAULT, PaletteMask::EMPTY, bg, fg, false);
        let harmonious = generate_256_color(DEFAULT, PaletteMask::EMPTY, bg, fg, true);

        assert_eq!(bg, harmonious[16]);
        assert_ne!(bg, inverted[16]);

        let mut differ = 0;
        for i in 16..232 {
            if inverted[i] != harmonious[i] {
                differ += 1;
            }
        }
        assert!(differ > 0);
    }

    #[test]
    fn generate_256_color_light_theme_harmonious_grayscale_ramp() {
        let bg = rgb(255, 255, 255);
        let fg = rgb(0, 0, 0);

        // harmonious=false swaps bg/fg, so the ramp runs black→white.
        {
            let palette = generate_256_color(DEFAULT, PaletteMask::EMPTY, bg, fg, false);
            let mut prev_lum = 0.0;
            for entry in palette.iter().take(256).skip(232) {
                let lum = entry.luminance();
                assert!(lum >= prev_lum);
                prev_lum = lum;
            }
        }

        // harmonious=true keeps the original order, so the ramp runs
        // white→black.
        {
            let palette = generate_256_color(DEFAULT, PaletteMask::EMPTY, bg, fg, true);
            let mut prev_lum = 1.0;
            for entry in palette.iter().take(256).skip(232) {
                let lum = entry.luminance();
                assert!(lum <= prev_lum);
                prev_lum = lum;
            }
        }
    }

    #[test]
    fn palette_cval_slice_conversion() {
        let mut src = DEFAULT;
        for (i, rgb) in src.iter_mut().enumerate() {
            *rgb = RGB::new(
                (i % 256) as u8,
                ((i * 7 + 1) % 256) as u8,
                ((i * 13 + 2) % 256) as u8,
            );
        }

        let mut dst = [RgbC::default(); 256];
        for len in 0..=src.len() {
            // Poison the destination so unwritten bytes are detected.
            unsafe {
                std::ptr::write_bytes(
                    dst.as_mut_ptr().cast::<u8>(),
                    0xAA,
                    std::mem::size_of_val(&dst),
                );
            }

            palette_cval_slice(&src[0..len], &mut dst[0..len]);
            for (rgb, c) in src[0..len].iter().zip(dst[0..len].iter()) {
                assert_eq!(rgb.r, c.r);
                assert_eq!(rgb.g, c.g);
                assert_eq!(rgb.b, c.b);
            }

            // Nothing beyond the requested length may be written.
            let bytes = unsafe {
                std::slice::from_raw_parts(dst.as_ptr().cast::<u8>(), std::mem::size_of_val(&dst))
            };
            for &b in &bytes[len * 3..] {
                assert_eq!(0xAA, b);
            }
        }
    }

    #[test]
    fn rgb_packing() {
        let color = rgb(0x12, 0x34, 0x56);
        assert_eq!(0x123456, color.to_u32());
        assert_eq!(color, RGB::from_u32(0x123456));
    }
}
