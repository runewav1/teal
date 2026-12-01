//! tmux control mode parser.
//!
//! This is a port of `src/terminal/tmux/control.zig`. See tmux(1) for the
//! control mode protocol. This module only parses the byte stream; establishing
//! the connection (exec, socket, ...) is left to the caller.
//!
//! # Divergence from Ghostty
//!
//! - Ghostty matches the structured notifications with Oniguruma regular
//!   expressions. This port uses hand-written matchers for the same patterns.
//!   Anchoring, greediness, and the "at least one character" rules of `.+`
//!   are preserved so the accepted syntax and parsed values are identical:
//!
//!   | pattern | matcher |
//!   | --- | --- |
//!   | `^%session-changed \$([0-9]+) (.+)$` | prefix, first space, decimal id, non-empty name |
//!   | `^%layout-change @([0-9]+) (.+) (.+) (.*)$` | prefix, id, then split the three remaining captures from the right (greedy `.+`/`.*`) |
//!   | `^%window-add @([0-9]+)$` | prefix and an all-decimal remainder |
//!   | `^%window-renamed @([0-9]+) (.+)$` | prefix, first space, decimal id, non-empty name |
//!   | `^%window-pane-changed @([0-9]+) %([0-9]+)$` | prefix, ` @`/` %` separators, decimal ids |
//!   | `^%client-detached (.+)$` | prefix and a non-empty remainder |
//!   | `^%client-session-changed (.+) \$([0-9]+) (.+)$` | rightmost ` $<id> ` that leaves a non-empty client and name (greedy client capture) |
//!
//!   Notifications that upstream parses without a regular expression keep the
//!   same byte-level rules (decimal id validation, exact `%sessions-changed`,
//!   block terminator token count, and so on).
//! - Notifications own their text (`String`/`Vec<u8>`) instead of borrowing the
//!   parser buffer. This keeps the Rust API free of a lifetime tied to the
//!   parser. Pane output stays a `Vec<u8>` because tmux passes pane bytes
//!   through verbatim and they need not be valid UTF-8. Textual notifications
//!   are UTF-8; invalid sequences are replaced rather than rejected.
//! - Allocation failure aborts in Rust, so the only `put` error mirrors the
//!   upstream buffer-limit tripwire: [`ControlError::OutOfMemory`].

/// A tmux control mode parser.
///
/// The parser is a byte-at-a-time state machine. It starts [`State::Idle`],
/// switches to [`State::Notification`] when a line starts with `%`, accumulates
/// the body of `%begin`/`%end` blocks in [`State::Block`], and permanently moves
/// to [`State::Broken`] if it sees unexpected input or exceeds the buffer
/// limit.
#[derive(Debug)]
pub struct ControlParser {
    /// Current parser state.
    pub state: State,

    /// In-progress notification or block data.
    buffer: Vec<u8>,

    /// Maximum stored bytes before the parser becomes broken.
    pub max_bytes: usize,
}

/// The parser state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Outside an active notification. Any byte other than `%` at a line start
    /// is unexpected control mode output.
    Idle,

    /// Inside an active notification started by `%`.
    Notification,

    /// Inside a `%begin`/`%end` (or `%error`) block.
    Block,

    /// Unrecoverable input. All further bytes are dropped.
    Broken,
}

impl Default for ControlParser {
    fn default() -> Self {
        Self::new()
    }
}

/// The only error [`ControlParser::put`] can produce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlError {
    /// The configured buffer limit was exceeded. The parser is now broken.
    OutOfMemory,
}

impl ControlParser {
    /// Create a parser with the default one MiB limit.
    pub const fn new() -> Self {
        Self {
            state: State::Idle,
            buffer: Vec::new(),
            max_bytes: 1024 * 1024,
        }
    }

    /// Release parser state. Owned Rust values are released on drop.
    pub fn deinit(self) {}

