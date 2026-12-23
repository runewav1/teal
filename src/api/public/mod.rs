//! Exposed API resources and methods.
//!
//! This module owns the JSON contracts, schemas, and method registry. It reads
//! and requests changes only through the private owner abstractions.

mod actions;
mod input;
mod methods;
mod protocol;
mod resources;
mod workspace;

pub(crate) use protocol::{ENDPOINT_ENV, Operation, PREFIX, Query};

use anyhow::{Context as _, Result};
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::{Value, json};

use crate::api::Mutation;
use crate::api::private;

pub(super) const API_REVISION: u32 = 5;

#[derive(Serialize, JsonSchema)]
pub(super) struct Queued {
    pub queued: bool,
}

/// A resource's resolver also supplies its schema. Discovery never evaluates it.
pub(super) struct Resources<'a> {
    pub(super) query: &'a Query,
    pub(super) values: serde_json::Map<String, Value>,
}

impl Resources<'_> {
    pub(super) fn add<T: Serialize + JsonSchema>(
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

    pub(crate) fn resolve(
        &self,
        owner: &private::Owner<'_>,
        pending: &mut Option<Mutation>,
    ) -> Result<Value> {
        let mut registry = Resources {
            query: self,
            values: Default::default(),
        };
        if self.operation != Operation::Read {
            registry.methods(owner)?;
        }
        registry.add("api", "Owner API revision", || {
            Ok(resources::Api {
                revision: API_REVISION,
            })
        })?;
        registry.add("app", "Owner build and platform", || {
            Ok(resources::App::from(owner.app_info()))
        })?;
        registry.add("owner", "Process and local renderer", || {
            Ok(resources::Owner::from(owner.owner_info()))
        })?;
        registry.add("protocols", "Supported wire versions", || {
            Ok(resources::Protocols::from(owner.protocols()?))
        })?;
        registry.add("tabs", "Workspace tabs in display order", || {
            Ok(owner
                .tabs()
                .into_iter()
                .map(resources::Tab::from)
                .collect::<Vec<_>>())
        })?;
        registry.add("terminals", "Workspace panes or service PTYs", || {
            Ok(owner
                .terminals()
                .iter()
                .map(|terminal| resources::Terminal::from(terminal.inspect()))
                .collect::<Vec<_>>())
        })?;
        registry.add(
            "context",
            "Selected terminal; actions default to their origin",
            || {
                Ok(owner
                    .context(self.token, self.target.as_deref())?
                    .map(|terminal| resources::Terminal::from(terminal.inspect())))
            },
        )?;
        if let Some(workspace) = owner.workspace() {
            registry.add("action", "Calling script and invocation context", || {
                Ok(owner
                    .action_context(self.token)?
                    .map(actions::ActionContext::from))
            })?;
            registry.add(
                "actions",
                "Available binding IDs at invocation or for the current focus",
                || owner.available_actions(self.token),
            )?;
            if self.operation != Operation::Read {
                registry.workspace_methods(owner, workspace, pending)?;
                registry.action_methods(owner, self.token, pending)?;
            }
        }
        registry.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::private::Owner;
    use serde_json::json;

    fn service(query: Query) -> Result<Value> {
        let owner = Owner::new(None, false, Vec::new, Vec::new);
        query.resolve(&owner, &mut None)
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
        let owner = Owner::new(
            None,
            false,
            || panic!("discovery visited terminals"),
            Vec::new,
        );
        let method = query.resolve(&owner, &mut None).unwrap();
        assert_eq!(
            method["input_schema"]["properties"]["id"]["default"],
            "context"
        );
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
        let owner = Owner::new(
            None,
            false,
            || panic!("should not visit terminals"),
            Vec::new,
        );
        let result = query.resolve(&owner, &mut None).unwrap();
        assert_eq!(result["app.version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(result["protocols.transfer.download.version"], 1);
        query.paths.push("app.missing".into());
        assert!(service(query).is_err());
    }
}
