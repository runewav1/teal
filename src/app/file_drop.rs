//! Native file events are shared by both renderers. winit sends one event
//! per path; keep the whole batch together for a single Kitty data request.

use super::{App, PaneId, PhysicalPosition, pane_pointer_point};
use crate::terminal::kitty::dnd::{MoveEvent, Operations};
use std::path::PathBuf;

#[derive(Default)]
pub(super) struct Drag {
    pub hovering: bool,
    pub position: Option<PhysicalPosition<f64>>,
    target: Option<(PaneId, u64, MoveEvent)>,
    paths: Vec<PathBuf>,
}

impl App {
    fn file_target(&self) -> Option<(PaneId, u64, MoveEvent)> {
        #[cfg(not(windows))]
        let position = self.file_drag.position;
        // Windows OLE takes over pointer events during a drag.
        #[cfg(windows)]
        let position = {
            use windows::Win32::{Foundation::POINT, UI::WindowsAndMessaging::GetCursorPos};
            let mut point = POINT::default();
            let origin = self.window.as_ref()?.inner_position().ok()?;
            unsafe { GetCursorPos(&mut point) }.ok()?;
            Some(PhysicalPosition::new(
                f64::from(point.x - origin.x),
                f64::from(point.y - origin.y),
            ))
        };
        self.drag_target(position)
    }

    pub(super) fn drag_target(
        &self,
        position: Option<PhysicalPosition<f64>>,
    ) -> Option<(PaneId, u64, MoveEvent)> {
        let workspace = self.workspace.as_ref()?;
        // Some backends provide no drag coordinates. Never use a stale
        // pre-drag mouse position to select a different host.
        let (id, x, y) = if let Some(position) = position {
            let (x, y) = pane_pointer_point(position)?;
            let id = workspace.pane_at(self.layout.as_ref()?, x, y)?;
            (id, x, y)
        } else {
            (workspace.focused_id(), 0, 0)
        };
        let session = workspace.session(id)?;
        if session.ssh_prompt.is_some() || session.ssh_pending {
            return None;
        }
        // A focused remote pane may be beside the actual drop target. Do
        // not send bytes off-machine if the destination is ambiguous.
        if position.is_none() && session.is_remote_viewer() && self.layout.as_ref()?.panes.len() > 1
        {
            return None;
        }
        let (rect, size) = self.mouse_geometry(session, id)?;
        let (cols, rows) = session.grid_size();
        let x = x
            .saturating_sub(rect.x + size.padding.left)
            .min(u32::from(cols) * size.cell.width - 1);
        let y = y
            .saturating_sub(rect.y + size.padding.top)
            .min(u32::from(rows) * size.cell.height - 1);
        Some((
            id,
            session.token,
            MoveEvent {
                cell_x: x / size.cell.width,
                cell_y: y / size.cell.height,
                pixel_x: x as i32,
                pixel_y: y as i32,
                operations: Operations {
                    copy: true,
                    r#move: false,
                },
            },
        ))
    }

    pub(super) fn file_hover(&mut self) {
        if !self.file_drag.paths.is_empty() {
            return;
        }
        self.file_drag.hovering = true;
        let target = self.file_target();
        if target == self.file_drag.target {
            return;
        }
        if self.file_drag.target.map(|t| t.1) != target.map(|t| t.1) {
            self.leave_target();
        }
        self.file_drag.target = target;
        if let Some((id, _, event)) = target
            && let Some(session) = self.workspace.as_mut().and_then(|w| w.session_mut(id))
        {
            session.file_hover(Some(event));
        }
    }

    fn leave_target(&mut self) {
        if let Some((id, token, _)) = self.file_drag.target.take()
            && let Some(session) = self.workspace.as_mut().and_then(|w| w.session_mut(id))
            && session.token == token
        {
            session.file_hover(None);
        }
    }

    pub(super) fn file_leave(&mut self) {
        if self.file_drag.paths.is_empty() {
            self.leave_target();
            self.file_drag = Drag::default();
        }
    }

    pub(super) fn file_dropped(&mut self, path: PathBuf) {
        if self.file_drag.paths.is_empty() {
            self.file_hover();
            self.file_drag.hovering = false;
        }
        self.file_drag.paths.push(path);
    }

    pub(super) fn finish_file_drop(&mut self) {
        if self.file_drag.paths.is_empty() {
            return;
        }
        let drag = std::mem::take(&mut self.file_drag);
        if let Some((id, token, event)) = drag.target
            && let Some(session) = self.workspace.as_mut().and_then(|w| w.session_mut(id))
            && session.token == token
            && let Err(err) = session.drop_files(event, &drag.paths)
        {
            if session.is_remote_viewer() {
                crate::drag::upload_error(&err);
            } else {
                eprintln!("teal: file drop failed: {err:#}");
            }
        }
    }
}
