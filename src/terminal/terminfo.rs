//! Terminfo source data and XTGETTCAP capability responses.
//!
//! This is a port of Ghostty's `src/terminfo/Source.zig` and
//! `src/terminfo/ghostty.zig`.
//!
//! # Divergence from Ghostty
//!
//! The upstream module lives at `src/terminfo`; this port keeps it under the
//! terminal module so it is available to the terminal stream without adding a
//! new crate-level module.
//!
//! Ghostty builds the XTGETTCAP lookup as a comptime `StaticStringMap`. This
//! port stores the capability list and computes the response on demand.
//! Values follow Ghostty's encoding, including the distinction between
//! parameterized strings (returned in terminfo source form) and
//! non-parameterized strings (with terminfo escapes translated).
//!
//! Teal omits the Ghostty capabilities it does not implement:
//!
//! - `hs` (status line): Teal accepts DECSASD but drops status-line output.
//! - `mc5i` (printer): media-copy printer control is not implemented.
//! - `Su` and `Smulx`: the renderer draws only solid underlines, so colored
//!   underline support does not imply styled underlines. `Setulc` remains
//!   advertised because underline colors are rendered, as do `Smol`/`Rmol`
//!   for overlines.

/// A terminfo source entry.
#[derive(Debug, Clone, Copy)]
pub struct Source {
    /// The set of names for the terminal, in terminfo order.
    pub names: &'static [&'static str],
    /// The capabilities in this entry.
    pub capabilities: &'static [Capability],
}

/// A capability in a terminfo source entry.
#[derive(Debug, Clone, Copy)]
pub struct Capability {
    /// The terminfo capability name.
    pub name: &'static str,
    /// The capability value.
    pub value: Value,
}

/// A terminfo capability value.
#[derive(Debug, Clone, Copy)]
pub enum Value {
    /// A canceled capability, written with `@`.
    Canceled,
    /// A boolean capability, present with no value.
    Boolean,
    /// A numeric capability.
    Numeric(u32),
    /// A string capability, using terminfo source escapes.
    String(&'static str),
}

impl Source {
    /// Encode this source as a terminfo source file.
    pub fn encode(&self, out: &mut String) {
        use std::fmt::Write;

        for (i, name) in self.names.iter().enumerate() {
            if i != 0 {
                out.push('|');
            }
            out.push_str(name);
        }
        out.push_str(",\n");

        for cap in self.capabilities {
            out.push('\t');
            out.push_str(cap.name);
            match cap.value {
                Value::Canceled => out.push('@'),
                Value::Boolean => {}
                Value::Numeric(v) => {
                    let _ = write!(out, "#{v}");
                }
                Value::String(v) => {
                    let _ = write!(out, "={v}");
                }
            }
            out.push_str(",\n");
        }
    }

    /// Return the XTGETTCAP response for an uppercase hex-encoded capability
    /// key, or `None` if the key is not present.
    ///
    /// The response includes the `DCS 1 + r` framing and terminator.
    pub fn xtgettcap_response(&self, key: &[u8]) -> Option<Vec<u8>> {
        let mut key_upper = key.to_vec();
        key_upper.make_ascii_uppercase();

        // The upstream map carries these extra queryable entries in addition
        // to the source capabilities.
        if key_upper == b"544E" {
            let name = self.names.first().copied().unwrap_or("").as_bytes();
            return Some(encode_response(&key_upper, name));
        }
        if key_upper == b"436F" {
            return Some(encode_response(&key_upper, b"256"));
        }
        if key_upper == b"524742" {
            return Some(encode_response(&key_upper, b"8"));
        }

        for cap in self.capabilities {
            if !hex_eq(cap.name.as_bytes(), &key_upper) {
                continue;
            }

            let mut value = Vec::new();
            match cap.value {
                Value::Canceled => return None,
                Value::Boolean => {}
                Value::Numeric(v) => value.extend_from_slice(v.to_string().as_bytes()),
                Value::String(v) => {
                    if v.contains('%') {
                        value.extend_from_slice(v.as_bytes());
                    } else {
                        value.extend_from_slice(&decode_value(v));
                    }
                }
            }
            return Some(encode_response(&key_upper, &value));
        }

        None
    }
}

/// Portable TERM default; Teal does not require a custom terminfo entry.
pub const DEFAULT_TERM: &str = "xterm-256color";

/// Teal's queryable capabilities, adapted from Ghostty's terminfo entry.
pub const TEAL: Source = Source {
    names: &NAMES,
    capabilities: &CAPABILITIES,
};

/// Uppercase hex digits used by XTGETTCAP encoding.
const HEX_UPPER: &[u8; 16] = b"0123456789ABCDEF";

/// Encode bytes as uppercase hex.
fn hex_encode(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX_UPPER[usize::from(b >> 4)]);
        out.push(HEX_UPPER[usize::from(b & 0x0F)]);
    }
    out
}

