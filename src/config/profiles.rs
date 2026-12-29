//! User terminal profiles, one flat config file per profile.

use std::path::Path;

use anyhow::{Context, Result, bail, ensure};

use super::file;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Environment {
    Local,
    Wsl { distro: Option<String> },
    Remote,
}

impl Environment {
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Wsl { .. } => "wsl",
            Self::Remote => "remote",
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Profile {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) command: String,
    pub(crate) environment: Option<Environment>,
}

/// Read profiles in ID order. An invalid file does not hide valid profiles.
pub(crate) fn load() -> Result<Vec<Profile>> {
    let Some(root) = file::config_dir() else {
        return Ok(Vec::new());
    };
    load_dir(&root.join("profiles"))
}

pub(crate) fn load_one(id: &str) -> Result<Profile> {
    read_profile(&profile_path(id)?).with_context(|| format!("reading profile `{id}`"))
}

pub(crate) fn exists(id: &str) -> Result<bool> {
    Ok(profile_path(id)?.is_file())
}

fn profile_path(id: &str) -> Result<std::path::PathBuf> {
    let root = file::config_dir().context("Teal config directory is unavailable")?;
    let path = Path::new(id);
    ensure!(
        path.file_name().and_then(|name| name.to_str()) == Some(id),
        "invalid profile ID `{id}`"
    );
    Ok(root.join("profiles").join(path))
}

fn load_dir(dir: &Path) -> Result<Vec<Profile>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error).with_context(|| format!("reading {}", dir.display())),
    };
    let mut profiles = Vec::new();
    for entry in entries {
        let entry = entry.with_context(|| format!("reading {}", dir.display()))?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        match read_profile(&path) {
            Ok(profile) => profiles.push(profile),
            Err(error) => eprintln!("teal: {}: {error:#}", path.display()),
        }
    }
    profiles.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(profiles)
}

fn read_profile(path: &Path) -> Result<Profile> {
    let id = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("profile filename is not valid UTF-8")?;
    parse(id, &file::read(path)?)
}

fn parse(id: &str, source: &str) -> Result<Profile> {
    let mut name = None;
    let mut command = None;
    let mut environment = None;
    let mut distro = None;
    for line in file::lines(file::strip_bom(source)) {
        let slot = match line.key {
            "name" => &mut name,
            "command" => &mut command,
            "environment" => &mut environment,
            "distro" => &mut distro,
            key => bail!("line {}: unknown key `{key}`", line.number),
        };
        ensure!(
            slot.is_none(),
            "line {}: duplicate `{}`",
            line.number,
            line.key
        );
        let value = line
            .value
            .filter(|value| !value.trim().is_empty())
            .with_context(|| format!("line {}: `{}` requires a value", line.number, line.key))?;
        *slot = Some(value);
    }
    ensure!(
        distro.is_none() || environment == Some("wsl"),
        "`distro` requires `environment = wsl`"
    );
    let environment = match environment {
        None => None,
        Some("local") => Some(Environment::Local),
        Some("wsl") => Some(Environment::Wsl {
            distro: distro.map(str::to_owned),
        }),
        Some("remote") => Some(Environment::Remote),
        Some(value) => bail!("unknown environment `{value}` (expected local, wsl, or remote)"),
    };
    Ok(Profile {
        id: id.to_owned(),
        name: name.unwrap_or(id).to_owned(),
        command: command.context("missing `command`")?.to_owned(),
        environment,
    })
}
