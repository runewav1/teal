//! Session names live on the host that owns the PTYs. Line numbers are
//! permanent slots so editing a label never changes an attachment's identity.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::PathBuf;

use anyhow::{Context, Result, ensure};

use crate::attachment::{PtyId, SessionName};

pub(super) struct Sessions {
    path: PathBuf,
    prefix: String,
    last_slot: usize,
}

impl Sessions {
    pub(super) fn for_host() -> Result<Self> {
        let (host, user) = host_account()?;
        for part in [&host, &user] {
            ensure!(
                crate::user_actions::valid_name(part) && !part.contains('@'),
                "invalid host or account name: {part:?}"
            );
        }
        let root =
            crate::config::file::config_dir().context("Teal config directory is unavailable")?;
        Ok(Self {
            path: root.join("sessions").join(&host).join(&user).join("list"),
            prefix: format!("{user}@{host}::"),
            last_slot: 0,
        })
    }

    pub(super) fn default_name(&self, id: PtyId) -> String {
        format!("{}{id}", self.prefix)
    }

    pub(super) fn read(&self) -> Result<String> {
        let mut text = match fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
            Err(error) => {
                return Err(error).with_context(|| format!("reading {}", self.path.display()));
            }
        };
        if text.starts_with('\u{feff}') {
            text.remove(0);
        }
        Ok(text)
    }

    // A deleted line shifts every following label onto a different PTY.
    // Never resolve names or rewrite the list using that shifted mapping.
    pub(super) fn lines<'a>(&self, text: &'a str) -> Result<Vec<&'a str>> {
        let lines: Vec<_> = text.lines().collect();
        self.check_slots(lines.len())?;
        Ok(lines)
    }

    fn check_slots(&self, slots: usize) -> Result<()> {
        ensure!(
            slots >= self.last_slot,
            "{} was shortened; restore the missing lines before using session names",
            self.path.display()
        );
        Ok(())
    }

    /// Blank inactive slots without renumbering existing sessions. The file is
    /// a name list; the owner loop alone decides which sessions are live.
    pub(super) fn retain_live(&self, mut is_live: impl FnMut(PtyId) -> bool) -> Result<()> {
        let text = self.read()?;
        let mut names = String::with_capacity(text.len());
        let mut changed = false;
        let mut slots = 0;
        for (index, name) in text.lines().enumerate() {
            slots = index + 1;
            if is_live(PtyId(index + 1)) {
                names.push_str(name);
            } else if !name.is_empty() {
                changed = true;
            }
            names.push('\n');
        }
        self.check_slots(slots)?;
        if !changed {
            return Ok(());
        }
        let mut file = tempfile::NamedTempFile::new_in(
            self.path.parent().expect("session list has a parent"),
        )?;
        file.write_all(names.as_bytes())?;
        // Avoid overwriting edits made while preparing the replacement.
        ensure!(
            self.read()? == text,
            "{} changed while removing exited sessions",
            self.path.display()
        );
        file.persist(&self.path)
            .with_context(|| format!("updating {}", self.path.display()))?;
        Ok(())
    }

    pub(super) fn name_at(&self, lines: &[&str], id: PtyId) -> String {
        let value = lines
            .get(id.0 - 1)
            .copied()
            .unwrap_or_default()
            .replace('*', "");
        if value.parse::<SessionName>().is_ok()
            && self.canonical_id(&value).is_none_or(|slot| slot == id)
        {
            value
        } else {
            self.default_name(id)
        }
    }

    pub(super) fn allocate(&mut self) -> Result<PtyId> {
        let text = self.read()?;
        let slots = text.lines().count();
        self.check_slots(slots)?;
        let id = PtyId(slots.checked_add(1).context("session slots exhausted")?);
        let separator = if text.is_empty() || text.ends_with('\n') {
            ""
        } else {
            "\n"
        };
        let line = format!("{separator}{}\n", self.default_name(id));
        fs::create_dir_all(self.path.parent().expect("session list has a parent"))?;
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .and_then(|mut file| file.write_all(line.as_bytes()))
            .with_context(|| format!("appending to {}", self.path.display()))?;
        self.last_slot = id.0;
        Ok(id)
    }

    pub(super) fn canonical_id(&self, name: &str) -> Option<PtyId> {
        let id = name.strip_prefix(&self.prefix)?.parse().ok()?;
        (self.default_name(id) == name).then_some(id)
    }
}

#[cfg(unix)]
fn host_account() -> Result<(String, String)> {
    fn query(program: &str, args: &[&str]) -> Result<String> {
        let output = std::process::Command::new(program)
            .args(args)
            .output()
            .with_context(|| format!("running {program}"))?;
        ensure!(
            output.status.success(),
            "{program} failed: {}",
            output.status
        );
        Ok(String::from_utf8(output.stdout)?.trim_end().to_owned())
    }
    Ok((query("hostname", &[])?, query("id", &["-un"])?))
}

#[cfg(not(unix))]
fn host_account() -> Result<(String, String)> {
    Ok((
        std::env::var("COMPUTERNAME").context("cannot determine the service hostname")?,
        std::env::var("USERNAME").context("cannot determine the service account")?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sessions() -> Sessions {
        Sessions {
            path: PathBuf::from("unused"),
            prefix: "user@host::".to_owned(),
            last_slot: 0,
        }
    }

    #[test]
    fn strips_stars_from_session_names() {
        let sessions = sessions();
        let lines = ["user@host::1", "*", "my*session", "user@host::4*"];
        assert_eq!(sessions.name_at(&lines, PtyId(1)), "user@host::1");
        assert_eq!(sessions.name_at(&lines, PtyId(2)), "user@host::2");
        assert_eq!(sessions.name_at(&lines, PtyId(3)), "mysession");
        assert_eq!(sessions.name_at(&lines, PtyId(4)), "user@host::4");
    }
}
