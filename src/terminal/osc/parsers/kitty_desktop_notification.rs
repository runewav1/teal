//! Kitty's desktop notification protocol (OSC 99).
//!
//! Specification: <https://sw.kovidgoyal.net/kitty/desktop-notifications/>
//!
//! This is a port of `src/terminal/osc/parsers/kitty_desktop_notification.zig`.
//!
//! # Divergence from Ghostty
//!
//! [`OSC`] owns its metadata and payload bytes. The comptime-typed
//! `readOption` is exposed as one typed accessor per option.

use crate::terminal::osc::encoding::is_safe_utf8;
use crate::terminal::osc::kitty_metadata::{ValueIterator, trim_ascii};
use crate::terminal::osc::{Command, Parser, State, Terminator, parse_int};

pub const MAX_PLAIN_PAYLOAD_BYTES: usize = 2048;
pub const MAX_ENCODED_PAYLOAD_BYTES: usize = 4096;

/// A parsed OSC 99 sequence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OSC {
    /// The raw metadata that was received.
    pub metadata: Vec<u8>,
    /// The raw payload. It may be Base64 encoded, check the `e` option.
    pub payload: Vec<u8>,
    /// The terminator that was used in case we need to send a response.
    pub terminator: Terminator,
}

impl OSC {
    fn first_value<'a>(&'a self, key: &'a [u8]) -> Option<&'a [u8]> {
        ValueIterator::new(&self.metadata, key, Some(VALID_METADATA_VALUE_CHARACTERS)).next()
    }

    /// The action(s) to take when the notification is clicked.
    pub fn action(&self) -> Action {
        match self.first_value(b"a") {
            Some(value) => Action::init(value),
            None => Action::DEFAULT,
        }
    }

    /// Whether a notification is sent when the notification is closed.
    pub fn close(&self) -> bool {
        self.first_value(b"c").and_then(parse_bool).unwrap_or(false)
    }

    /// Whether the notification is ready to be sent.
    pub fn done(&self) -> bool {
        self.first_value(b"d").and_then(parse_bool).unwrap_or(true)
    }

    /// Whether the payload is Base64 encoded.
    pub fn encoded(&self) -> bool {
        self.first_value(b"e").and_then(parse_bool).unwrap_or(false)
    }

    /// The name of the application sending the notification.
    pub fn app(&self) -> Option<&[u8]> {
        self.first_value(b"f")
    }

    /// The icon identifier.
    pub fn icon_id(&self) -> Option<&[u8]> {
        parse_identifier(self.first_value(b"g")?)
    }

    /// The notification identifier.
    pub fn id(&self) -> Option<&[u8]> {
        parse_identifier(self.first_value(b"i")?)
    }

    /// An iterator over icon names.
    pub fn icon_names(&self) -> ValueIterator<'_> {
        ValueIterator::new(&self.metadata, b"n", Some(VALID_METADATA_VALUE_CHARACTERS))
    }

    /// When to honor the notification request.
    pub fn occasion(&self) -> Occasion {
        match self.first_value(b"o") {
            Some(value) => Occasion::init(value),
            None => Occasion::DEFAULT,
        }
    }

    /// The type of the payload.
    pub fn payload_type(&self) -> Payload {
        match self.first_value(b"p") {
            Some(value) => Payload::init(value),
            None => Payload::DEFAULT,
        }
    }

    /// The sound name to play with the notification.
    pub fn sound(&self) -> &[u8] {
        self.first_value(b"s").unwrap_or(b"system")
    }

    /// An iterator over notification types.
    pub fn notification_types(&self) -> ValueIterator<'_> {
        ValueIterator::new(&self.metadata, b"t", Some(VALID_METADATA_VALUE_CHARACTERS))
    }

    /// The urgency of the notification.
    pub fn urgency(&self) -> Urgency {
        match self.first_value(b"u") {
            Some(value) => Urgency::init(value),
            None => Urgency::DEFAULT,
        }
    }

    /// When to auto-close the notification.
    pub fn wait(&self) -> i32 {
        let Some(value) = self.first_value(b"w") else {
            return -1;
        };
        let Some(tmp) = parse_int(value, 10) else {
            return -1;
        };
        let Ok(tmp) = i32::try_from(tmp) else {
            return -1;
        };
        if tmp < -1 {
            return -1;
        }
        tmp
    }
}

/// The action(s) to take when a notification is clicked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Action {
    pub focus: bool,
    pub report: bool,
}

impl Action {
    pub const DEFAULT: Action = Action {
        focus: true,
        report: false,
    };

