//! tmux layout parsing.
//!
//! This is a port of `src/terminal/tmux/layout.zig`.
//!
//! # Divergence from Ghostty
//!
//! - The tree owns its children in [`Vec`] instead of an arena-allocated
//!   slice. Dropping a [`Layout`] releases the entire tree; there is no
//!   `Allocator` parameter and no `deinit`.
//! - The checksum is a plain [`Checksum`] newtype over `u16` rather than an
//!   enum with an integer backing type. The calculation and formatting are
//!   unchanged.
//! - Allocation failure aborts in Rust, so [`ParseError`] only contains
//!   [`ParseError::SyntaxError`]. A checksum mismatch is reported separately by
//!   [`LayoutError::ChecksumMismatch`].

/// A tmux layout node.
///
/// Each node has a size and offset in terminal cells and either names one pane
/// or contains more nodes split horizontally (left to right) or vertically (top
/// to bottom).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    /// The width of this node in terminal cells. Always at least one.
    pub width: usize,

    /// The height of this node in terminal cells. Always at least one.
    pub height: usize,

    /// The X offset from the window's top-left corner.
    pub x: usize,

    /// The Y offset from the window's top-left corner.
    pub y: usize,

    /// A pane leaf or a split with child nodes.
    pub content: Content,
}

/// The content of a layout node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Content {
    /// A leaf pane with the given tmux pane id.
    Pane(usize),

    /// A left-to-right split.
    Horizontal(Vec<Layout>),

    /// A top-to-bottom split.
    Vertical(Vec<Layout>),
}

/// A layout parse failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseError {
    /// The string is not a valid layout. This includes well-formed strings
    /// that contain a zero-sized node.
    SyntaxError,
}

/// A layout checksum failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutError {
    /// The layout string is invalid.
    SyntaxError,
    /// The leading checksum does not match the layout.
    ChecksumMismatch,
}

impl From<ParseError> for LayoutError {
    fn from(_: ParseError) -> Self {
        Self::SyntaxError
    }
}

impl Layout {
    /// Parse a layout string that starts with a four-character checksum.
    ///
    /// This is the form tmux sends in `%layout-change` notifications and
    /// `list-windows` output: four lowercase hex digits, a comma, then the
    /// layout itself. The checksum only catches accidental corruption.
    pub fn parse_with_checksum(str: &str) -> Result<Self, LayoutError> {
        let bytes = str.as_bytes();

        // Four checksum characters plus a comma. Shorter strings cannot be
        // correct; anything longer may still fail `parse` below.
        if bytes.len() < 5 {
            return Err(LayoutError::SyntaxError);
        }
        if bytes[4] != b',' {
            return Err(LayoutError::SyntaxError);
        }

        let checksum = Checksum::calculate(&bytes[5..]);
        if !bytes.starts_with(checksum.as_string().as_bytes()) {
            return Err(LayoutError::ChecksumMismatch);
        }

        Self::parse(&str[5..]).map_err(LayoutError::from)
    }

    /// Parse a layout string without a checksum.
    ///
    /// Returns [`ParseError::SyntaxError`] if the string is malformed, has
    /// trailing characters, or contains a zero-sized node.
    pub fn parse(str: &str) -> Result<Self, ParseError> {
        let bytes = str.as_bytes();
        let mut offset = 0;
        let root = parse_next(bytes, &mut offset)?;
        if offset != bytes.len() {
            return Err(ParseError::SyntaxError);
        }
        Ok(root)
    }
}

