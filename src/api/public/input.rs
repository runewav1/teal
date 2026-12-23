//! JSON input types for terminal input methods.

use schemars::JsonSchema;
use serde::Deserialize;

use super::methods::context_id;
use crate::api::private::InputPart;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Key {
    #[serde(default = "context_id")]
    pub id: String,
    /// A key trigger such as enter, arrow_up or ctrl+c.
    pub key: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Input {
    #[serde(default = "context_id")]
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

impl From<Part> for InputPart {
    fn from(part: Part) -> Self {
        match part {
            Part::Key(key) => InputPart::Key(key),
            Part::Paste(text) => InputPart::Paste(text),
        }
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Paste {
    #[serde(default = "context_id")]
    pub id: String,
    /// Printable text. Line breaks and tabs require bracketed paste.
    pub text: String,
}