/// Return whether `hex` is exactly the uppercase hex encoding of `bytes`.
///
/// This is the allocation-free equivalent of `hex_encode(bytes) == hex`, used
/// for the per-capability lookup so a request does not allocate once per
/// capability.
fn hex_eq(bytes: &[u8], hex: &[u8]) -> bool {
    if hex.len() != bytes.len() * 2 {
        return false;
    }

    bytes.iter().enumerate().all(|(i, &b)| {
        hex[i * 2] == HEX_UPPER[usize::from(b >> 4)]
            && hex[i * 2 + 1] == HEX_UPPER[usize::from(b & 0x0F)]
    })
}

/// Encode one XTGETTCAP response.
fn encode_response(key_hex: &[u8], value: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + key_hex.len() + value.len() * 2 + 2);
    out.extend_from_slice(b"\x1bP1+r");
    out.extend_from_slice(key_hex);
    if !value.is_empty() {
        out.push(b'=');
        out.extend_from_slice(&hex_encode(value));
    }
    out.extend_from_slice(b"\x1b\\");
    out
}

/// Decode a non-parameterized terminfo source string for XTGETTCAP.
///
/// Parameterized strings are returned unchanged by [`Source::xtgettcap_response`].
fn decode_value(value: &str) -> Vec<u8> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' => {
                let Some(&next) = bytes.get(i + 1) else {
                    out.push(b'\\');
                    break;
                };

                match next {
                    b'E' | b'e' => out.push(0x1B),
                    b'n' | b'l' => out.push(b'\n'),
                    b'r' => out.push(b'\r'),
                    b't' => out.push(b'\t'),
                    b'b' => out.push(0x08),
                    b'f' => out.push(0x0C),
                    b's' => out.push(b' '),
                    b'^' | b'\\' | b',' | b':' => out.push(next),
                    b'0'..=b'7' => {
                        let mut byte = 0u8;
                        let mut digits = 0;
                        while digits < 3 {
                            let Some(&digit @ b'0'..=b'7') = bytes.get(i + 1 + digits) else {
                                break;
                            };
                            byte = byte.wrapping_mul(8).wrapping_add(digit - b'0');
                            digits += 1;
                        }

                        // Terminfo represents NUL as 0x80 in compiled strings.
                        out.push(if byte == 0 { 0x80 } else { byte });
                        i += 1 + digits;
                        continue;
                    }
                    _ => {
                        // Keep unknown escapes intact rather than dropping data.
                        out.push(b'\\');
                        out.push(next);
                    }
                }

                i += 2;
            }
            b'^' => {
                if let Some(&next) = bytes.get(i + 1) {
                    out.push(if next == b'?' { 0x7F } else { next & 0x1F });
                    i += 2;
                } else {
                    out.push(b'^');
                    i += 1;
                }
            }
            byte => {
                out.push(byte);
                i += 1;
            }
        }
    }
    out
}

pub const NAMES: [&str; 2] = [DEFAULT_TERM, "Teal terminal emulator"];

