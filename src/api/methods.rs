//! Register typed calls and their documentation together. Only the selected
//! handler runs; discovery must work even with no terminals.
use anyhow::{Context, Result, ensure};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::json;

use super::input::{self, Input};
use super::{API, APP, Api, App, Entry, Operation, Protocols, Resources, protocols};
use crate::input::binding::Action;
use crate::terminal::point::Tag;
use crate::user_actions::Capture;
use crate::user_actions::{self, Running, TextTarget};
use crate::workspace::Workspace;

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

#[derive(Default, Deserialize, JsonSchema, Serialize)]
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

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Paste {
    id: String,
    /// Printable text. Line breaks and tabs require bracketed paste.
    text: String,
}

#[derive(Serialize, JsonSchema)]
struct Queued {
    queued: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Run {
    /// Executable binding ID from action.list, e.g. new_split:right.
    id: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Submission {
    /// Quote a single local path according to the origin's shell.
    PastePath(std::path::PathBuf),
    Paste(String),
    Copy(String),
    /// A Teal binding ID such as new_split:right.
    Binding(String),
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
            "Read plain text from the viewport (default), active screen or selection",
            |target: Format| {
                let session = lookup(Target { id: target.id })?.session;
                let source = match target.source {
                    Source::Viewport => Capture::Region(Tag::Viewport),
                    Source::Active => Capture::Region(Tag::Active),
                    Source::Selection => Capture::Selection,
                };
                Ok(Screen {
                    content: session.capture_text(source, false)(),
                })
            },
        )?;
        self.method(
            "terminal.input",
            "Queue key presses and pastes as one ordered write without changing focus",
            |input: Input| {
                input::send(lookup(Target { id: input.id })?.session, input.parts)?;
                Ok(Queued { queued: true })
            },
        )?;
        self.method(
            "terminal.paste",
            "Queue text for a terminal without pressing Enter",
            |paste: Paste| {
                let session = lookup(Target { id: paste.id })?.session;
                input::send(session, vec![input::Part::Paste(paste.text)])?;
                Ok(Queued { queued: true })
            },
        )
    }

    pub(super) fn action_methods<'a, 'b>(
        &mut self,
        workspace: &Workspace,
        renderer: bool,
        running: impl FnOnce() -> Result<&'a Running>,
        available: impl FnOnce() -> Result<&'b [String]>,
        pending: &mut Option<super::Pending>,
    ) -> Result<()> {
        self.method(
            "action.list",
            "Named commands and installed scripts with binding IDs",
            |_: Empty| Ok(user_actions::commands(Some(available()?), renderer)),
        )?;
        let token = self.query.token;
        self.method(
            "action.run",
            "Dispatch a binding in the focused pane; scripts use action.submit to return a binding",
            |run: Run| {
                if let Some(token) = token {
                    ensure!(
                        workspace.focused().token == token,
                        "the invoking pane is no longer focused"
                    );
                    ensure!(
                        workspace.focused().action.is_none(),
                        "use action.submit inside an action terminal"
                    );
                }
                *pending = Some(super::Pending::Action(Action::parse(&run.id)?));
                Ok(Queued { queued: true })
            },
        )?;
        self.method(
            "action.submit",
            "Return one result to the calling script's origin on successful exit",
            |input: Submission| {
                let action = running()?;
                let path = action
                    .result_dir()
                    .context("not inside an action script")?
                    .join("result");
                let origin = workspace
                    .session(action.origin)
                    .context("originating terminal closed")?;
                match input {
                    Submission::PastePath(file) => {
                        ensure!(
                            !origin.is_remote_viewer(),
                            "local paths require a local origin"
                        );
                        let text = origin.quote_paste_paths(&[file])?;
                        TextTarget::Paste.submit(&path, &text)?;
                    }
                    Submission::Paste(text) | Submission::Copy(text) if text.is_empty() => {
                        return Ok(Queued { queued: false });
                    }
                    Submission::Paste(text) => TextTarget::Paste.submit(&path, &text)?,
                    Submission::Copy(text) => TextTarget::Copy.submit(&path, &text)?,
                    Submission::Binding(id) => {
                        Action::parse(&id)?;
                        user_actions::submit_result(&path, &id)?;
                    }
                }
                Ok(Queued { queued: true })
            },
        )
    }
}
