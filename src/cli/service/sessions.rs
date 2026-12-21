//! The owner loop is the sole authority for live session names.

use std::collections::BTreeMap;
use std::time::Instant;

use anyhow::{Context, Result, bail};

use crate::attachment::{PtyId, SessionName, ViewerRequest};
use crate::session::{Session, Viewer};

pub(super) type Panes = BTreeMap<PtyId, Pane>;

pub(super) struct Pane {
    pub session: Session,
    pub name: SessionName,
    pub last_input: Option<Instant>,
}

impl Pane {
    pub fn new(id: PtyId, session: Session) -> Self {
        Self {
            session,
            name: id.to_string().parse().expect("numeric session name"),
            last_input: None,
        }
    }

    pub fn control(
        &mut self,
        viewer: &Viewer,
        request: &ViewerRequest<'_>,
    ) -> Result<Option<crate::attachment::queue::Backpressure>> {
        let wait = self.session.try_viewer_request(viewer, request)?;
        if matches!(request, ViewerRequest::Input(bytes) if !matches!(bytes.as_ref(), b"" | b"\x1b[I" | b"\x1b[O"))
        {
            self.last_input = Some(Instant::now());
        }
        Ok(wait)
    }

    pub fn discard_on_detach(&mut self, viewer: &Viewer) -> bool {
        self.session.detach_viewer(viewer);
        self.last_input.is_none() && !self.session.has_viewer()
    }
}

pub(super) fn allocate(last: &mut usize, panes: &Panes) -> Result<PtyId> {
    loop {
        *last = last.checked_add(1).context("session IDs exhausted")?;
        let name = last.to_string().parse::<SessionName>()?;
        if !panes.values().any(|pane| pane.name == name) {
            return Ok(PtyId(*last));
        }
    }
}

pub(super) fn select(panes: &Panes, name: Option<SessionName>) -> Result<PtyId> {
    if let Some(name) = name {
        return panes
            .iter()
            .find_map(|(&id, pane)| (pane.name == name).then_some(id))
            .with_context(|| format!("no running session named {name}"));
    }
    match panes.len() {
        0 => bail!("the service has no running PTYs"),
        1 => Ok(*panes.first_key_value().unwrap().0),
        _ => bail!("multiple PTYs are running; list sessions on the target and specify --id"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_unused_detached_shells_are_disposable() -> Result<()> {
        let (sender, _events) = std::sync::mpsc::channel();
        let command = if cfg!(windows) {
            vec!["cmd.exe".into(), "/d".into(), "/q".into()]
        } else {
            vec!["/bin/sh".into()]
        };
        let session = Session::spawn_headless(80, 24, sender, &Default::default(), Some(&command))?;
        let mut pane = Pane::new(PtyId(1), session);
        let old = pane.session.attach()?;
        let current = pane.session.attach()?;
        assert!(!pane.discard_on_detach(&old.viewer));
        let input = ViewerRequest::Input(b"x"[..].into());
        assert!(pane.control(&old.viewer, &input).is_err());
        pane.control(&current.viewer, &ViewerRequest::Input(b"\x1b[I"[..].into()))?;
        assert!(pane.discard_on_detach(&current.viewer));
        let next = pane.session.attach()?;
        pane.control(&next.viewer, &input)?;
        assert!(!pane.discard_on_detach(&next.viewer));
        Ok(())
    }
}
