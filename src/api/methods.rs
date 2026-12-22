//! Register typed calls and their documentation together. Only the selected
//! handler runs; discovery must work even with no terminals.
use anyhow::{Context, Result, ensure};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::json;

use super::{API, APP, Api, App, Entry, Operation, Protocols, Resources, protocols};

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Empty {}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Target {
    /// Exact pane: or pty: ID returned by terminal.list on this owner.
    id: String,
}

#[derive(Serialize, JsonSchema)]
struct Version {
    app: App,
    api: Api,
    protocols: Protocols,
}

#[derive(Serialize, JsonSchema)]
struct Screen {
    content: String,
}

impl Resources<'_> {
    fn method<I: DeserializeOwned + JsonSchema, O: Serialize + JsonSchema>(
        &mut self,
        name: &str,
        description: &str,
        handler: impl FnOnce(I) -> Result<O>,
    ) -> Result<()> {
        let value = match &self.query.operation {
            Operation::List => json!(description),
            Operation::Describe
                if self.query.paths.is_empty() || self.query.paths.iter().any(|p| p == name) =>
            {
                json!({
                    "name": name,
                    "description": description,
                    "input_schema": schemars::schema_for!(I),
                    "output_schema": schemars::schema_for!(O),
                })
            }
            Operation::Call { method, args } if method == name => {
                ensure!(args.is_object(), "bad_request: expected a JSON object");
                let input = serde_json::from_value(args.clone())
                    .map_err(|err| anyhow::anyhow!("bad_request: {name}: {err}"))?;
                serde_json::to_value(handler(input)?)?
            }
            _ => return Ok(()),
        };
        self.values.insert(name.into(), value);
        Ok(())
    }

    pub(super) fn methods<'a>(&mut self, entries: impl Fn() -> &'a [Entry<'a>]) -> Result<()> {
        let lookup = |target: Target| {
            entries()
                .iter()
                .find(|entry| entry.id == target.id)
                .with_context(|| format!("terminal_not_found: {}", target.id))
        };
        self.method(
            "server.version",
            "Owner build, API revision and wire protocols",
            |_: Empty| {
                Ok(Version {
                    app: APP,
                    api: API,
                    protocols: protocols()?,
                })
            },
        )?;
        self.method(
            "terminal.list",
            "List this owner's terminals",
            |_: Empty| Ok(entries().iter().map(Entry::inspect).collect::<Vec<_>>()),
        )?;
        self.method(
            "terminal.inspect",
            "Inspect a terminal by ID",
            |target: Target| Ok(lookup(target)?.inspect()),
        )?;
        self.method(
            "terminal.format",
            "Read the visible viewport as plain text, joining soft wraps",
            |target: Target| {
                let session = lookup(target)?.session;
                let viewport =
                    crate::user_actions::Capture::Region(crate::terminal::point::Tag::Viewport);
                Ok(Screen {
                    content: session.capture_text(viewport, false)(),
                })
            },
        )
    }
}