    /// Feed one byte.
    ///
    /// Returns a notification when a line or block completed. The first time
    /// the buffer limit is exceeded the parser reports
    /// [`ControlError::OutOfMemory`] and becomes broken; later calls return
    /// `Ok(None)`.
    pub fn put(&mut self, byte: u8) -> Result<Option<ControlNotification>, ControlError> {
        if self.state == State::Broken {
            return Ok(None);
        }

        match self.state {
            State::Broken => return Ok(None),

            State::Idle => {
                if byte != b'%' {
                    self.broken();
                    return Ok(Some(ControlNotification::Exit));
                }

                self.buffer.clear();
                self.state = State::Notification;
            }

            State::Notification => {
                if byte == b'\n' {
                    // A completed notification. Parsing failures are not
                    // fatal: the parser returns to idle and continues so
                    // unknown or unsupported notifications can be skipped.
                    return Ok(self.parse_notification());
                }
            }

            State::Block => {
                if byte == b'\n' {
                    let idx = self
                        .buffer
                        .iter()
                        .rposition(|&b| b == b'\n')
                        .map_or(0, |v| v + 1);
                    let line: Vec<u8> = self.buffer[idx..].to_vec();

                    if let Some(terminator) = parse_block_terminator(&line) {
                        let output = trim_end_bytes(&self.buffer[..idx], b"\r\n").to_vec();

                        // Do not clear the buffer: the notification owns a
                        // copy of the output bytes.
                        self.buffer.clear();
                        self.state = State::Idle;
                        return Ok(Some(match terminator {
                            BlockTerminator::End => ControlNotification::BlockEnd(output),
                            BlockTerminator::Err => ControlNotification::BlockErr(output),
                        }));
                    }

                    // Not a terminator, keep accumulating.
                }
            }
        }

        // Only enforce the limit on bytes we actually store, so a line
        // filling the buffer exactly can still be terminated.
        if self.buffer.len() >= self.max_bytes {
            self.broken();
            return Err(ControlError::OutOfMemory);
        }

        self.buffer.push(byte);
        Ok(None)
    }

    fn parse_notification(&mut self) -> Option<ControlNotification> {
        let line: Vec<u8> = {
            let mut line = self.buffer.as_slice();
            if line.last() == Some(&b'\r') {
                line = &line[..line.len() - 1];
            }
            line.to_vec()
        };
        let cmd_end = line.iter().position(|&b| b == b' ').unwrap_or(line.len());
        let cmd = &line[..cmd_end];

        let result = match cmd {
            b"%begin" => {
                // tmux guarantees begin/end ordering; the rest of the
                // metadata is intentionally not validated here.
                self.state = State::Block;
                self.buffer.clear();
                return None;
            }

            b"%output" => self.parse_output(&line),

            b"%session-changed" => self.parse_session_changed(&line),

            b"%sessions-changed" => {
                if line != b"%sessions-changed" {
                    None
                } else {
                    Some(ControlNotification::SessionsChanged)
                }
            }

            b"%layout-change" => self.parse_layout_change(&line),

            b"%window-add" => self.parse_window_add(&line),

            b"%window-close" | b"%unlinked-window-close" => self.parse_window_close(&line, cmd),

            b"%window-renamed" => self.parse_window_renamed(&line),

            b"%window-pane-changed" => self.parse_window_pane_changed(&line),

            b"%session-window-changed" => self.parse_session_window_changed(&line),

            b"%client-detached" => self.parse_client_detached(&line),

            b"%exit" => {
                // tmux and htm both emit %exit when the control client
                // should leave control mode. Any reason string is dropped.
                Some(ControlNotification::Exit)
            }

            b"%client-session-changed" => self.parse_client_session_changed(&line),

            // Unknown notification: clear and continue.
            _ => None,
        };

        self.buffer.clear();
        self.state = State::Idle;
        result
    }

    fn parse_output(&self, line: &[u8]) -> Option<ControlNotification> {
        // `%output %<pane> <data>`. Data is the rest of the line and may be
        // empty. It is not necessarily valid UTF-8, so keep raw bytes.
        let prefix = b"%output %";
        let rest = line.strip_prefix(prefix)?;
        let split = rest.iter().position(|&b| b == b' ')?;
        let pane_id = parse_decimal_id(&rest[..split])?;
        Some(ControlNotification::Output {
            pane_id,
            data: rest[split + 1..].to_vec(),
        })
    }

    fn parse_session_changed(&self, line: &[u8]) -> Option<ControlNotification> {
        let rest = line.strip_prefix(b"%session-changed $")?;
        let split = rest.iter().position(|&b| b == b' ')?;
        let id = parse_decimal_id(&rest[..split])?;
        let name = &rest[split + 1..];
        if name.is_empty() {
            return None;
        }
        Some(ControlNotification::SessionChanged {
            id,
            name: text(name),
        })
    }

