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
