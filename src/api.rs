//! Live resources and typed methods shared by resident and headless owners.
//! Control framing and CLI presentation are deliberately outside the resolvers.

use anyhow::{Context as _, Result, ensure};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::remote::transfer::Direction;
use crate::session::Session;
use crate::workspace::Workspace;

mod input;
mod methods;
mod workspace;

/// Resolved against the current workspace and applied by the same event-loop
/// turn, after the immutable snapshot is released and before the reply.
pub(crate) enum Pending {
    Action(crate::input::binding::Action),
    FocusPane(crate::workspace::PaneId),
    FocusTab(usize),
    RenameTab(usize, Option<String>),
}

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

#[derive(Serialize, JsonSchema)]
struct Api {
    revision: u32,
}

const API: Api = Api { revision: 4 };

#[derive(Serialize, JsonSchema)]
struct App {
    version: &'static str,
    os: &'static str,
    arch: &'static str,
}

const APP: App = App {
    version: env!("CARGO_PKG_VERSION"),
    os: std::env::consts::OS,
    arch: std::env::consts::ARCH,
};

#[derive(Serialize, JsonSchema)]
struct Owner {
    pid: u32,
    kind: &'static str,
    /// A local window is rendering this workspace.
    renderer_attached: bool,
}

#[derive(Serialize, JsonSchema)]
struct Protocols {
    attachment: Protocol,
    transfer: Transfer,
}

fn protocols() -> Result<Protocols> {
    Ok(Protocols {
        attachment: Protocol::new(std::str::from_utf8(crate::attachment::FILE_VERSION)?),
        transfer: Transfer {
            upload: Protocol::new(Direction::Upload.command()),
            download: Protocol::new(Direction::Download.command()),
        },
    })
}

#[derive(Serialize, JsonSchema)]
struct Transfer {
    upload: Protocol,
    download: Protocol,
}

#[derive(Serialize, JsonSchema)]
struct Protocol {
    wire: &'static str,
    version: u32,
}

impl Protocol {
    fn new(wire: &'static str) -> Self {
        let prefix = wire.trim_end_matches(|c: char| c.is_ascii_digit());
        Self {
            wire,
            version: wire[prefix.len()..]
                .parse()
                .expect("versioned protocol marker"),
        }
    }
}

#[derive(Serialize, JsonSchema)]
struct Terminal {
    /// Stable for this pane or PTY's lifetime within its owner.
    id: String,
    tab: Option<String>,
    /// Mutable service session name.
    name: Option<String>,
    focused: Option<bool>,
    viewer_attached: Option<bool>,
    /// True for a viewer of a terminal owned by another host.
    remote: bool,
    host: Option<String>,
    program: Option<String>,
    profile: Option<String>,
    title: Option<String>,
    cwd: Option<String>,
    cols: u16,
    rows: u16,
    selection: bool,
}

#[derive(Serialize, JsonSchema)]
struct Tab {
    id: String,
    title: Option<String>,
    active: bool,
}

pub(crate) struct Entry<'a> {
    pub id: String,
    pub session: &'a Session,
    pub tab: Option<String>,
    pub name: Option<String>,
    pub focused: Option<bool>,
}

impl Entry<'_> {
    fn inspect(&self) -> Terminal {
        let session = self.session;
        let remote = session.is_remote_viewer();
        let (cols, rows) = session.grid_size();
        let program = || session.program.to_string_lossy().into_owned();
        Terminal {
            id: self.id.clone(),
            tab: self.tab.clone(),
            name: self.name.clone(),
            focused: self.focused,
            viewer_attached: self.name.as_ref().map(|_| session.has_viewer()),
            remote,
            host: remote.then(program),
            program: (!remote).then(program),
            profile: session.profile().map(|profile| profile.name.clone()),
            title: session.title(),
            cwd: session
                .cwd()
                .map(|path| path.to_string_lossy().into_owned()),
            cols,
            rows,
            selection: session.has_selection(),
        }
    }
}

pub(crate) fn workspace_entries(workspace: &Workspace) -> impl Iterator<Item = Entry<'_>> {
    workspace.tabs().iter().flat_map(move |tab| {
        tab.tree.iter().map(move |(_, id)| Entry {
            id: format!("pane:{}", id.get()),
            session: workspace.session(*id).expect("workspace leaf"),
            tab: Some(format!("tab:{}", tab.id.get())),
            name: None,
            focused: Some(*id == workspace.focused_id()),
        })
    })
}

/// A resource's resolver also supplies its schema. Discovery never evaluates it.
struct Resources<'a> {
    query: &'a Query,
    values: serde_json::Map<String, Value>,
}

