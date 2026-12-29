//! Wire protocol accepted by the owner control endpoint and presented by the CLI.

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub(crate) const ENDPOINT_ENV: &str = "TEAL_ENDPOINT";
pub(crate) const PREFIX: &str = "api\n";

#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Query {
    pub token: Option<u64>,
    pub target: Option<String>,
    pub paths: Vec<String>,
    pub operation: Operation,
}

#[derive(Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Operation {
    #[default]
    Read,
    List,
    Describe,
    Call {
        method: String,
        args: Value,
    },
}

impl Query {
    /// Short single-line description for debug logs. Large payloads are
    /// truncated, and the per-pane authentication token is never included.
    pub(crate) fn summary(&self) -> String {
        let operation = match &self.operation {
            Operation::Read if self.paths.is_empty() => "read *".to_owned(),
            Operation::Read => format!("read {}", self.paths.join(",")),
            Operation::List => "list".to_owned(),
            Operation::Describe if self.paths.is_empty() => "describe *".to_owned(),
            Operation::Describe => format!("describe {}", self.paths.join(",")),
            Operation::Call { method, args } => {
                let mut text = args.to_string();
                const MAX: usize = 240;
                if text.chars().count() > MAX {
                    let end = text.char_indices().nth(MAX).map_or(text.len(), |(i, _)| i);
                    text.truncate(end);
                    text.push('…');
                }
                format!("call {method} {text}")
            }
        };
        match &self.target {
            Some(target) => format!("{operation} target={target}"),
            None => operation,
        }
    }
}