    fn parse_layout_change(&self, line: &[u8]) -> Option<ControlNotification> {
        let rest = line.strip_prefix(b"%layout-change @")?;
        let split = rest.iter().position(|&b| b == b' ')?;
        let window_id = parse_decimal_id(&rest[..split])?;
        let rest = &rest[split + 1..];

        // Greedy `(.+) (.+) (.*)$`. The `.*` capture is the final token after
        // the last space. The greedy `.+` layout capture then ends at the
        // rightmost space that still leaves at least one character for the
        // visible-layout capture, and the visible capture may itself contain
        // spaces. Both `.+` captures must be non-empty.
        let last = rest.iter().rposition(|&b| b == b' ')?;
        if last < 2 {
            return None;
        }
        let raw_flags = &rest[last + 1..];
        let before = &rest[..last - 1];
        let second = before.iter().rposition(|&b| b == b' ')?;
        let layout = &rest[..second];
        let visible_layout = &rest[second + 1..last];
        if layout.is_empty() || visible_layout.is_empty() {
            return None;
        }

        Some(ControlNotification::LayoutChange {
            window_id,
            layout: text(layout),
            visible_layout: text(visible_layout),
            raw_flags: text(raw_flags),
        })
    }

    fn parse_window_add(&self, line: &[u8]) -> Option<ControlNotification> {
        let rest = line.strip_prefix(b"%window-add @")?;
        Some(ControlNotification::WindowAdd {
            id: parse_decimal_id(rest)?,
        })
    }

    fn parse_window_close(&self, line: &[u8], cmd: &[u8]) -> Option<ControlNotification> {
        let prefix: &[u8] = if cmd == b"%window-close" {
            b"%window-close @"
        } else {
            b"%unlinked-window-close @"
        };
        let rest = line.strip_prefix(prefix)?;
        Some(ControlNotification::WindowClose {
            id: parse_decimal_id(rest)?,
        })
    }

    fn parse_window_renamed(&self, line: &[u8]) -> Option<ControlNotification> {
        let rest = line.strip_prefix(b"%window-renamed @")?;
        let split = rest.iter().position(|&b| b == b' ')?;
        let id = parse_decimal_id(&rest[..split])?;
        let name = &rest[split + 1..];
        if name.is_empty() {
            return None;
        }
        Some(ControlNotification::WindowRenamed {
            id,
            name: text(name),
        })
    }

    fn parse_window_pane_changed(&self, line: &[u8]) -> Option<ControlNotification> {
        let rest = line.strip_prefix(b"%window-pane-changed @")?;
        let split = rest.windows(2).position(|w| w == b" %")?;
        let window_id = parse_decimal_id(&rest[..split])?;
        let pane_id = parse_decimal_id(&rest[split + 2..])?;
        Some(ControlNotification::WindowPaneChanged { window_id, pane_id })
    }

    fn parse_session_window_changed(&self, line: &[u8]) -> Option<ControlNotification> {
        let rest = line.strip_prefix(b"%session-window-changed $")?;
        let split = rest.windows(2).position(|w| w == b" @")?;
        let session_id = parse_decimal_id(&rest[..split])?;
        let window_id = parse_decimal_id(&rest[split + 2..])?;
        Some(ControlNotification::SessionWindowChanged {
            session_id,
            window_id,
        })
    }

    fn parse_client_detached(&self, line: &[u8]) -> Option<ControlNotification> {
        let client = line.strip_prefix(b"%client-detached ")?;
        if client.is_empty() {
            return None;
        }
        Some(ControlNotification::ClientDetached {
            client: text(client),
        })
    }

    fn parse_client_session_changed(&self, line: &[u8]) -> Option<ControlNotification> {
        let rest = line.strip_prefix(b"%client-session-changed ")?;

        // `(.+) \$([0-9]+) (.+)$` with a greedy client capture: try every
        // ` $<digits> ` separator from right to left.
        for start in (0..rest.len()).rev() {
            if !rest[start..].starts_with(b" $") {
                continue;
            }
            let client = &rest[..start];
            if client.is_empty() {
                continue;
            }
            let after = &rest[start + 2..];
            let Some(split) = after.iter().position(|&b| b == b' ') else {
                continue;
            };
            let Some(session_id) = parse_decimal_id(&after[..split]) else {
                continue;
            };
            let name = &after[split + 1..];
            if name.is_empty() {
                continue;
            }
            return Some(ControlNotification::ClientSessionChanged {
                client: text(client),
                session_id,
                name: text(name),
            });
        }

        None
    }

