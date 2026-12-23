//! Workspace-facing owner abstractions.

use anyhow::{Context, Result, ensure};

use super::Mutation;
use crate::workspace::{PaneId, Tab, Workspace};

pub(crate) struct WorkspaceView {
    pub active_tab: String,
    pub focused_pane: String,
    pub tabs: Vec<TabView>,
}

pub(crate) struct TabView {
    pub id: String,
    pub title: Option<String>,
    pub focused_pane: String,
    pub zoomed_pane: Option<String>,
    pub panes: Vec<PaneView>,
}

pub(crate) struct PaneView {
    pub id: String,
    pub bounds: [f32; 4],
    pub z: Option<u32>,
    pub follow: bool,
}

pub(crate) struct TabInfo {
    pub id: String,
    pub title: Option<String>,
    pub active: bool,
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
        panes.push(PaneView {
            id: pane_id(id),
            bounds: [slot.x, slot.y, slot.width, slot.height],
            z: None,
            follow: false,
        });
    }
    for (_, &id) in tab.tree.iter() {
        if let Some(state) = workspace.floating_state(tab, id) {
            panes.push(PaneView {
                id: pane_id(id),
                bounds: [state.x, state.y, state.width, state.height],
                z: Some(state.z),
                follow: state.follow,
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
            .and_then(|handle| tab.tree.view(handle))
            .copied()
            .map(pane_id),
        panes,
    }
}

#[derive(Clone, Copy)]
pub(crate) struct WorkspaceRef<'a> {
    workspace: &'a Workspace,
}

impl<'a> WorkspaceRef<'a> {
    pub(crate) const fn new(workspace: &'a Workspace) -> Self {
        Self { workspace }
    }

    pub(crate) fn tabs(&self) -> Vec<TabInfo> {
        self.workspace
            .tabs()
            .iter()
            .enumerate()
            .map(|(index, tab)| TabInfo {
                id: tab_id(tab),
                title: tab.title.clone(),
                active: index == self.workspace.active_tab_index(),
            })
            .collect()
    }

    pub(crate) fn view(&self) -> WorkspaceView {
        WorkspaceView {
            active_tab: tab_id(
                self.workspace
                    .tabs()
                    .get(self.workspace.active_tab_index())
                    .expect("active workspace tab"),
            ),
            focused_pane: pane_id(self.workspace.focused_id()),
            tabs: self
                .workspace
                .tabs()
                .iter()
                .map(|tab| inspect(self.workspace, tab))
                .collect(),
        }
    }

    pub(crate) fn tab(&self, id: &str) -> Result<TabView> {
        let index = self.index(id)?;
        Ok(inspect(self.workspace, &self.workspace.tabs()[index]))
    }

    pub(crate) fn focus_tab(&self, id: &str) -> Result<Mutation> {
        Ok(Mutation::FocusTab(self.index(id)?))
    }

    pub(crate) fn rename_tab(&self, id: &str, title: &str) -> Result<Mutation> {
        let index = self.index(id)?;
        // `trim` removes newlines too, so validate controls before trimming.
        ensure!(
            !title.chars().any(char::is_control) && title.trim().chars().count() <= 128,
            "bad_request: expected up to 128 title characters without controls"
        );
        let title = title.trim();
        Ok(Mutation::RenameTab(
            index,
            (!title.is_empty()).then(|| title.to_owned()),
        ))
    }

    pub(crate) fn focus_pane(&self, id: &str) -> Result<Mutation> {
        Ok(Mutation::FocusPane(self.pane(id)?))
    }

    pub(crate) fn change_terminal(
        &self,
        id: &str,
        change: super::TerminalChange,
    ) -> Result<Mutation> {
        Ok(Mutation::Terminal(self.pane(id)?, change))
    }

    fn pane(&self, id: &str) -> Result<PaneId> {
        self.workspace
            .tabs()
            .iter()
            .flat_map(|tab| tab.tree.iter())
            .find_map(|(_, &pane)| (pane_id(pane) == id).then_some(pane))
            .with_context(|| format!("pane_not_found: {id}"))
    }

    fn index(&self, id: &str) -> Result<usize> {
        self.workspace
            .tabs()
            .iter()
            .position(|tab| tab_id(tab) == id)
            .with_context(|| format!("tab_not_found: {id}"))
    }
}
