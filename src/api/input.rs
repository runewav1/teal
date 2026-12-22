//! Encode an entire input request before queuing any part of it.
use anyhow::{Context, Result, ensure};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::input::binding::{Trigger, TriggerKey};
use crate::input::key::{Action, Key, KeyEvent};
use crate::input::{key_encode, paste};
use crate::session::Session;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Input {
    pub id: String,
    /// Ordered input, encoded together using the target's current terminal modes.
    #[schemars(length(min = 1))]
    pub parts: Vec<Part>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum Part {
    /// A Teal key trigger like enter, arrow_up, shift+tab or ctrl+c. Bypasses keybindings.
    Key(String),
    /// Printable text. Line breaks and tabs require bracketed paste.
    Paste(String),
}

pub(super) fn send(session: &Session, mut parts: Vec<Part>) -> Result<()> {
    ensure!(
        !session.ssh_pending && session.ssh_prompt.is_none(),
        "terminal is connecting"
    );
    let (keys, paste) = session.with_terminal(|t| {
        (
            key_encode::Options::from_terminal(t),
            paste::Options::from_terminal(t),
        )
    });
    // A standalone paste can also recheck bracketed mode at IO time.
    if let [Part::Paste(text)] = parts.as_mut_slice() {
        validate_paste(text, paste)?;
        session.write_action_paste(std::mem::take(text))?;
    } else {
        session.write_owned_input(encode(parts, keys, paste)?)?;
    }
    Ok(())
}

fn validate_paste(text: &str, options: paste::Options) -> Result<()> {
    ensure!(
        !text.is_empty() && paste::is_action_paste_text(text),
        "bad_request: expected nonempty paste text without control keys"
    );
    ensure!(
        options.bracketed || !text.contains(['\r', '\n', '\t']),
        "line breaks and tabs require bracketed paste"
    );
    Ok(())
}

fn encode(parts: Vec<Part>, keys: key_encode::Options, paste: paste::Options) -> Result<Vec<u8>> {
    ensure!(
        !parts.is_empty(),
        "bad_request: expected at least one input part"
    );
    let mut out = Vec::new();
    for part in parts {
        match part {
            Part::Paste(text) => {
                validate_paste(&text, paste)?;
                out.extend(
                    paste::encode_action_paste(text, paste)
                        .context("line breaks and tabs require bracketed paste")?,
                );
            }
            Part::Key(name) => {
                let mut trigger =
                    Trigger::parse(&name).context("bad_request: invalid key trigger")?;
                let key = match trigger.key {
                    TriggerKey::Physical(key) if !key.modifier() && key != Key::Unidentified => {
                        Some(key)
                    }
                    TriggerKey::Unicode(cp) if (32..127).contains(&cp) => {
                        trigger.mods.shift |= (cp as u8).is_ascii_uppercase();
                        Key::from_ascii((cp as u8).to_ascii_lowercase())
                    }
                    _ => None,
                }
                .context("bad_request: expected a named key or ASCII key; use paste for text")?;
                let mut buffer = [0; 4];
                let cp = key.codepoint().unwrap_or_default();
                let utf8 = match char::from_u32(cp).filter(|c| !c.is_control()) {
                    Some(c) if trigger.mods.shift => {
                        ensure!(
                            c.is_ascii_alphabetic() || c == ' ',
                            "bad_request: use paste for layout-dependent shifted symbols"
                        );
                        c.to_ascii_uppercase().encode_utf8(&mut buffer)
                    }
                    Some(c) => c.encode_utf8(&mut buffer),
                    None => "",
                };
                let mut event = KeyEvent {
                    key,
                    mods: trigger.mods,
                    action: Action::Press,
                    utf8,
                    unshifted_codepoint: cp,
                    ..Default::default()
                };
                let before = out.len();
                key_encode::encode(&mut out, &event, keys);
                ensure!(out.len() > before, "bad_request: unsupported key: {name}");
                event.action = Action::Release;
                key_encode::encode(&mut out, &event, keys);
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordered_parts_use_terminal_modes() {
        let parts = vec![
            Part::Paste("a\r\nb".into()),
            Part::Key("enter".into()),
            Part::Key("arrow_up".into()),
            Part::Key("ctrl+c".into()),
        ];
        let keys = key_encode::Options {
            cursor_key_application: true,
            ..Default::default()
        };
        let bytes = encode(parts, keys, paste::Options { bracketed: true }).unwrap();
        assert_eq!(bytes, b"\x1b[200~a\nb\x1b[201~\r\x1bOA\x03");
    }

    #[test]
    fn invalid_sequences_produce_no_write() {
        for parts in [
            vec![],
            vec![Part::Paste("x\n".into())],
            vec![Part::Paste("\x1b".into())],
            vec![Part::Key("enter".into()), Part::Key("catch_all".into())],
        ] {
            assert!(encode(parts, Default::default(), Default::default()).is_err());
        }
    }
}
