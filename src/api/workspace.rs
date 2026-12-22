//! Resident workspace methods. IDs are resolved exactly, independent of tab order.
use anyhow::{Context, Result, ensure};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{Pending, Resources, methods::Empty};
use crate::workspace::{PaneId, Tab, Workspace};

#[derive(Serialize, JsonSchema)]
struct View {
    active_tab: String,
    focused_pane: String,
    tabs: Vec<TabView>,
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

fn pane_id(id: PaneId) -> String {
    format!("pane:{}", id.get())
}

fn tab_id(tab: &Tab) -> String {
    format!("tab:{}", tab.id.get())
}

fn inspect(workspace: &Workspace, tab: &Tab) -> TabView {
    let tiled = workspace.tiled_tree(tab);
    let spatial = tiled.spatial();
    let mut panes = Vec::new();
    for (handle, &id) in tiled.iter() {
        if workspace.floating_state(tab, id).is_some() {
            continue;
        }
        let slot = spatial.slots[handle.idx()];
        panes.push(Pane {
            id: pane_id(id),
            bounds: [slot.x, slot.y, slot.width, slot.height],
            z: None,
            follow: false,
        });
    }
    for (_, &id) in tab.tree.iter() {
        if let Some(f) = workspace.floating_state(tab, id) {
            panes.push(Pane {
                id: pane_id(id),
                bounds: [f.x, f.y, f.width, f.height],
                z: Some(f.z),
                follow: f.follow,
            });
        }
    }
    TabView {
        id: tab_id(tab),
        title: tab.title.clone(),
        focused_pane: pane_id(tab.focused),
        zoomed_pane: tab
            .tree
            .zoomed()
            .and_then(|h| tab.tree.view(h))
            .copied()
            .map(pane_id),
        panes,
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

#[cfg(test)]
#[test]
fn workspace_methods_resolve_exact_ids_and_reveal_hidden_tiles() -> Result<()> {
    use crate::{api, config::Config, input::binding::SplitDirection, session::Session};
    use serde_json::json;
    let (tx, _rx) = std::sync::mpsc::channel();
    #[cfg(windows)]
    let command = ["cmd.exe".into(), "/d".into(), "/c".into(), "exit".into()];
    #[cfg(not(windows))]
    let command = ["/bin/true".into()];
    let spawn = || Session::spawn_headless(80, 24, tx.clone(), &Config::default(), Some(&command));
    let mut w = Workspace::new(spawn()?);
    let first = w.focused_id();
    let second = w.new_split(SplitDirection::Right, spawn()?).unwrap();
    assert!(w.toggle_split_zoom());
    w.new_tab(spawn()?, true);
    let call = |method: &str, args| {
        let query = api::Query {
            operation: api::Operation::Call {
                method: method.into(),
                args,
            },
            ..Default::default()
        };
        let mut pending = None;
        let value = query.resolve(
            Some(&w),
            false,
            api::workspace_entries(&w),
            Vec::new,
            &mut pending,
        )?;
        Ok::<_, anyhow::Error>((value, pending))
    };
    let (view, _) = call("workspace.view", json!({}))?;
    assert_eq!(view["active_tab"], "tab:2");
    assert_eq!(view["tabs"][0]["zoomed_pane"], pane_id(second));
    assert_eq!(view["tabs"][0]["panes"].as_array().unwrap().len(), 2);
    assert!(call("pane.focus", json!({"id":"tab:1"})).is_err());
    assert!(call("tab.rename", json!({"id":"tab:1","title":"a\nb"})).is_err());
    let (_, rename) = call("tab.rename", json!({"id":"tab:1","title":" build "}))?;
    assert!(matches!(rename, Some(Pending::RenameTab(0, Some(title))) if title == "build"));
    let (_, focus) = call("pane.focus", json!({"id":pane_id(first)}))?;
    let Some(Pending::FocusPane(id)) = focus else {
        panic!("expected pane focus")
    };
    assert!(w.reveal(id));
    assert_eq!(w.focused_id(), first);
    assert_eq!(w.active_tab_index(), 0);
    assert!(w.tabs()[0].tree.zoomed().is_none());
    Ok(())
}

#[derive(Serialize, JsonSchema)]
struct Applied {
    id: String,
}

impl Resources<'_> {
    pub(super) fn workspace_methods(
        &mut self,
        workspace: &Workspace,
        pending: &mut Option<Pending>,
    ) -> Result<()> {
        let tabs = workspace.tabs();
        let index = |id: &str| {
            tabs.iter()
                .position(|tab| tab_id(tab) == id)
                .with_context(|| format!("tab_not_found: {id}"))
        };
        self.method(
            "workspace.view",
            "Snapshot tabs, pane bounds, floating layers, zoom and focus",
            |_: Empty| {
                Ok(View {
                    active_tab: tab_id(&tabs[workspace.active_tab_index()]),
                    focused_pane: pane_id(workspace.focused_id()),
                    tabs: tabs.iter().map(|tab| inspect(workspace, tab)).collect(),
                })
            },
        )?;
        self.method(
            "tab.inspect",
            "Read one tab's layout and remembered focus",
            |target: TabTarget| Ok(inspect(workspace, &tabs[index(&target.id)?])),
        )?;
        self.method(
            "tab.focus",
            "Activate a tab by ID, preserving follow floats",
            |target: TabTarget| {
                *pending = Some(Pending::FocusTab(index(&target.id)?));
                Ok(Applied { id: target.id })
            },
        )?;
        self.method(
            "tab.rename",
            "Set or clear a tab title without switching tabs",
            |target: Rename| {
                let title = target.title.trim();
                ensure!(
                    !target.title.chars().any(char::is_control) && title.chars().count() <= 128,
                    "bad_request: expected up to 128 title characters without controls"
                );
                *pending = Some(Pending::RenameTab(
                    index(&target.id)?,
                    (!title.is_empty()).then(|| title.to_owned()),
                ));
                Ok(Applied { id: target.id })
            },
        )?;
        self.method(
            "pane.focus",
            "Reveal a pane by ID, switching tabs or ending a conflicting zoom",
            |target: PaneTarget| {
                let pane = tabs
                    .iter()
                    .flat_map(|tab| tab.tree.iter())
                    .find_map(|(_, &id)| (pane_id(id) == target.id).then_some(id))
                    .with_context(|| format!("pane_not_found: {}", target.id))?;
                *pending = Some(Pending::FocusPane(pane));
                Ok(Applied { id: target.id })
            },
        )
    }
}
