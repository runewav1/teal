//! Glyph Protocol responses and wire formatting.
//!
//! This is a port of `src/terminal/apc/glyph/response.zig`.

use std::fmt;

/// Query response coverage state for a codepoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Coverage {
    /// A system font covers the codepoint.
    pub system: bool,

    /// A session glyph registration covers the codepoint.
    pub glossary: bool,
}

impl Coverage {
    /// No system font or registered glyph covers the codepoint.
    pub const FREE: Coverage = Coverage {
        system: false,
        glossary: false,
    };

    /// Parse the query response coverage list from its comma-separated form.
    /// Unknown coverage names are ignored for forward compatibility.
    pub fn parse(value: &[u8]) -> Coverage {
        let mut result = Coverage::FREE;
        for name in value.split(|&byte| byte == b',') {
            if name == b"system" {
                result.system = true;
            } else if name == b"glossary" {
                result.glossary = true;
            }
        }

        result
    }
}

/// Response to a glyph APC request, formatted for the wire protocol.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Response {
    /// Support query response listing supported payload formats.
    Support { fmt: Formats },

    /// Codepoint coverage query response.
    Query { cp: u32, status: Coverage },

    /// Glyph registration response (success or error).
    Register {
        cp: u32,
        status: Status,
        reason: Option<Reason>,
    },

    /// Registration clear response.
    Clear {
        status: Status,
        reason: Option<String>,
    },
}

impl Response {
    /// Recommended fixed buffer size for formatting a Glyph Protocol response.
    ///
    /// Glyph Protocol responses contain only framing plus bounded scalar
    /// fields: a u21 codepoint as hex, a decimal u8 status, a small fixed set
    /// of supported format names, coverage names, and the reason names
    /// produced by the executor. 1024 bytes is therefore far above the
    /// longest response we can emit today, while still being small enough for
    /// stack allocation in stream handlers. If callers construct responses
    /// with arbitrary `.other` or clear reason strings, they must ensure those
    /// strings fit.
    pub const MAX_WIRE_BYTES: usize = 1024;

    /// Write the response in the glyph APC wire format to `writer`.
    ///
    /// The framing is: `ESC _ 25a1 ; <verb> ; <key=value>* ESC \`
    pub fn write_wire<W: fmt::Write>(&self, writer: &mut W) -> fmt::Result {
        writer.write_str("\x1b_25a1;")?;
        match self {
            Response::Support { fmt } => {
                // From the spec:
                // Order is not significant; clients MUST treat the value as a
                // set. An empty fmt= value means the terminal recognises
                // Glyph Protocol but currently advertises no payload formats
                // — every r will be rejected. Clients MUST ignore names they
                // do not recognise rather than failing the reply, so future
                // format names are forward-compatible.
                writer.write_str("s;fmt=")?;
                let mut first = true;
                if fmt.glyf {
                    first = false;
                    writer.write_str("glyf")?;
                }
                if fmt.colrv0 {
                    if !first {
                        writer.write_char(',')?;
                    }
                    first = false;
                    writer.write_str("colrv0")?;
                }
                if fmt.colrv1 {
                    if !first {
                        writer.write_char(',')?;
                    }
                    writer.write_str("colrv1")?;
                }
            }
            Response::Query { cp, status } => {
                // status is a comma-separated list of coverage names — the
                // set of sources that can render cp in this session. Order is
                // not significant; clients MUST treat the value as a set.
                write!(writer, "q;cp={cp:x};status=")?;
                let mut first = true;
                if status.system {
                    first = false;
                    writer.write_str("system")?;
                }
                if status.glossary {
                    if !first {
                        writer.write_char(',')?;
                    }
                    writer.write_str("glossary")?;
                }
            }
            Response::Register { cp, status, reason } => {
                write!(writer, "r;cp={cp:x};status={}", status.0)?;
                if let Some(reason) = reason {
                    writer.write_str(";reason=")?;
                    writer.write_str(reason.name())?;
                }
            }
            Response::Clear { status, reason } => {
                write!(writer, "c;status={}", status.0)?;
                if let Some(reason) = reason {
                    writer.write_str(";reason=")?;
                    writer.write_str(reason)?;
                }
            }
        }
        writer.write_str("\x1b\\")
    }

    /// Format the response into a new `String` in the glyph APC wire format.
    pub fn format_wire(&self) -> String {
        let mut result = String::new();
        self.write_wire(&mut result)
            .expect("writing to a String cannot fail");
        result
    }
}

/// Supported payload formats advertised by a support response.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Formats {
    /// TrueType simple glyph outlines (required in v1).
    pub glyf: bool,

    /// COLR v0 layered flat-colour glyphs.
    pub colrv0: bool,

    /// COLR v1 paint-graph glyphs.
    pub colrv1: bool,
}

/// Result status of a register or clear operation.
///
/// The protocol allows arbitrary decimal `u8` status values, so this is a
/// newtype rather than a closed enum.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Status(pub u8);

impl Status {
    /// The operation completed successfully.
    pub const OK: Status = Status(0);

    /// A generic or unspecified error occurred.
    pub const ERR: Status = Status(1);
}