fn parse_next(str: &[u8], offset: &mut usize) -> Result<Layout, ParseError> {
    let width = {
        let idx = find_byte(&str[*offset..], b'x').ok_or(ParseError::SyntaxError)?;
        let value = parse_decimal(&str[*offset..*offset + idx])?;
        *offset += idx + 1; // Consume `x`
        value
    };

    let height = {
        let idx = find_byte(&str[*offset..], b',').ok_or(ParseError::SyntaxError)?;
        let value = parse_decimal(&str[*offset..*offset + idx])?;
        *offset += idx + 1; // Consume `,`
        value
    };

    // tmux never produces zero-sized nodes, and a terminal cannot have zero
    // rows or columns.
    if width == 0 || height == 0 {
        return Err(ParseError::SyntaxError);
    }

    let x = {
        let idx = find_byte(&str[*offset..], b',').ok_or(ParseError::SyntaxError)?;
        let value = parse_decimal(&str[*offset..*offset + idx])?;
        *offset += idx + 1; // Consume `,`
        value
    };

    // Y is terminated by any of `,`, `{` or `[`. The delimiter is not
    // consumed: it selects the node content below.
    let y = {
        let idx = find_any(&str[*offset..], b",{[").ok_or(ParseError::SyntaxError)?;
        let value = parse_decimal(&str[*offset..*offset + idx])?;
        *offset += idx;
        value
    };

    let content = match str[*offset] {
        b',' => {
            *offset += 1;

            // A leaf pane. The id ends at `,`, `}` or `]` because we may be
            // inside a split, or at the end of the string.
            let idx = find_any(&str[*offset..], b",}]").unwrap_or(str.len() - *offset);
            let pane_id = parse_decimal(&str[*offset..*offset + idx])?;
            *offset += idx;
            Content::Pane(pane_id)
        }

        opening @ (b'{' | b'[') => {
            *offset += 1;
            let mut nodes = Vec::new();

            loop {
                nodes.push(parse_next(str, offset)?);

                // We expect a closing bracket, so the string cannot end here.
                if *offset >= str.len() {
                    return Err(ParseError::SyntaxError);
                }

                if str[*offset] == b',' {
                    *offset += 1;
                    continue;
                }

                match opening {
                    b'{' if str[*offset] != b'}' => {
                        return Err(ParseError::SyntaxError);
                    }
                    b'[' if str[*offset] != b']' => {
                        return Err(ParseError::SyntaxError);
                    }
                    _ => {}
                }

                *offset += 1; // Consume the closing bracket
                break match opening {
                    b'{' => Content::Horizontal(nodes),
                    b'[' => Content::Vertical(nodes),
                    _ => unreachable!(),
                };
            }
        }

        _ => unreachable!(),
    };

    Ok(Layout {
        width,
        height,
        x,
        y,
        content,
    })
}

fn find_byte(haystack: &[u8], needle: u8) -> Option<usize> {
    haystack.iter().position(|&b| b == needle)
}

fn find_any(haystack: &[u8], needles: &[u8]) -> Option<usize> {
    haystack.iter().position(|b| needles.contains(b))
}

fn parse_decimal(bytes: &[u8]) -> Result<usize, ParseError> {
    if bytes.is_empty() {
        return Err(ParseError::SyntaxError);
    }
    for &byte in bytes {
        if !byte.is_ascii_digit() {
            return Err(ParseError::SyntaxError);
        }
    }
    std::str::from_utf8(bytes)
        .ok()
        .and_then(|s| s.parse().ok())
        .ok_or(ParseError::SyntaxError)
}

/// A tmux layout checksum.
///
/// The algorithm rotates the checksum right by one bit (with wraparound) and
/// adds the ASCII value of each character.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Checksum(pub u16);

impl Checksum {
    /// Calculate the checksum of a tmux layout string.
    pub fn calculate(str: &[u8]) -> Self {
        let mut result: u16 = 0;
        for &c in str {
            // Rotate right by one: (result >> 1) | ((result & 1) << 15)
            result = (result >> 1) | ((result & 1) << 15);
            result = result.wrapping_add(u16::from(c));
        }
        Self(result)
    }

    /// Format the checksum as four zero-padded lowercase hex characters,
    /// matching tmux's `layout-custom.c`.
    pub fn as_string(self) -> String {
        format!("{:04x}", self.0)
    }

