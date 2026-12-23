//! Server and terminal methods on the public API surface.

use anyhow::{Result, ensure};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::json;

use super::super::{Operation, private};
use super::input::{Input, Paste};
use super::resources::{Api, App, Protocols, Terminal};
use super::{API_REVISION, Queued, Resources};

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Empty {}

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

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Format {
    id: String,
    #[serde(default)]
    source: Source,
}

#[derive(Default, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Source {
    /// Visible rows, including any scrolled history.
    #[default]
    Viewport,
    /// The program's current screen, regardless of scroll position.
    Active,
    /// Selected text, or an empty string when nothing is selected.
    Selection,
}

impl From<Source> for private::TextSource {
    fn from(source: Source) -> Self {
        match source {
            Source::Viewport => private::TextSource::Viewport,
            Source::Active => private::TextSource::Active,
            Source::Selection => private::TextSource::Selection,
        }
    }
}

impl Resources<'_> {
    pub(super) fn method<I: DeserializeOwned + JsonSchema, O: Serialize + JsonSchema>(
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

    pub(super) fn methods(&mut self, owner: &private::Owner<'_>) -> Result<()> {
        self.method(
            "server.version",
            "Owner build, API revision and wire protocols",
            |_: Empty| {
                Ok(Version {
                    app: owner.app_info().into(),
                    api: Api {
                        revision: API_REVISION,
                    },
                    protocols: owner.protocols()?.into(),
                })
            },
        )?;
        self.method(
            "terminal.list",
            "List this owner's terminals",
            |_: Empty| {
                Ok(owner
                    .terminals()
                    .iter()
                    .map(|terminal| Terminal::from(terminal.inspect()))
                    .collect::<Vec<_>>())
            },
        )?;
        self.method(
            "terminal.inspect",
            "Inspect a terminal by ID",
            |target: Target| Ok(Terminal::from(owner.terminal(&target.id)?.inspect())),
        )?;
        self.method(
            "terminal.format",
            "Read plain text from the viewport (default), active screen or selection",
            |target: Format| {
                let source = private::TextSource::from(target.source);
                Ok(Screen {
                    content: owner.terminal(&target.id)?.capture(source),
                })
            },
        )?;
        self.method(
            "terminal.input",
            "Queue key presses and pastes as one ordered write without changing focus",
            |input: Input| {
                owner.terminal(&input.id)?.send_input(
                    input
                        .parts
                        .into_iter()
                        .map(private::InputPart::from)
                        .collect(),
                )?;
                Ok(Queued { queued: true })
            },
        )?;
        self.method(
            "terminal.paste",
            "Queue text for a terminal without pressing Enter",
            |paste: Paste| {
                owner
                    .terminal(&paste.id)?
                    .send_input(vec![private::InputPart::Paste(paste.text)])?;
                Ok(Queued { queued: true })
            },
        )
    }
}