    fn broken(&mut self) {
        self.state = State::Broken;
        self.buffer.clear();
        self.buffer.shrink_to_fit();
    }
}

/// The kind of guard line ending a block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockTerminator {
    End,
    Err,
}

/// Block payload is raw data, so a line only terminates a block if it exactly
/// matches tmux's `%end`/`%error` guard-line shape.
fn parse_block_terminator(line_raw: &[u8]) -> Option<BlockTerminator> {
    let line = line_raw.strip_suffix(b"\r").unwrap_or(line_raw);

    // Zig's `tokenizeScalar` skips empty tokens; `split(' ')` plus a filter
    // has the same result for a space-only separator.
    let mut fields = line.split(|&b| b == b' ').filter(|field| !field.is_empty());
    let cmd = fields.next()?;
    let terminator = if cmd == b"%end" {
        BlockTerminator::End
    } else if cmd == b"%error" {
        BlockTerminator::Err
    } else {
        return None;
    };

    let time = fields.next()?;
    let command_id = fields.next()?;
    let flags = fields.next()?;
    let extra = fields.next();

    if parse_decimal_id(time).is_none()
        || parse_decimal_id(command_id).is_none()
        || parse_decimal_id(flags).is_none()
    {
        return None;
    }
    if extra.is_some() {
        return None;
    }

    Some(terminator)
}

/// A tmux numeric id: a non-empty run of decimal digits that fits in `usize`.
/// Oversized values are rejected so a hostile notification cannot crash us.
fn parse_decimal_id(text: &[u8]) -> Option<usize> {
    if text.is_empty() {
        return None;
    }
    for &byte in text {
        if !byte.is_ascii_digit() {
            return None;
        }
    }
    std::str::from_utf8(text).ok()?.parse().ok()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn trim_end_bytes<'a>(bytes: &'a [u8], set: &[u8]) -> &'a [u8] {
    let mut end = bytes.len();
    while end > 0 && set.contains(&bytes[end - 1]) {
        end -= 1;
    }
    &bytes[..end]
}

