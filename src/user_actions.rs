//! User-installed actions and the result of a temporary action terminal.
//!
//! Under `~/.teal/actions/<name>/`, `run.ps1` or `run.exe` on Windows and
//! `run.sh` or `run` on Unix get a PTY. Use `run.stdio.ps1`, `run.stdio.exe`,
//! `run.stdio.sh` or `run.stdio` to use pipes instead. `TEAL_ACTION_SURFACE`
//! reports `pty` or `stdio` to the child.
//!
//! Stdio actions read raw input and terminal replies from stdin. Both output
//! streams feed the emulator; flush writes and use CRLF for new lines. There
//! is no OS line editing, echo or resize signal. `COLUMNS` and `LINES` give
//! the initial size; `teal +api --self context` gives the current size.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};

use crate::input::binding::Action;
use crate::pty::CommandBuilder;
use crate::workspace::PaneId;

pub(crate) const MAX_TEXT_BYTES: usize = 1024 * 1024;

pub(crate) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name == name.trim()
        && !name.ends_with('.')
        && !name.chars().any(|ch| {
            ch.is_control() || matches!(ch, '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*')
        })
}

fn root() -> Result<PathBuf> {
    Ok(crate::config::path::home_dir()
        .context("cannot locate the home directory")?
        .join(".teal")
        .join("actions"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Surface {
    Pty,
    Stdio,
}

// Select the transport before starting the interpreter. Existing entry points
// win if a directory contains both kinds.
fn entry(dir: &Path) -> Option<(PathBuf, Surface)> {
    use Surface::{Pty, Stdio};
    #[cfg(windows)]
    let names = [
        ("run.ps1", Pty),
        ("run.exe", Pty),
        ("run.stdio.ps1", Stdio),
        ("run.stdio.exe", Stdio),
    ];
    #[cfg(not(windows))]
    let names = [
        ("run.sh", Pty),
        ("run", Pty),
        ("run.stdio.sh", Stdio),
        ("run.stdio", Stdio),
    ];
    names
        .into_iter()
        .map(|(name, surface)| (dir.join(name), surface))
        .find(|(path, _)| path.is_file())
}

pub(crate) fn installed() -> Vec<String> {
    let Ok(entries) = root().and_then(|dir| Ok(fs::read_dir(dir)?)) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for item in entries.flatten() {
        if let Ok(name) = item.file_name().into_string()
            && valid_name(&name)
            && entry(&item.path()).is_some()
        {
            names.push(name);
        }
    }
    names.sort_unstable();
    names
}

pub(crate) fn display_name(name: &str) -> String {
    let label = name
        .split(|ch: char| ch.is_whitespace() || matches!(ch, '-' | '_'))
        .filter(|word| !word.is_empty())
        .map(|word| {
            let mut chars = word.chars();
            let first = chars.next().expect("nonempty word");
            first.to_uppercase().chain(chars).collect::<String>()
        })
        .collect::<Vec<_>>()
        .join(" ");
    if label.is_empty() {
        name.to_owned()
    } else {
        label
    }
}

pub(crate) struct Command {
    pub id: String,
    pub name: String,
    pub title: String,
    pub description: String,
    pub available: bool,
    pub builtin: bool,
}

/// Share command metadata between the owner catalog and internal callers.
pub(crate) fn commands(available: Option<&[String]>, renderer: bool) -> Vec<Command> {
    let available = available.map(|ids| ids.iter().collect::<std::collections::HashSet<_>>());
    let builtins = crate::input::command::defaults().iter().map(|entry| {
        let id = entry.action.to_string();
        Command {
            available: available.as_ref().is_none_or(|ids| ids.contains(&id)),
            id,
            name: entry.action.name().into(),
            title: entry.title.into(),
            description: entry.description.into(),
            builtin: true,
        }
    });
    builtins
        .chain(installed().into_iter().map(|name| Command {
            id: format!("run_action:{name}"),
            name: format!("run_action:{name}"),
            title: display_name(&name),
            description: format!("Run {name} in an action terminal."),
            available: renderer,
            builtin: false,
        }))
        .collect()
}

pub(crate) enum Launch {
    Script(Script),
    EditSessions(Option<OsString>),
}

pub(crate) struct Script {
    pub(crate) name: String,
    pub(crate) available: Vec<String>,
    pub(crate) link: Option<String>,
}

impl Launch {
    pub(crate) fn build(
        self,
        origin: PaneId,
        configure: impl FnOnce(CommandBuilder) -> CommandBuilder,
    ) -> Result<(CommandBuilder, Running, Surface)> {
        match self {
            Self::Script(script) => {
                let (builder, dir, surface) = script.command()?;
                let mut builder = configure(builder);
                builder.env(
                    "TEAL_ACTION_SURFACE",
                    match surface {
                        Surface::Pty => "pty",
                        Surface::Stdio => "stdio",
                    },
                );
                let action = script.prepare(&mut builder, dir, origin)?;
                Ok((builder, action, surface))
            }
            Self::EditSessions(host) => {
                let builder = crate::pty::session_editor_command(&std::env::current_exe()?);
                let mut builder = configure(builder);
                if let Some(host) = host {
                    builder.env("TEAL_EDIT_HOST", host);
                } else {
                    builder.env_remove("TEAL_EDIT_HOST");
                }
                Ok((
                    builder,
                    Running {
                        origin,
                        script: None,
                        result: None,
                    },
                    Surface::Pty,
                ))
            }
        }
    }
}

impl Script {
    fn command(&self) -> Result<(CommandBuilder, PathBuf, Surface)> {
        ensure!(valid_name(&self.name), "invalid user action name");
        let dir = root()?.join(&self.name);
        let (script, surface) =
            entry(&dir).with_context(|| format!("no action entry point in {}", dir.display()))?;
        let builder = match script.extension().and_then(|extension| extension.to_str()) {
            #[cfg(windows)]
            Some("ps1") => {
                let shell = crate::shell_integration::windows_default_shell()
                    .context("PowerShell was not found")?;
                let mut builder = CommandBuilder::new(shell);
                builder.args(["-NoLogo", "-NoProfile", "-File"]);
                builder.arg(script);
                builder
            }
            Some("sh") => {
                let mut builder = CommandBuilder::new("/bin/sh");
                builder.arg(script);
                builder
            }
            _ => CommandBuilder::new(script),
        };
        Ok((builder, dir, surface))
    }

    pub(crate) fn prepare(
        self,
        builder: &mut CommandBuilder,
        dir: PathBuf,
        origin: PaneId,
    ) -> Result<Running> {
        let result = tempfile::Builder::new().prefix("teal-action-").tempdir()?;
        // Scripts invoke `teal` even when the resident was launched outside PATH.
        let exe = std::env::current_exe()?;
        let bin = exe.parent().context("missing Teal executable directory")?;
        let mut paths = vec![bin.to_owned()];
        if let Some(path) = builder.get_env("PATH") {
            paths.extend(std::env::split_paths(path).filter(|p| p != bin));
        }
        builder.env("PATH", std::env::join_paths(paths)?);
        Ok(Running {
            origin,
            script: Some(ScriptContext {
                name: self.name,
                dir: dir.to_string_lossy().into_owned(),
                link: self.link,
                origin: format!("pane:{}", origin.get()),
                available: self.available,
            }),
            result: Some(result),
        })
    }
}

pub(crate) struct Running {
    pub(crate) origin: PaneId,
    pub(crate) script: Option<ScriptContext>,
    result: Option<tempfile::TempDir>,
}

pub(crate) struct ScriptContext {
    pub(crate) name: String,
    pub(crate) dir: String,
    /// Hovered link at invocation, before the popup took focus.
    pub(crate) link: Option<String>,
    pub(crate) origin: String,
    pub(crate) available: Vec<String>,
}

pub(crate) enum ActionResult {
    Binding(Action),
    Text(TextTarget, String),
}

#[derive(Clone, Copy)]
pub(crate) enum TextTarget {
    Paste,
    Copy,
}

impl TextTarget {
    fn prefix(self) -> &'static str {
        match self {
            Self::Paste => "paste\n",
            Self::Copy => "copy\n",
        }
    }

    fn validate(self, text: &str) -> Result<()> {
        ensure!(text.len() <= MAX_TEXT_BYTES, "action text exceeds 1 MiB");
        match self {
            Self::Paste => ensure!(
                crate::input::paste::is_action_paste_text(text),
                "action paste contains control characters"
            ),
            Self::Copy => ensure!(!text.contains('\0'), "clipboard text contains NUL"),
        }
        Ok(())
    }

    pub(crate) fn submit(self, path: &Path, text: &str) -> Result<()> {
        self.validate(text)?;
        if text.is_empty() {
            return Ok(());
        }
        persist_result(path, &[self.prefix().as_bytes(), text.as_bytes()])
    }
}

impl Running {
    pub(crate) fn result_dir(&self) -> Option<&Path> {
        self.result.as_ref().map(tempfile::TempDir::path)
    }
    pub(crate) fn read_result(&self) -> Result<Option<ActionResult>> {
        let Some(result) = &self.result else {
            return Ok(None);
        };
        let file = match File::open(result.path().join("result")) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        read_result_file(file)
    }
}

fn read_result_file(file: File) -> Result<Option<ActionResult>> {
    let mut data = String::new();
    file.take((TextTarget::Paste.prefix().len() + MAX_TEXT_BYTES + 1) as u64)
        .read_to_string(&mut data)?;
    for target in [TextTarget::Paste, TextTarget::Copy] {
        if data.starts_with(target.prefix()) {
            let text = data.split_off(target.prefix().len());
            target.validate(&text)?;
            return Ok((!text.is_empty()).then_some(ActionResult::Text(target, text)));
        }
    }
    ensure!(
        data.len() <= crate::control::MAX_REQUEST,
        "action result is too long"
    );
    Ok(Some(ActionResult::Binding(Action::parse(&data)?)))
}

pub(crate) fn submit_result(path: &Path, id: &str) -> Result<()> {
    ensure!(
        id.len() <= crate::control::MAX_REQUEST,
        "action result is too long"
    );
    persist_result(path, &[id.as_bytes()])
}

fn persist_result(path: &Path, parts: &[&[u8]]) -> Result<()> {
    let parent = path.parent().context("action result path has no parent")?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    for part in parts {
        file.write_all(part)?;
    }
    file.persist_noclobber(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stdio_is_opt_in_and_preserves_existing_entries() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        #[cfg(windows)]
        let names = ["run.stdio.exe", "run.stdio.ps1", "run.exe", "run.ps1"];
        #[cfg(not(windows))]
        let names = ["run.stdio", "run.stdio.sh", "run", "run.sh"];
        for (name, mode) in
            names
                .into_iter()
                .zip([Surface::Stdio, Surface::Stdio, Surface::Pty, Surface::Pty])
        {
            let path = dir.join(name);
            File::create(&path).unwrap();
            assert_eq!(entry(dir), Some((path, mode)));
        }
    }

    #[test]
    fn owner_keeps_invocation_metadata_and_private_result_directory() {
        let mut cmd = CommandBuilder::new("demo");
        let script = Script {
            name: "demo".into(),
            link: Some("日本語".into()),
            available: vec!["quit".into()],
        };
        let running = script
            .prepare(&mut cmd, "demo".into(), PaneId::FIRST)
            .unwrap();
        let public = running.script.as_ref().unwrap();
        assert_eq!(public.link.as_deref(), Some("日本語"));
        assert_eq!(public.name, "demo");
        assert_eq!(public.origin, "pane:1");
        assert!(running.result_dir().unwrap().is_dir());
        assert!(
            !cmd.iter_extra_env_as_str()
                .any(|(name, _)| name.starts_with("TEAL_ACTION_"))
        );
    }

    #[test]
    fn session_editor_is_a_builtin_action() {
        let action = Action::parse("edit_sessions").unwrap();
        assert_eq!(action, Action::EditSessions(None));
        assert_eq!(action.to_string(), "edit_sessions");
        let named = Action::parse("edit_sessions:rune@kiwi").unwrap();
        assert_eq!(named.to_string(), "edit_sessions:rune@kiwi");
        assert!(Action::parse("edit_sessions:-bad").is_err());
    }

    #[test]
    fn only_one_action_result_can_be_submitted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("result");
        submit_result(&path, "new_split:right").unwrap();
        assert!(submit_result(&path, "quit").is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "new_split:right");
    }

    #[test]
    fn paste_result_is_distinct_from_a_binding_and_preserves_the_input() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("result");
        TextTarget::Paste.submit(&path, "").unwrap();
        assert!(!path.exists());
        assert!(TextTarget::Paste.submit(&path, "bad\x1b[201~").is_err());
        assert!(!path.exists());

        let text = "  line 1\r\n\tline 2\n\n";
        TextTarget::Paste.submit(&path, text).unwrap();
        assert!(submit_result(&path, "quit").is_err());
        assert!(
            matches!(read_result_file(File::open(path).unwrap()).unwrap(), Some(ActionResult::Text(TextTarget::Paste, value)) if value == text)
        );
    }

    #[test]
    fn clipboard_result_is_literal_and_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("result");
        assert!(TextTarget::Copy.submit(&path, "bad\0text").is_err());
        assert!(
            TextTarget::Copy
                .submit(&path, &"x".repeat(MAX_TEXT_BYTES + 1))
                .is_err()
        );
        let text = "paste\nquit\n日本語\r\n";
        TextTarget::Copy.submit(&path, text).unwrap();
        assert!(TextTarget::Paste.submit(&path, "second").is_err());
        assert!(
            matches!(read_result_file(File::open(&path).unwrap()).unwrap(),
            Some(ActionResult::Text(TextTarget::Copy, value)) if value == text)
        );
        fs::write(&path, "copy\nbad\0text").unwrap();
        assert!(read_result_file(File::open(path).unwrap()).is_err());
    }

    #[test]
    fn action_names_are_single_directory_components() {
        let action = Action::parse("run_action:command-palette").unwrap();
        assert_eq!(action.to_string(), "run_action:command-palette");
        assert!(Action::parse("run_action:Search in 日本語").is_ok());
        assert!(Action::parse("run_action:../command-palette").is_err());
        assert!(Action::parse(r"run_action:C:\script").is_err());
    }
}
