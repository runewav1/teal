//! Terminal-facing owner abstractions.

use std::path::PathBuf;

use anyhow::{Context, Result, ensure};

use crate::input::binding::{Trigger, TriggerKey};
use crate::input::key::{Action, Key, KeyEvent};
use crate::input::{key_encode, paste};
use crate::session::{Capture, Session};
use crate::terminal::point::Tag;
use crate::user_actions::{Running, ScriptContext};
use crate::workspace::{PaneId, Workspace};

/// A terminal known to the owner, with its pane/service identity.
pub(crate) struct TerminalRef<'a> {
    id: String,
    tab: Option<String>,
    name: Option<String>,
    focused: Option<bool>,
    session: &'a Session,
}

pub(crate) struct TerminalInfo {
    pub id: String,
    pub tab: Option<String>,
    pub name: Option<String>,
    pub focused: Option<bool>,
    pub viewer_attached: Option<bool>,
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

#[derive(Clone, Copy)]
pub(crate) enum TextSource {
    Viewport,
    Active,
    Selection,
    Range(super::Selection),
}

pub(crate) enum TerminalChange {
    Top,
    Bottom,
    Row(usize),
    Delta(i32),
    SelectAll,
    Select(super::Selection),
    ClearSelection,
    Clear,
}

impl TerminalChange {
    pub(crate) fn apply(self, session: &mut Session) -> Result<()> {
        match self {
            Self::Top => session.scroll_to_top(),
            Self::Bottom => {
                session.scroll_to_bottom();
            }
            Self::Row(row) => session.scroll_to_row(row),
            Self::Delta(rows) => {
                session.scroll_viewport(rows as isize);
            }
            Self::SelectAll => {
                session.select_all();
            }
            Self::Select(range) => session.select_range(range)?,
            Self::ClearSelection => session.clear_selection(),
            Self::Clear => {
                ensure!(!session.is_remote_viewer(), "cannot clear a remote viewer");
                session.clear_screen();
            }
        }
        Ok(())
    }
}

pub(crate) struct Page<T = String> {
    pub start: usize,
    pub limit: usize,
    pub total: usize,
    pub viewport: usize,
    pub content: T,
}

pub(crate) struct LinkInfo {
    pub text: String,
    pub target: String,
    pub path: bool,
    pub osc8: bool,
    pub range: super::Selection,
}

impl Page {
    /// Match once per physical row, after releasing the terminal lock.
    pub(crate) fn matches(
        &self,
        query: &str,
        ignore_case: bool,
    ) -> impl Iterator<Item = (usize, &str)> {
        let lower = ignore_case.then(|| query.to_lowercase());
        self.content
            .split('\n')
            .enumerate()
            .filter_map(move |(offset, text)| {
                let found = match &lower {
                    Some(needle) => text.to_lowercase().contains(needle),
                    None => text.contains(query),
                };
                found.then_some((self.start + offset, text))
            })
    }
}

#[derive(Clone)]
pub(crate) enum InputPart {
    Key(String),
    Paste(String),
}

impl<'a> TerminalRef<'a> {
    pub(crate) fn new(
        id: String,
        session: &'a Session,
        tab: Option<String>,
        name: Option<String>,
        focused: Option<bool>,
    ) -> Self {
        Self {
            id,
            tab,
            name,
            focused,
            session,
        }
    }

    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    pub(crate) fn focused(&self) -> Option<bool> {
        self.focused
    }

    pub(crate) fn token(&self) -> u64 {
        self.session.token
    }

    pub(crate) fn is_remote(&self) -> bool {
        self.session.is_remote_viewer()
    }

    pub(crate) fn cwd(&self) -> Option<PathBuf> {
        self.session.cwd()
    }

    pub(crate) fn is_connecting(&self) -> bool {
        self.session.ssh_pending || self.session.ssh_prompt.is_some()
    }

    pub(crate) fn action(&self) -> Option<&Running> {
        self.session.action.as_ref()
    }

    pub(crate) fn action_script(&self) -> Option<&ScriptContext> {
        self.action().and_then(|running| running.script.as_ref())
    }