impl Resources<'_> {
    fn add<T: Serialize + JsonSchema>(
        &mut self,
        name: &str,
        summary: &str,
        resolve: impl FnOnce() -> Result<T>,
    ) -> Result<()> {
        if !self.query.wants(name) {
            return Ok(());
        }
        let value = match self.query.operation {
            Operation::Call { .. } => return Ok(()),
            Operation::List => json!(summary),
            Operation::Describe => json!({"summary": summary, "schema": schemars::schema_for!(T)}),
            Operation::Read => serde_json::to_value(resolve()?)?,
        };
        self.values.insert(name.into(), value);
        Ok(())
    }

    fn finish(mut self) -> Result<Value> {
        if let Operation::Call { method, .. } = &self.query.operation {
            return self
                .values
                .remove(method)
                .with_context(|| format!("method_not_found: {method}"));
        }
        let root = Value::Object(self.values);
        let paths = &self.query.paths;
        let select = |path: &str| -> Result<Value> {
            if self.query.operation == Operation::Describe {
                return root
                    .get(path)
                    .cloned()
                    .with_context(|| format!("unknown API resource or method: {path}"));
            }
            let mut value = &root;
            for key in path.split('.') {
                value = match value {
                    Value::Array(items) => key.parse::<usize>().ok().and_then(|i| items.get(i)),
                    _ => value.get(key),
                }
                .with_context(|| format!("unknown or unavailable API path: {path}"))?;
            }
            Ok(value.clone())
        };
        match paths.as_slice() {
            [] => Ok(root),
            [path] => select(path),
            _ => paths
                .iter()
                .map(|path| Ok((path.clone(), select(path)?)))
                .collect(),
        }
    }
}

impl Query {
    fn wants(&self, name: &str) -> bool {
        self.paths.is_empty()
            || self
                .paths
                .iter()
                .any(|path| path.split('.').next() == Some(name))
    }

