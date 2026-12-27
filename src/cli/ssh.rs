//! Resolve authentication before handing an attachment to the GUI. An
//! explicit device target never goes through SSH host resolution.

use anyhow::{Result, bail, ensure};

use super::{RemoteCommand, parse_remote_command};
use crate::config::{Config, app::SshAuth};
use crate::remote::Target;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Auth {
    Login(SshAuth),
    Join,
}

impl Auth {
    pub(super) fn target(self, host: &str) -> Result<Target> {
        if self == Self::Login(SshAuth::Ssh) {
            return Ok(Target::Ssh(host.into()));
        }
        #[cfg(not(feature = "tpm"))]
        bail!("device authentication requires --features tpm");
        #[cfg(feature = "tpm")]
        {
            crate::remote::device::validate(host)?;
            if self == Self::Join {
                super::device::join(host, None)?;
            }
            Ok(Target::Device(host.into()))
        }
    }
}

fn configured(config: &Config) -> Result<SshAuth> {
    if let Some(error) = config.diagnostics().iter().find(|d| d.key == "ssh-auth") {
        bail!("{error}; expected ssh or device");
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
            Auth::Login(
                SshAuth::parse(value)
                    .map_err(|_| anyhow::anyhow!("expected --auth=ssh or --auth=device"))?,
            )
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
                "management uses SSH; --auth=device and --join are attachment options"
            );
            // Management predates device profiles and remains SSH-only.
            Auth::Login(SshAuth::Ssh)
        }
    };
    Ok((command, auth))
}

pub(crate) fn profile(
    args: &[&str],
    config: &Config,
) -> Result<(Target, Option<crate::attachment::SessionName>)> {
    let (RemoteCommand::Attach { host, id }, auth) = parse(args, config)? else {
        bail!("expected a remote attachment")
    };
    ensure!(
        auth != Auth::Join,
        "enroll once from a terminal with teal +ssh {host} --join"
    );
    Ok((auth.target(host)?, id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_selection_never_falls_back() -> Result<()> {
        let mut config = Config::default();
        assert_eq!(parse(&["home"], &config)?.1, Auth::Login(SshAuth::Ssh));
        assert_eq!(parse(&["home", "--join"], &config)?.1, Auth::Join);
        config.load_str("ssh-auth = device\n", None);
        assert_eq!(
            parse(&["home", "--id", "--auth=ssh"], &config)?.1,
            Auth::Login(SshAuth::Device)
        );
        assert_eq!(
            parse(&["home", "--auth=ssh"], &config)?.1,
            Auth::Login(SshAuth::Ssh)
        );
        #[cfg(feature = "tpm")]
        {
            let (_, configured) = parse(&["home"], &config)?;
            assert!(matches!(
                configured.target("home")?,
                Target::Device(name) if name == "home"
            ));
            let (_, overridden) = parse(&["home", "--auth=ssh"], &config)?;
            assert!(matches!(
                overridden.target("home")?,
                Target::Ssh(name) if name == "home"
            ));
        }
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
        for flag in ["--auth=device", "--join", "--auth=typo"] {
            assert!(parse(&["home", "--list", flag], &config).is_err());
        }
        assert!(parse(&["home", "--join", "--auth=ssh"], &config).is_err());
        assert!(profile(&["home", "--join"], &config).is_err());
        config.load_str("ssh-auth = typo\n", None);
        assert!(parse(&["home"], &config).is_err());
        Ok(())
    }
}
