//! Authenticate the host before offering any user credentials.

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use hmac::{Hmac, KeyInit, Mac};
use russh::keys::ssh_key::known_hosts::{HostPatterns, KnownHosts};
use russh::keys::{
    HashAlg, PublicKey, PublicKeyOrCertificate, known_hosts::learn_known_hosts_path,
};
use ssh2_config::StrictHostKeyChecking;

use super::{AttachError, target::Target};
use crate::remote::prompt::Prompt;

pub(super) struct Verify {
    pub target: Arc<Target>,
    pub prompt: Prompt,
}

impl russh::client::Handler for Verify {
    type Error = anyhow::Error;

    async fn check_server_key(&mut self, server: &PublicKeyOrCertificate) -> Result<bool> {
        let PublicKeyOrCertificate::PublicKey { key, .. } = server else {
            anyhow::bail!(AttachError::Unsupported);
        };
        self.verify(key).await.context(AttachError::HostKey)?;
        Ok(true)
    }
}

impl Verify {
    async fn verify(&self, key: &PublicKey) -> Result<()> {
        let target = &self.target;
        let name = if target.port == 22 {
            target.host.clone()
        } else {
            format!("[{}]:{}", target.host, target.port)
        };
        if trusted(&target.known_hosts, &name, key)? {
            return Ok(());
        }
        ensure!(
            target.options.strict_host_key_checking != Some(StrictHostKeyChecking::Yes)
                && target.options.batch_mode != Some(true),
            "unknown host {name}"
        );
        let fingerprint = key.fingerprint(HashAlg::Sha256);
        let answer = self
            .prompt
            .ask(format!(
                "Trust {name} {} {fingerprint}? Type yes to save: ",
                key.algorithm()
            ))
            .await?;
        ensure!(answer.trim() == "yes", "host key declined");
        // Another pane may have confirmed this host while the prompt was open.
        static WRITE: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _lock = WRITE.lock().unwrap();
        if !trusted(&target.known_hosts, &name, key)? {
            learn_known_hosts_path(&target.host, target.port, key, &target.known_hosts)?;
        }
        Ok(())
    }
}

fn trusted(path: &Path, host: &str, key: &PublicKey) -> Result<bool> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err.into()),
    };
    let mut known = false;
    let mut matched = false;
    for entry in KnownHosts::new(&text) {
        let entry = entry.context("cannot parse known_hosts; use ssh.backend = \"openssh\"")?;
        let applies = match entry.host_patterns() {
            HostPatterns::Patterns(names) => {
                ensure!(
                    !names
                        .iter()
                        .any(|s| s.contains(['*', '?']) || s.starts_with('!')),
                    "known_hosts patterns require ssh.backend = \"openssh\""
                );
                names.iter().any(|name| name.eq_ignore_ascii_case(host))
            }
            HostPatterns::HashedName { salt, hash } => Hmac::<sha1::Sha1>::new_from_slice(salt)?
                .chain_update(host.as_bytes())
                .verify_slice(hash)
                .is_ok(),
        };
        if applies {
            ensure!(
                entry.marker().is_none(),
                "revoked or certificate-managed SSH host"
            );
            known = true;
            matched |= entry.public_key().key_data() == key.key_data();
        }
    }
    ensure!(!known || matched, "SSH host key changed for {host}");
    Ok(matched)
}