    pub(crate) fn action_origin(&self) -> Option<PaneId> {
        self.action().map(|running| running.origin)
    }

    pub(crate) fn inspect(&self) -> TerminalInfo {
        let session = self.session;
        let remote = self.is_remote();
        let (cols, rows) = session.grid_size();
        let program = || session.program.to_string_lossy().into_owned();
        TerminalInfo {
            id: self.id.clone(),
            tab: self.tab.clone(),
            name: self.name.clone(),
            focused: self.focused,
            viewer_attached: self.name.as_ref().map(|_| session.has_viewer()),
            remote,
            host: remote.then(program),
            program: (!remote).then(program),
            profile: session.profile().map(|profile| profile.name.clone()),
            title: session.title(),
            cwd: session
                .cwd()
                .map(|path| path.to_string_lossy().into_owned()),
            cols,
            rows,
            selection: session.has_selection(),
        }
    }

    pub(crate) fn capture(&self, source: TextSource, trim: bool, unwrap: bool) -> Result<String> {
        let capture = match source {
            TextSource::Viewport => Capture::Region(Tag::Viewport),
            TextSource::Active => Capture::Region(Tag::Active),
            TextSource::Selection => Capture::Selection,
            TextSource::Range(range) => Capture::Range(range),
        };
        self.session.capture_text(capture, trim, unwrap)
    }

    pub(crate) fn state(&self) -> super::inspection::State {
        super::inspection::State::read(self.session)
    }

    pub(crate) fn modes(&self) -> super::Modes {
        self.session.with_terminal(super::Modes::read)
    }

    pub(crate) fn links(
        &self,
        start: usize,
        limit: usize,
        filenames: bool,
    ) -> Result<Page<Vec<LinkInfo>>> {
        ensure!(
            (1..=1000).contains(&limit),
            "bad_request: limit must be 1..=1000"
        );
        let (bar, links) = self.session.capture_links(start, limit, filenames)?;
        let content = links
            .into_iter()
            .map(|link| LinkInfo {
                text: link.text,
                path: matches!(link.target, crate::input::link::Target::Path(_)),
                target: link.target.into_text(),
                osc8: link.osc8,
                range: super::Selection {
                    start: (link.start.y, link.start.x),
                    end: (link.end.y, link.end.x),
                    rectangular: false,
                },
            })
            .collect();
        Ok(Page {
            start,
            limit,
            total: bar.total,
            viewport: bar.offset,
            content,
        })
    }

    pub(crate) fn rows(&self, start: usize, limit: usize) -> Result<Page> {
        ensure!(
            (1..=1000).contains(&limit),
            "bad_request: limit must be 1..=1000"
        );
        let (bar, content) = self.session.capture_rows(start, limit)?;
        Ok(Page {
            start,
            limit,
            total: bar.total,
            viewport: bar.offset,
            content,
        })
    }

    pub(crate) fn send_input(&self, mut parts: Vec<InputPart>) -> Result<()> {
        ensure!(!self.is_connecting(), "terminal is connecting");
        let (keys, paste) = self.session.with_terminal(|t| {
            (
                key_encode::Options::from_terminal(t),
                paste::Options::from_terminal(t),
            )
        });
        // A standalone paste can also recheck bracketed mode at IO time.
        if let [InputPart::Paste(text)] = parts.as_mut_slice() {
            validate_paste(text, paste)?;
            self.session.write_action_paste(std::mem::take(text))?;
        } else {
            self.session
                .write_owned_input(encode(parts, keys, paste)?)?;
        }
        Ok(())
    }

    pub(crate) fn quote_paths(&self, paths: &[PathBuf]) -> Result<String> {
        self.session.quote_paste_paths(paths)
    }
}

pub(crate) fn workspace_terminals(workspace: &Workspace) -> Vec<TerminalRef<'_>> {
    workspace
        .tabs()
        .iter()
        .flat_map(move |tab| {
            tab.tree.iter().map(move |(_, id)| {
                TerminalRef::new(
                    format!("pane:{}", id.get()),
                    workspace.session(*id).expect("workspace leaf"),
                    Some(format!("tab:{}", tab.id.get())),
                    None,
                    Some(*id == workspace.focused_id()),
                )
            })
        })
        .collect()
}

