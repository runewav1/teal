//! Glyph Protocol request execution.
//!
//! This is a port of `src/terminal/apc/glyph/execute.zig`.

use super::glossary::{Entry, Glossary, InitError, RegisterError};
use super::request::{DecodeError, Register, Reply, Request};
use super::response::{Coverage, Formats, Reason, Response, Status};

/// Payload formats we support. Hardcoded because the support is fixed.
pub const SUPPORTED_FORMATS: Formats = Formats {
    glyf: true,
    colrv0: false,
    colrv1: false,
};

/// Execute a Glyph protocol request against the given state.
///
/// This will never fail, but the response may indicate an error and the
/// terminal state may not be updated to reflect the command. This will never
/// put the terminal in a corrupt or non-recoverable state.
///
/// Query responses only report glossary coverage. Callers that can determine
/// system font coverage must update the returned query response before sending
/// it to the client.
pub fn execute(glossary: &mut Glossary, req: &Request) -> Option<Response> {
    match req {
        Request::Support => Some(Response::Support {
            fmt: SUPPORTED_FORMATS,
        }),
        Request::Query(query) => execute_query(glossary, query),
        Request::Register(register) => execute_register(glossary, register),
        Request::Clear(clear) => execute_clear(glossary, clear),
    }
}

fn execute_query(glossary: &Glossary, query: &super::request::Query) -> Option<Response> {
    let cp = query.cp()?;
    Some(Response::Query {
        cp,
        status: Coverage {
            system: false,
            glossary: glossary.contains(cp),
        },
    })
}

fn execute_register(glossary: &mut Glossary, register: &Register) -> Option<Response> {
    let reply = register.reply();
    match register_fallible(glossary, register) {
        Ok(cp) => match reply {
            Reply::None | Reply::Failures => None,
            Reply::All => Some(Response::Register {
                cp,
                status: Status::OK,
                reason: None,
            }),
        },
        Err(err) => match reply {
            Reply::None => None,
            Reply::All | Reply::Failures => Some(Response::Register {
                cp: register.cp().unwrap_or(0),
                status: Status::ERR,
                reason: Some(match err {
                    RegisterFailure::PayloadTooLarge => Reason::PayloadTooLarge,
                    RegisterFailure::OutOfNamespace => Reason::OutOfNamespace,
                    RegisterFailure::MalformedPayload => Reason::MalformedPayload,
                    RegisterFailure::CompositeUnsupported => Reason::CompositeUnsupported,
                    RegisterFailure::HintingUnsupported => Reason::HintingUnsupported,
                }),
            }),
        },
    }
}

fn register_fallible(glossary: &mut Glossary, register: &Register) -> Result<u32, RegisterFailure> {
    let cp = register.cp().ok_or(RegisterFailure::MalformedPayload)?;

    let entry = Entry::new(register).map_err(RegisterFailure::from)?;

    glossary.register(cp, entry).map_err(|err| match err {
        RegisterError::OutOfNamespace => RegisterFailure::OutOfNamespace,
    })?;
    Ok(cp)
}

fn execute_clear(glossary: &mut Glossary, clear: &super::request::Clear) -> Option<Response> {
    if let Some(cp) = clear.cp() {
        if glossary.delete(cp).is_err() {
            return Some(Response::Clear {
                status: Status::ERR,
                reason: Some("out_of_namespace".to_string()),
            });
        }
    } else if clear.has_cp() {
        return Some(Response::Clear {
            status: Status::ERR,
            reason: Some("malformed_payload".to_string()),
        });
    } else {
        glossary.clear_and_free();
    }

    Some(Response::Clear {
        status: Status::OK,
        reason: None,
    })
}

/// Internal error classification used to select a wire reason code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RegisterFailure {
    OutOfNamespace,
    PayloadTooLarge,
    MalformedPayload,
    CompositeUnsupported,
    HintingUnsupported,
}

