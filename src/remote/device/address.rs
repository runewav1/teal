//! Resolve a destination for direct device connections. SSH aliases supply
//! hostname and account, but the native listener always uses its own port.

use std::io::BufReader;
use std::net::{SocketAddr, ToSocketAddrs};
use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use ssh2_config::{HostQuery, ParseRule, SshConfig};

pub(crate) const DEFAULT_PORT: u16 = 4443;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Destination {
    pub username: String,
    pub address: SocketAddr,
    pub label: String,
}

pub(crate) fn profile_name(destination: &str) -> Result<String> {
    let (user, alias, port) = split(destination)?;
    let alias = alias.to_ascii_lowercase();
    let port = port.unwrap_or(DEFAULT_PORT);
    // Preserve simple aliases. Never silently reuse their credentials for
    // an explicitly requested account, another port, or a lossy spelling.
    if user.is_none()
        && port == DEFAULT_PORT
        && alias != super::keys::HOST
        && super::keys::validate(&alias).is_ok()
    {
        return Ok(alias);
    }
    let stem: String = alias
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let stem = stem.trim_matches('-');
    let stem = &stem[..stem.len().min(23)];
    let key = format!("{}\0{alias}\0{port}", user.unwrap_or_default());
    let digest = Sha256::digest(key.as_bytes());
    Ok(format!(
        "{stem}-{}",
        data_encoding::HEXLOWER.encode(&digest[..12])
    ))
}

pub(crate) fn resolve(destination: &str) -> Result<Destination> {
    let (user, alias, explicit_port) = split(destination)?;
    let home = home_dir().context("cannot locate home directory for SSH config")?;
    let path = home.join(".ssh/config");
    let config = match std::fs::File::open(&path) {
        Ok(file) => SshConfig::default()
            .home_dir(&home)
            .parse(&mut BufReader::new(file), ParseRule::STRICT)
            .with_context(|| format!("cannot parse {}", path.display()))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => SshConfig::default(),
        Err(error) => return Err(error.into()),
    };
    let local = local_user();
    let mut query = HostQuery::new(alias);
    if let Some(user) = user {
        query = query.user(user);
    }
    if let Some(local) = &local {
        query = query.local_user(local);
    }
    let options = config.query_with(&query);
    let username = user
        .map(str::to_owned)
        .or_else(|| options.user.clone())
        .or(local)
        .context("specify user@host")?;
    ensure!(
        !username.is_empty() && !username.chars().any(char::is_control),
        "invalid remote username"
    );
    let host = options
        .host_name
        .as_deref()
        .unwrap_or(alias)
        .replace("%h", alias);
    ensure!(
        !host.is_empty()
            && !host.starts_with(['-', '!', '#'])
            && !host
                .chars()
                .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '/' | '\\' | '@')),
        "invalid device host"
    );
    let port = explicit_port.unwrap_or(DEFAULT_PORT);
    let address = (host.as_str(), port)
        .to_socket_addrs()
        .with_context(|| format!("cannot resolve device host {host}"))?
        .next()
        .with_context(|| format!("device host {host} has no addresses"))?;
    Ok(Destination {
        username,
        address,
        label: alias.to_owned(),
    })
}

fn split(destination: &str) -> Result<(Option<&str>, &str, Option<u16>)> {
    ensure!(
        !destination.is_empty() && !destination.chars().any(char::is_control),
        "invalid device destination"
    );
    let (user, rest) = destination
        .rsplit_once('@')
        .map_or((None, destination), |(user, rest)| (Some(user), rest));
    ensure!(user != Some("") && !rest.is_empty(), "invalid user or host");
    if let Some(rest) = rest.strip_prefix('[') {
        let (host, tail) = rest.split_once(']').context("unterminated IPv6 address")?;
        let port = if tail.is_empty() {
            None
        } else {
            Some(
                tail.strip_prefix(':')
                    .context("expected :PORT after IPv6 address")?
                    .parse()
                    .context("invalid device port")?,
            )
        };
        ensure!(
            !host.is_empty() && port != Some(0),
            "invalid device address"
        );
        return Ok((user, host, port));
    }
    if rest.parse::<std::net::Ipv6Addr>().is_ok() {
        return Ok((user, rest, None));
    }
    if let Some((host, port)) = rest.rsplit_once(':') {
        ensure!(!host.is_empty(), "invalid device host");
        let port: u16 = port.parse().context("invalid device port")?;
        ensure!(port != 0, "invalid device port");
        return Ok((user, host, Some(port)));
    }
    Ok((user, rest, None))
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn local_user() -> Option<String> {
    let vars: &[&str] = if cfg!(windows) {
        &["USERNAME"]
    } else {
        &["USER", "LOGNAME", "USERNAME"]
    };
    vars.iter()
        .find_map(|name| std::env::var(name).ok().filter(|value| !value.is_empty()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profiles_use_stable_local_names() -> Result<()> {
        assert_eq!(profile_name("mango")?, "mango");
        let name = profile_name("user@Mango")?;
        assert_eq!(profile_name("user@mango:4443")?, name);
        assert_ne!(profile_name("other@mango")?, name);
        assert_ne!(profile_name("user@mango:4444")?, name);
        assert_ne!(profile_name("mango")?, name);
        assert_ne!(profile_name("a.b")?, profile_name("a-b")?);
        assert_ne!(profile_name("host")?, "host");
        super::super::keys::validate(&profile_name("user@[::1]:4443")?)?;
        assert!(profile_name("").is_err());
        assert!(profile_name("@mango").is_err());
        assert_eq!(split("user@mango")?, (Some("user"), "mango", None));
        assert_eq!(split("[::1]:4443")?, (None, "::1", Some(4443)));
        Ok(())
    }

    #[test]
    fn explicit_ports_are_validated() -> Result<()> {
        assert_eq!(split("mango:22")?, (None, "mango", Some(22)));
        assert!(split("mango:").is_err());
        assert!(split("[::1]:0").is_err());
        assert!(split("mango:0").is_err());
        Ok(())
    }
}
