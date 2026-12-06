//! User-installed actions and the result of a temporary action terminal.

use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};

use crate::input::binding::Action;
use crate::pty::CommandBuilder;
use crate::workspace::PaneId;

pub(crate) const RESULT_ENV: &str = "TEAL_ACTION_RESULT";
pub(crate) const AVAILABLE_ENV: &str = "TEAL_ACTION_AVAILABLE";
const NAME_ENV: &str = "TEAL_ACTION_NAME";
const DIR_ENV: &str = "TEAL_ACTION_DIR";
const ORIGIN_ENV: &str = "TEAL_ACTION_ORIGIN";
const SHELL_ENV: &str = "TEAL_ACTION_SHELL";
const CWD_ENV: &str = "TEAL_ACTION_CWD";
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

pub(crate) struct Launch {
    pub(crate) name: String,
    pub(crate) program: OsString,
    pub(crate) available: String,
}

impl Launch {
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
        cwd: Option<&Path>,
    ) -> Result<Running> {
        let result = tempfile::Builder::new().prefix("teal-action-").tempdir()?;
        builder.env(RESULT_ENV, result.path().join("result"));
        builder.env(AVAILABLE_ENV, &self.available);
        builder.env(NAME_ENV, self.name);
        builder.env(DIR_ENV, dir);
        builder.env(ORIGIN_ENV, origin.get().to_string());
        builder.env(SHELL_ENV, self.program);
        builder.env(EXE_ENV, std::env::current_exe()?);
        if let Some(cwd) = cwd {
            builder.env(CWD_ENV, cwd);
        } else {
            builder.env_remove(CWD_ENV);
        }
        Ok(Running { origin, result })
    }
}

pub(crate) struct Running {
    pub(crate) origin: PaneId,
    result: tempfile::TempDir,
}

impl Running {
    pub(crate) fn read_result(&self) -> Result<Option<Action>> {
        let file = match File::open(self.result.path().join("result")) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        let mut id = String::new();
        file.take((crate::control::MAX_REQUEST + 1) as u64)
            .read_to_string(&mut id)?;
        ensure!(
            id.len() <= crate::control::MAX_REQUEST,
            "action result is too long"
        );
        Ok(Some(Action::parse(&id)?))
    }
}

pub(crate) fn submit_result(path: &Path, id: &str) -> Result<()> {
    ensure!(
        id.len() <= crate::control::MAX_REQUEST,
        "action result is too long"
    );
    let parent = path.parent().context("action result path has no parent")?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(id.as_bytes())?;
    file.persist_noclobber(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_action_result_can_be_submitted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("result");
        submit_result(&path, "new_split:right").unwrap();
        assert!(submit_result(&path, "quit").is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "new_split:right");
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