    /// Parse the packed action list.
    pub fn init(str: &[u8]) -> Action {
        let mut result = Action::DEFAULT;

        for raw in str.split(|&b| b == b',') {
            let trimmed = trim_ascii(raw);
            let (part, value) = match trimmed.strip_prefix(b"-") {
                Some(part) => (part, false),
                None => (trimmed, true),
            };

            match part {
                b"focus" => result.focus = value,
                b"report" => result.report = value,
                _ => return Action::DEFAULT,
            }
        }

        result
    }
}

/// When to honor a notification request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Occasion {
    Always,
    Invisible,
    Unfocused,
}

impl Occasion {
    pub const DEFAULT: Occasion = Occasion::Always;

    /// Parse an occasion, falling back to the default.
    pub fn init(str: &[u8]) -> Occasion {
        match str {
            b"always" => Occasion::Always,
            b"invisible" => Occasion::Invisible,
            b"unfocused" => Occasion::Unfocused,
            _ => Occasion::DEFAULT,
        }
    }
}

/// The type of a notification payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Payload {
    Alive,
    Body,
    Buttons,
    Close,
    Icon,
    Query,
    Title,
    /// This is a special value to indicate that an unknown payload value was
    /// specified and it should be ignored.
    Unknown,
}

impl Payload {
    pub const DEFAULT: Payload = Payload::Title;

    /// Parse a payload type.
    pub fn init(str: &[u8]) -> Payload {
        if str == b"?" {
            return Payload::Query;
        }
        // The string `query` is not allowed, it should be a single question
        // mark if you want a query.
        if str == b"query" {
            return Payload::Unknown;
        }
        match str {
            b"alive" => Payload::Alive,
            b"body" => Payload::Body,
            b"buttons" => Payload::Buttons,
            b"close" => Payload::Close,
            b"icon" => Payload::Icon,
            b"title" => Payload::Title,
            _ => Payload::Unknown,
        }
    }
}

/// The urgency of a notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Urgency {
    Low,
    Normal,
    High,
}

impl Urgency {
    pub const DEFAULT: Urgency = Urgency::Normal;

    /// Parse an urgency.
    pub fn init(str: &[u8]) -> Urgency {
        if str.len() != 1 {
            return Urgency::DEFAULT;
        }
        match str[0] {
            b'0' => Urgency::Low,
            b'1' => Urgency::Normal,
            b'2' => Urgency::High,
            _ => Urgency::DEFAULT,
        }
    }
}

/// Parse the protocol's booleans.
fn parse_bool(str: &[u8]) -> Option<bool> {
    if str.len() != 1 {
        return None;
    }
    match str[0] {
        b'0' => Some(false),
        b'1' => Some(true),
        _ => None,
    }
}

/// Characters that are valid in a metadata value. Including `=` is technically
/// against the spec but is needed since Base64 encoded values (with padding)
/// are valid for some options. Including `?` is technically against the spec
/// but is needed since it is a valid value for the `p` option.
const VALID_METADATA_VALUE_CHARACTERS: &[u8] =
    b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-_+./,(){}[]*&^%$#@!`~=?";

fn is_valid_identifier(str: &[u8]) -> bool {
    str.iter().all(|b| VALID_IDENTIFIER_CHARACTERS.contains(b))
}

const VALID_IDENTIFIER_CHARACTERS: &[u8] =
    b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-_+.";

fn parse_identifier(str: &[u8]) -> Option<&[u8]> {
    is_valid_identifier(str).then_some(str)
}

/// Read the `e` option from raw metadata before building an [`OSC`].
fn metadata_encoded(metadata: &[u8]) -> bool {
    ValueIterator::new(metadata, b"e", Some(VALID_METADATA_VALUE_CHARACTERS))
        .next()
        .and_then(parse_bool)
        .unwrap_or(false)
}