impl From<InitError> for RegisterFailure {
    fn from(value: InitError) -> Self {
        match value {
            InitError::InvalidOptions | InitError::UnsupportedFormat => Self::MalformedPayload,
            InitError::Decode(err) => match err {
                DecodeError::PayloadTooLarge => Self::PayloadTooLarge,
                DecodeError::MalformedPayload => Self::MalformedPayload,
                DecodeError::CompositeUnsupported => Self::CompositeUnsupported,
                DecodeError::HintingUnsupported => Self::HintingUnsupported,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::request::CommandParser;
    use super::*;

    fn test_parse(data: &str) -> Request {
        let mut parser = CommandParser::new(1024 * 1024);
        for byte in data.bytes() {
            parser.feed(byte).unwrap();
        }
        parser.complete().unwrap()
    }

    fn test_execute(glossary: &mut Glossary, req: &Request) -> Option<Response> {
        execute(glossary, req)
    }

    #[test]
    fn execute_register_stores_glyph_and_returns_success() {
        let mut glossary = Glossary::new();

        let req = test_parse("r;cp=e0a0;AAAAAAAAAAAAAA==");
        assert_eq!(
            Some(Response::Register {
                cp: 0xE0A0,
                status: Status::OK,
                reason: None,
            }),
            test_execute(&mut glossary, &req)
        );
        assert!(glossary.contains(0xE0A0));
    }

    #[test]
    fn execute_register_reply_failures_suppresses_success() {
        let mut glossary = Glossary::new();

        let req = test_parse("r;cp=e0a0;reply=2;AAAAAAAAAAAAAA==");
        assert_eq!(None, test_execute(&mut glossary, &req));
        assert!(glossary.contains(0xE0A0));
    }

    #[test]
    fn execute_register_reply_none_suppresses_failure() {
        let mut glossary = Glossary::new();

        let req = test_parse("r;cp=41;reply=0;%%%not-base64%%%");
        assert_eq!(None, test_execute(&mut glossary, &req));
        assert!(!glossary.contains(u32::from(b'A')));
    }

    #[test]
    fn execute_register_rejects_non_pua() {
        let mut glossary = Glossary::new();

        let req = test_parse("r;cp=41;AAAAAAAAAAAAAA==");
        assert_eq!(
            Some(Response::Register {
                cp: u32::from(b'A'),
                status: Status::ERR,
                reason: Some(Reason::OutOfNamespace),
            }),
            test_execute(&mut glossary, &req)
        );
        assert!(!glossary.contains(u32::from(b'A')));
    }

    #[test]
    fn execute_register_reports_malformed_payload() {
        let mut glossary = Glossary::new();

        let req = test_parse("r;cp=e0a0;%%%not-base64%%%");
        assert_eq!(
            Some(Response::Register {
                cp: 0xE0A0,
                status: Status::ERR,
                reason: Some(Reason::MalformedPayload),
            }),
            test_execute(&mut glossary, &req)
        );
        assert!(!glossary.contains(0xE0A0));
    }

    #[test]
    fn execute_clear_removes_all_glyphs() {
        let mut glossary = Glossary::new();

        let reg1 = test_parse("r;cp=e0a0;AAAAAAAAAAAAAA==");
        let _ = test_execute(&mut glossary, &reg1);

        let reg2 = test_parse("r;cp=e0a1;AAAAAAAAAAAAAA==");
        let _ = test_execute(&mut glossary, &reg2);

        let req = test_parse("c");
        assert_eq!(
            Some(Response::Clear {
                status: Status::OK,
                reason: None,
            }),
            test_execute(&mut glossary, &req)
        );
        assert!(!glossary.contains(0xE0A0));
        assert!(!glossary.contains(0xE0A1));
    }

    #[test]
    fn execute_clear_removes_one_glyph() {
        let mut glossary = Glossary::new();

        let reg1 = test_parse("r;cp=e0a0;AAAAAAAAAAAAAA==");
        let _ = test_execute(&mut glossary, &reg1);

        let reg2 = test_parse("r;cp=e0a1;AAAAAAAAAAAAAA==");
        let _ = test_execute(&mut glossary, &reg2);

        let req = test_parse("c;cp=e0a0");
        assert_eq!(
            Some(Response::Clear {
                status: Status::OK,
                reason: None,
            }),
            test_execute(&mut glossary, &req)
        );
        assert!(!glossary.contains(0xE0A0));
        assert!(glossary.contains(0xE0A1));
    }

    #[test]
    fn execute_clear_rejects_non_pua() {
        let mut glossary = Glossary::new();

        let req = test_parse("c;cp=41");
        assert_eq!(
            Some(Response::Clear {
                status: Status::ERR,
                reason: Some("out_of_namespace".to_string()),
            }),
            test_execute(&mut glossary, &req)
        );
    }

    #[test]
    fn execute_clear_rejects_malformed_cp_without_clearing_glossary() {
        let mut glossary = Glossary::new();

        let reg1 = test_parse("r;cp=e0a0;AAAAAAAAAAAAAA==");
        let _ = test_execute(&mut glossary, &reg1);

        let reg2 = test_parse("r;cp=e0a1;AAAAAAAAAAAAAA==");
        let _ = test_execute(&mut glossary, &reg2);

        for data in ["c;cp=zz", "c;cp=", "c;cp=200000"] {
            let req = test_parse(data);
            assert_eq!(
                Some(Response::Clear {
                    status: Status::ERR,
                    reason: Some("malformed_payload".to_string()),
                }),
                test_execute(&mut glossary, &req)
            );
            assert!(glossary.contains(0xE0A0));
            assert!(glossary.contains(0xE0A1));
        }
    }

    #[test]
    fn execute_query_reports_no_coverage() {
        let mut glossary = Glossary::new();

        let req = test_parse("q;cp=e0a0");
        assert_eq!(
            Some(Response::Query {
                cp: 0xE0A0,
                status: Coverage::FREE,
            }),
            test_execute(&mut glossary, &req)
        );
    }

    #[test]
    fn execute_query_reports_glossary_coverage() {
        let mut glossary = Glossary::new();

        let reg = test_parse("r;cp=e0a0;AAAAAAAAAAAAAA==");
        let _ = test_execute(&mut glossary, &reg);

        let req = test_parse("q;cp=e0a0");
        assert_eq!(
            Some(Response::Query {
                cp: 0xE0A0,
                status: Coverage {
                    system: false,
                    glossary: true,
                },
            }),
            test_execute(&mut glossary, &req)
        );
    }

    #[test]
    fn execute_query_without_cp_returns_no_response() {
        let mut glossary = Glossary::new();

        let req = test_parse("q;foo=bar");
        assert_eq!(None, test_execute(&mut glossary, &req));
    }
}
