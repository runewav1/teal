//! Resolve +ssh authentication before handing an attachment to the GUI.
//! Native first contact uses an interactive password login; established
//! profiles avoid the prompt. Auto can fall back to SSH only before a native
//! connection is established, never after an authentication denial.

use anyhow::{Result, bail, ensure};

use super::{RemoteCommand, parse_remote_command};
use crate::config::{Config, app::SshAuth};
use crate::remote::{Target, device};

pub(super) fn target(mode: SshAuth, host: &str) -> Result<Target> {
    resolve(mode, host, true)
}

fn resolve(mode: SshAuth, host: &str, interactive: bool) -> Result<Target> {
    if mode == SshAuth::Ssh {
        return Ok(Target::Ssh(host.into()));
    }
    let name = device::profile_name(host)?;
    if device::has_profile(&name)? {
        return Ok(Target::Device(name));
    }
    if interactive {
        match device::FirstContact::connect(host) {
            Ok(contact) => {
                contact.authenticate(&name)?;
                return Ok(Target::Device(name));
            }
            Err(error) if mode == SshAuth::Device => return Err(error),
            Err(_) => {}
        }
    } else if mode == SshAuth::Device {
        bail!("no device profile for {host}; connect once from a terminal with teal +ssh {host}");
    }
    Ok(Target::Ssh(host.into()))
}

fn configured(config: &Config) -> Result<SshAuth> {
    if let Some(error) = config.diagnostics().iter().find(|d| d.key == "ssh-auth") {
        bail!("{error}; expected ssh, device or auto");
    }
    Ok(config.app.ssh_auth)
}

pub(super) fn parse<'a>(args: &[&'a str], config: &Config) -> Result<(RemoteCommand<'a>, SshAuth)> {
    let mut selected = None;
    let mut rest = Vec::new();
    let mut words = args.iter().copied();
    while let Some(word) = words.next() {
        let auth = if let Some(value) = word.strip_prefix("--auth=") {
            SshAuth::parse(value)
                .map_err(|_| anyhow::anyhow!("expected --auth=ssh, --auth=device or --auth=auto"))?
        } else {
            rest.push(word);
            if matches!(word, "--id" | "--kill")
                && let Some(label) = words.next()
            {
                rest.push(label);
            }
            continue;
        };
        ensure!(
            selected.replace(auth).is_none(),
            "select one authentication method"
        );
    }
    let command = parse_remote_command(&rest)?;
    let auth = match command {
        RemoteCommand::Attach { .. } => match selected {
            Some(auth) => auth,
            None => configured(config)?,
        },
        _ => {
            ensure!(
                matches!(selected, None | Some(SshAuth::Ssh)),
                "management uses SSH; --auth=device or --auth=auto are attachment options"
            );
            // Management predates device profiles and remains SSH-only.
            SshAuth::Ssh
        }
    };
    Ok((command, auth))
}

/// Noninteractive target resolution for terminal profiles. First-time native
/// enrollment runs from a terminal; profiles use an existing device or SSH.
pub(crate) fn profile(
    args: &[&str],
    config: &Config,
) -> Result<(Target, Option<crate::attachment::SessionName>)> {
    let (RemoteCommand::Attach { host, id }, auth) = parse(args, config)? else {
        bail!("expected a remote attachment")
    };
    Ok((resolve(auth, host, false)?, id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authentication_selection_and_management_are_explicit() -> Result<()> {
        let mut config = Config::default();
        assert_eq!(parse(&["home"], &config)?.1, SshAuth::Auto);
        config.load_str("ssh-auth = device\n", None);
        assert_eq!(parse(&["home", "--auth=ssh"], &config)?.1, SshAuth::Ssh);
        assert_eq!(parse(&["home", "--auth=auto"], &config)?.1, SshAuth::Auto);
        for flag in ["--stop", "--list"] {
            assert_eq!(parse(&["home", flag], &config)?.1, SshAuth::Ssh);
        }
        assert_eq!(
            parse(&["home", "--edit", "--auth=ssh"], &config)?.1,
            SshAuth::Ssh
        );
        for flag in ["--auth=device", "--auth=auto", "--join", "--auth=typo"] {
            assert!(parse(&["home", "--list", flag], &config).is_err());
        }
        assert!(parse(&["home", "--join", "--auth=ssh"], &config).is_err());
        assert!(profile(&["home", "--join"], &config).is_err());
        config.load_str("ssh-auth = typo\n", None);
        assert!(parse(&["home"], &config).is_err());
        Ok(())
    }
}