/// Register error reason codes defined by Glyph Protocol §6.2.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reason {
    /// `cp` is not in any PUA range.
    OutOfNamespace,

    /// Payload contains composite glyphs.
    CompositeUnsupported,

    /// Payload contains hinting instructions.
    HintingUnsupported,

    /// Payload failed to parse as the declared `fmt`.
    MalformedPayload,

    /// Payload exceeds 64 KiB after base64 decoding.
    PayloadTooLarge,

    /// A reason code not known by this version of the terminal.
    Other(String),
}

impl Reason {
    /// Return the wire-format reason name.
    pub fn name(&self) -> &str {
        match self {
            Reason::OutOfNamespace => "out_of_namespace",
            Reason::CompositeUnsupported => "composite_unsupported",
            Reason::HintingUnsupported => "hinting_unsupported",
            Reason::MalformedPayload => "malformed_payload",
            Reason::PayloadTooLarge => "payload_too_large",
            Reason::Other(value) => value,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn support_formats_default_to_no_advertised_formats() {
        let formats = Formats::default();
        assert!(!formats.glyf);
        assert!(!formats.colrv0);
        assert!(!formats.colrv1);
    }

    #[test]
    fn response_support_format_wire() {
        let response = Response::Support {
            fmt: Formats {
                glyf: true,
                colrv0: true,
                colrv1: false,
            },
        };
        assert_eq!("\x1b_25a1;s;fmt=glyf,colrv0\x1b\\", response.format_wire());
    }

    #[test]
    fn response_support_format_wire_with_no_formats() {
        let response = Response::Support {
            fmt: Formats::default(),
        };
        assert_eq!("\x1b_25a1;s;fmt=\x1b\\", response.format_wire());
    }

    #[test]
    fn response_query_format_wire() {
        let response = Response::Query {
            cp: 0xE0A0,
            status: Coverage {
                system: true,
                glossary: true,
            },
        };
        assert_eq!(
            "\x1b_25a1;q;cp=e0a0;status=system,glossary\x1b\\",
            response.format_wire()
        );
    }

    #[test]
    fn response_query_format_wire_with_no_coverage() {
        let response = Response::Query {
            cp: 0xE0A0,
            status: Coverage::FREE,
        };
        assert_eq!("\x1b_25a1;q;cp=e0a0;status=\x1b\\", response.format_wire());
    }

    #[test]
    fn coverage_parses_comma_separated_names() {
        assert_eq!(Coverage::FREE, Coverage::parse(b""));
        assert_eq!(
            Coverage {
                system: true,
                glossary: false,
            },
            Coverage::parse(b"system")
        );
        assert_eq!(
            Coverage {
                system: false,
                glossary: true,
            },
            Coverage::parse(b"glossary")
        );
        assert_eq!(
            Coverage {
                system: true,
                glossary: true,
            },
            Coverage::parse(b"system,glossary")
        );
        assert_eq!(
            Coverage {
                system: true,
                glossary: true,
            },
            Coverage::parse(b"glossary,system")
        );
        assert_eq!(
            Coverage {
                system: true,
                glossary: false,
            },
            Coverage::parse(b"system,future")
        );
        assert_eq!(Coverage::FREE, Coverage::parse(b"future"));
    }

    #[test]
    fn response_register_success_format_wire() {
        let response = Response::Register {
            cp: 0xE0A0,
            status: Status::OK,
            reason: None,
        };
        assert_eq!("\x1b_25a1;r;cp=e0a0;status=0\x1b\\", response.format_wire());
    }

    #[test]
    fn response_register_error_format_wire() {
        let response = Response::Register {
            cp: 0xE0A0,
            status: Status::ERR,
            reason: Some(Reason::OutOfNamespace),
        };
        assert_eq!(
            "\x1b_25a1;r;cp=e0a0;status=1;reason=out_of_namespace\x1b\\",
            response.format_wire()
        );
    }

    #[test]
    fn response_register_arbitrary_status_format_wire() {
        let response = Response::Register {
            cp: 0xE0A0,
            status: Status(37),
            reason: Some(Reason::PayloadTooLarge),
        };
        assert_eq!(
            "\x1b_25a1;r;cp=e0a0;status=37;reason=payload_too_large\x1b\\",
            response.format_wire()
        );
    }

    #[test]
    fn register_reason_names() {
        assert_eq!("out_of_namespace", Reason::OutOfNamespace.name());
        assert_eq!("composite_unsupported", Reason::CompositeUnsupported.name());
        assert_eq!("hinting_unsupported", Reason::HintingUnsupported.name());
        assert_eq!("malformed_payload", Reason::MalformedPayload.name());
        assert_eq!("payload_too_large", Reason::PayloadTooLarge.name());
        assert_eq!(
            "future_reason",
            Reason::Other("future_reason".to_string()).name()
        );
    }

    #[test]
    fn response_clear_format_wire() {
        let response = Response::Clear {
            status: Status::OK,
            reason: None,
        };
        assert_eq!("\x1b_25a1;c;status=0\x1b\\", response.format_wire());
    }

    #[test]
    fn response_clear_error_format_wire() {
        let response = Response::Clear {
            status: Status::ERR,
            reason: Some("out_of_namespace".to_string()),
        };
        assert_eq!(
            "\x1b_25a1;c;status=1;reason=out_of_namespace\x1b\\",
            response.format_wire()
        );
    }
}
