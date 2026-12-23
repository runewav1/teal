//! Workspace methods on the public API surface.

use anyhow::Result;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::super::private;
use super::Resources;
use super::methods::Empty;
use crate::api::Mutation;

#[derive(Serialize, JsonSchema)]
struct View {
    active_tab: String,
    focused_pane: String,
    tabs: Vec<TabView>,
}

impl From<private::WorkspaceView> for View {
    fn from(view: private::WorkspaceView) -> Self {
        Self {
            active_tab: view.active_tab,
            focused_pane: view.focused_pane,
            tabs: view.tabs.into_iter().map(TabView::from).collect(),
        }
    }
}

#[derive(Serialize, JsonSchema)]
struct TabView {
    id: String,
    title: Option<String>,
    /// Remembered focus, excluding floating panes that follow across tabs.
    focused_pane: String,
    zoomed_pane: Option<String>,
    panes: Vec<Pane>,
}

impl From<private::TabView> for TabView {
    fn from(view: private::TabView) -> Self {
        Self {
            id: view.id,
            title: view.title,
            focused_pane: view.focused_pane,
            zoomed_pane: view.zoomed_pane,
            panes: view.panes.into_iter().map(Pane::from).collect(),
        }
    }
}

#[derive(Serialize, JsonSchema)]
struct Pane {
    id: String,
    /// [left, top, width, height] in fractions of the content area before zoom.
    bounds: [f32; 4],
    /// Floating stacking order, or null for tiled panes.
    z: Option<u32>,
    /// Visible across tabs; listed only under the tab that owns the pane.
    follow: bool,
}

impl From<private::PaneView> for Pane {
    fn from(view: private::PaneView) -> Self {
        Self {
            id: view.id,
            bounds: view.bounds,
            z: view.z,
            follow: view.follow,
        }
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct PaneTarget {
    /// Exact pane: ID from workspace.view.
    id: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct TabTarget {
    /// Exact tab: ID from workspace.view.
    id: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Rename {
    id: String,
    /// Trimmed title, up to 128 characters. Empty clears the title.
    title: String,
}

#[derive(Serialize, JsonSchema)]
struct Applied {
    id: String,
}

impl Resources<'_> {
    pub(super) fn workspace_methods(
        &mut self,
        workspace: private::WorkspaceRef<'_>,
        pending: &mut Option<Mutation>,
    ) -> Result<()> {
        self.method(
            "workspace.view",
            "Snapshot tabs, pane bounds, floating layers, zoom and focus",
            |_: Empty| Ok(View::from(workspace.view())),
        )?;
        self.method(
            "tab.inspect",
            "Read one tab's layout and remembered focus",
            |target: TabTarget| Ok(TabView::from(workspace.tab(&target.id)?)),
        )?;
        self.method(
            "tab.focus",
            "Activate a tab by ID, preserving follow floats",
            |target: TabTarget| {
                *pending = Some(workspace.focus_tab(&target.id)?);
                Ok(Applied { id: target.id })
            },
        )?;
        self.method(
            "tab.rename",
            "Set or clear a tab title without switching tabs",
            |target: Rename| {
                *pending = Some(workspace.rename_tab(&target.id, &target.title)?);
                Ok(Applied { id: target.id })
            },
        )?;
        self.method(
            "pane.focus",
            "Reveal a pane by ID, switching tabs or ending a conflicting zoom",
            |target: PaneTarget| {
                *pending = Some(workspace.focus_pane(&target.id)?);
                Ok(Applied { id: target.id })
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::{Operation, Query};
    use crate::config::Config;
    use crate::input::binding::SplitDirection;
    use crate::session::Session;
    use crate::workspace::Workspace;
    use serde_json::json;

    #[test]
    fn workspace_methods_resolve_exact_ids_and_reveal_hidden_tiles() -> Result<()> {
        let (tx, _rx) = std::sync::mpsc::channel();
        #[cfg(windows)]
        let command = ["cmd.exe".into(), "/d".into(), "/c".into(), "exit".into()];
        #[cfg(not(windows))]
        let command = ["/bin/true".into()];
        let spawn =
            || Session::spawn_headless(80, 24, tx.clone(), &Config::default(), Some(&command));
        let mut workspace = Workspace::new(spawn()?);
        let first = workspace.focused_id();
        let second = workspace
            .new_split(SplitDirection::Right, spawn()?)
            .unwrap();
        assert!(workspace.toggle_split_zoom());
        workspace.new_tab(spawn()?, true);
        let call = |method: &str, args| {
            let query = Query {
                operation: Operation::Call {
                    method: method.into(),
                    args,
                },
                ..Default::default()
            };
            let mut pending = None;
            let owner = private::Owner::new(
                Some(&workspace),
                false,
                || private::workspace_terminals(&workspace),
                Vec::new,
            );
            let value = query.resolve(&owner, &mut pending)?;
            Ok::<_, anyhow::Error>((value, pending))
        };
        let (view, _) = call("workspace.view", json!({}))?;
        assert_eq!(view["active_tab"], "tab:2");
        assert_eq!(
            view["tabs"][0]["zoomed_pane"],
            format!("pane:{}", second.get())
        );
        assert_eq!(view["tabs"][0]["panes"].as_array().unwrap().len(), 2);
        assert!(call("pane.focus", json!({"id":"tab:1"})).is_err());
        assert!(call("tab.rename", json!({"id":"tab:1","title":"a\nb"})).is_err());
        let (_, rename) = call("tab.rename", json!({"id":"tab:1","title":" build "}))?;
        assert!(matches!(rename, Some(Mutation::RenameTab(0, Some(title))) if title == "build"));
        let (_, focus) = call("pane.focus", json!({"id":format!("pane:{}", first.get())}))?;
        let Some(Mutation::FocusPane(id)) = focus else {
            panic!("expected pane focus")
        };
        assert!(workspace.reveal(id));
        assert_eq!(workspace.focused_id(), first);
        assert_eq!(workspace.active_tab_index(), 0);
        assert!(workspace.tabs()[0].tree.zoomed().is_none());
        Ok(())
    }
}