/// Parse OSC 99.
pub(crate) fn parse(parser: &mut Parser, terminator_ch: Option<u8>) -> Option<()> {
    debug_assert_eq!(parser.state, State::S99);

    let data = {
        let Some(capture) = parser.capture.as_ref() else {
            parser.state = State::Invalid;
            return None;
        };
        capture.trailing().to_vec()
    };

    let payload_start = data.iter().position(|&b| b == b';').unwrap_or_else(|| {
        parser.state = State::Invalid;
        usize::MAX
    });
    if payload_start == usize::MAX {
        return None;
    }

    let metadata = data[..payload_start].to_vec();
    let payload = data[payload_start + 1..].to_vec();

    let max_payload_bytes = if metadata_encoded(&metadata) {
        MAX_ENCODED_PAYLOAD_BYTES
    } else {
        MAX_PLAIN_PAYLOAD_BYTES
    };
    if payload.len() > max_payload_bytes {
        parser.state = State::Invalid;
        return None;
    }

    // Payload has to be an escape-code-safe UTF-8 string.
    if !is_safe_utf8(&payload) {
        parser.state = State::Invalid;
        return None;
    }

    parser.command = Command::KittyDesktopNotification(OSC {
        metadata,
        payload,
        terminator: Terminator::from_char(terminator_ch),
    });

    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(input: &[u8]) -> Parser {
        let mut p = Parser::new();
        for &ch in input {
            p.next(ch);
        }
        p
    }

    fn osc(input: &[u8]) -> OSC {
        match feed(input).end(Some(0x1b)).cloned().unwrap() {
            Command::KittyDesktopNotification(osc) => osc,
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn empty_metadata_and_payload() {
        let osc = osc(b"99;;");
        assert!(osc.metadata.is_empty());
        assert!(osc.payload.is_empty());
        assert_eq!(osc.action(), Action::DEFAULT);
        assert!(!osc.close());
        assert!(osc.done());
        assert!(!osc.encoded());
        assert_eq!(osc.app(), None);
        assert_eq!(osc.icon_id(), None);
        assert_eq!(osc.id(), None);
        {
            let mut it = osc.icon_names();
            assert_eq!(it.next(), None);
        }
        assert_eq!(osc.occasion(), Occasion::Always);
        assert_eq!(osc.payload_type(), Payload::Title);
        assert_eq!(osc.sound(), b"system");
        {
            let mut it = osc.notification_types();
            assert_eq!(it.next(), None);
        }
        assert_eq!(osc.urgency(), Urgency::Normal);
        assert_eq!(osc.wait(), -1);
        assert_eq!(osc.terminator, Terminator::St);
    }

    #[test]
    fn empty_metadata_with_payload() {
        let osc = osc(b"99;;bobr");
        assert!(osc.metadata.is_empty());
        assert_eq!(osc.payload, b"bobr");
        assert_eq!(osc.action(), Action::DEFAULT);
        assert!(!osc.close());
        assert!(osc.done());
        assert!(!osc.encoded());
        assert_eq!(osc.app(), None);
        assert_eq!(osc.icon_id(), None);
        assert_eq!(osc.id(), None);
        {
            let mut it = osc.icon_names();
            assert_eq!(it.next(), None);
        }
        assert_eq!(osc.occasion(), Occasion::Always);
        assert_eq!(osc.payload_type(), Payload::Title);
        assert_eq!(osc.sound(), b"system");
        {
            let mut it = osc.notification_types();
            assert_eq!(it.next(), None);
        }
        assert_eq!(osc.urgency(), Urgency::Normal);
        assert_eq!(osc.wait(), -1);
    }

    #[test]
    fn payload_size_limits() {
        struct Case {
            metadata: &'static [u8],
            payload_size: usize,
            valid: bool,
        }
        let cases = [
            Case {
                metadata: b"",
                payload_size: MAX_PLAIN_PAYLOAD_BYTES,
                valid: true,
            },
            Case {
                metadata: b"",
                payload_size: MAX_PLAIN_PAYLOAD_BYTES + 1,
                valid: false,
            },
            Case {
                metadata: b"e=1",
                payload_size: MAX_ENCODED_PAYLOAD_BYTES,
                valid: true,
            },
            Case {
                metadata: b"e=1",
                payload_size: MAX_ENCODED_PAYLOAD_BYTES + 1,
                valid: false,
            },
        ];

        for case in cases {
            let mut p = Parser::with_allocator();
            for &ch in b"99;" {
                p.next(ch);
            }
            for &ch in case.metadata {
                p.next(ch);
            }
            p.next(b';');
            for _ in 0..case.payload_size {
                p.next(b'a');
            }
            assert_eq!(p.end(Some(0x1b)).is_some(), case.valid);
        }
    }

    #[test]
    fn unknown_prefix_does_not_hide_dotted_identifier() {
        let osc = osc(b"99;invalid=wrong:i=org.ghostty;payload");
        assert_eq!(osc.id().unwrap(), b"org.ghostty");
    }

    #[test]
    fn single_parameter_i() {
        let osc = osc(b"99;i=bobr;payload");
        assert_eq!(osc.id().unwrap(), b"bobr");
        assert_eq!(osc.payload, b"payload");
    }

    #[test]
    fn repeated_parameter_i() {
        let osc = osc(b"99;i=bobr:i=foobar;payload");
        assert_eq!(osc.id().unwrap(), b"bobr");
        assert_eq!(osc.payload, b"payload");
    }

    #[test]
    fn multiple_types() {
        let osc = osc(b"99;t=mail: t = chat : t = alert ;notification");
        assert_eq!(osc.payload, b"notification");
        let mut it = osc.notification_types();
        assert_eq!(it.next(), Some(b"mail".as_slice()));
        assert_eq!(it.next(), Some(b"chat".as_slice()));
        assert_eq!(it.next(), Some(b"alert".as_slice()));
        assert_eq!(it.next(), None);
    }

    #[test]
    fn action_1() {
        let osc = osc(b"99;a=report,focus;foobar");
        assert_eq!(osc.payload, b"foobar");
        assert_eq!(
            osc.action(),
            Action {
                report: true,
                focus: true
            }
        );
    }

    #[test]
    fn action_2() {
        let osc = osc(b"99;a=report,-focus;foobar");
        assert_eq!(osc.payload, b"foobar");
        assert_eq!(
            osc.action(),
            Action {
                report: true,
                focus: false
            }
        );
    }

    #[test]
    fn action_3() {
        let osc = osc(b"99;a=-report,focus;foobar");
        assert_eq!(
            osc.action(),
            Action {
                report: false,
                focus: true
            }
        );
    }

    #[test]
    fn action_4() {
        let osc = osc(b"99;a=-report,-focus;foobar");
        assert_eq!(
            osc.action(),
            Action {
                report: false,
                focus: false
            }
        );
    }

    #[test]
    fn c_1() {
        assert!(!osc(b"99;c=0;foobar").close());
    }

    #[test]
    fn c_2() {
        assert!(osc(b"99;c=1;foobar").close());
    }

    #[test]
    fn c_3() {
        assert!(!osc(b"99;c=bobr;foobar").close());
    }

    #[test]
    fn d_1() {
        assert!(!osc(b"99;d=0;foobar").done());
    }

    #[test]
    fn d_2() {
        assert!(osc(b"99;d=1;foobar").done());
    }

    #[test]
    fn d_3() {
        assert!(osc(b"99;d=bobr;foobar").done());
    }

    #[test]
    fn e_1() {
        assert!(!osc(b"99;e=0;foobar").encoded());
    }

    #[test]
    fn e_2() {
        assert!(osc(b"99;e=1;foobar").encoded());
    }

    #[test]
    fn e_3() {
        assert!(!osc(b"99;e=bobr;foobar").encoded());
    }

    #[test]
    fn f_1() {
        let osc = osc(b"99;f=R2hvc3R0eQ==;foobar");
        assert_eq!(osc.app().unwrap(), b"R2hvc3R0eQ==");
    }

    #[test]
    fn f_2() {
        let osc = osc(b"99;c=0:f= R2hvc3R0eQ== ;foobar");
        assert_eq!(osc.app().unwrap(), b"R2hvc3R0eQ==");
    }

    #[test]
    fn g_1() {
        let osc = osc(b"99;c=0:g=7f8a9129-a35d-4e9f-8043-ce2700e15e2c;foobar");
        assert_eq!(
            osc.icon_id().unwrap(),
            b"7f8a9129-a35d-4e9f-8043-ce2700e15e2c"
        );
    }

    #[test]
    fn g_2() {
        assert_eq!(osc(b"99;c=0:g=aaa*bbb;foobar").icon_id(), None);
    }

    #[test]
    fn i_1() {
        assert_eq!(osc(b"99;;foobar").id(), None);
    }

    #[test]
    fn i_2() {
        assert_eq!(osc(b"99;i=bobr;foobar").id().unwrap(), b"bobr");
    }

    #[test]
    fn i_3() {
        assert_eq!(osc(b"99;i=;foobar").id().unwrap(), b"");
    }

    #[test]
    fn i_4() {
        assert_eq!(osc(b"99;i= :;foobar").id().unwrap(), b"");
    }

    #[test]
    fn i_5() {
        assert_eq!(osc(b"99;i= bobr ;foobar").id().unwrap(), b"bobr");
    }

    #[test]
    fn i_6() {
        assert_eq!(osc(b"99;i= bobr : i=kurwa ;foobar").id().unwrap(), b"bobr");
    }

    #[test]
    fn n_1() {
        let osc = osc(b"99;n=R2hvc3R0eQ==;foobar");
        let mut it = osc.icon_names();
        assert_eq!(it.next(), Some(b"R2hvc3R0eQ==".as_slice()));
        assert_eq!(it.next(), None);
    }

    #[test]
    fn n_2() {
        let osc = osc(b"99;n=R2hvc3R0eQ==:n=R2hvc3R0eQ==;foobar");
        let mut it = osc.icon_names();
        assert_eq!(it.next(), Some(b"R2hvc3R0eQ==".as_slice()));
        assert_eq!(it.next(), Some(b"R2hvc3R0eQ==".as_slice()));
        assert_eq!(it.next(), None);
    }

    #[test]
    fn o_1() {
        assert_eq!(osc(b"99;o= ;foobar").occasion(), Occasion::Always);
    }

    #[test]
    fn o_2() {
        assert_eq!(osc(b"99;o=always;foobar").occasion(), Occasion::Always);
    }

    #[test]
    fn o_3() {
        assert_eq!(
            osc(b"99;o=unfocused;foobar").occasion(),
            Occasion::Unfocused
        );
    }

    #[test]
    fn o_4() {
        assert_eq!(
            osc(b"99;o=invisible;foobar").occasion(),
            Occasion::Invisible
        );
    }

    #[test]
    fn o_5() {
        assert_eq!(osc(b"99;o=bobr;foobar").occasion(), Occasion::Always);
    }

    #[test]
    fn p_1() {
        assert_eq!(osc(b"99;p=alive;foobar").payload_type(), Payload::Alive);
    }

    #[test]
    fn p_2() {
        assert_eq!(osc(b"99;p=body;foobar").payload_type(), Payload::Body);
    }

    #[test]
    fn p_3() {
        assert_eq!(osc(b"99;p=buttons;foobar").payload_type(), Payload::Buttons);
    }

    #[test]
    fn p_4() {
        assert_eq!(osc(b"99;p=close;foobar").payload_type(), Payload::Close);
    }

    #[test]
    fn p_5() {
        assert_eq!(osc(b"99;p=icon;foobar").payload_type(), Payload::Icon);
    }

    #[test]
    fn p_6() {
        assert_eq!(osc(b"99;p=?;foobar").payload_type(), Payload::Query);
    }

    #[test]
    fn p_7() {
        assert_eq!(osc(b"99;p=title;foobar").payload_type(), Payload::Title);
    }

    #[test]
    fn p_8() {
        assert_eq!(osc(b"99;p=query;foobar").payload_type(), Payload::Unknown);
    }

    #[test]
    fn p_9() {
        assert_eq!(osc(b"99;p=bobr;foobar").payload_type(), Payload::Unknown);
    }

    #[test]
    fn s_1() {
        assert_eq!(osc(b"99;s=R2hvc3R0eQ==;foobar").sound(), b"R2hvc3R0eQ==");
    }

    #[test]
    fn t_1() {
        let osc = osc(b"99;t=R2hvc3R0eQ==;foobar");
        let mut it = osc.notification_types();
        assert_eq!(it.next(), Some(b"R2hvc3R0eQ==".as_slice()));
        assert_eq!(it.next(), None);
    }

    #[test]
    fn t_2() {
        let osc = osc(b"99;t=R2hvc3R0eQ==:t=R2hvc3R0eQ==;foobar");
        let mut it = osc.notification_types();
        assert_eq!(it.next(), Some(b"R2hvc3R0eQ==".as_slice()));
        assert_eq!(it.next(), Some(b"R2hvc3R0eQ==".as_slice()));
        assert_eq!(it.next(), None);
    }

    #[test]
    fn u_1() {
        assert_eq!(osc(b"99;u=0;foobar").urgency(), Urgency::Low);
    }

    #[test]
    fn u_2() {
        assert_eq!(osc(b"99;u=1;foobar").urgency(), Urgency::Normal);
    }

    #[test]
    fn u_3() {
        assert_eq!(osc(b"99;u=2;foobar").urgency(), Urgency::High);
    }

    #[test]
    fn u_4() {
        assert_eq!(osc(b"99;u=bobr;foobar").urgency(), Urgency::Normal);
    }

    #[test]
    fn w_1() {
        assert_eq!(osc(b"99;w=0;foobar").wait(), 0);
    }

    #[test]
    fn w_2() {
        assert_eq!(osc(b"99;w=-1;foobar").wait(), -1);
    }

    #[test]
    fn w_3() {
        assert_eq!(osc(b"99;w=-42;foobar").wait(), -1);
    }

    #[test]
    fn w_4() {
        assert_eq!(osc(b"99;w=4294967296;foobar").wait(), -1);
    }

    #[test]
    fn w_5() {
        assert_eq!(osc(b"99;w=4_2;foobar").wait(), -1);
    }
}
