use super::{App, PaneId, PhysicalPosition, SessionEvent, mouse};
use crate::drag::Prepared;
use crate::terminal::kitty::dnd::MoveEvent;
use std::sync::{Arc, mpsc};

pub(super) struct Gesture {
    pane: PaneId,
    token: u64,
    origin: PhysicalPosition<f64>,
    point: MoveEvent,
    ready: Option<mpsc::Receiver<Prepared>>,
    held: Arc<()>,
}

impl App {
    pub(super) fn arm_drag(&mut self) {
        self.cancel_drag();
        if !self.modifiers.shift_key()
            && let Some((pane, token, point)) = self.drag_target(Some(self.mouse_position))
            && let Some(workspace) = &self.workspace
            && pane == workspace.focused_id()
            && workspace.focused().drag_registered()
        {
            self.drag_out = Some(Gesture {
                pane,
                token,
                point,
                origin: self.mouse_position,
                ready: None,
                held: Arc::new(()),
            });
        }
    }

    pub(super) fn cancel_drag(&mut self) {
        if let Some(gesture) = self.drag_out.take()
            && gesture.ready.is_some()
            && let Some(session) = self
                .workspace
                .as_ref()
                .and_then(|w| w.session(gesture.pane))
            && gesture.token == session.token
        {
            session.cancel_source();
        }
    }

    pub(super) fn move_drag(&mut self) {
        let Some(gesture) = &mut self.drag_out else {
            return;
        };
        let delta = (self.mouse_position.x - gesture.origin.x)
            .hypot(self.mouse_position.y - gesture.origin.y);
        if gesture.ready.is_some() || delta < 5.0 {
            return;
        }
        let Some(workspace) = &self.workspace else {
            return;
        };
        if workspace.focused_id() != gesture.pane || workspace.focused().token != gesture.token {
            self.cancel_drag();
            return;
        }
        let (tx, rx) = mpsc::channel();
        gesture.ready = Some(rx);
        let proxy = self.proxy.clone();
        let publish = Box::new(move |offer, staged| {
            let (done, result) = mpsc::channel();
            if tx
                .send(Prepared {
                    offer,
                    staged,
                    done,
                })
                .is_err()
                || proxy.send_event(SessionEvent::Wakeup).is_err()
            {
                return Default::default();
            }
            result.recv().unwrap_or_default()
        });
        if let Err(err) =
            workspace
                .focused()
                .begin_drag(gesture.point, Arc::downgrade(&gesture.held), publish)
        {
            eprintln!("teal: cannot start drag: {err:#}");
            self.cancel_drag();
        }
    }

    pub(super) fn dispatch_drag(&mut self) {
        let Some(gesture) = &self.drag_out else {
            return;
        };
        let Some(rx) = &gesture.ready else { return };
        let prepared = match rx.try_recv() {
            Ok(prepared) => prepared,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(_) => {
                self.cancel_drag();
                return;
            }
        };
        let pane = gesture.pane;
        let valid = self.focused
            && self.workspace.as_ref().is_some_and(|workspace| {
                workspace.focused_id() == pane && workspace.focused().token == gesture.token
            });
        self.drag_out = None;
        if !valid {
            return;
        }
        self.reset_selection_gesture(Some(pane));
        let Some(window) = &self.window else { return };
        let outcome = self
            .desktop_drag
            .run(window, &prepared.offer)
            .unwrap_or_else(|err| {
                eprintln!("teal: native drag failed: {err:#}");
                Default::default()
            });
        if matches!(outcome, crate::drag::Outcome::Dropped { .. })
            && let Some(batch) = prepared.staged
            && let Some(session) = self.workspace.as_mut().and_then(|w| w.session_mut(pane))
        {
            session.retain_download(batch);
        }
        let _ = prepared.done.send(outcome);
        if self.pressed_buttons.contains(&mouse::Button::Left) {
            self.pressed_buttons.retain(|b| *b != mouse::Button::Left);
            self.write_mouse(mouse::Action::Release, Some(mouse::Button::Left));
        }
    }
}
