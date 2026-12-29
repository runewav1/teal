//! Resolve the subset of OpenSSH configuration supported by the native client.

use std::io::{BufReader, ErrorKind};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use ssh2_config::{HostParams, HostQuery, ParseRule, SshConfig};

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Target {
    pub alias: String,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub options: HostParams,
    pub keys: Vec<PathBuf>,
    pub known_hosts: PathBuf,
}

impl Target {
    pub fn load(destination: &str) -> Result<Self> {
        let home = std::env::home_dir().context("cannot locate SSH home directory")?;
        let path = home.join(".ssh/config");
        let config = match std::fs::File::open(&path) {
            Ok(file) => SshConfig::default()
                .home_dir(&home)
                .parse(&mut BufReader::new(file), ParseRule::STRICT)
                .with_context(|| format!("cannot parse {}", path.display()))?,
            Err(err) if err.kind() == ErrorKind::NotFound => SshConfig::default(),
            Err(err) => return Err(err.into()),
        };
        Self::resolve(destination, &home, config)
    }

    pub(super) fn resolve(destination: &str, home: &Path, config: SshConfig) -> Result<Self> {
        let (user, alias) = destination
            .rsplit_once('@')
            .map_or((None, destination), |(user, host)| (Some(user), host));
        ensure!(
            !alias.is_empty() && user != Some(""),
            "invalid SSH destination"
        );
        // Windows OpenSSH lowercases the implicit account name. SSH usernames
        // on the target are case-sensitive, so preserve explicit overrides.
        #[cfg(windows)]
        let local = std::env::var("USERNAME")
            .ok()
            .map(|name| name.to_ascii_lowercase());
        #[cfg(not(windows))]
        let local = std::env::var("USER").ok();
        let mut query = HostQuery::new(alias);
        if let Some(user) = user {
            query = query.user(user);
        }
        if let Some(local) = &local {
            query = query.local_user(local);
        }
        let options = config.query_with(&query);
        let user = user
            .map(str::to_owned)
            .or_else(|| options.user.clone())
            .or(local)
            .context("specify user@host")?;
        let host = options
            .host_name
            .as_deref()
            .unwrap_or(alias)
            .replace("%h", alias)
            .to_ascii_lowercase();
        super::validate(&host)?;
        ensure!(
            !host.contains([',', '*', '?', '|', '/', '\\', '%', '@', '[', ']'])
                && !host.starts_with(['!', '#']),
            "invalid SSH hostname"
        );
        let port = options.port.unwrap_or(22);
        let defaults = HostParams::new(&Default::default());
        // Never silently connect directly when a proxy, different host trust
        // policy or restricted negotiation was requested.
        ensure!(
            options.proxy_command.is_none()
                && options.proxy_jump.is_none()
                && options.known_hosts_command.is_none()
                && options.host_key_alias.is_none()
                && options.global_known_hosts_file.is_none()
                && options.revoked_host_keys.is_none()
                && options.certificate_file.is_none()
                && options.verify_host_key_dns.is_none()
                && options.check_host_ip != Some(true)
                && options.hash_known_hosts != Some(true)
                && options.mac == defaults.mac
                && options
                    .identity_agent
                    .as_deref()
                    .is_none_or(|s| s == "none")
                && options.host_key_algorithms == defaults.host_key_algorithms
                && options.kex_algorithms == defaults.kex_algorithms
                && options.ciphers == defaults.ciphers
                && options.pubkey_accepted_algorithms == defaults.pubkey_accepted_algorithms
                && options.preferred_authentications.is_none(),
            "SSH configuration for {alias} requires ssh.backend = \"openssh\""
        );
        let expand = |path: &Path| -> Result<PathBuf> {
            let path = path
                .strip_prefix("~")
                .map_or_else(|_| path.to_owned(), |rest| home.join(rest));
            ensure!(
                path.is_absolute() && !path.to_string_lossy().contains('%'),
                "unsupported SSH path: {}",
                path.display()
            );
            Ok(path)
        };
        let known_hosts = match options.user_known_hosts_file.as_deref() {
            None => home.join(".ssh/known_hosts"),
            Some([name]) => expand(Path::new(name))?,
            _ => anyhow::bail!("multiple known_hosts files require system SSH"),
        };
        let keys = match &options.identity_file {
            Some(files) => files
                .iter()
                .filter(|p| p.as_os_str() != "none")
                .map(|p| expand(p))
                .collect::<Result<_>>()?,
            None => ["id_ed25519", "id_ecdsa", "id_rsa"]
                .map(|n| home.join(".ssh").join(n))
                .to_vec(),
        };
        Ok(Self {
            alias: alias.to_owned(),
            host,
            port,
            user,
            keys,
            options,
            known_hosts,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aliases_respect_user_override_and_never_bypass_jump_hosts() {
        let dir = tempfile::tempdir().unwrap();
        let config = SshConfig::default().home_dir(dir.path()).parse(
            &mut &b"Host demo\n HostName example.org\n User alice\n Port 2222\n IdentityFile ~/.ssh/demo\nHost private\n ProxyJump bastion\n"[..],
            ParseRule::STRICT).unwrap();
        let target = Target::resolve("Bob@demo", dir.path(), config.clone()).unwrap();
        assert_eq!(target.host, "example.org");
        assert_eq!(target.port, 2222);
        assert_eq!(target.user, "Bob");
        assert_eq!(target.keys, [dir.path().join(".ssh/demo")]);
        assert!(Target::resolve("bob@private", dir.path(), config).is_err());
    }
}
