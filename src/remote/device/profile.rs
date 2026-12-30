//! A profile pins a service and names our local signing key. A reset changes
//! the key, never the pin. Only the unused key name survives a local forget.

use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use data_encoding::HEXLOWER;
use serde::{Deserialize, Serialize};
use sshake::{Peer, enrollment::DeviceName};

use super::{directory, keys};

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Profile {
    pub name: String,
    pub key: String,
    pub address: SocketAddr,
    pub alias: String,
    pub account: String,
    pub user: String,
    pub hostname: String,
    pub id: String,
    pub(super) certificate: Vec<u8>,
    pub(super) server: Vec<u8>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "lowercase")]
enum Record {
    Enrolled(Box<Profile>),
    Unused { key: String },
}

fn path(name: &str) -> Result<PathBuf> {
    keys::validate(name)?;
    ensure!(
        name != keys::HOST,
        "the service key cannot have a client profile"
    );
    Ok(directory()?.join(format!("profile-{name}.json")))
}

impl Record {
    fn read(name: &str) -> Result<Option<Self>> {
        let bytes = match fs::read(path(name)?) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let record: Self = serde_json::from_slice(&bytes)
            .with_context(|| format!("invalid device profile {name}"))?;
        let key = match &record {
            Self::Unused { key } => key,
            Self::Enrolled(profile) => {
                profile.validate(name)?;
                &profile.key
            }
        };
        ensure!(
            keys::owner(key)? == name,
            "key belongs to a different profile"
        );
        Ok(Some(record))
    }

    fn write(&self, name: &str) -> Result<()> {
        let mut file = tempfile::NamedTempFile::new_in(directory()?)?;
        serde_json::to_writer(&mut file, self)?;
        file.as_file().sync_all()?;
        file.persist(path(name)?)?;
        #[cfg(unix)]
        fs::File::open(directory()?)?.sync_all()?;
        Ok(())
    }
}

impl Profile {
    fn validate(&self, name: &str) -> Result<()> {
        ensure!(self.name == name, "wrong device profile");
        ensure!(
            self.id.len() == 32 && HEXLOWER.decode(self.id.as_bytes()).is_ok(),
            "invalid device ID"
        );
        for field in [&self.account, &self.alias] {
            ensure!(
                !field.is_empty() && !field.chars().any(char::is_control),
                "invalid device destination"
            );
        }
        DeviceName::new(&self.user, &self.hostname)?;
        Peer::from_der(&self.server)?;
        Peer::from_der(&self.certificate)?;
        Ok(())
    }

    pub(super) fn saved(name: &str) -> Result<Option<Self>> {
        Ok(match Record::read(name)? {
            Some(Record::Enrolled(profile)) => Some(*profile),
            _ => None,
        })
    }

    pub(in crate::remote) fn load(name: &str) -> Result<Self> {
        Self::saved(name)?.context("device profile unavailable")
    }

    pub(super) fn save(self) -> Result<()> {
        let name = self.name.clone();
        self.validate(&name)?;
        ensure!(
            keys::owner(&self.key)? == name,
            "key belongs to a different profile"
        );
        Record::Enrolled(Box::new(self)).write(&name)
    }

    pub fn fingerprint(&self) -> Result<String> {
        Ok(HEXLOWER.encode(Peer::from_der(&self.server)?.id().as_bytes()))
    }

    pub fn key_id(&self) -> Result<String> {
        Ok(HEXLOWER.encode(&Peer::from_der(&self.certificate)?.key_fingerprint()?))
    }
}

pub(super) fn enrollment_key(name: &str) -> Result<String> {
    match Record::read(name)? {
        Some(Record::Enrolled(_)) => anyhow::bail!("device profile already exists"),
        Some(Record::Unused { key }) => Ok(key),
        None => Ok(name.to_owned()),
    }
}

pub(crate) fn profiles() -> Result<Vec<Profile>> {
    let mut profiles = Vec::new();
    for file in fs::read_dir(directory()?)? {
        let filename = file?.file_name();
        if let Some(name) = filename
            .to_str()
            .and_then(|s| s.strip_prefix("profile-"))
            .and_then(|s| s.strip_suffix(".json"))
        {
            match Profile::saved(name) {
                Ok(Some(profile)) => profiles.push(profile),
                Ok(None) => {}
                Err(error) => warn!(
                    "skipping unreadable device profile {}: {error:#}",
                    filename.to_string_lossy()
                ),
            }
        }
    }
    profiles.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(profiles)
}

fn ensure_unused(key: &str) -> Result<()> {
    let owner = keys::owner(key)?;
    if owner != keys::HOST {
        ensure!(
            !Profile::saved(owner)?.is_some_and(|p| p.key == key),
            "key is in use; forget its host first"
        );
    }
    Ok(())
}

pub(crate) fn inventory() -> Result<Vec<(keys::KeyInfo, Option<String>)>> {
    let mut rows = Vec::new();
    for mut info in keys::inventory()? {
        let owner = keys::owner(&info.name)?;
        let host = if owner == keys::HOST {
            Some("local".into())
        } else {
            match Profile::saved(owner) {
                Ok(Some(p)) if p.key == info.name => {
                    if p.key_id()? != info.id {
                        info.status = "mismatch".into();
                    }
                    Some(format!("{}@{}", p.account, p.alias))
                }
                Ok(_) => {
                    if info.status == "available" {
                        info.status = "unused".into();
                    }
                    None
                }
                Err(_) => {
                    info.status = "unreadable".into();
                    Some(owner.to_owned())
                }
            }
        };
        rows.push((info, host));
    }
    Ok(rows)
}

pub(crate) fn create(name: &str, handles: &[&str]) -> Result<String> {
    let _guard = keys::lifecycle()?;
    keys::validate(name)?;
    ensure_unused(name)?;
    let peer = keys::create(name, handles)?;
    Ok(HEXLOWER.encode(&peer.key_fingerprint()?))
}

pub(crate) fn delete(name: &str, expected: &str) -> Result<()> {
    let _guard = keys::lifecycle()?;
    ensure_unused(name)?;
    keys::delete(name, expected)?;
    let owner = keys::owner(name)?;
    if owner != name && matches!(Record::read(owner)?, Some(Record::Unused { key }) if key == name)
    {
        fs::remove_file(path(owner)?).context("key deleted but could not clear its saved name")?;
    }
    Ok(())
}

pub(crate) fn forget(profile: &Profile, delete_key: bool) -> Result<()> {
    let _guard = keys::lifecycle()?;
    ensure!(
        Profile::load(&profile.name)? == *profile,
        "profile changed; list devices again"
    );
    if delete_key || profile.key == profile.name {
        fs::remove_file(path(&profile.name)?)?;
    } else {
        Record::Unused {
            key: profile.key.clone(),
        }
        .write(&profile.name)?;
    }
    if delete_key {
        keys::delete(&profile.key, &profile.key_id()?)
            .context("host forgotten but key deletion failed; run `teal +ssh --devices keys`")?;
    }
    Ok(())
}
