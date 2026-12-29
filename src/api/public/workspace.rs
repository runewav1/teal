//! Workspace methods on the public API surface.

use anyhow::Result;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::super::private;
use super::Resources;
use super::methods::{Empty, Target, context_id};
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

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Select {
    #[serde(default = "context_id")]
    id: String,
    range: super::inspection::Selection,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Scroll {
    #[serde(default = "context_id")]
    id: String,
    to: Position,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Position {
    Top,
    Bottom,
    /// Absolute zero-based row from terminal.rows.
    Row(usize),
    /// Relative rows; positive moves toward newer output.
    Delta(i32),
}

#[derive(Serialize, JsonSchema)]
struct Applied {
    id: String,
}

impl Resources<'_> {
    pub(super) fn workspace_methods(
        &mut self,
        owner: &private::Owner<'_>,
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
        let token = self.query.token;
        let mut apply = |id: &str, change| {
            let id = owner.selected(token, id)?.id();
            *pending = Some(workspace.change_terminal(id, change)?);
            Ok(Applied { id: id.into() })
        };
        self.method(
            "terminal.select",
            "Select an inclusive cell range without moving focus or copying to the clipboard",
            |select: Select| {
                apply(
                    &select.id,
                    private::TerminalChange::Select(select.range.into()),
                )
            },
        )?;
        self.method(
            "terminal.scroll",
            "Move a pane's viewport without changing focus",
            |scroll: Scroll| {
                use private::TerminalChange;
                let change = match scroll.to {
                    Position::Top => TerminalChange::Top,
                    Position::Bottom => TerminalChange::Bottom,
                    Position::Row(row) => TerminalChange::Row(row),
                    Position::Delta(rows) => TerminalChange::Delta(rows),
                };
                apply(&scroll.id, change)
            },
        )?;
        for (name, summary, change) in [
            (
                "terminal.select_all",
                "Select all written text",
                private::TerminalChange::SelectAll,
            ),
            (
                "terminal.clear_selection",
                "Remove the selection",
                private::TerminalChange::ClearSelection,
            ),
            (
                "terminal.clear",
                "Erase the local screen and scrollback",
                private::TerminalChange::Clear,
            ),
        ] {
            self.method(name, summary, |target: Target| apply(&target.id, change))?;
        }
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

    fn spawn() -> Result<Session> {
        let (tx, _rx) = std::sync::mpsc::channel();
        #[cfg(windows)]
        let command = ["cmd.exe".into(), "/d".into(), "/c".into(), "exit".into()];
        #[cfg(not(windows))]
        let command = ["/bin/true".into()];
        Session::spawn_headless(80, 24, tx, &Config::default(), Some(&command))
    }

    fn resolve(
        workspace: &Workspace,
        token: Option<u64>,
        method: &str,
        args: serde_json::Value,
    ) -> Result<(serde_json::Value, Option<Mutation>)> {
        let query = Query {
            token,
            operation: Operation::Call {
                method: method.into(),
                args,
            },
            ..Default::default()
        };
        let mut pending = None;
        let owner = private::Owner::new(
            Some(workspace),
            false,
            || private::workspace_terminals(workspace),
            Vec::new,
        );
        let value: serde_json::Value = serde_json::from_str(&query.resolve(&owner, &mut pending)?)?;
        Ok((value, pending))
    }

    #[test]
    fn profile_picker_uses_ids_for_direct_and_submitted_bindings() -> Result<()> {
        use crate::user_actions::{ActionResult, Script};
        // Isolate profile discovery without changing the environment of parallel tests.
        if std::env::var_os("TEAL_TEST_PROFILE_HOME").is_none() {
            let dir = tempfile::tempdir()?;
            let profiles = dir
                .path()
                .join(if cfg!(windows) { ".teal" } else { "teal" })
                .join("profiles");
            std::fs::create_dir_all(&profiles)?;
            std::fs::write(
                profiles.join("python"),
                "name = Python shell\ncommand = python\nenvironment = local\n",
            )?;
            std::fs::write(
                profiles.join("linux"),
                "command = wsl\nenvironment = wsl\ndistro = Debian\n",
            )?;
            let status = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    std::thread::current().name().unwrap(),
                    "--nocapture",
                ])
                .env("TEAL_TEST_PROFILE_HOME", dir.path())
                .env("USERPROFILE", dir.path())
                .env("XDG_CONFIG_HOME", dir.path())
                .status()?;
            assert!(status.success());
            return Ok(());
        }
        let mut workspace = Workspace::new(spawn()?);
        let origin = workspace.focused_id();
        let (profiles, _) = resolve(&workspace, None, "profile.list", json!({}))?;
        assert_eq!(profiles[0]["distro"], "Debian");
        assert_eq!(
            profiles[1],
            json!({"id":"python","name":"Python shell","command":"python","environment":"local","distro":null})
        );
        let profile = &profiles[1]["id"];
        let run = |method, args| resolve(&workspace, None, method, args);
        let (_, pending) = run("pane.float", json!({"profile":profile}))?;
        assert!(
            matches!(pending, Some(Mutation::Action(a)) if a == crate::input::binding::Action::floating(Some("python".into())))
        );
        let (_, pending) = run("pane.split", json!({"profile":"linux","direction":"down"}))?;
        assert!(
            matches!(pending, Some(Mutation::Action(a)) if a == crate::input::binding::Action::split(SplitDirection::Down, Some("linux".into())))
        );
        assert!(run("action.run", json!({"id":"new_split","profile":"python"})).is_err());
        assert!(run("pane.split", json!({"profile":"missing"})).is_err());
        assert!(run("pane.split", json!({"profile":"../python"})).is_err());
        assert!(run("pane.float", json!({"direction":"down"})).is_err());
        assert!(run("pane.split", json!({"direction":"sideways"})).is_err());

        let mut picker = spawn()?;
        picker.action = Some(
            Script {
                name: "picker".into(),
                available: vec![],
                link: None,
            }
            .prepare(
                &mut crate::pty::CommandBuilder::new("picker"),
                Default::default(),
                origin,
            )?,
        );
        let token = Some(picker.token);
        workspace.new_tab(picker, true);
        let submit = |args| resolve(&workspace, token, "action.submit", args);
        assert!(submit(json!({"paste":"text","profile":profile})).is_err());
        assert!(submit(json!({"binding":"new_split:right","profile":profile})).is_err());
        assert!(resolve(&workspace, token, "pane.float", json!({})).is_err());
        let (result, _) =
            submit(json!({"action":"pane.split","direction":"right","profile":profile}))?;
        assert_eq!(result["queued"], true);
        let action = workspace.focused().action.as_ref().unwrap().read_result()?;
        assert!(
            matches!(action, Some(ActionResult::Binding(a)) if a == crate::input::binding::Action::split(SplitDirection::Right, Some("python".into())))
        );
        Ok(())
    }

    #[test]
    fn workspace_methods_resolve_exact_ids_and_reveal_hidden_tiles() -> Result<()> {
        let mut workspace = Workspace::new(spawn()?);
        let first = workspace.focused_id();
        let second = workspace
            .new_split(SplitDirection::Right, spawn()?)
            .unwrap();
        assert!(workspace.toggle_split_zoom());
        workspace.new_tab(spawn()?, true);
        let call = |method: &str, args| resolve(&workspace, None, method, args);
        let (actions, _) = call("action.list", json!({}))?;
        for id in ["pane.float", "toggle_float", "toggle_float_follow"] {
            assert!(
                actions
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|action| action["id"] == id)
            );
        }
        for id in ["pane.float", r#"pane.split {"direction":"right"}"#] {
            let (reply, pending) = call("action.run", json!({"id":id}))?;
            assert_eq!(reply["queued"], true);
            assert!(matches!(pending, Some(Mutation::Action(action)) if action.to_string() == id));
        }
        let (view, _) = call("workspace.view", json!({}))?;
        let (selected, _) = call("terminal.inspect", json!({}))?;
        assert_eq!(selected["id"], view["focused_pane"]);
        assert_eq!(selected["selection"], false);
        assert_eq!(selected["selection_range"], serde_json::Value::Null);
        assert_eq!(selected["scrollback"]["height"], selected["rows"]);
        assert_eq!(selected["scrollback"]["at_bottom"], true);
        assert_eq!(selected["cursor"]["row"], selected["cursor"]["active_row"]);
        assert!(selected["cell_width_px"].is_number());
        assert!(selected["modes"]["kitty_keyboard_flags"].is_number());
        for field in ["cursor", "scrollback", "modes"] {
            assert_eq!(
                call(&format!("terminal.{field}"), json!({}))?.0,
                selected[field]
            );
        }
        assert!(call("terminal.selection", json!({}))?.0.is_null());
        let range = json!({"start":{"row":0,"col":1},"end":{"row":1,"col":3},"rectangular":true});
        let (_, change) = call("terminal.select", json!({"range":range}))?;
        assert!(
            matches!(change, Some(Mutation::Terminal(_, private::TerminalChange::Select(r))) if r.rectangular && r.end == (1,3))
        );
        call(
            "terminal.read",
            json!({"source":{"range":range},"trim":true,"unwrap":false}),
        )?;
        assert!(
            call(
                "terminal.read",
                json!({"source":{"range":{"start":{"row":0,"col":0},"end":{"row":0,"col":999}}}})
            )
            .is_err()
        );
        let (applied, _) = call("terminal.scroll", json!({"to":"top"}))?;
        assert_eq!(applied["id"], selected["id"]);
        assert!(call("terminal.clear", json!({"id":null})).is_err());
        assert!(call("terminal.key", json!({"key":"catch_all"})).is_err());
        for method in ["terminal.read", "terminal.format"] {
            assert!(call(method, json!({}))?.0["content"].is_string());
        }
        let id = format!("pane:{}", first.get());
        let (page, _) = call("terminal.rows", json!({"id":id,"limit":2}))?;
        assert_eq!(page["start"], 0);
        assert_eq!(page["limit"], 2);
        assert_eq!(page["count"], 2);
        assert_eq!(page["next"], 2);
        let (search, _) = call(
            "terminal.search",
            json!({"id":id,"query":"nonexistent","limit":2}),
        )?;
        assert_eq!(search["matches"], json!([]));
        let (links, _) = call(
            "terminal.links",
            json!({"id":id,"limit":2,"kind":"path","extensions":[".png","JPG"]}),
        )?;
        assert_eq!(links["links"], json!([]));
        assert!(call("terminal.links", json!({"limit":0})).is_err());
        assert!(call("terminal.links", json!({"extensions":["."]})).is_err());
        for field in ["start", "limit", "count", "total", "viewport", "next"] {
            assert_eq!(search[field], page[field]);
            assert_eq!(links[field], page[field]);
        }
        let last = page["total"].as_u64().unwrap() - 1;
        let (tail, _) = call("terminal.rows", json!({"id":id,"start":last}))?;
        assert_eq!(tail["limit"], 100);
        assert_eq!(tail["count"], 1);
        assert!(tail["next"].is_null());
        assert!(call("terminal.rows", json!({"id":id,"limit":0})).is_err());
        let (end, _) = call("terminal.rows", json!({"id":id,"start":usize::MAX}))?;
        assert!(end["next"].is_null());
        assert_eq!(end["count"], 0);
        assert_eq!(end["content"], "");
        let (_, scroll) = call("terminal.scroll", json!({"id":id,"to":{"delta":-3}}))?;
        assert!(
            matches!(scroll, Some(Mutation::Terminal(pane, private::TerminalChange::Delta(-3))) if pane == first)
        );
        assert!(call("terminal.clear", json!({"id":"tab:1"})).is_err());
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
