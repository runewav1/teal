//! Resolve +ssh authentication before handing an attachment to the GUI.
//! Native first contact uses an interactive password login; established
//! profiles avoid the prompt. Auto can fall back to SSH only before a native
//! connection is established, never after an authentication denial.

use anyhow::{Result, bail, ensure};

use super::{RemoteCommand, parse_remote_options};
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
    if let Some(error) = config.diagnostics().iter().find(|d| d.key == "ssh.auth") {
        bail!("{error}; expected ssh, device or auto");
    }
    Ok(config.app.ssh_auth)
}

pub(super) fn parse<'a>(args: &[&'a str], config: &Config) -> Result<(RemoteCommand<'a>, SshAuth)> {
    let (command, selected) = parse_remote_options(args)?;
    let auth = match command {
        RemoteCommand::Attach { .. } => match selected {
            Some(auth) => auth,
            None => configured(config)?,
        },
        _ => {
            ensure!(
                matches!(selected, None | Some(SshAuth::Ssh)),
                "session commands require --auth=ssh"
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
    if let ["--devices", "connect", rest @ ..] = args {
        return super::device::connection(rest);
    }
    let (RemoteCommand::Attach { host, id }, auth) = parse(args, config)? else {
        bail!("expected a remote attachment")
    };
    Ok((resolve(auth, host, false)?, id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_accepts_both_forms_and_preserves_session_names() -> Result<()> {
        for args in [
            &["home", "--id", "--help", "--auth", "ssh"][..],
            &["--auth=ssh", "--id=--help", "home"],
        ] {
            let (command, mode) = parse(args, &Config::default())?;
            assert_eq!(mode, SshAuth::Ssh);
            assert!(
                matches!(command, RemoteCommand::Attach { host: "home", id: Some(name) } if name.to_string() == "--help")
            );
        }
        Ok(())
    }

    #[test]
    fn authentication_selection_and_management_are_explicit() -> Result<()> {
        let mut config = Config::default();
        assert_eq!(parse(&["home"], &config)?.1, SshAuth::Auto);
        config.load_str("ssh.auth = 'device'\n", None);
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
        config.load_str("ssh.auth = 'typo'\n", None);
        assert!(parse(&["home"], &config).is_err());
        Ok(())
    }
}
