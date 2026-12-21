//! User-installed actions and the result of a temporary action terminal.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};

use crate::input::binding::Action;
use crate::pty::CommandBuilder;
use crate::workspace::PaneId;

mod capture;
pub(crate) use capture::{Capture, read_capture, start_capture};

pub(crate) const RESULT_ENV: &str = "TEAL_ACTION_RESULT";
pub(crate) const AVAILABLE_ENV: &str = "TEAL_ACTION_AVAILABLE";
pub(crate) const MAX_TEXT_BYTES: usize = 1024 * 1024;
const NAME_ENV: &str = "TEAL_ACTION_NAME";
const DIR_ENV: &str = "TEAL_ACTION_DIR";
const ORIGIN_ENV: &str = "TEAL_ACTION_ORIGIN";
const SHELL_ENV: &str = "TEAL_ACTION_SHELL";
const CWD_ENV: &str = "TEAL_ACTION_CWD";
const HOST_ENV: &str = "TEAL_ACTION_HOST";
const TAB_ENV: &str = "TEAL_ACTION_TAB";
const COLS_ENV: &str = "TEAL_ACTION_COLS";
const ROWS_ENV: &str = "TEAL_ACTION_ROWS";
const TITLE_ENV: &str = "TEAL_ACTION_TITLE";
const LINK_ENV: &str = "TEAL_ACTION_LINK";
const EXE_ENV: &str = "TEAL_EXE";

pub(crate) fn clear_context(builder: &mut CommandBuilder) {
    if builder.get_env(RESULT_ENV).is_some() {
        for key in [
            RESULT_ENV,
            AVAILABLE_ENV,
            NAME_ENV,
            DIR_ENV,
            ORIGIN_ENV,
            SHELL_ENV,
            CWD_ENV,
            HOST_ENV,
            TAB_ENV,
            COLS_ENV,
            ROWS_ENV,
            TITLE_ENV,
            LINK_ENV,
            EXE_ENV,
        ] {
            builder.env_remove(key);
        }
    }
}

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

fn entry(dir: &Path) -> Option<PathBuf> {
    #[cfg(windows)]
    let names = ["run.ps1", "run.exe"];
    #[cfg(not(windows))]
    let names = ["run.sh", "run"];
    names
        .iter()
        .map(|name| dir.join(name))
        .find(|path| path.is_file())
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

pub(crate) enum Launch {
    Script(Script),
    EditSessions(Option<OsString>),
}

pub(crate) struct Script {
    pub(crate) name: String,
    pub(crate) program: OsString,
    pub(crate) available: String,
    pub(crate) remote: bool,
    pub(crate) cwd: Option<PathBuf>,
    pub(crate) tab: u64,
    pub(crate) grid: (u16, u16),
    pub(crate) title: Option<String>,
    pub(crate) link: Option<String>,
}

impl Launch {
    pub(crate) fn build(
        self,
        origin: PaneId,
        configure: impl FnOnce(CommandBuilder) -> CommandBuilder,
    ) -> Result<(CommandBuilder, Running)> {
        match self {
            Self::Script(script) => {
                let (builder, dir) = script.command()?;
                let mut builder = configure(builder);
                let action = script.prepare(&mut builder, dir, origin)?;
                Ok((builder, action))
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
                        result: None,
                    },
                ))
            }
        }
    }
}

impl Script {
    pub(crate) fn command(&self) -> Result<(CommandBuilder, PathBuf)> {
        ensure!(valid_name(&self.name), "invalid user action name");
        let dir = root()?.join(&self.name);
        let script =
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
        Ok((builder, dir))
    }

    pub(crate) fn prepare(
        self,
        builder: &mut CommandBuilder,
        dir: PathBuf,
        origin: PaneId,
    ) -> Result<Running> {
        let result = tempfile::Builder::new().prefix("teal-action-").tempdir()?;
        builder.env(RESULT_ENV, result.path().join("result"));
        builder.env(AVAILABLE_ENV, &self.available);
        builder.env(NAME_ENV, self.name);
        builder.env(DIR_ENV, dir);
        builder.env(ORIGIN_ENV, origin.get().to_string());
        builder.env(TAB_ENV, self.tab.to_string());
        builder.env(COLS_ENV, self.grid.0.to_string());
        builder.env(ROWS_ENV, self.grid.1.to_string());
        if self.remote {
            builder.env(HOST_ENV, self.program);
            builder.env_remove(SHELL_ENV);
        } else {
            builder.env(SHELL_ENV, self.program);
            builder.env_remove(HOST_ENV);
        }
        for (key, value) in [(TITLE_ENV, self.title), (LINK_ENV, self.link)] {
            // Terminal output can contain arbitrary, very large strings.
            if let Some(value) = value.filter(|s| s.len() <= 4096 && !s.contains('\0')) {
                builder.env(key, value);
            } else {
                builder.env_remove(key);
            }
        }
        builder.env(EXE_ENV, std::env::current_exe()?);
        if let Some(cwd) = self.cwd {
            builder.env(CWD_ENV, cwd);
        } else {
            builder.env_remove(CWD_ENV);
        }
        Ok(Running {
            origin,
            result: Some(result),
        })
    }
}

pub(crate) struct Running {
    pub(crate) origin: PaneId,
    result: Option<tempfile::TempDir>,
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
    fn scripts_receive_origin_metadata_without_inheriting_stale_values() {
        let mut cmd = CommandBuilder::new("demo");
        cmd.env(SHELL_ENV, "stale");
        cmd.env(LINK_ENV, "stale");
        let script = Script {
            name: "demo".into(),
            program: "user@host".into(),
            remote: true,
            cwd: Some("/remote/path".into()),
            tab: 3,
            grid: (110, 42),
            title: Some("日本語".into()),
            link: Some("x".repeat(4097)),
            available: String::new(),
        };
        let _running = script
            .prepare(&mut cmd, "demo".into(), PaneId::FIRST)
            .unwrap();
        for (key, value) in [
            (HOST_ENV, "user@host"),
            (CWD_ENV, "/remote/path"),
            (TAB_ENV, "3"),
            (COLS_ENV, "110"),
            (ROWS_ENV, "42"),
            (TITLE_ENV, "日本語"),
        ] {
            assert_eq!(cmd.get_env(key), Some(std::ffi::OsStr::new(value)));
        }
        assert!(cmd.get_env(SHELL_ENV).is_none() && cmd.get_env(LINK_ENV).is_none());
        clear_context(&mut cmd);
        assert!(cmd.get_env(HOST_ENV).is_none() && cmd.get_env(TITLE_ENV).is_none());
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