    pub(crate) fn resolve<'a>(
        &self,
        workspace: Option<&Workspace>,
        renderer: bool,
        entries: impl Iterator<Item = Entry<'a>>,
        available: impl FnOnce() -> Vec<String>,
        pending: &mut Option<Pending>,
    ) -> Result<Value> {
        let mut resources = Resources {
            query: self,
            values: Default::default(),
        };
        let entries = std::cell::LazyCell::new(|| entries.collect::<Vec<_>>());
        if self.operation != Operation::Read {
            resources.methods(|| &entries)?;
        }
        resources.add("api", "Owner API revision", || Ok(API))?;
        resources.add("app", "Owner build and platform", || Ok(APP))?;
        resources.add("owner", "Process and local renderer", || {
            Ok(Owner {
                pid: std::process::id(),
                kind: if workspace.is_some() {
                    "resident"
                } else {
                    "service"
                },
                renderer_attached: renderer,
            })
        })?;
        resources.add("protocols", "Supported wire versions", protocols)?;
        resources.add("tabs", "Workspace tabs in display order", || {
            Ok(workspace
                .into_iter()
                .flat_map(|w| {
                    w.tabs().iter().enumerate().map(|(index, tab)| Tab {
                        id: format!("tab:{}", tab.id.get()),
                        title: tab.title.clone(),
                        active: index == w.active_tab_index(),
                    })
                })
                .collect::<Vec<_>>())
        })?;
        resources.add("terminals", "Workspace panes or service PTYs", || {
            Ok(entries.iter().map(Entry::inspect).collect::<Vec<_>>())
        })?;
        let caller = || -> Result<Option<&Entry<'_>>> {
            match self.token {
                Some(token) => {
                    ensure!(token != 0, "invalid pane token");
                    Ok(Some(
                        entries
                            .iter()
                            .find(|e| e.session.token == token)
                            .context("calling terminal closed")?,
                    ))
                }
                None => Ok(entries.iter().find(|e| e.focused == Some(true))),
            }
        };
        resources.add(
            "context",
            "Selected terminal; actions default to their origin",
            || {
                let selected = match self.target.as_deref() {
                    Some("self") => caller()?,
                    None => {
                        let current = caller()?;
                        if let Some(action) = current.and_then(|e| e.session.action.as_ref()) {
                            let id = format!("pane:{}", action.origin.get());
                            Some(
                                entries
                                    .iter()
                                    .find(|e| e.id == id)
                                    .context("originating pane closed")?,
                            )
                        } else {
                            current
                        }
                    }
                    Some(id) => Some(
                        entries
                            .iter()
                            .find(|e| e.id == id)
                            .context("unknown terminal ID")?,
                    ),
                };
                Ok(selected.map(Entry::inspect))
            },
        )?;
        if let Some(workspace) = workspace {
            let script = || -> Result<_> {
                Ok(caller()?
                    .and_then(|entry| entry.session.action.as_ref())
                    .and_then(|running| running.script.as_ref()))
            };
            resources.add("action", "Calling script and invocation context", script)?;
            let available = std::cell::LazyCell::new(available);
            let ids = || -> Result<&[String]> {
                Ok(match script()? {
                    Some(script) => &script.available,
                    None => &available,
                })
            };
            resources.add(
                "actions",
                "Available binding IDs at invocation or for the current focus",
                ids,
            )?;
            if self.operation != Operation::Read {
                resources.workspace_methods(workspace, pending)?;
                resources.action_methods(
                    workspace,
                    renderer,
                    || {
                        ensure!(
                            self.token.is_some(),
                            "action.submit requires a calling action terminal"
                        );
                        caller()?
                            .and_then(|e| e.session.action.as_ref())
                            .context("not inside an action terminal")
                    },
                    ids,
                    pending,
                )?;
            }
        }
        resources.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn service(query: Query) -> Result<Value> {
        query.resolve(
            None,
            false,
            std::iter::empty(),
            || panic!("no renderer"),
            &mut None,
        )
    }

    #[test]
    fn methods_share_snapshot_types_and_validate_before_lookup() {
        let call = |name: &str, args| {
            service(Query {
                operation: Operation::Call {
                    method: name.into(),
                    args,
                },
                ..Query::default()
            })
        };
        let snapshot = service(Query::default()).unwrap();
        let version = call("server.version", json!({})).unwrap();
        for field in ["app", "api", "protocols"] {
            assert_eq!(version[field], snapshot[field]);
        }
        assert_eq!(call("terminal.list", json!({})).unwrap(), json!([]));
        for (name, args, code) in [
            ("missing", json!({}), "method_not_found"),
            ("server.version", json!({"extra":true}), "bad_request"),
            ("terminal.inspect", json!([]), "bad_request"),
            ("terminal.format", json!({}), "bad_request"),
            ("terminal.paste", json!({"text":"hi"}), "bad_request"),
            (
                "terminal.paste",
                json!({"id":"pty:1","text":"hi"}),
                "terminal_not_found",
            ),
            ("action.run", json!({"id":"new_tab"}), "method_not_found"),
            (
                "terminal.inspect",
                json!({"id":"pty:1"}),
                "terminal_not_found",
            ),
        ] {
            assert!(call(name, args).unwrap_err().to_string().starts_with(code));
        }
    }

    #[test]
    fn dotted_method_discovery_never_reads_the_terminal() {
        let query = Query {
            operation: Operation::Describe,
            paths: vec!["terminal.format".into()],
            ..Query::default()
        };
        let entries = std::iter::from_fn(|| panic!("discovery visited terminals"));
        let method = query
            .resolve(None, false, entries, Vec::new, &mut None)
            .unwrap();
        assert_eq!(method["input_schema"]["required"], json!(["id"]));
        assert_eq!(method["input_schema"]["additionalProperties"], false);
        assert_eq!(
            method["output_schema"]["properties"]["content"]["type"],
            "string"
        );
    }

    #[test]
    fn discovery_and_snapshot_share_the_owner_registry() {
        let snapshot = service(Query::default()).unwrap();
        assert!(snapshot["context"].is_null());
        assert_eq!(snapshot["owner"]["renderer_attached"], false);
        assert_eq!(snapshot["protocols"]["attachment"]["version"], 5);
        assert_eq!(snapshot["protocols"]["transfer"]["upload"]["version"], 2);
        let descriptions = service(Query {
            operation: Operation::Describe,
            ..Query::default()
        })
        .unwrap();
        assert!(descriptions["server.version"]["output_schema"].is_object());
        for key in snapshot.as_object().unwrap().keys() {
            assert!(descriptions[key]["schema"].is_object());
        }
        assert!(descriptions.get("actions").is_none());
    }

    #[test]
    fn projections_skip_unrelated_state_and_reject_unknown_fields() {
        let mut query = Query {
            paths: vec![
                "app.version".into(),
                "protocols.transfer.download.version".into(),
            ],
            ..Query::default()
        };
        let entries = std::iter::from_fn(|| panic!("should not visit terminals"));
        let result = query
            .resolve(None, false, entries, Vec::new, &mut None)
            .unwrap();
        assert_eq!(result["app.version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(result["protocols.transfer.download.version"], 1);
        query.paths.push("app.missing".into());
        assert!(service(query).is_err());
    }
}
