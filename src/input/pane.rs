//! Pane creation arguments shared by bindings, scripts and direct calls.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::binding::{Action, SplitDirection};

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "action")]
pub enum PaneAction {
    #[serde(rename = "pane.split")]
    Split(Split),
    #[serde(rename = "pane.float")]
    Float(Float),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Split {
    /// Auto splits along the longer axis.
    #[serde(default)]
    pub direction: SplitDirection,
    /// Profile ID from profile.list. Omit to inherit the current context.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Float {
    /// Profile ID from profile.list. Omit to inherit the current context.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
}

impl PaneAction {
    pub const SPLIT: &'static str = "pane.split";
    pub const FLOAT: &'static str = "pane.float";

    pub fn profile(&self) -> Option<&str> {
        match self {
            Self::Split(args) => args.profile.as_deref(),
            Self::Float(args) => args.profile.as_deref(),
        }
    }

    pub const fn name(&self) -> &'static str {
        match self {
            Self::Split(_) => Self::SPLIT,
            Self::Float(_) => Self::FLOAT,
        }
    }

    /// Text commands use the same method and argument object as `+api call`.
    pub(crate) fn parse(input: &str) -> Result<Self, super::binding::Error> {
        use super::binding::Error;
        let (method, args) = input.split_once(' ').unwrap_or((input, "{}"));
        if !args.trim_start().starts_with('{') {
            return Err(Error::InvalidFormat);
        }
        match method {
            Self::SPLIT => serde_json::from_str(args).map(Self::Split),
            Self::FLOAT => serde_json::from_str(args).map(Self::Float),
            _ => return Err(Error::InvalidAction),
        }
        .map_err(|_| Error::InvalidFormat)
    }

    pub(crate) fn fmt_args(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let args = match self {
            Self::Split(args) if args == &Split::default() => return Ok(()),
            Self::Float(args) if args.profile.is_none() => return Ok(()),
            Self::Split(args) => serde_json::to_string(args),
            Self::Float(args) => serde_json::to_string(args),
        }
        .map_err(|_| std::fmt::Error)?;
        write!(f, " {args}")
    }
}

impl Action {
    pub const fn split(direction: SplitDirection, profile: Option<String>) -> Self {
        Self::Pane(PaneAction::Split(Split { direction, profile }))
    }

    pub const fn floating(profile: Option<String>) -> Self {
        Self::Pane(PaneAction::Float(Float { profile }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn structured_and_text_pane_actions_agree() {
        for (text, object) in [
            ("pane.split", json!({"action":"pane.split"})),
            (
                r#"pane.split {"direction":"right"}"#,
                json!({"action":"pane.split","direction":"right"}),
            ),
            (
                r#"pane.split {"profile":"python"}"#,
                json!({"action":"pane.split","profile":"python"}),
            ),
            (
                r#"pane.split {"direction":"left","profile":"my shell"}"#,
                json!({"action":"pane.split","direction":"left","profile":"my shell"}),
            ),
            ("pane.float", json!({"action":"pane.float"})),
            (
                r#"pane.float {"profile":"python"}"#,
                json!({"action":"pane.float","profile":"python"}),
            ),
        ] {
            let pane: PaneAction = serde_json::from_value(object).unwrap();
            let action = Action::Pane(pane);
            assert_eq!(Action::parse(text).unwrap(), action);
            assert_eq!(Action::parse(&action.to_string()).unwrap(), action);
        }
        for old in [
            "new_split",
            "new_split:right",
            "new_split_profile:python",
            "new_floating_pane",
            "new_floating_pane_profile:python",
        ] {
            assert!(Action::parse(old).is_err());
        }
        for invalid in [
            json!({"action":"pane.split","direction":"sideways"}),
            json!({"action":"pane.float","direction":"up"}),
            json!({"action":"pane.split","profiles":["python"]}),
        ] {
            assert!(serde_json::from_value::<PaneAction>(invalid).is_err());
        }
        assert!(Action::parse("pane.float [null]").is_err());
    }
}
