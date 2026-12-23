//! The owner loop is the sole authority for live session names.

use std::collections::BTreeMap;
use std::time::Instant;

use anyhow::{Context, Result, bail, ensure};

use crate::attachment::{AttachProgress, PtyId, Resume, Selection, SessionName, ViewerRequest};
use crate::session::{Session, Viewer};

pub(super) type Panes = BTreeMap<PtyId, Pane>;

pub(super) struct Pane {
    resume: Option<Resume>,
    pub transfer: Option<(crate::remote::transfer::Ticket, Viewer)>,
    pub session: Session,
    pub name: SessionName,
    created: Instant,
    last_input: Option<Instant>,
    revision: u64,
    renamed: bool,
}

// A stale editor must not rename a replacement PTY after a service restart.
fn revision() -> Result<u64> {
    getrandom::u64().map_err(|err| anyhow::anyhow!("cannot create session revision: {err}"))
}

impl Pane {
    pub fn new(id: PtyId, session: Session) -> Result<Self> {
        Ok(Self {
            resume: None,
            transfer: None,
            session,
            name: id.to_string().parse()?,
            created: Instant::now(),
            last_input: None,
            revision: revision()?,
            renamed: false,
        })
    }

    pub fn attach(
        &mut self,
        id: PtyId,
        existing: bool,
        state: &crate::attachment::state::State,
        ticket: Option<crate::remote::transfer::Ticket>,
        progress: &std::sync::mpsc::Sender<AttachProgress>,
    ) -> Result<()> {
        let resume = if state.resumable {
            Some(Resume {
                id,
                generation: revision()?,
            })
        } else {
            None
        };
        self.session.deliver_attachment(
            existing.then_some(state),
            |bytes| {
                let _ = progress.send(AttachProgress::Ready(bytes, resume));
            },
            |attached| {
                let max = crate::attachment::MAX_SNAPSHOT;
                ensure!(
                    attached.ready_len <= max
                        && attached.snapshot.len() - attached.ready_len <= max,
                    "terminal snapshot exceeds attachment limits"
                );
                let transfer = ticket.map(|key| (key, attached.viewer.clone()));
                progress
                    .send(AttachProgress::Done(Ok((id, attached))))
                    .map_err(|_| anyhow::anyhow!("attachment worker disconnected"))?;
                self.transfer = transfer;
                self.resume = resume;
                Ok(())
            },
        )
    }

    pub fn describe(&self, id: PtyId) -> String {
        let status = if self.session.has_viewer() {
            "attached"
        } else {
            "detached"
        };
        let (cols, rows) = self.session.grid_size();
        let age = self.created.elapsed().as_secs();
        let input = self
            .last_input
            .map_or_else(|| "-".into(), |at| at.elapsed().as_secs().to_string());
        format!(
            "{id}\t{}\t{status}\t{cols}x{rows}\t{age}\t{input}\t{}",
            self.revision, self.name
        )
    }

    pub fn control(
        &mut self,
        viewer: &Viewer,
        request: &ViewerRequest<'_>,
    ) -> Result<Option<crate::attachment::queue::Backpressure>> {
        let wait = self.session.try_viewer_request(viewer, request)?;
        if matches!(request, ViewerRequest::Input(bytes) if !matches!(bytes.as_ref(), b"" | b"\x1b[I" | b"\x1b[O"))
            || matches!(request, ViewerRequest::Files(_))
        {
            self.last_input = Some(Instant::now());
        }
        Ok(wait)
    }

    pub fn discard_on_detach(&mut self, viewer: &Viewer) -> bool {
        if self
            .transfer
            .as_ref()
            .is_some_and(|(_, current)| current.same_as(viewer))
        {
            self.transfer = None;
        }
        self.session.detach_viewer(viewer);
        self.resume.is_none()
            && !self.renamed
            && self.last_input.is_none()
            && !self.session.has_viewer()
    }
}

/// Only an explicit create or the ordinary CLI default may allocate a shell.
pub(super) fn resolve(panes: &Panes, selection: Selection) -> Result<Option<PtyId>> {
    match selection {
        Selection::New => Ok(None),
        Selection::NewIfBusy if panes.values().any(|p| p.session.has_viewer()) => Ok(None),
        Selection::NewIfBusy => Ok(panes.keys().next_back().copied()),
        Selection::Existing(name) => select(panes, name).map(Some),
        Selection::Resume(handle) => {
            ensure!(
                panes
                    .get(&handle.id)
                    .is_some_and(|pane| pane.resume == Some(handle)),
                "the remote PTY exited or another viewer took over"
            );
            Ok(Some(handle.id))
        }
    }
}