    /// The raw checksum value.
    pub const fn value(self) -> u16 {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simple_single_pane() {
        let layout = Layout::parse("80x24,0,0,42").unwrap();
        assert_eq!(80, layout.width);
        assert_eq!(24, layout.height);
        assert_eq!(0, layout.x);
        assert_eq!(0, layout.y);
        assert_eq!(Content::Pane(42), layout.content);
    }

    #[test]
    fn single_pane_with_offset() {
        let layout = Layout::parse("40x12,10,5,7").unwrap();
        assert_eq!(40, layout.width);
        assert_eq!(12, layout.height);
        assert_eq!(10, layout.x);
        assert_eq!(5, layout.y);
        assert_eq!(Content::Pane(7), layout.content);
    }

    #[test]
    fn single_pane_large_values() {
        let layout = Layout::parse("1920x1080,100,200,999").unwrap();
        assert_eq!(1920, layout.width);
        assert_eq!(1080, layout.height);
        assert_eq!(100, layout.x);
        assert_eq!(200, layout.y);
        assert_eq!(Content::Pane(999), layout.content);
    }

    #[test]
    fn horizontal_split_two_panes() {
        let layout = Layout::parse("80x24,0,0{40x24,0,0,1,40x24,40,0,2}").unwrap();
        assert_eq!(80, layout.width);
        assert_eq!(24, layout.height);
        assert_eq!(0, layout.x);
        assert_eq!(0, layout.y);

        let Content::Horizontal(children) = &layout.content else {
            panic!("expected horizontal split");
        };
        assert_eq!(2, children.len());

        assert_eq!(40, children[0].width);
        assert_eq!(24, children[0].height);
        assert_eq!(0, children[0].x);
        assert_eq!(0, children[0].y);
        assert_eq!(Content::Pane(1), children[0].content);

        assert_eq!(40, children[1].width);
        assert_eq!(24, children[1].height);
        assert_eq!(40, children[1].x);
        assert_eq!(0, children[1].y);
        assert_eq!(Content::Pane(2), children[1].content);
    }

    #[test]
    fn vertical_split_two_panes() {
        let layout = Layout::parse("80x24,0,0[80x12,0,0,1,80x12,0,12,2]").unwrap();
        assert_eq!(80, layout.width);
        assert_eq!(24, layout.height);
        assert_eq!(0, layout.x);
        assert_eq!(0, layout.y);

        let Content::Vertical(children) = &layout.content else {
            panic!("expected vertical split");
        };
        assert_eq!(2, children.len());

        assert_eq!(80, children[0].width);
        assert_eq!(12, children[0].height);
        assert_eq!(0, children[0].x);
        assert_eq!(0, children[0].y);
        assert_eq!(Content::Pane(1), children[0].content);

        assert_eq!(80, children[1].width);
        assert_eq!(12, children[1].height);
        assert_eq!(0, children[1].x);
        assert_eq!(12, children[1].y);
        assert_eq!(Content::Pane(2), children[1].content);
    }

    #[test]
    fn horizontal_split_three_panes() {
        let layout = Layout::parse("120x24,0,0{40x24,0,0,1,40x24,40,0,2,40x24,80,0,3}").unwrap();
        assert_eq!(120, layout.width);
        assert_eq!(24, layout.height);

        let Content::Horizontal(children) = &layout.content else {
            panic!("expected horizontal split");
        };
        assert_eq!(3, children.len());
        assert_eq!(Content::Pane(1), children[0].content);
        assert_eq!(Content::Pane(2), children[1].content);
        assert_eq!(Content::Pane(3), children[2].content);
    }

    #[test]
    fn nested_horizontal_in_vertical() {
        let layout =
            Layout::parse("80x24,0,0[80x12,0,0,1,80x12,0,12{40x12,0,12,2,40x12,40,12,3}]").unwrap();
        assert_eq!(80, layout.width);
        assert_eq!(24, layout.height);

        let Content::Vertical(vert_children) = &layout.content else {
            panic!("expected vertical split");
        };
        assert_eq!(2, vert_children.len());

        assert_eq!(Content::Pane(1), vert_children[0].content);

        let Content::Horizontal(horiz_children) = &vert_children[1].content else {
            panic!("expected nested horizontal split");
        };
        assert_eq!(2, horiz_children.len());
        assert_eq!(Content::Pane(2), horiz_children[0].content);
        assert_eq!(Content::Pane(3), horiz_children[1].content);
    }

    #[test]
    fn nested_vertical_in_horizontal() {
        let layout =
            Layout::parse("80x24,0,0{40x24,0,0,1,40x24,40,0[40x12,40,0,2,40x12,40,12,3]}").unwrap();
        assert_eq!(80, layout.width);
        assert_eq!(24, layout.height);

        let Content::Horizontal(horiz_children) = &layout.content else {
            panic!("expected horizontal split");
        };
        assert_eq!(2, horiz_children.len());

        assert_eq!(Content::Pane(1), horiz_children[0].content);

        let Content::Vertical(vert_children) = &horiz_children[1].content else {
            panic!("expected nested vertical split");
        };
        assert_eq!(2, vert_children.len());
        assert_eq!(Content::Pane(2), vert_children[0].content);
        assert_eq!(Content::Pane(3), vert_children[1].content);
    }

    #[test]
    fn deeply_nested_layout() {
        let layout =
            Layout::parse("80x24,0,0{40x24,0,0[40x12,0,0,1,40x12,0,12,2],40x24,40,0,3}").unwrap();

        let Content::Horizontal(horiz) = &layout.content else {
            panic!("expected horizontal split");
        };
        assert_eq!(2, horiz.len());

        let Content::Vertical(vert) = &horiz[0].content else {
            panic!("expected vertical split");
        };
        assert_eq!(2, vert.len());
        assert_eq!(Content::Pane(1), vert[0].content);
        assert_eq!(Content::Pane(2), vert[1].content);

        assert_eq!(Content::Pane(3), horiz[1].content);
    }

    #[test]
    fn syntax_error_empty_string() {
        assert_eq!(Err(ParseError::SyntaxError), Layout::parse(""));
    }

    #[test]
    fn syntax_error_missing_width() {
        assert_eq!(Err(ParseError::SyntaxError), Layout::parse("x24,0,0,1"));
    }

    #[test]
    fn syntax_error_missing_height() {
        assert_eq!(Err(ParseError::SyntaxError), Layout::parse("80x,0,0,1"));
    }

    #[test]
    fn syntax_error_zero_width() {
        assert_eq!(Err(ParseError::SyntaxError), Layout::parse("0x24,0,0,1"));
    }

    #[test]
    fn syntax_error_zero_height() {
        assert_eq!(Err(ParseError::SyntaxError), Layout::parse("80x0,0,0,1"));
    }

    #[test]
    fn syntax_error_zero_size_child_in_split() {
        assert_eq!(
            Err(ParseError::SyntaxError),
            Layout::parse("80x24,0,0{40x24,0,0,1,0x24,40,0,2}")
        );
        assert_eq!(
            Err(ParseError::SyntaxError),
            Layout::parse("80x24,0,0[80x12,0,0,1,80x0,0,13,2]")
        );
    }

    #[test]
    fn parse_with_checksum_zero_size_with_valid_checksum() {
        // Sanity check that the checksum is valid so we're testing the size
        // validation and not the checksum validation.
        let str = "83x44,0,0[83x22,0,0,0,0x21,0,23,2]";
        assert_eq!("52aa", Checksum::calculate(str.as_bytes()).as_string());
        assert_eq!(
            Err(LayoutError::SyntaxError),
            Layout::parse_with_checksum(&format!("52aa,{str}"))
        );
    }

    #[test]
    fn syntax_error_missing_x() {
        assert_eq!(Err(ParseError::SyntaxError), Layout::parse("80x24,,0,1"));
    }

    #[test]
    fn syntax_error_missing_y() {
        assert_eq!(Err(ParseError::SyntaxError), Layout::parse("80x24,0,,1"));
    }

    #[test]
    fn syntax_error_missing_pane_id() {
        assert_eq!(Err(ParseError::SyntaxError), Layout::parse("80x24,0,0,"));
    }

    #[test]
    fn syntax_error_non_numeric_width() {
        assert_eq!(Err(ParseError::SyntaxError), Layout::parse("abcx24,0,0,1"));
    }

    #[test]
    fn syntax_error_non_numeric_pane_id() {
        assert_eq!(Err(ParseError::SyntaxError), Layout::parse("80x24,0,0,abc"));
    }

    #[test]
    fn syntax_error_unclosed_horizontal_bracket() {
        assert_eq!(
            Err(ParseError::SyntaxError),
            Layout::parse("80x24,0,0{40x24,0,0,1")
        );
    }

    #[test]
    fn syntax_error_unclosed_vertical_bracket() {
        assert_eq!(
            Err(ParseError::SyntaxError),
            Layout::parse("80x24,0,0[40x24,0,0,1")
        );
    }

    #[test]
    fn syntax_error_mismatched_brackets() {
        assert_eq!(
            Err(ParseError::SyntaxError),
            Layout::parse("80x24,0,0{40x24,0,0,1]")
        );
        assert_eq!(
            Err(ParseError::SyntaxError),
            Layout::parse("80x24,0,0[40x24,0,0,1}")
        );
    }

    #[test]
    fn syntax_error_trailing_data() {
        assert_eq!(
            Err(ParseError::SyntaxError),
            Layout::parse("80x24,0,0,1extra")
        );
    }

    #[test]
    fn syntax_error_no_x_separator() {
        assert_eq!(Err(ParseError::SyntaxError), Layout::parse("8024,0,0,1"));
    }

    #[test]
    fn syntax_error_no_content_delimiter() {
        assert_eq!(Err(ParseError::SyntaxError), Layout::parse("80x24,0,0"));
    }

    #[test]
    fn parse_with_checksum_valid() {
        let layout =
            Layout::parse_with_checksum("f8f9,80x24,0,0{40x24,0,0,1,40x24,40,0,2}").unwrap();
        assert_eq!(80, layout.width);
        assert_eq!(24, layout.height);
    }

    #[test]
    fn parse_with_checksum_mismatch() {
        assert_eq!(
            Err(LayoutError::ChecksumMismatch),
            Layout::parse_with_checksum("0000,80x24,0,0{40x24,0,0,1,40x24,40,0,2}")
        );
    }

    #[test]
    fn parse_with_checksum_too_short() {
        assert_eq!(
            Err(LayoutError::SyntaxError),
            Layout::parse_with_checksum("bb62")
        );
        assert_eq!(
            Err(LayoutError::SyntaxError),
            Layout::parse_with_checksum("")
        );
    }

    #[test]
    fn parse_with_checksum_missing_comma() {
        assert_eq!(
            Err(LayoutError::SyntaxError),
            Layout::parse_with_checksum("bb62x159x48,0,0")
        );
    }

    #[test]
    fn checksum_empty_string() {
        let checksum = Checksum::calculate(b"");
        assert_eq!(0, checksum.value());
        assert_eq!("0000", checksum.as_string());
    }

    #[test]
    fn checksum_single_character() {
        // 'A' = 65, first iteration: csum = 0 >> 1 | 0 = 0, then 0 + 65 = 65
        let checksum = Checksum::calculate(b"A");
        assert_eq!(65, checksum.value());
        assert_eq!("0041", checksum.as_string());
    }

    #[test]
    fn checksum_two_characters() {
        // 'A' (65): csum = 0, rotate = 0, add 65 => 65
        // 'B' (66): csum = 65, rotate => (65 >> 1) | ((65 & 1) << 15)
        //           = 32 | 32768 = 32800, add 66 => 32866
        let checksum = Checksum::calculate(b"AB");
        assert_eq!(32866, checksum.value());
        assert_eq!("8062", checksum.as_string());
    }

    #[test]
    fn checksum_simple_layout() {
        let checksum = Checksum::calculate(b"80x24,0,0,42");
        assert_eq!("d962", checksum.as_string());
    }

    #[test]
    fn checksum_horizontal_split_layout() {
        let checksum = Checksum::calculate(b"80x24,0,0{40x24,0,0,1,40x24,40,0,2}");
        assert_eq!("f8f9", checksum.as_string());
    }

    #[test]
    fn checksum_as_string_zero_padding() {
        // Value 0x000f should produce "000f"
        let checksum = Checksum(0x000f);
        assert_eq!("000f", checksum.as_string());
    }

    #[test]
    fn checksum_as_string_all_digits() {
        // Value 0x1234 should produce "1234"
        let checksum = Checksum(0x1234);
        assert_eq!("1234", checksum.as_string());
    }

    #[test]
    fn checksum_as_string_with_letters() {
        // Value 0xabcd should produce "abcd"
        let checksum = Checksum(0xabcd);
        assert_eq!("abcd", checksum.as_string());
    }

    #[test]
    fn checksum_as_string_max_value() {
        // Value 0xffff should produce "ffff"
        let checksum = Checksum(0xffff);
        assert_eq!("ffff", checksum.as_string());
    }

    #[test]
    fn checksum_wraparound() {
        let checksum = Checksum::calculate(b"\xff\xff\xff\xff\xff\xff\xff\xff");
        assert_eq!("03fc", checksum.as_string());
    }

    #[test]
    fn checksum_deterministic() {
        // Same input should always produce same output.
        let str = b"159x48,0,0{79x48,0,0,79x48,80,0}";
        let checksum1 = Checksum::calculate(str);
        let checksum2 = Checksum::calculate(str);
        assert_eq!(checksum1, checksum2);
    }

    #[test]
    fn checksum_different_inputs_different_outputs() {
        let checksum1 = Checksum::calculate(b"80x24,0,0,1");
        let checksum2 = Checksum::calculate(b"80x24,0,0,2");
        assert_ne!(checksum1.value(), checksum2.value());
    }

    #[test]
    fn checksum_known_tmux_layout_bb62() {
        // From tmux documentation: "bb62,159x48,0,0{79x48,0,0,79x48,80,0}"
        let checksum = Checksum::calculate(b"159x48,0,0{79x48,0,0,79x48,80,0}");
        assert_eq!("bb62", checksum.as_string());
    }
}
