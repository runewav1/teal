//! JSON resource representations exposed by the public API surface.

use schemars::JsonSchema;
use serde::Serialize;

use crate::api::private;

#[derive(Serialize, JsonSchema)]
pub(super) struct Api {
    pub revision: u32,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct App {
    pub version: &'static str,
    pub os: &'static str,
    pub arch: &'static str,
}

impl From<private::AppInfo> for App {
    fn from(info: private::AppInfo) -> Self {
        Self {
            version: info.version,
            os: info.os,
            arch: info.arch,
        }
    }
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Owner {
    pub pid: u32,
    pub kind: &'static str,
    /// A local window is rendering this workspace.
    pub renderer_attached: bool,
}

impl From<private::OwnerInfo> for Owner {
    fn from(info: private::OwnerInfo) -> Self {
        Self {
            pid: info.pid,
            kind: info.kind,
            renderer_attached: info.renderer_attached,
        }
    }
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Protocols {
    pub attachment: Protocol,
    pub transfer: Transfer,
}

impl From<private::ProtocolsInfo> for Protocols {
    fn from(info: private::ProtocolsInfo) -> Self {
        Self {
            attachment: info.attachment.into(),
            transfer: Transfer {
                upload: info.transfer.upload.into(),
                download: info.transfer.download.into(),
            },
        }
    }
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Transfer {
    pub upload: Protocol,
    pub download: Protocol,
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Protocol {
    pub wire: &'static str,
    pub version: u32,
}

impl From<private::ProtocolInfo> for Protocol {
    fn from(info: private::ProtocolInfo) -> Self {
        Self {
            wire: info.wire,
            version: info.version,
        }
    }
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Terminal {
    /// Stable for this pane or PTY's lifetime within its owner.
    pub id: String,
    pub tab: Option<String>,
    /// Mutable service session name.
    pub name: Option<String>,
    pub focused: Option<bool>,
    pub viewer_attached: Option<bool>,
    /// True for a viewer of a terminal owned by another host.
    pub remote: bool,
    pub host: Option<String>,
    pub program: Option<String>,
    pub profile: Option<String>,
    pub title: Option<String>,
    pub cwd: Option<String>,
    pub cols: u16,
    pub rows: u16,
    pub selection: bool,
}

impl From<private::TerminalInfo> for Terminal {
    fn from(info: private::TerminalInfo) -> Self {
        Self {
            id: info.id,
            tab: info.tab,
            name: info.name,
            focused: info.focused,
            viewer_attached: info.viewer_attached,
            remote: info.remote,
            host: info.host,
            program: info.program,
            profile: info.profile,
            title: info.title,
            cwd: info.cwd,
            cols: info.cols,
            rows: info.rows,
            selection: info.selection,
        }
    }
}

#[derive(Serialize, JsonSchema)]
pub(super) struct Tab {
    pub id: String,
    pub title: Option<String>,
    pub active: bool,
}

impl From<private::TabInfo> for Tab {
    fn from(info: private::TabInfo) -> Self {
        Self {
            id: info.id,
            title: info.title,
            active: info.active,
        }
    }
}