/// Possible notifications from tmux control mode. These are documented in
/// tmux(1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlNotification {
    /// Entering tmux control mode. Emitted by the DCS parser, not by tmux.
    Enter,

    /// Exit control mode. The human-readable reason is intentionally dropped.
    Exit,

    /// A command block ended successfully. Contains the raw command output.
    BlockEnd(Vec<u8>),

    /// A command block ended with `%error`. Contains the raw command output.
    BlockErr(Vec<u8>),

    /// Raw output from a pane. The data keeps tmux's escaping and is not
    /// necessarily valid UTF-8.
    Output {
        /// The tmux pane id (`%<id>`).
        pane_id: usize,
        /// Raw pane bytes.
        data: Vec<u8>,
    },

    /// The client is now attached to this session.
    SessionChanged {
        /// The tmux session id (`$<id>`).
        id: usize,
        /// The session name.
        name: String,
    },

    /// A session was created or destroyed.
    SessionsChanged,

    /// The layout of a window changed.
    LayoutChange {
        /// The tmux window id (`@<id>`).
        window_id: usize,
        /// The layout string, including its checksum.
        layout: String,
        /// The visible layout string.
        visible_layout: String,
        /// Raw layout flags.
        raw_flags: String,
    },

    /// A window was linked to the current session.
    WindowAdd {
        /// The tmux window id (`@<id>`).
        id: usize,
    },

    /// A window was closed or unlinked from the current session.
    WindowClose {
        /// The tmux window id (`@<id>`).
        id: usize,
    },

    /// A window was renamed.
    WindowRenamed {
        /// The tmux window id (`@<id>`).
        id: usize,
        /// The new name.
        name: String,
    },

    /// The active pane of a window changed.
    WindowPaneChanged {
        /// The tmux window id (`@<id>`).
        window_id: usize,
        /// The tmux pane id (`%<id>`).
        pane_id: usize,
    },

    /// The current window of a session changed.
    SessionWindowChanged {
        /// The tmux session id (`$<id>`).
        session_id: usize,
        /// The tmux window id (`@<id>`).
        window_id: usize,
    },

    /// A client detached.
    ClientDetached {
        /// The client name.
        client: String,
    },

    /// A client switched to another session.
    ClientSessionChanged {
        /// The client name.
        client: String,
        /// The tmux session id (`$<id>`).
        session_id: usize,
        /// The session name.
        name: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parser() -> ControlParser {
        ControlParser::new()
    }

    fn feed_none(parser: &mut ControlParser, bytes: &[u8]) {
        for &byte in bytes {
            assert!(
                parser.put(byte).expect("put").is_none(),
                "unexpected notification for byte {byte:#x}"
            );
        }
    }

    fn feed_expect(parser: &mut ControlParser, bytes: &[u8]) -> ControlNotification {
        feed_none(parser, bytes);
        parser.put(b'\n').expect("put").expect("notification")
    }

    #[test]
    fn tmux_begin_end_empty() {
        let mut c = parser();
        feed_none(&mut c, b"%begin 1578922740 269 1\n");
        let n = feed_expect(&mut c, b"%end 1578922740 269 1");
        assert_eq!(ControlNotification::BlockEnd(Vec::new()), n);
    }

    #[test]
    fn tmux_begin_error_empty() {
        let mut c = parser();
        feed_none(&mut c, b"%begin 1578922740 269 1\n");
        let n = feed_expect(&mut c, b"%error 1578922740 269 1");
        assert_eq!(ControlNotification::BlockErr(Vec::new()), n);
    }

    #[test]
    fn tmux_notification_exactly_max_bytes() {
        let line = b"%sessions-changed";
        let mut c = parser();
        c.max_bytes = line.len();

        // Twice, because the second '%' arrives while the buffer is still
        // full from the first notification.
        for _ in 0..2 {
            feed_none(&mut c, line);
            let n = c.put(b'\n').expect("put").expect("notification");
            assert_eq!(ControlNotification::SessionsChanged, n);
        }
    }

    #[test]
    fn tmux_block_terminator_exactly_max_bytes() {
        let block = b"hello\n%end 1578922740 269 1";
        let mut c = parser();
        c.max_bytes = block.len();
        feed_none(&mut c, b"%begin 1578922740 269 1\n");
        feed_none(&mut c, block);
        let n = c.put(b'\n').expect("put").expect("notification");
        assert_eq!(ControlNotification::BlockEnd(b"hello".to_vec()), n);
    }

    #[test]
    fn tmux_exceeding_max_bytes() {
        let line = b"%sessions-changed";
        let mut c = parser();
        c.max_bytes = line.len() - 1;
        feed_none(&mut c, &line[..line.len() - 1]);
        assert_eq!(Err(ControlError::OutOfMemory), c.put(line[line.len() - 1]));
        assert_eq!(Ok(None), c.put(b'\n'));
    }

    #[test]
    fn tmux_begin_end_data() {
        let mut c = parser();
        feed_none(&mut c, b"%begin 1578922740 269 1\n");
        feed_none(&mut c, b"hello\nworld\n");
        let n = feed_expect(&mut c, b"%end 1578922740 269 1");
        assert_eq!(ControlNotification::BlockEnd(b"hello\nworld".to_vec()), n);
    }

    #[test]
    fn tmux_block_payload_may_start_with_end() {
        let mut c = parser();
        feed_none(&mut c, b"%begin 1 1 1\n");
        feed_none(&mut c, b"%end not really\n");
        feed_none(&mut c, b"hello\n");
        let n = feed_expect(&mut c, b"%end 1 1 1");
        assert_eq!(
            ControlNotification::BlockEnd(b"%end not really\nhello".to_vec()),
            n
        );
    }

    #[test]
    fn tmux_block_payload_may_start_with_error() {
        let mut c = parser();
        feed_none(&mut c, b"%begin 1 1 1\n");
        feed_none(&mut c, b"%error not really\n");
        feed_none(&mut c, b"hello\n");
        let n = feed_expect(&mut c, b"%end 1 1 1");
        assert_eq!(
            ControlNotification::BlockEnd(b"%error not really\nhello".to_vec()),
            n
        );
    }

    #[test]
    fn tmux_block_may_terminate_with_real_error_after_misleading_payload() {
        let mut c = parser();
        feed_none(&mut c, b"%begin 1 1 1\n");
        feed_none(&mut c, b"%error not really\n");
        feed_none(&mut c, b"hello\n");
        let n = feed_expect(&mut c, b"%error 1 1 1");
        assert_eq!(
            ControlNotification::BlockErr(b"%error not really\nhello".to_vec()),
            n
        );
    }

    #[test]
    fn tmux_block_terminator_requires_exact_token_count() {
        let mut c = parser();
        feed_none(&mut c, b"%begin 1 1 1\n");
        feed_none(&mut c, b"%end 1 1 1 trailing\n");
        feed_none(&mut c, b"hello\n");
        let n = feed_expect(&mut c, b"%end 1 1 1");
        assert_eq!(
            ControlNotification::BlockEnd(b"%end 1 1 1 trailing\nhello".to_vec()),
            n
        );
    }

    #[test]
    fn tmux_block_terminator_requires_numeric_metadata() {
        let mut c = parser();
        feed_none(&mut c, b"%begin 1 1 1\n");
        feed_none(&mut c, b"%end foo bar baz\n");
        feed_none(&mut c, b"hello\n");
        let n = feed_expect(&mut c, b"%end 1 1 1");
        assert_eq!(
            ControlNotification::BlockEnd(b"%end foo bar baz\nhello".to_vec()),
            n
        );
    }

    #[test]
    fn tmux_output() {
        let mut c = parser();
        let n = feed_expect(&mut c, b"%output %42 foo bar baz");
        assert_eq!(
            ControlNotification::Output {
                pane_id: 42,
                data: b"foo bar baz".to_vec(),
            },
            n
        );
    }

    #[test]
    fn tmux_output_with_invalid_utf8() {
        let mut c = parser();
        // tmux does not escape bytes at or above 0x80, so pane output reaches
        // us as whatever bytes the application wrote.
        let n = feed_expect(&mut c, b"%output %42 a\xff\xc3b");
        assert_eq!(
            ControlNotification::Output {
                pane_id: 42,
                data: b"a\xff\xc3b".to_vec(),
            },
            n
        );
    }

    #[test]
    fn tmux_output_with_empty_data() {
        let mut c = parser();
        let n = feed_expect(&mut c, b"%output %42 ");
        assert_eq!(
            ControlNotification::Output {
                pane_id: 42,
                data: Vec::new(),
            },
            n
        );
    }

    #[test]
    fn tmux_output_rejects_an_oversized_id() {
        let mut c = parser();
        let line = b"%output %1111111111111111111111 foo";
        feed_none(&mut c, line);
        assert_eq!(Ok(None), c.put(b'\n'));
        assert_eq!(State::Idle, c.state);
    }

    #[test]
    fn tmux_output_rejects_malformed_lines() {
        let mut c = parser();
        let lines: &[&[u8]] = &[
            b"%output",
            b"%output %42",
            b"%output 42 foo",
            b"%output % foo",
            b"%output %4x2 foo",
        ];
        for line in lines {
            feed_none(&mut c, line);
            assert_eq!(Ok(None), c.put(b'\n'));
            assert_eq!(State::Idle, c.state);
        }
    }

    #[test]
    fn tmux_session_changed() {
        let mut c = parser();
        let n = feed_expect(&mut c, b"%session-changed $42 foo");
        assert_eq!(
            ControlNotification::SessionChanged {
                id: 42,
                name: "foo".to_string(),
            },
            n
        );
    }

    #[test]
    fn tmux_sessions_changed() {
        let mut c = parser();
        let n = feed_expect(&mut c, b"%sessions-changed");
        assert_eq!(ControlNotification::SessionsChanged, n);
    }

    #[test]
    fn tmux_sessions_changed_carriage_return() {
        let mut c = parser();
        let n = feed_expect(&mut c, b"%sessions-changed\r");
        assert_eq!(ControlNotification::SessionsChanged, n);
    }

    #[test]
    fn tmux_layout_change() {
        let mut c = parser();
        let n = feed_expect(
            &mut c,
            b"%layout-change @2 1234x791,0,0{617x791,0,0,0,617x791,618,0,1} 1234x791,0,0{617x791,0,0,0,617x791,618,0,1} *-",
        );
        let layout = "1234x791,0,0{617x791,0,0,0,617x791,618,0,1}";
        assert_eq!(
            ControlNotification::LayoutChange {
                window_id: 2,
                layout: layout.to_string(),
                visible_layout: layout.to_string(),
                raw_flags: "*-".to_string(),
            },
            n
        );
    }

    #[test]
    fn tmux_window_add() {
        let mut c = parser();
        let n = feed_expect(&mut c, b"%window-add @14");
        assert_eq!(ControlNotification::WindowAdd { id: 14 }, n);
    }

    #[test]
    fn tmux_window_close() {
        let mut c = parser();
        let n = feed_expect(&mut c, b"%window-close @7");
        assert_eq!(ControlNotification::WindowClose { id: 7 }, n);
    }

    #[test]
    fn tmux_unlinked_window_close() {
        let mut c = parser();
        let n = feed_expect(&mut c, b"%unlinked-window-close @2");
        assert_eq!(ControlNotification::WindowClose { id: 2 }, n);
    }

    #[test]
    fn tmux_window_close_rejects_an_oversized_id() {
        let mut c = parser();
        let line = b"%window-close @1111111111111111111111";
        feed_none(&mut c, line);
        assert_eq!(Ok(None), c.put(b'\n'));
        assert_eq!(State::Idle, c.state);
    }

    #[test]
    fn tmux_window_close_rejects_trailing_junk() {
        let mut c = parser();
        feed_none(&mut c, b"%window-close @7 extra");
        assert_eq!(Ok(None), c.put(b'\n'));
        assert_eq!(State::Idle, c.state);
    }

    #[test]
    fn tmux_window_renamed() {
        let mut c = parser();
        let n = feed_expect(&mut c, b"%window-renamed @42 bar");
        assert_eq!(
            ControlNotification::WindowRenamed {
                id: 42,
                name: "bar".to_string(),
            },
            n
        );
    }

    #[test]
    fn tmux_window_pane_changed() {
        let mut c = parser();
        let n = feed_expect(&mut c, b"%window-pane-changed @42 %2");
        assert_eq!(
            ControlNotification::WindowPaneChanged {
                window_id: 42,
                pane_id: 2,
            },
            n
        );
    }

    #[test]
    fn tmux_session_window_changed() {
        let mut c = parser();
        let n = feed_expect(&mut c, b"%session-window-changed $0 @3");
        assert_eq!(
            ControlNotification::SessionWindowChanged {
                session_id: 0,
                window_id: 3,
            },
            n
        );
    }

    #[test]
    fn tmux_session_window_changed_rejects_an_oversized_id() {
        let mut c = parser();
        let line = b"%session-window-changed $1 @1111111111111111111111";
        feed_none(&mut c, line);
        assert_eq!(Ok(None), c.put(b'\n'));
        assert_eq!(State::Idle, c.state);
    }

    #[test]
    fn tmux_exit() {
        let mut c = parser();
        let n = feed_expect(&mut c, b"%exit");
        assert_eq!(ControlNotification::Exit, n);
        assert_eq!(State::Idle, c.state);
    }

    #[test]
    fn tmux_exit_with_reason() {
        let mut c = parser();
        // tmux reasons can contain spaces ("server exited"). The reason is
        // currently dropped; the notification is still an exit.
        let n = feed_expect(&mut c, b"%exit server exited");
        assert_eq!(ControlNotification::Exit, n);
        assert_eq!(State::Idle, c.state);
    }

    #[test]
    fn tmux_client_detached() {
        let mut c = parser();
        let n = feed_expect(&mut c, b"%client-detached /dev/pts/1");
        assert_eq!(
            ControlNotification::ClientDetached {
                client: "/dev/pts/1".to_string(),
            },
            n
        );
    }

    #[test]
    fn tmux_client_session_changed() {
        let mut c = parser();
        let n = feed_expect(&mut c, b"%client-session-changed /dev/pts/1 $2 mysession");
        assert_eq!(
            ControlNotification::ClientSessionChanged {
                client: "/dev/pts/1".to_string(),
                session_id: 2,
                name: "mysession".to_string(),
            },
            n
        );
    }
}