/// Resolve a batch against the same live state. A rejected change keeps its
/// old name, which can block other moves. Cycles (including swaps) are valid.
pub(super) fn rename(panes: &mut Panes, input: &str) -> Result<usize> {
    let mut changes = BTreeMap::new();
    for line in input.lines() {
        let mut fields = line.split('\t');
        let id = fields
            .next()
            .context("missing session ID")?
            .parse::<PtyId>()?;
        let version = fields.next().context("missing revision")?.parse::<u64>()?;
        let name = fields
            .next()
            .context("missing name")?
            .parse::<SessionName>()?;
        ensure!(
            fields.next().is_none() && name.to_string() != "*",
            "invalid session rename"
        );
        if let Some(pane) = panes.get(&id)
            && pane.revision == version
            && pane.name != name
        {
            ensure!(
                changes.insert(id, name).is_none(),
                "duplicate session change"
            );
        }
    }
    loop {
        let mut counts = BTreeMap::new();
        for (id, pane) in panes.iter() {
            let name = changes.get(id).unwrap_or(&pane.name);
            *counts.entry(name.to_string()).or_insert(0usize) += 1;
        }
        let before = changes.len();
        changes.retain(|_, name| counts[&name.to_string()] == 1);
        if changes.len() == before {
            break;
        }
    }
    let count = changes.len();
    let next = revision()?;
    for (id, name) in changes {
        let pane = panes.get_mut(&id).expect("validated live session");
        pane.name = name;
        pane.revision = next;
        pane.renamed = true;
    }
    Ok(count)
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

    fn shell(id: usize) -> Result<Pane> {
        let (sender, _events) = std::sync::mpsc::channel();
        let command = if cfg!(windows) {
            vec!["cmd.exe".into(), "/d".into(), "/q".into()]
        } else {
            vec!["/bin/sh".into()]
        };
        let session = Session::spawn_headless(80, 24, sender, &Default::default(), Some(&command))?;
        Pane::new(PtyId(id), session)
    }

    #[test]
    fn changes_are_atomic_for_swaps_and_skip_stale_or_colliding_names() -> Result<()> {
        let mut panes = Panes::new();
        for id in 1..=3 {
            panes.insert(PtyId(id), shell(id)?);
        }
        let change = |id, name: &str| format!("{id}\t{}\t{name}\n", panes[&PtyId(id)].revision);
        let swap = change(1, "2") + &change(2, "1");
        let stale = change(1, "old") + &change(3, "4");
        assert_eq!(rename(&mut panes, &swap)?, 2);
        assert_eq!(rename(&mut panes, &stale)?, 1);
        assert_eq!(select(&panes, Some("2".parse()?))?, PtyId(1));
        assert_eq!(select(&panes, Some("1".parse()?))?, PtyId(2));
        let mut last = 3;
        assert_eq!(allocate(&mut last, &panes)?, PtyId(5));
        let blocked = format!(
            "1\t{}\t1\n2\t{}\t4\n",
            panes[&PtyId(1)].revision,
            panes[&PtyId(2)].revision
        );
        assert_eq!(rename(&mut panes, &blocked)?, 0);
        Ok(())
    }

    #[test]
    fn recovery_follows_the_viewer_across_rename_but_never_replacement() -> Result<()> {
        let id = PtyId(1);
        let mut panes = Panes::from([(id, shell(1)?)]);
        let attach = |pane: &mut Pane| -> Result<_> {
            let (tx, rx) = std::sync::mpsc::channel();
            let mut state =
                crate::attachment::state::State::new((80, 24, 1, 1), &Default::default());
            state.resumable = true;
            pane.attach(id, true, &state, None, &tx)?;
            let AttachProgress::Ready(_, Some(handle)) = rx.recv()? else {
                bail!("missing handle")
            };
            let AttachProgress::Done(Ok((_, attached))) = rx.recv()? else {
                bail!("missing viewer")
            };
            Ok((handle, attached))
        };
        let (first, viewer) = attach(panes.get_mut(&id).unwrap())?;
        assert!(
            !panes
                .get_mut(&id)
                .unwrap()
                .discard_on_detach(&viewer.viewer)
        );
        assert_eq!(resolve(&panes, Selection::New)?, None);
        assert_eq!(resolve(&panes, Selection::NewIfBusy)?, Some(id));
        let change = format!("1\t{}\trenamed", panes[&id].revision);
        assert_eq!(rename(&mut panes, &change)?, 1);
        assert_eq!(resolve(&panes, Selection::Resume(first))?, Some(id));
        let (second, _viewer) = attach(panes.get_mut(&id).unwrap())?;
        assert!(resolve(&panes, Selection::Resume(first)).is_err());
        assert_eq!(resolve(&panes, Selection::Resume(second))?, Some(id));
        panes.insert(id, shell(1)?);
        assert!(resolve(&panes, Selection::Resume(second)).is_err());
        Ok(())
    }

    #[test]
    fn only_unused_detached_shells_are_disposable() -> Result<()> {
        let mut pane = shell(1)?;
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
