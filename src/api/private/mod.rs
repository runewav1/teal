//! Rust-only abstractions over live owner state.
//!
//! This layer has no transport or JSON concerns. The public API surface uses
//! these types to read and request changes against the same state the
//! application uses, without reaching into terminal or workspace internals.

mod actions;
mod inspection;
mod terminal;
mod viewer;
pub(crate) use viewer::{ImageSource, ViewerChange, ViewerState};
mod workspace;

pub(crate) use actions::{ActionCommand, ActionContext, ActionSubmission};
pub(crate) use inspection::{Cursor, Modes, Scrollback, Selection};
pub(crate) use terminal::{
    InputPart, Page, TerminalChange, TerminalInfo, TerminalRef, TextSource, workspace_terminals,
};
pub(crate) use workspace::{PaneView, TabInfo, TabView, WorkspaceRef, WorkspaceView};

use std::cell::{OnceCell, RefCell};

use anyhow::{Context, Result, bail};

use crate::input::binding::Action;
use crate::remote::transfer::Direction;
use crate::workspace::{PaneId, Workspace};

/// A state change resolved against a snapshot, to be applied by the owner
/// event loop before the public call returns.
pub(crate) enum Mutation {
    Viewer(ViewerChange),
    Terminal(PaneId, TerminalChange),
    Action(Action),
    FocusPane(PaneId),
    FocusTab(usize),
    RenameTab(usize, Option<String>),
}

pub(crate) struct AppInfo {
    pub version: &'static str,
    pub os: &'static str,
    pub arch: &'static str,
}

pub(crate) struct OwnerInfo {
    pub pid: u32,
    pub kind: &'static str,
    pub renderer_attached: bool,
}

pub(crate) struct ProtocolInfo {
    pub wire: &'static str,
    pub version: u32,
}

pub(crate) struct TransferInfo {
    pub upload: ProtocolInfo,
    pub download: ProtocolInfo,
}

pub(crate) struct ProtocolsInfo {
    pub attachment: ProtocolInfo,
    pub transfer: TransferInfo,
}

impl ProtocolInfo {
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

type TerminalsInit<'a> = RefCell<Option<Box<dyn FnOnce() -> Vec<TerminalRef<'a>> + 'a>>>;
type AvailableInit<'a> = RefCell<Option<Box<dyn FnOnce() -> Vec<String> + 'a>>>;

/// The owner state exposed to the public API.
///
/// Terminal discovery and action availability are lazy because API discovery
/// must be able to answer from schemas without touching live panes.
pub(crate) struct Owner<'a> {
    pub(crate) viewer: ViewerState,
    workspace: Option<&'a Workspace>,
    renderer: bool,
    terminals: OnceCell<Vec<TerminalRef<'a>>>,
    terminals_init: TerminalsInit<'a>,
    available: OnceCell<Vec<String>>,
    available_init: AvailableInit<'a>,
}

impl<'a> Owner<'a> {
    pub(crate) fn new(
        workspace: Option<&'a Workspace>,
        renderer: bool,
        terminals: impl FnOnce() -> Vec<TerminalRef<'a>> + 'a,
        available: impl FnOnce() -> Vec<String> + 'a,
    ) -> Self {
        Self {
            viewer: ViewerState::default(),
            workspace,
            renderer,
            terminals: OnceCell::new(),
            terminals_init: RefCell::new(Some(Box::new(terminals))),
            available: OnceCell::new(),
            available_init: RefCell::new(Some(Box::new(available))),
        }
    }

    pub(crate) fn terminals(&self) -> &[TerminalRef<'a>] {
        self.terminals.get_or_init(|| {
            self.terminals_init
                .borrow_mut()
                .take()
                .map(|init| init())
                .unwrap_or_default()
        })
    }

    pub(crate) fn available_ids(&self) -> &[String] {
        self.available.get_or_init(|| {
            self.available_init
                .borrow_mut()
                .take()
                .map(|init| init())
                .unwrap_or_default()
        })
    }

    pub(crate) fn workspace(&self) -> Option<WorkspaceRef<'a>> {
        self.workspace.map(WorkspaceRef::new)
    }

    pub(crate) fn has_workspace(&self) -> bool {
        self.workspace.is_some()
    }

    pub(crate) fn renderer(&self) -> bool {
        self.renderer
    }

    pub(crate) fn app_info(&self) -> AppInfo {
        AppInfo {
            version: env!("CARGO_PKG_VERSION"),
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
        }
    }

    pub(crate) fn owner_info(&self) -> OwnerInfo {
        OwnerInfo {
            pid: std::process::id(),
            kind: if self.has_workspace() {
                "resident"
            } else {
                "service"
            },
            renderer_attached: self.renderer,
        }
    }

    pub(crate) fn protocols(&self) -> Result<ProtocolsInfo> {
        Ok(ProtocolsInfo {
            attachment: ProtocolInfo::new(std::str::from_utf8(crate::attachment::FILE_VERSION)?),
            transfer: TransferInfo {
                upload: ProtocolInfo::new(Direction::Upload.command()),
                download: ProtocolInfo::new(Direction::Download.command()),
            },
        })
    }

    pub(crate) fn tabs(&self) -> Vec<TabInfo> {
        self.workspace
            .map(|workspace| WorkspaceRef::new(workspace).tabs())
            .unwrap_or_default()
    }

    pub(crate) fn terminal(&self, id: &str) -> Result<&TerminalRef<'a>> {
        self.terminals()
            .iter()
            .find(|terminal| terminal.id() == id)
            .with_context(|| format!("terminal_not_found: {id}"))
    }

    pub(crate) fn focused_terminal(&self) -> Option<&TerminalRef<'a>> {
        self.terminals()
            .iter()
            .find(|terminal| terminal.focused() == Some(true))
    }

    pub(crate) fn selected(&self, token: Option<u64>, id: &str) -> Result<&TerminalRef<'a>> {
        self.context(token, (id != "context").then_some(id))?
            .context("bad_request: no terminal selected; supply an id from terminal.list")
    }

    pub(crate) fn caller(&self, token: Option<u64>) -> Result<Option<&TerminalRef<'a>>> {
        match token {
            Some(0) => bail!("invalid pane token"),
            Some(token) => self
                .terminals()
                .iter()
                .find(|terminal| terminal.token() == token)
                .map(Some)
                .context("calling terminal closed"),
            None => Ok(self.focused_terminal()),
        }
    }

    pub(crate) fn context(
        &self,
        token: Option<u64>,
        target: Option<&str>,
    ) -> Result<Option<&TerminalRef<'a>>> {
        match target {
            Some("self") => self.caller(token),
            None => {
                let current = self.caller(token)?;
                if let Some(origin) = current.and_then(TerminalRef::action_origin) {
                    let id = format!("pane:{}", origin.get());
                    Ok(Some(
                        self.terminals()
                            .iter()
                            .find(|terminal| terminal.id() == id)
                            .context("originating pane closed")?,
                    ))
                } else {
                    Ok(current)
                }
            }
            Some(id) => Ok(Some(self.terminal(id)?)),
        }
    }
}
