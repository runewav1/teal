//! Settings stored in the main configuration file, independent of a resident.

use anyhow::Result;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

use super::Resources;
use crate::config::settings;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Get {
    /// Dotted setting path, e.g. appearance.theme.
    key: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Set {
    key: String,
    /// A scalar or array accepted by this TOML setting.
    value: Value,
}

impl Resources<'_> {
    pub(super) fn config_methods(&mut self) -> Result<()> {
        self.method(
            "config.get",
            "Read a main-file setting, or null if unset (local only)",
            |input: Get| settings::get(&input.key),
        )?;
        self.method(
            "config.set",
            "Validate and save one main-file setting (local only)",
            |input: Set| {
                settings::set(&input.key, &input.value)?;
                Ok(input.value)
            },
        )
    }
}
