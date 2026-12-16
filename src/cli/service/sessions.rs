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
        match fs::read_to_string(&self.path) {
            Ok(text) => Ok(crate::config::file::strip_bom(&text).to_owned()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
            Err(error) => Err(error).with_context(|| format!("reading {}", self.path.display())),
        }
    }

    pub(super) fn name_at(&self, lines: &[&str], id: PtyId) -> String {
        let value = lines.get(id.0 - 1).copied().unwrap_or_default();
        if value.parse::<SessionName>().is_ok()
            && self.canonical_id(value).is_none_or(|slot| slot == id)
        {
            value.to_owned()
        } else {
            self.default_name(id)
        }
    }

    pub(super) fn allocate(&mut self) -> Result<PtyId> {
        let text = self.read()?;
        let slots = text.lines().count();
        ensure!(
            slots >= self.last_slot,
            "{} was shortened; restore the missing lines before creating sessions",
            self.path.display()
        );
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