fn validate_paste(text: &str, options: paste::Options) -> Result<()> {
    ensure!(
        !text.is_empty() && paste::is_action_paste_text(text),
        "bad_request: expected nonempty paste text without control keys"
    );
    ensure!(
        options.bracketed || !text.contains(['\r', '\n', '\t']),
        "line breaks and tabs require bracketed paste"
    );
    Ok(())
}

fn encode(
    parts: Vec<InputPart>,
    keys: key_encode::Options,
    paste: paste::Options,
) -> Result<Vec<u8>> {
    ensure!(
        !parts.is_empty(),
        "bad_request: expected at least one input part"
    );
    let mut out = Vec::new();
    for part in parts {
        match part {
            InputPart::Paste(text) => {
                validate_paste(&text, paste)?;
                out.extend(
                    paste::encode_action_paste(text, paste)
                        .context("line breaks and tabs require bracketed paste")?,
                );
            }
            InputPart::Key(name) => {
                let mut trigger =
                    Trigger::parse(&name).context("bad_request: invalid key trigger")?;
                let key = match trigger.key {
                    TriggerKey::Physical(key) if !key.modifier() && key != Key::Unidentified => {
                        Some(key)
                    }
                    TriggerKey::Unicode(cp) if (32..127).contains(&cp) => {
                        trigger.mods.shift |= (cp as u8).is_ascii_uppercase();
                        Key::from_ascii((cp as u8).to_ascii_lowercase())
                    }
                    _ => None,
                }
                .context("bad_request: expected a named key or ASCII key; use paste for text")?;
                let mut buffer = [0; 4];
                let cp = key.codepoint().unwrap_or_default();
                let utf8 = match char::from_u32(cp).filter(|c| !c.is_control()) {
                    Some(c) if trigger.mods.shift => {
                        ensure!(
                            c.is_ascii_alphabetic() || c == ' ',
                            "bad_request: use paste for layout-dependent shifted symbols"
                        );
                        c.to_ascii_uppercase().encode_utf8(&mut buffer)
                    }
                    Some(c) => c.encode_utf8(&mut buffer),
                    None => "",
                };
                let mut event = KeyEvent {
                    key,
                    mods: trigger.mods,
                    action: Action::Press,
                    utf8,
                    unshifted_codepoint: cp,
                    ..Default::default()
                };
                let before = out.len();
                key_encode::encode(&mut out, &event, keys);
                ensure!(out.len() > before, "bad_request: unsupported key: {name}");
                event.action = Action::Release;
                key_encode::encode(&mut out, &event, keys);
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_preserves_row_numbers_and_original_text() {
        let page = Page {
            start: 40,
            limit: 4,
            total: 45,
            viewport: 30,
            content: "Öl\n\nöl öl\n日本語".into(),
        };
        assert!(page.matches("öl", false).eq([(42, "öl öl")]));
        assert!(page.matches("öl", true).eq([(40, "Öl"), (42, "öl öl")]));
        assert!(page.matches("日本", false).eq([(43, "日本語")]));
        assert!(page.matches("missing", false).next().is_none());
    }

    #[test]
    fn ordered_parts_use_terminal_modes() {
        let parts = vec![
            InputPart::Paste("a\r\nb".into()),
            InputPart::Key("enter".into()),
            InputPart::Key("arrow_up".into()),
            InputPart::Key("ctrl+c".into()),
        ];
        let keys = key_encode::Options {
            cursor_key_application: true,
            ..Default::default()
        };
        let bytes = encode(parts, keys, paste::Options { bracketed: true }).unwrap();
        assert_eq!(bytes, b"\x1b[200~a\nb\x1b[201~\r\x1bOA\x03");
    }

    #[test]
    fn invalid_sequences_produce_no_write() {
        for parts in [
            vec![],
            vec![InputPart::Paste("x\n".into())],
            vec![InputPart::Paste("\x1b".into())],
            vec![
                InputPart::Key("enter".into()),
                InputPart::Key("catch_all".into()),
            ],
        ] {
            assert!(encode(parts, Default::default(), Default::default()).is_err());
        }
    }
}
