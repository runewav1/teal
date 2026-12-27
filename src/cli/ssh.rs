//! Resolve +ssh authentication before handing an attachment to the GUI.
//! Native first contact uses an interactive password login; established
//! profiles avoid the prompt. Auto can fall back to SSH only before a native
//! connection is established, never after an authentication denial.

use anyhow::{Context, Result, bail, ensure};

use super::{RemoteCommand, parse_remote_command};
use crate::config::{Config, app::SshAuth};
use crate::remote::{Target, device};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Auth {
    Login(SshAuth),
    Join,
}

impl Auth {
    /// Attach target for an interactive CLI invocation.
    pub(super) fn target(self, host: &str) -> Result<Target> {
        match self {
            Self::Join => {
                super::device::join(host, None)?;
                Ok(Target::Device(host.into()))
            }
            Self::Login(SshAuth::Ssh) => Ok(Target::Ssh(host.into())),
            Self::Login(mode @ (SshAuth::Device | SshAuth::Auto)) => native_target(host, mode),
        }
    }
}

fn native_target(host: &str, mode: SshAuth) -> Result<Target> {
    let name = device::profile_name(host)?;
    if device::has_profile(&name)? {
        return Ok(Target::Device(name));
    }
    let destination = match device::resolve(host) {
        Ok(destination) => destination,
        Err(_) if mode == SshAuth::Auto => return Ok(Target::Ssh(host.into())),
        Err(error) => return Err(error).with_context(|| format!("cannot resolve {host}")),
    };
    let stream = match device::open_bootstrap(destination.address) {
        Ok(stream) => stream,
        Err(_) if mode == SshAuth::Auto => return Ok(Target::Ssh(host.into())),
        Err(error) => {
            return Err(error).with_context(|| format!("cannot reach device service for {host}"));
        }
    };
    device::bootstrap_interactive(&destination, stream)?;
    Ok(Target::Device(destination.profile))
}

fn configured(config: &Config) -> Result<SshAuth> {
    if let Some(error) = config.diagnostics().iter().find(|d| d.key == "ssh-auth") {
        bail!("{error}; expected ssh, device or auto");
    }
    Ok(config.app.ssh_auth)
}

pub(super) fn parse<'a>(args: &[&'a str], config: &Config) -> Result<(RemoteCommand<'a>, Auth)> {
    let mut selected = None;
    let mut rest = Vec::new();
    let mut words = args.iter().copied();
    while let Some(word) = words.next() {
        let auth = if word == "--join" {
            Auth::Join
        } else if let Some(value) = word.strip_prefix("--auth=") {
            Auth::Login(SshAuth::parse(value).map_err(|_| {
                anyhow::anyhow!("expected --auth=ssh, --auth=device or --auth=auto")
            })?)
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
            None => Auth::Login(configured(config)?),
        },
        _ => {
            ensure!(
                matches!(selected, None | Some(Auth::Login(SshAuth::Ssh))),
                "management uses SSH; --auth=device, --auth=auto and --join are attachment options"
            );
            // Management predates device profiles and remains SSH-only.
            Auth::Login(SshAuth::Ssh)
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
    let target = match auth {
        Auth::Join => bail!("enroll once from a terminal with teal +ssh {host} --join"),
        Auth::Login(SshAuth::Ssh) => Target::Ssh(host.into()),
        Auth::Login(SshAuth::Device | SshAuth::Auto) => {
            let name = device::profile_name(host)?;
            if device::has_profile(&name)? {
                Target::Device(name)
            } else if auth == Auth::Login(SshAuth::Auto) {
                Target::Ssh(host.into())
            } else {
                bail!(
                    "no device profile for {host}; connect once from a terminal with teal +ssh {host}"
                )
            }
        }
    };
    Ok((target, id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authentication_selection_and_management_are_explicit() -> Result<()> {
        let mut config = Config::default();
        assert_eq!(parse(&["home"], &config)?.1, Auth::Login(SshAuth::Auto));
        assert_eq!(parse(&["home", "--join"], &config)?.1, Auth::Join);
        config.load_str("ssh-auth = device\n", None);
        assert_eq!(
            parse(&["home", "--auth=ssh"], &config)?.1,
            Auth::Login(SshAuth::Ssh)
        );
        assert_eq!(
            parse(&["home", "--auth=auto"], &config)?.1,
            Auth::Login(SshAuth::Auto)
        );
        for flag in ["--stop", "--list"] {
            assert_eq!(
                parse(&["home", flag], &config)?.1,
                Auth::Login(SshAuth::Ssh)
            );
        }
        assert_eq!(
            parse(&["home", "--edit", "--auth=ssh"], &config)?.1,
            Auth::Login(SshAuth::Ssh)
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