pub const CAPABILITIES: [Capability; 266] = [
    Capability {
        name: "am",
        value: Value::Boolean,
    },
    Capability {
        name: "bce",
        value: Value::Boolean,
    },
    Capability {
        name: "ccc",
        value: Value::Boolean,
    },
    Capability {
        name: "km",
        value: Value::Boolean,
    },
    Capability {
        name: "mir",
        value: Value::Boolean,
    },
    Capability {
        name: "msgr",
        value: Value::Boolean,
    },
    Capability {
        name: "npc",
        value: Value::Boolean,
    },
    Capability {
        name: "xenl",
        value: Value::Boolean,
    },
    Capability {
        name: "AX",
        value: Value::Boolean,
    },
    Capability {
        name: "Tc",
        value: Value::Boolean,
    },
    Capability {
        name: "XT",
        value: Value::Boolean,
    },
    Capability {
        name: "fullkbd",
        value: Value::Boolean,
    },
    Capability {
        name: "colors",
        value: Value::Numeric(256),
    },
    Capability {
        name: "cols",
        value: Value::Numeric(80),
    },
    Capability {
        name: "it",
        value: Value::Numeric(8),
    },
    Capability {
        name: "lines",
        value: Value::Numeric(24),
    },
    Capability {
        name: "pairs",
        value: Value::Numeric(32767),
    },
    Capability {
        name: "acsc",
        value: Value::String(
            "++\\,\\,--..00``aaffgghhiijjkkllmmnnooppqqrrssttuuvvwwxxyyzz{{||}}~~",
        ),
    },
    Capability {
        name: "Smol",
        value: Value::String("\\E[53m"),
    },
    Capability {
        name: "Rmol",
        value: Value::String("\\E[55m"),
    },
    Capability {
        name: "Setulc",
        value: Value::String("\\E[58:2::%p1%{65536}%/%d:%p1%{256}%/%{255}%&%d:%p1%{255}%&%d%;m"),
    },
    Capability {
        name: "Ss",
        value: Value::String("\\E[%p1%d q"),
    },
    Capability {
        name: "Se",
        value: Value::String("\\E[0 q"),
    },
    Capability {
        name: "Ms",
        value: Value::String("\\E]52;%p1%s;%p2%s\\007"),
    },
    Capability {
        name: "Sync",
        value: Value::String("\\E[?2026%?%p1%{1}%-%tl%eh%;"),
    },
    Capability {
        name: "BD",
        value: Value::String("\\E[?2004l"),
    },
    Capability {
        name: "BE",
        value: Value::String("\\E[?2004h"),
    },
    Capability {
        name: "PS",
        value: Value::String("\\E[200~"),
    },
    Capability {
        name: "PE",
        value: Value::String("\\E[201~"),
    },
    Capability {
        name: "XM",
        value: Value::String("\\E[?1006;1000%?%p1%{1}%=%th%el%;"),
    },
    Capability {
        name: "xm",
        value: Value::String("\\E[<%i%p3%d;%p1%d;%p2%d;%?%p4%tM%em%;"),
    },
    Capability {
        name: "RV",
        value: Value::String("\\E[>c"),
    },
    Capability {
        name: "rv",
        value: Value::String("\\E\\\\[[0-9]+;[0-9]+;[0-9]+c"),
    },
    Capability {
        name: "XR",
        value: Value::String("\\E[>0q"),
    },
    Capability {
        name: "xr",
        value: Value::String("\\EP>\\\\|[ -~]+a\\E\\\\"),
    },
    Capability {
        name: "Enmg",
        value: Value::String("\\E[?69h"),
    },
    Capability {
        name: "Dsmg",
        value: Value::String("\\E[?69l"),
    },
    Capability {
        name: "Clmg",
        value: Value::String("\\E[s"),
    },
    Capability {
        name: "Cmg",
        value: Value::String("\\E[%i%p1%d;%p2%ds"),
    },
    Capability {
        name: "clear",
        value: Value::String("\\E[H\\E[2J"),
    },
    Capability {
        name: "E3",
        value: Value::String("\\E[3J"),
    },
    Capability {
        name: "fe",
        value: Value::String("\\E[?1004h"),
    },
    Capability {
        name: "fd",
        value: Value::String("\\E[?1004l"),
    },
    Capability {
        name: "kxIN",
        value: Value::String("\\E[I"),
    },
    Capability {
        name: "kxOUT",
        value: Value::String("\\E[O"),
    },
    Capability {
        name: "bel",
        value: Value::String("^G"),
    },
    Capability {
        name: "blink",
        value: Value::String("\\E[5m"),
    },
    Capability {
        name: "bold",
        value: Value::String("\\E[1m"),
    },
    Capability {
        name: "cbt",
        value: Value::String("\\E[Z"),
    },
    Capability {
        name: "civis",
        value: Value::String("\\E[?25l"),
    },
    Capability {
        name: "cnorm",
        value: Value::String("\\E[?12l\\E[?25h"),
    },
    Capability {
        name: "cr",
        value: Value::String("\\r"),
    },
    Capability {
        name: "csr",
        value: Value::String("\\E[%i%p1%d;%p2%dr"),
    },
    Capability {
        name: "cub",
        value: Value::String("\\E[%p1%dD"),
    },
    Capability {
        name: "cub1",
        value: Value::String("^H"),
    },
    Capability {
        name: "cud",
        value: Value::String("\\E[%p1%dB"),
    },
    Capability {
        name: "cud1",
        value: Value::String("^J"),
    },
    Capability {
        name: "cuf",
        value: Value::String("\\E[%p1%dC"),
    },
    Capability {
        name: "cuf1",
        value: Value::String("\\E[C"),
    },
    Capability {
        name: "cup",
        value: Value::String("\\E[%i%p1%d;%p2%dH"),
    },
    Capability {
        name: "cuu",
        value: Value::String("\\E[%p1%dA"),
    },
    Capability {
        name: "cuu1",
        value: Value::String("\\E[A"),
    },
    Capability {
        name: "cvvis",
        value: Value::String("\\E[?12;25h"),
    },
    Capability {
        name: "dch",
        value: Value::String("\\E[%p1%dP"),
    },
    Capability {
        name: "dch1",
        value: Value::String("\\E[P"),
    },
    Capability {
        name: "dim",
        value: Value::String("\\E[2m"),
    },
    Capability {
        name: "dl",
        value: Value::String("\\E[%p1%dM"),
    },
    Capability {
        name: "dl1",
        value: Value::String("\\E[M"),
    },
    Capability {
        name: "dsl",
        value: Value::String("\\E]2;\\007"),
    },
    Capability {
        name: "ech",
        value: Value::String("\\E[%p1%dX"),
    },
    Capability {
        name: "ed",
        value: Value::String("\\E[J"),
    },
    Capability {
        name: "el",
        value: Value::String("\\E[K"),
    },
    Capability {
        name: "el1",
        value: Value::String("\\E[1K"),
    },
    Capability {
        name: "flash",
        value: Value::String("\\E[?5h$<100/>\\E[?5l"),
    },
    Capability {
        name: "fsl",
        value: Value::String("^G"),
    },
    Capability {
        name: "home",
        value: Value::String("\\E[H"),
    },
    Capability {
        name: "hpa",
        value: Value::String("\\E[%i%p1%dG"),
    },
    Capability {
        name: "ht",
        value: Value::String("^I"),
    },
    Capability {
        name: "hts",
        value: Value::String("\\EH"),
    },
    Capability {
        name: "ich",
        value: Value::String("\\E[%p1%d@"),
    },
    Capability {
        name: "ich1",
        value: Value::String("\\E[@"),
    },
    Capability {
        name: "il",
        value: Value::String("\\E[%p1%dL"),
    },
    Capability {
        name: "il1",
        value: Value::String("\\E[L"),
    },
    Capability {
        name: "ind",
        value: Value::String("\\n"),
    },
    Capability {
        name: "indn",
        value: Value::String("\\E[%p1%dS"),
    },
    Capability {
        name: "initc",
        value: Value::String(
            "\\E]4;%p1%d;rgb\\:%p2%{255}%*%{1000}%/%2.2X/%p3%{255}%*%{1000}%/%2.2X/%p4%{255}%*%{1000}%/%2.2X\\E\\\\",
        ),
    },
    Capability {
        name: "invis",
        value: Value::String("\\E[8m"),
    },
    Capability {
        name: "oc",
        value: Value::String("\\E]104\\007"),
    },
    Capability {
        name: "op",
        value: Value::String("\\E[39;49m"),
    },
    Capability {
        name: "rc",
        value: Value::String("\\E8"),
    },
    Capability {
        name: "rep",
        value: Value::String("%p1%c\\E[%p2%{1}%-%db"),
    },
    Capability {
        name: "rev",
        value: Value::String("\\E[7m"),
    },
    Capability {
        name: "ri",
        value: Value::String("\\EM"),
    },
    Capability {
        name: "rin",
        value: Value::String("\\E[%p1%dT"),
    },
    Capability {
        name: "ritm",
        value: Value::String("\\E[23m"),
    },
    Capability {
        name: "rmacs",
        value: Value::String("\\E(B"),
    },
    Capability {
        name: "rmam",
        value: Value::String("\\E[?7l"),
    },
    Capability {
        name: "rmcup",
        value: Value::String("\\E[?1049l"),
    },
    Capability {
        name: "rmir",
        value: Value::String("\\E[4l"),
    },
    Capability {
        name: "rmkx",
        value: Value::String("\\E[?1l\\E>"),
    },
    Capability {
        name: "rmso",
        value: Value::String("\\E[27m"),
    },
    Capability {
        name: "rmul",
        value: Value::String("\\E[24m"),
    },
    Capability {
        name: "rmxx",
        value: Value::String("\\E[29m"),
    },
    Capability {
        name: "setab",
        value: Value::String("\\E[%?%p1%{8}%<%t4%p1%d%e%p1%{16}%<%t10%p1%{8}%-%d%e48;5;%p1%d%;m"),
    },
    Capability {
        name: "setaf",
        value: Value::String("\\E[%?%p1%{8}%<%t3%p1%d%e%p1%{16}%<%t9%p1%{8}%-%d%e38;5;%p1%d%;m"),
    },
    Capability {
        name: "setrgbb",
        value: Value::String("\\E[48:2:%p1%d:%p2%d:%p3%dm"),
    },
    Capability {
        name: "setrgbf",
        value: Value::String("\\E[38:2:%p1%d:%p2%d:%p3%dm"),
    },
    Capability {
        name: "sgr",
        value: Value::String(
            "%?%p9%t\\E(0%e\\E(B%;\\E[0%?%p6%t;1%;%?%p5%t;2%;%?%p2%t;4%;%?%p1%p3%|%t;7%;%?%p4%t;5%;%?%p7%t;8%;m",
        ),
    },
    Capability {
        name: "sgr0",
        value: Value::String("\\E(B\\E[m"),
    },
    Capability {
        name: "sitm",
        value: Value::String("\\E[3m"),
    },
    Capability {
        name: "smacs",
        value: Value::String("\\E(0"),
    },
    Capability {
        name: "smam",
        value: Value::String("\\E[?7h"),
    },
    Capability {
        name: "smcup",
        value: Value::String("\\E[?1049h"),
    },
    Capability {
        name: "smir",
        value: Value::String("\\E[4h"),
    },
    Capability {
        name: "smkx",
        value: Value::String("\\E[?1h\\E="),
    },
    Capability {
        name: "smso",
        value: Value::String("\\E[7m"),
    },
    Capability {
        name: "smul",
        value: Value::String("\\E[4m"),
    },
    Capability {
        name: "smxx",
        value: Value::String("\\E[9m"),
    },
    Capability {
        name: "tbc",
        value: Value::String("\\E[3g"),
    },
    Capability {
        name: "tsl",
        value: Value::String("\\E]2;"),
    },
    Capability {
        name: "u6",
        value: Value::String("\\E[%i%d;%dR"),
    },
    Capability {
        name: "u7",
        value: Value::String("\\E[6n"),
    },
    Capability {
        name: "u8",
        value: Value::String("\\E[?%[;0123456789]c"),
    },
    Capability {
        name: "u9",
        value: Value::String("\\E[c"),
    },
    Capability {
        name: "vpa",
        value: Value::String("\\E[%i%p1%dd"),
    },
    Capability {
        name: "kDC",
        value: Value::String("\\E[3;2~"),
    },
    Capability {
        name: "kDC3",
        value: Value::String("\\E[3;3~"),
    },
    Capability {
        name: "kDC4",
        value: Value::String("\\E[3;4~"),
    },
    Capability {
        name: "kDC5",
        value: Value::String("\\E[3;5~"),
    },
    Capability {
        name: "kDC6",
        value: Value::String("\\E[3;6~"),
    },
    Capability {
        name: "kDC7",
        value: Value::String("\\E[3;7~"),
    },
    Capability {
        name: "kDN",
        value: Value::String("\\E[1;2B"),
    },
    Capability {
        name: "kDN3",
        value: Value::String("\\E[1;3B"),
    },
    Capability {
        name: "kDN4",
        value: Value::String("\\E[1;4B"),
    },
    Capability {
        name: "kDN5",
        value: Value::String("\\E[1;5B"),
    },
    Capability {
        name: "kDN6",
        value: Value::String("\\E[1;6B"),
    },
    Capability {
        name: "kDN7",
        value: Value::String("\\E[1;7B"),
    },
    Capability {
        name: "kEND",
        value: Value::String("\\E[1;2F"),
    },
    Capability {
        name: "kEND3",
        value: Value::String("\\E[1;3F"),
    },
    Capability {
        name: "kEND4",
        value: Value::String("\\E[1;4F"),
    },
    Capability {
        name: "kEND5",
        value: Value::String("\\E[1;5F"),
    },
    Capability {
        name: "kEND6",
        value: Value::String("\\E[1;6F"),
    },
    Capability {
        name: "kEND7",
        value: Value::String("\\E[1;7F"),
    },
    Capability {
        name: "kHOM",
        value: Value::String("\\E[1;2H"),
    },
    Capability {
        name: "kHOM3",
        value: Value::String("\\E[1;3H"),
    },
    Capability {
        name: "kHOM4",
        value: Value::String("\\E[1;4H"),
    },
    Capability {
        name: "kHOM5",
        value: Value::String("\\E[1;5H"),
    },
    Capability {
        name: "kHOM6",
        value: Value::String("\\E[1;6H"),
    },
    Capability {
        name: "kHOM7",
        value: Value::String("\\E[1;7H"),
    },
    Capability {
        name: "kIC",
        value: Value::String("\\E[2;2~"),
    },
    Capability {
        name: "kIC3",
        value: Value::String("\\E[2;3~"),
    },
    Capability {
        name: "kIC4",
        value: Value::String("\\E[2;4~"),
    },
    Capability {
        name: "kIC5",
        value: Value::String("\\E[2;5~"),
    },
    Capability {
        name: "kIC6",
        value: Value::String("\\E[2;6~"),
    },
    Capability {
        name: "kIC7",
        value: Value::String("\\E[2;7~"),
    },
    Capability {
        name: "kLFT",
        value: Value::String("\\E[1;2D"),
    },
    Capability {
        name: "kLFT3",
        value: Value::String("\\E[1;3D"),
    },
    Capability {
        name: "kLFT4",
        value: Value::String("\\E[1;4D"),
    },
    Capability {
        name: "kLFT5",
        value: Value::String("\\E[1;5D"),
    },
    Capability {
        name: "kLFT6",
        value: Value::String("\\E[1;6D"),
    },
    Capability {
        name: "kLFT7",
        value: Value::String("\\E[1;7D"),
    },
    Capability {
        name: "kNXT",
        value: Value::String("\\E[6;2~"),
    },
    Capability {
        name: "kNXT3",
        value: Value::String("\\E[6;3~"),
    },
    Capability {
        name: "kNXT4",
        value: Value::String("\\E[6;4~"),
    },
    Capability {
        name: "kNXT5",
        value: Value::String("\\E[6;5~"),
    },
    Capability {
        name: "kNXT6",
        value: Value::String("\\E[6;6~"),
    },
    Capability {
        name: "kNXT7",
        value: Value::String("\\E[6;7~"),
    },
    Capability {
        name: "kPRV",
        value: Value::String("\\E[5;2~"),
    },
    Capability {
        name: "kPRV3",
        value: Value::String("\\E[5;3~"),
    },
    Capability {
        name: "kPRV4",
        value: Value::String("\\E[5;4~"),
    },
    Capability {
        name: "kPRV5",
        value: Value::String("\\E[5;5~"),
    },
    Capability {
        name: "kPRV6",
        value: Value::String("\\E[5;6~"),
    },
    Capability {
        name: "kPRV7",
        value: Value::String("\\E[5;7~"),
    },
    Capability {
        name: "kRIT",
        value: Value::String("\\E[1;2C"),
    },
    Capability {
        name: "kRIT3",
        value: Value::String("\\E[1;3C"),
    },
    Capability {
        name: "kRIT4",
        value: Value::String("\\E[1;4C"),
    },
    Capability {
        name: "kRIT5",
        value: Value::String("\\E[1;5C"),
    },
    Capability {
        name: "kRIT6",
        value: Value::String("\\E[1;6C"),
    },
    Capability {
        name: "kRIT7",
        value: Value::String("\\E[1;7C"),
    },
    Capability {
        name: "kUP",
        value: Value::String("\\E[1;2A"),
    },
    Capability {
        name: "kUP3",
        value: Value::String("\\E[1;3A"),
    },
    Capability {
        name: "kUP4",
        value: Value::String("\\E[1;4A"),
    },
    Capability {
        name: "kUP5",
        value: Value::String("\\E[1;5A"),
    },
    Capability {
        name: "kUP6",
        value: Value::String("\\E[1;6A"),
    },
    Capability {
        name: "kUP7",
        value: Value::String("\\E[1;7A"),
    },
    Capability {
        name: "kbs",
        value: Value::String("^?"),
    },
    Capability {
        name: "kcbt",
        value: Value::String("\\E[Z"),
    },
    Capability {
        name: "kcub1",
        value: Value::String("\\EOD"),
    },
    Capability {
        name: "kcud1",
        value: Value::String("\\EOB"),
    },
    Capability {
        name: "kcuf1",
        value: Value::String("\\EOC"),
    },
    Capability {
        name: "kcuu1",
        value: Value::String("\\EOA"),
    },
    Capability {
        name: "kdch1",
        value: Value::String("\\E[3~"),
    },
    Capability {
        name: "kend",
        value: Value::String("\\EOF"),
    },
    Capability {
        name: "kent",
        value: Value::String("\\EOM"),
    },
    Capability {
        name: "kf1",
        value: Value::String("\\EOP"),
    },
    Capability {
        name: "kf10",
        value: Value::String("\\E[21~"),
    },
    Capability {
        name: "kf11",
        value: Value::String("\\E[23~"),
    },
    Capability {
        name: "kf12",
        value: Value::String("\\E[24~"),
    },
    Capability {
        name: "kf13",
        value: Value::String("\\E[1;2P"),
    },
    Capability {
        name: "kf14",
        value: Value::String("\\E[1;2Q"),
    },
    Capability {
        name: "kf15",
        value: Value::String("\\E[1;2R"),
    },
    Capability {
        name: "kf16",
        value: Value::String("\\E[1;2S"),
    },
    Capability {
        name: "kf17",
        value: Value::String("\\E[15;2~"),
    },
    Capability {
        name: "kf18",
        value: Value::String("\\E[17;2~"),
    },
    Capability {
        name: "kf19",
        value: Value::String("\\E[18;2~"),
    },
    Capability {
        name: "kf2",
        value: Value::String("\\EOQ"),
    },
    Capability {
        name: "kf20",
        value: Value::String("\\E[19;2~"),
    },
    Capability {
        name: "kf21",
        value: Value::String("\\E[20;2~"),
    },
    Capability {
        name: "kf22",
        value: Value::String("\\E[21;2~"),
    },
    Capability {
        name: "kf23",
        value: Value::String("\\E[23;2~"),
    },
    Capability {
        name: "kf24",
        value: Value::String("\\E[24;2~"),
    },
    Capability {
        name: "kf25",
        value: Value::String("\\E[1;5P"),
    },
    Capability {
        name: "kf26",
        value: Value::String("\\E[1;5Q"),
    },
    Capability {
        name: "kf27",
        value: Value::String("\\E[1;5R"),
    },
    Capability {
        name: "kf28",
        value: Value::String("\\E[1;5S"),
    },
    Capability {
        name: "kf29",
        value: Value::String("\\E[15;5~"),
    },
    Capability {
        name: "kf3",
        value: Value::String("\\EOR"),
    },
    Capability {
        name: "kf30",
        value: Value::String("\\E[17;5~"),
    },
    Capability {
        name: "kf31",
        value: Value::String("\\E[18;5~"),
    },
    Capability {
        name: "kf32",
        value: Value::String("\\E[19;5~"),
    },
    Capability {
        name: "kf33",
        value: Value::String("\\E[20;5~"),
    },
    Capability {
        name: "kf34",
        value: Value::String("\\E[21;5~"),
    },
    Capability {
        name: "kf35",
        value: Value::String("\\E[23;5~"),
    },
    Capability {
        name: "kf36",
        value: Value::String("\\E[24;5~"),
    },
    Capability {
        name: "kf37",
        value: Value::String("\\E[1;6P"),
    },
    Capability {
        name: "kf38",
        value: Value::String("\\E[1;6Q"),
    },
    Capability {
        name: "kf39",
        value: Value::String("\\E[1;6R"),
    },
    Capability {
        name: "kf4",
        value: Value::String("\\EOS"),
    },
    Capability {
        name: "kf40",
        value: Value::String("\\E[1;6S"),
    },
    Capability {
        name: "kf41",
        value: Value::String("\\E[15;6~"),
    },
    Capability {
        name: "kf42",
        value: Value::String("\\E[17;6~"),
    },
    Capability {
        name: "kf43",
        value: Value::String("\\E[18;6~"),
    },
    Capability {
        name: "kf44",
        value: Value::String("\\E[19;6~"),
    },
    Capability {
        name: "kf45",
        value: Value::String("\\E[20;6~"),
    },
    Capability {
        name: "kf46",
        value: Value::String("\\E[21;6~"),
    },
    Capability {
        name: "kf47",
        value: Value::String("\\E[23;6~"),
    },
    Capability {
        name: "kf48",
        value: Value::String("\\E[24;6~"),
    },
    Capability {
        name: "kf49",
        value: Value::String("\\E[1;3P"),
    },
    Capability {
        name: "kf5",
        value: Value::String("\\E[15~"),
    },
    Capability {
        name: "kf50",
        value: Value::String("\\E[1;3Q"),
    },
    Capability {
        name: "kf51",
        value: Value::String("\\E[1;3R"),
    },
    Capability {
        name: "kf52",
        value: Value::String("\\E[1;3S"),
    },
    Capability {
        name: "kf53",
        value: Value::String("\\E[15;3~"),
    },
    Capability {
        name: "kf54",
        value: Value::String("\\E[17;3~"),
    },
    Capability {
        name: "kf55",
        value: Value::String("\\E[18;3~"),
    },
    Capability {
        name: "kf56",
        value: Value::String("\\E[19;3~"),
    },
    Capability {
        name: "kf57",
        value: Value::String("\\E[20;3~"),
    },
    Capability {
        name: "kf58",
        value: Value::String("\\E[21;3~"),
    },
    Capability {
        name: "kf59",
        value: Value::String("\\E[23;3~"),
    },
    Capability {
        name: "kf6",
        value: Value::String("\\E[17~"),
    },
    Capability {
        name: "kf60",
        value: Value::String("\\E[24;3~"),
    },
    Capability {
        name: "kf61",
        value: Value::String("\\E[1;4P"),
    },
    Capability {
        name: "kf62",
        value: Value::String("\\E[1;4Q"),
    },
    Capability {
        name: "kf63",
        value: Value::String("\\E[1;4R"),
    },
    Capability {
        name: "kf7",
        value: Value::String("\\E[18~"),
    },
    Capability {
        name: "kf8",
        value: Value::String("\\E[19~"),
    },
    Capability {
        name: "kf9",
        value: Value::String("\\E[20~"),
    },
    Capability {
        name: "khome",
        value: Value::String("\\EOH"),
    },
    Capability {
        name: "kich1",
        value: Value::String("\\E[2~"),
    },
    Capability {
        name: "kind",
        value: Value::String("\\E[1;2B"),
    },
    Capability {
        name: "kmous",
        value: Value::String("\\E[<"),
    },
    Capability {
        name: "knp",
        value: Value::String("\\E[6~"),
    },
    Capability {
        name: "kpp",
        value: Value::String("\\E[5~"),
    },
    Capability {
        name: "kri",
        value: Value::String("\\E[1;2A"),
    },
    Capability {
        name: "rs1",
        value: Value::String("\\E]\\E\\\\\\Ec"),
    },
    Capability {
        name: "sc",
        value: Value::String("\\E7"),
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    fn test_source() -> Source {
        Source {
            names: &["ghostty", "xterm-ghostty", "Ghostty"],
            capabilities: &[
                Capability {
                    name: "am",
                    value: Value::Boolean,
                },
                Capability {
                    name: "colors",
                    value: Value::Numeric(256),
                },
                Capability {
                    name: "kx",
                    value: Value::String("^?"),
                },
                Capability {
                    name: "kbs",
                    value: Value::String("^H"),
                },
                Capability {
                    name: "kf1",
                    value: Value::String("\\EOP"),
                },
                Capability {
                    name: "Smulx",
                    value: Value::String("\\E[4:%p1%dm"),
                },
            ],
        }
    }

    fn response(src: Source, key: &str) -> Option<Vec<u8>> {
        src.xtgettcap_response(&hex_encode(key.as_bytes()))
    }

    #[test]
    fn xtgettcap_map() {
        let src = test_source();
        assert_eq!(Some(b"\x1bP1+r616D\x1b\\".to_vec()), response(src, "am"));
        assert_eq!(Some(b"\x1bP1+r6B78=7F\x1b\\".to_vec()), response(src, "kx"));
        assert_eq!(
            Some(b"\x1bP1+r6B6273=08\x1b\\".to_vec()),
            response(src, "kbs")
        );
        assert_eq!(
            Some(b"\x1bP1+r6B6631=1B4F50\x1b\\".to_vec()),
            response(src, "kf1")
        );
        assert_eq!(
            Some(b"\x1bP1+r536D756C78=5C455B343A25703125646D\x1b\\".to_vec()),
            response(src, "Smulx")
        );
    }

    #[test]
    fn xtgettcap_unescapes_nonparameterized_values() {
        // Real table entries that use terminfo source escapes rather than
        // parameter substitutions.
        assert_eq!(
            Some(b"\x1bP1+r6372=0D\x1b\\".to_vec()),
            response(TEAL, "cr")
        );
        assert_eq!(
            Some(b"\x1bP1+r696E64=0A\x1b\\".to_vec()),
            response(TEAL, "ind")
        );
        assert_eq!(
            Some(b"\x1bP1+r6F63=1B5D31303407\x1b\\".to_vec()),
            response(TEAL, "oc")
        );
        assert_eq!(
            Some(b"\x1bP1+r64736C=1B5D323B07\x1b\\".to_vec()),
            response(TEAL, "dsl")
        );
        assert_eq!(
            Some(encode_response(
                &hex_encode(b"rv"),
                b"\x1b\\[[0-9]+;[0-9]+;[0-9]+c"
            )),
            response(TEAL, "rv")
        );
        assert_eq!(
            Some(encode_response(
                &hex_encode(b"xr"),
                b"\x1bP>\\|[ -~]+a\x1b\\"
            )),
            response(TEAL, "xr")
        );
        assert_eq!(
            Some(encode_response(
                &hex_encode(b"acsc"),
                b"++,,--..00``aaffgghhiijjkkllmmnnooppqqrrssttuuvvwwxxyyzz{{||}}~~"
            )),
            response(TEAL, "acsc")
        );
    }

    #[test]
    fn decodes_terminfo_source_escapes() {
        assert_eq!(decode_value("\\E\\e"), b"\x1b\x1b");
        assert_eq!(decode_value("\\n\\l"), b"\n\n");
        assert_eq!(decode_value("\\r\\t\\b\\f\\s"), b"\r\t\x08\x0c ");
        assert_eq!(decode_value("\\^"), b"^");
        assert_eq!(decode_value("\\\\"), b"\\");
        assert_eq!(decode_value("\\,"), b",");
        assert_eq!(decode_value("\\:"), b":");
        assert_eq!(decode_value("\\007"), b"\x07");
        assert_eq!(decode_value("^?"), b"\x7f");
        assert_eq!(decode_value("^A"), b"\x01");
        assert_eq!(decode_value("\\0"), b"\x80");
    }

    #[test]
    fn xtgettcap_parameterized_values_keep_source_form() {
        assert_eq!(
            Some(encode_response(
                &hex_encode(b"Ms"),
                b"\\E]52;%p1%s;%p2%s\\007"
            )),
            response(TEAL, "Ms")
        );
        assert_eq!(
            Some(encode_response(&hex_encode(b"Ss"), b"\\E[%p1%d q")),
            response(TEAL, "Ss")
        );
    }

    #[test]
    fn encode() {
        let src = Source {
            names: &["ghostty", "xterm-ghostty", "Ghostty"],
            capabilities: &[
                Capability {
                    name: "am",
                    value: Value::Boolean,
                },
                Capability {
                    name: "ccc",
                    value: Value::Canceled,
                },
                Capability {
                    name: "colors",
                    value: Value::Numeric(256),
                },
                Capability {
                    name: "bel",
                    value: Value::String("^G"),
                },
            ],
        };

        let mut out = String::new();
        src.encode(&mut out);
        assert_eq!(
            "ghostty|xterm-ghostty|Ghostty,\n\
             \tam,\n\
             \tccc@,\n\
             \tcolors#256,\n\
             \tbel=^G,\n",
            out
        );
    }
}
