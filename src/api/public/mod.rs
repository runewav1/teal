//! Exposed API resources and methods.
//!
//! This module owns the JSON contracts, schemas, and method registry. It reads
//! and requests changes only through the private owner abstractions.

mod actions;
mod catalog;
mod config;
mod input;
mod inspection;
mod methods;
mod protocol;
mod resources;
mod viewer;
mod workspace;

pub(crate) use protocol::{ENDPOINT_ENV, Operation, PREFIX, Query};

use crate::api::format::json::Resources;
use anyhow::Result;
use schemars::JsonSchema;
use serde::Serialize;

use crate::api::Mutation;
use crate::api::private;

pub(super) const API_REVISION: u32 = 12;

#[derive(Serialize, JsonSchema)]
pub(super) struct Queued {
    pub queued: bool,
}

impl Query {
    /// Queries backed only by this installation and the user's files.
    fn local_registry(&self) -> Result<Resources<'_>> {
        let mut registry = Resources::new(self);
        if self.operation != Operation::Read {
            registry.catalog_methods()?;
            registry.version_method()?;
        }
        registry.add("api", "API revision", || {
            Ok(resources::Api {
                revision: API_REVISION,
            })
        })?;
        registry.add("app", "Build and platform", || {
            Ok(resources::App::from(private::app_info()))
        })?;
        registry.add("protocols", "Supported wire versions", || {
            Ok(resources::Protocols::from(private::protocols()?))
        })?;
        Ok(registry)
    }

    pub(crate) fn discovery(&self) -> bool {
        self.paths.is_empty() && matches!(self.operation, Operation::List | Operation::Describe)
    }

    pub(crate) fn resolve_local(&self) -> Result<Option<String>> {
        let mut registry = self.local_registry()?;
        if self.operation != Operation::Read {
            registry.config_methods()?;
        }
        if self.discovery() || registry.covers_selection() {
            return registry.finish().map(Some);
        }
        Ok(None)
    }

    pub(crate) fn resolve(
        &self,
        owner: &private::Owner<'_>,
        pending: &mut Option<Mutation>,
    ) -> Result<String> {
        let mut registry = self.local_registry()?;
        // Advertise local settings without allowing writes over the control socket.
        if matches!(self.operation, Operation::List | Operation::Describe) {
            registry.config_methods()?;
        }
        if self.operation != Operation::Read {
            registry.methods(owner)?;
        }
        registry.add("owner", "Process and local renderer", || {
            Ok(resources::Owner::from(owner.owner_info()))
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
                registry.viewer_methods(owner, pending)?;
            }
        }
        registry.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::private::Owner;
    use serde_json::{Value, json};

    fn service(query: Query) -> Result<Value> {
        let owner = Owner::new(None, false, Vec::new, Vec::new);
        Ok(serde_json::from_str(&query.resolve(&owner, &mut None)?)?)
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
            ("terminal.search", json!({"query":""}), "bad_request"),
            ("terminal.search", json!({"query":"a\nb"}), "bad_request"),
            (
                "terminal.search",
                json!({"query":"a","typo":1}),
                "bad_request",
            ),
            (
                "terminal.search",
                json!({"query":"a","id":"pty:1"}),
                "terminal_not_found",
            ),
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
        let method: Value =
            serde_json::from_str(&query.resolve(&owner, &mut None).unwrap()).unwrap();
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
        assert_eq!(snapshot["protocols"]["transfer"]["upload"]["version"], 3);
        let descriptions = service(Query {
            operation: Operation::Describe,
            ..Query::default()
        })
        .unwrap();
        assert!(descriptions["server.version"]["output_schema"].is_object());
        let search = &descriptions["terminal.search"];
        assert_eq!(search["input_schema"]["required"], json!(["query"]));
        assert_eq!(
            search["input_schema"]["properties"]["limit"]["default"],
            100
        );
        assert!(search["output_schema"]["properties"]["next"].is_object());
        for name in [
            "terminal.inspect",
            "terminal.links",
            "terminal.cursor",
            "terminal.selection",
            "terminal.scrollback",
            "terminal.modes",
        ] {
            assert!(descriptions[name]["output_schema"].is_object());
        }
        assert!(descriptions["terminal.inspect"]["output_schema"]["properties"]["id"].is_object());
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
        let result: Value =
            serde_json::from_str(&query.resolve(&owner, &mut None).unwrap()).unwrap();
        assert_eq!(result["app.version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(result["protocols.transfer.download.version"], 1);
        query.paths.push("app.missing".into());
        assert!(service(query).is_err());
    }
}
