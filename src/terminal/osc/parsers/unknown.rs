//! Unknown OSC sequences.
//!
//! This is a port of `src/terminal/osc/parsers/unknown.zig`.

use crate::terminal::osc::{Command, Parser, State, Terminator, Unknown};

/// Build `Command::Unknown` from the bytes collected for a sequence whose
/// number the parser does not implement. Only reached when
/// `Parser::unknown_max_bytes` is nonzero.
pub(crate) fn parse(parser: &mut Parser, terminator_ch: Option<u8>) -> Option<()> {
    debug_assert!(matches!(
        parser.state,
        State::Unknown | State::UnknownTruncated
    ));

    let content = parser
        .capture
        .as_ref()
        .map(|capture| capture.trailing().to_vec())
        .unwrap_or_default();
    parser.command = Command::Unknown(Unknown {
        content,
        truncated: parser.state == State::UnknownTruncated,
        terminator: Terminator::from_char(terminator_ch),
    });
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::osc::CaptureBacking;

    fn parse_unknown(input: &[u8], max: usize, terminator_ch: Option<u8>) -> Option<Command> {
        let mut p = Parser::with_allocator();
        p.unknown_max_bytes = max;
        p.next_slice(input);
        p.end(terminator_ch).cloned()
    }

    #[test]
    fn prefix_state_names_are_the_bytes_consumed() {
        // `begin_unknown` recovers the consumed identifier from the prefix
        // state, so every prefix state must be reachable by feeding its name.
        for &state in State::ALL {
            match state {
                State::Start | State::Invalid | State::Unknown | State::UnknownTruncated => {}
                _ => {
                    let mut p = Parser::new();
                    for &ch in state.prefix_bytes() {
                        p.next(ch);
                    }
                    assert_eq!(p.state, state, "prefix {:?}", state.prefix_bytes());
                }
            }
        }
    }

    #[test]
    fn disabled_by_default() {
        let mut p = Parser::with_allocator();
        assert_eq!(p.unknown_max_bytes, 0);
        p.next_slice(b"7400;status=busy");
        assert_eq!(p.state, State::Invalid);
        assert!(p.capture.is_none());
        assert!(p.end(Some(0x07)).is_none());

        // A sequence ending on a partial number is dropped too.
        p.reset();
        p.next_slice(b"77");
        assert!(p.end(Some(0x07)).is_none());
    }

    #[test]
    fn reported() {
        struct Case {
            input: &'static [u8],
            terminator_ch: Option<u8>,
            terminator: Terminator,
        }

        let cases = [
            // Unsupported number with a body.
            Case {
                input: b"7400;status=busy",
                terminator_ch: Some(0x1B),
                terminator: Terminator::St,
            },
            // Unsupported number with no body, BEL terminated.
            Case {
                input: b"7400",
                terminator_ch: Some(0x07),
                terminator: Terminator::Bel,
            },
            // Bridge states that only lead to longer identifiers.
            Case {
                input: b"3;x",
                terminator_ch: Some(0x1B),
                terminator: Terminator::St,
            },
            Case {
                input: b"30;x",
                terminator_ch: Some(0x1B),
                terminator: Terminator::St,
            },
            Case {
                input: b"300;x",
                terminator_ch: Some(0x1B),
                terminator: Terminator::St,
            },
            Case {
                input: b"55;x",
                terminator_ch: Some(0x1B),
                terminator: Terminator::St,
            },
            Case {
                input: b"552;x",
                terminator_ch: Some(0x1B),
                terminator: Terminator::St,
            },
            Case {
                input: b"6;x",
                terminator_ch: Some(0x1B),
                terminator: Terminator::St,
            },
            Case {
                input: b"77;x",
                terminator_ch: Some(0x1B),
                terminator: Terminator::St,
            },
            // Bridge states with no body end on the prefix itself.
            Case {
                input: b"3",
                terminator_ch: Some(0x1B),
                terminator: Terminator::St,
            },
            Case {
                input: b"300",
                terminator_ch: Some(0x1B),
                terminator: Terminator::St,
            },
            Case {
                input: b"77",
                terminator_ch: Some(0x07),
                terminator: Terminator::Bel,
            },
            // Known number extended by a digit.
            Case {
                input: b"1338;x",
                terminator_ch: Some(0x1B),
                terminator: Terminator::St,
            },
            Case {
                input: b"1339",
                terminator_ch: Some(0x1B),
                terminator: Terminator::St,
            },
            // Leading zero is not a known number.
            Case {
                input: b"0133;x",
                terminator_ch: Some(0x1B),
                terminator: Terminator::St,
            },
            // Non-numeric identifier.
            Case {
                input: b"I;name",
                terminator_ch: Some(0x1B),
                terminator: Terminator::St,
            },
            // Known number followed by junk before ';'.
            Case {
                input: b"133 x",
                terminator_ch: Some(0x1B),
                terminator: Terminator::St,
            },
            // Empty identifier.
            Case {
                input: b";x",
                terminator_ch: Some(0x1B),
                terminator: Terminator::St,
            },
            // A null terminator is treated as ST.
            Case {
                input: b"7400;x",
                terminator_ch: None,
                terminator: Terminator::St,
            },
        ];

        for case in cases {
            let cmd = parse_unknown(case.input, 64, case.terminator_ch).unwrap();
            match cmd {
                Command::Unknown(unknown) => {
                    assert_eq!(unknown.content, case.input);
                    assert!(!unknown.truncated);
                    assert_eq!(unknown.terminator, case.terminator);
                }
                other => panic!("unexpected command: {other:?}"),
            }
        }
    }

    #[test]
    fn supported_commands_are_unchanged() {
        let mut p = Parser::with_allocator();
        p.unknown_max_bytes = 64;

        p.next_slice(b"0;title");
        match p.end(Some(0x07)).unwrap() {
            Command::ChangeWindowTitle { title } => assert_eq!(title, b"title"),
            other => panic!("unexpected command: {other:?}"),
        }

        // A known number with a malformed body is not reported as unknown.
        p.reset();
        p.next_slice(b"9;4;9");
        if let Some(c) = p.end(Some(0x07)) {
            assert!(!matches!(c, Command::Unknown(_)));
        }

        // A known number with an unsupported sub-command is not reported.
        p.reset();
        p.next_slice(b"1337;SetUserVar=foo=YmFy");
        if let Some(c) = p.end(Some(0x07)) {
            assert!(!matches!(c, Command::Unknown(_)));
        }

        // A known number without a body is not reported.
        p.reset();
        p.next_slice(b"7");
        if let Some(c) = p.end(Some(0x07)) {
            assert!(!matches!(c, Command::Unknown(_)));
        }

        // An empty OSC has no identifier and is not reported.
        p.reset();
        assert!(p.end(Some(0x07)).is_none());
    }

    #[test]
    fn aborted_sequences_are_dropped() {
        let mut p = Parser::with_allocator();
        p.unknown_max_bytes = 64;

        p.next_slice(b"7400;x");
        assert!(p.end(Some(0x18)).is_none());

        p.reset();
        p.next_slice(b"7400;x");
        assert!(p.end(Some(0x1A)).is_none());

        // Bridge prefixes are dropped on abort too.
        p.reset();
        p.next_slice(b"77");
        assert!(p.end(Some(0x18)).is_none());
    }

    #[test]
    fn truncated_at_the_limit() {
        let mut p = Parser::with_allocator();
        p.unknown_max_bytes = 8;

        // Exactly at the limit is not truncated.
        p.next_slice(b"7400;abc");
        match p.end(Some(0x07)).unwrap() {
            Command::Unknown(unknown) => {
                assert_eq!(unknown.content, b"7400;abc");
                assert!(!unknown.truncated);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // One byte over is truncated but still reported.
        p.reset();
        p.next_slice(b"7400;abcd");
        match p.end(Some(0x07)).unwrap() {
            Command::Unknown(unknown) => {
                assert_eq!(unknown.content, b"7400;abc");
                assert!(unknown.truncated);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // Later input is discarded, both by slice and by byte.
        p.reset();
        p.next_slice(b"7400;abcdef");
        p.next_slice(b"ghi");
        p.next(b'j');
        match p.end(Some(0x07)).unwrap() {
            Command::Unknown(unknown) => {
                assert_eq!(unknown.content, b"7400;abc");
                assert!(unknown.truncated);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn limit_smaller_than_the_identifier() {
        let mut p = Parser::with_allocator();
        p.unknown_max_bytes = 2;

        // The prefix itself overflows while beginning the capture.
        p.next_slice(b"7400;x");
        match p.end(Some(0x07)).unwrap() {
            Command::Unknown(unknown) => {
                assert_eq!(unknown.content, b"74");
                assert!(unknown.truncated);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // The prefix fits but the unrecognized byte does not.
        p.reset();
        p.next_slice(b"77x");
        match p.end(Some(0x07)).unwrap() {
            Command::Unknown(unknown) => {
                assert_eq!(unknown.content, b"77");
                assert!(unknown.truncated);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // A bridge prefix longer than the limit at end.
        p.reset();
        p.unknown_max_bytes = 1;
        p.next_slice(b"77");
        match p.end(Some(0x07)).unwrap() {
            Command::Unknown(unknown) => {
                assert_eq!(unknown.content, b"7");
                assert!(unknown.truncated);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn fixed_tier_does_not_allocate() {
        let mut p = Parser::new();
        p.unknown_max_bytes = Parser::MAX_BUF;

        p.next_slice(b"7400;");
        assert_eq!(p.capture.as_ref().unwrap().backing, CaptureBacking::Fixed);
        assert_eq!(p.capture.as_ref().unwrap().max_bytes, Parser::MAX_BUF);
        p.next_slice(b"x");
        match p.end(Some(0x07)).unwrap() {
            Command::Unknown(unknown) => assert_eq!(unknown.content, b"7400;x"),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn allocating_tier() {
        let limit = Parser::MAX_BUF * 2;

        let mut p = Parser::with_allocator();
        p.unknown_max_bytes = limit;

        p.next_slice(b"7400;");
        assert_eq!(
            p.capture.as_ref().unwrap().backing,
            CaptureBacking::Allocating
        );

        let body = vec![b'a'; limit];

        // Fill to exactly the limit, including the 5 identifier bytes.
        p.next_slice(&body[..limit - 5]);
        assert_eq!(p.state, State::Unknown);
        assert_eq!(p.capture.as_ref().unwrap().len(), limit);

        // One more byte truncates without growing the allocation.
        p.next_slice(b"a");
        assert_eq!(p.state, State::UnknownTruncated);
        assert_eq!(p.capture.as_ref().unwrap().len(), limit);

        match p.end(Some(0x07)).unwrap() {
            Command::Unknown(unknown) => {
                assert!(unknown.truncated);
                assert_eq!(unknown.content.len(), limit);
                assert!(unknown.content.starts_with(b"7400;aaa"));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn large_limit_without_allocator_uses_fixed_buffer() {
        let mut p = Parser::new();
        p.unknown_max_bytes = Parser::MAX_BUF * 2;

        p.next_slice(b"7400;");
        assert_eq!(p.capture.as_ref().unwrap().backing, CaptureBacking::Fixed);

        let body = vec![b'a'; Parser::MAX_BUF];
        p.next_slice(&body);

        match p.end(Some(0x07)).unwrap() {
            Command::Unknown(unknown) => {
                assert!(unknown.truncated);
                assert_eq!(unknown.content.len(), Parser::MAX_BUF);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn next_slice_matches_per_byte_parsing() {
        let inputs: [&[u8]; 5] = [
            b"7400;status=busy:jobs=4",
            b"I;name",
            b"1338;x",
            b"77",
            b"7400;abcdefghijklmnop",
        ];

        for input in inputs {
            // Per-byte reference.
            let mut reference = Parser::with_allocator();
            reference.unknown_max_bytes = 12;
            for &ch in input {
                reference.next(ch);
            }
            let expected = match reference.end(Some(0x07)).unwrap() {
                Command::Unknown(unknown) => unknown.clone(),
                other => panic!("unexpected command: {other:?}"),
            };

            // Every two-way split of the input must parse identically.
            for split in 0..=input.len() {
                let mut p = Parser::with_allocator();
                p.unknown_max_bytes = 12;
                p.next_slice(&input[..split]);
                p.next_slice(&input[split..]);

                match p.end(Some(0x07)).unwrap() {
                    Command::Unknown(unknown) => {
                        assert_eq!(unknown.content, expected.content);
                        assert_eq!(unknown.truncated, expected.truncated);
                    }
                    other => panic!("unexpected command: {other:?}"),
                }
            }
        }
    }
}
