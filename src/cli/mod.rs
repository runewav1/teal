//! Command-line interface and helper commands.
//!
//! This ports the action dispatch in `src/cli/ghostty.zig` plus the commands
//! under `src/cli/` that Teal's current configuration and font layers can
//! support. [`args`] ports the argument semantics of `src/cli/args.zig` and
//! special command detection.
//!
//! Every command is invoked as `teal +<command>`. `--version` always maps to
//! [`Action::Version`] and `--help`/`-h` fall back to [`Action::Help`] unless a
//! special command is present.
//!
//! # Divergence from Ghostty
//!
//! - Help text and command documentation are hand-written instead of being
//!   generated from Zig doc comments.
//! - There is no pager or terminal UI. Output is always the plain listing that
//!   upstream emits when stdout is not a TTY.
//! - Live control uses the GUI's private local IPC endpoint on Windows
//!   (named pipe) and Unix (runtime-directory socket).
//! - SSH terminfo management, crash reporting and renderer diagnostic commands remain
//!   stubs.
//! - `+config edit` uses the OS default opener when `$VISUAL`/`$EDITOR` is
//!   unset. Upstream always requires an editor on Unix and rejects Windows.

pub mod args;

mod api;
mod device;
mod edit_config;
mod edit_sessions;
mod explain_config;
mod help;
mod list_colors;
mod list_fonts;
mod list_keybinds;
mod list_themes;
mod output;
mod quit;
mod service;
mod show_config;
pub(crate) mod ssh;
mod style;
mod validate_config;
mod version;

use anyhow::Result;

/// A special command selected by `+<command>` or a shorthand flag.
///
/// The declaration order matches `cli/ghostty.zig`; [`Action::ALL`] is used for
/// detection and name lookup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Action {
    /// Output the version and exit.
    Version,
    /// Output help information for the CLI or a configuration key.
    Help,
    /// Inspect or change configuration.
    Config,
    /// Browse terminal resources.
    List,
    /// List available fonts.
    ListFonts,
    /// List available keybinds.
    ListKeybinds,
    /// List available themes.
    ListThemes,
    /// List named RGB colors.
    ListColors,
    /// List configured terminal profiles.
    Profiles,
    /// Inspect the running owner.
    Api,
    /// Attach a GUI to a remote Teal service over SSH.
    Ssh,
    /// Compatibility spelling for `+ssh --devices`.
    Device,
    /// Manage the SSH terminfo cache.
    SshCache,
    /// Edit the configuration file in the configured editor.
    EditConfig,
    /// Dump the effective configuration to stdout.
    ShowConfig,
    /// Explain a single configuration option or keybind action.
    ExplainConfig,
    /// Validate the configuration.
    ValidateConfig,
    /// Show which font face a codepoint comes from.
    ShowFace,
    /// List or view crash reports.
    CrashReport,
    /// Use IPC to open a new window.
    NewWindow,
    /// Use IPC to toggle the quick terminal.
    ToggleQuickTerminal,
    /// Exit the resident Teal process from the command line.
    Quit,
    /// Start, inspect, or stop the local headless PTY owner.
    Service,
}

impl Action {
    /// Every action, in upstream declaration order.
    pub const ALL: &[Self] = &[
        Self::Version,
        Self::Help,
        Self::Config,
        Self::List,
        Self::ListFonts,
        Self::ListKeybinds,
        Self::ListThemes,
        Self::ListColors,
        Self::Profiles,
        Self::Api,
        Self::Ssh,
        Self::Device,
        Self::SshCache,
        Self::EditConfig,
        Self::ShowConfig,
        Self::ExplainConfig,
        Self::ValidateConfig,
        Self::ShowFace,
        Self::CrashReport,
        Self::NewWindow,
        Self::ToggleQuickTerminal,
        Self::Quit,
        Self::Service,
    ];

    /// The `+<command>` spelling without the leading `+`.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Version => "version",
            Self::Help => "help",
            Self::Config => "config",
            Self::List => "list",
            Self::ListFonts => "list-fonts",
            Self::ListKeybinds => "list-keybinds",
            Self::ListThemes => "list-themes",
            Self::ListColors => "list-colors",
            Self::Profiles => "profiles",
            Self::Api => "api",
            Self::Ssh => "ssh",
            Self::Device => "device",
            Self::SshCache => "ssh-cache",
            Self::EditConfig => "edit-config",
            Self::ShowConfig => "show-config",
            Self::ExplainConfig => "explain-config",
            Self::ValidateConfig => "validate-config",
            Self::ShowFace => "show-face",
            Self::CrashReport => "crash-report",
            Self::NewWindow => "new-window",
            Self::ToggleQuickTerminal => "toggle-quick-terminal",
            Self::Quit => "quit",
            Self::Service => "service",
        }
    }

    /// Parse an action name, without the leading `+`.
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|action| action.name() == name)
    }

    /// Short description used in the general help listing.
    pub const fn summary(self) -> &'static str {
        match self {
            Self::Version => "Print version and build information",
            Self::Help => "Show this help",
            Self::Config => "Inspect, edit or validate your configuration",
            Self::List => "Browse fonts, themes, colors and keybindings",
            Self::ListFonts => "List installed fonts",
            Self::ListKeybinds => "List effective keybindings",
            Self::ListThemes => "List installed themes",
            Self::ListColors => "List X11 named colors",
            Self::Profiles => "List terminal profiles",
            Self::Api => "Query the running owner's API",
            Self::Ssh => "Connect to a host or manage sessions and devices",
            Self::Device => "Manage automatic enrollment and TPM devices",
            Self::SshCache => "Manage the SSH terminfo cache",
            Self::EditConfig => "Open the configuration file in an editor",
            Self::ShowConfig => "Show settings that differ from the defaults",
            Self::ExplainConfig => "Look up a setting or keybinding action",
            Self::ValidateConfig => "Validate the configuration",
            Self::ShowFace => "Show which font face a codepoint uses",
            Self::CrashReport => "List or view crash reports",
            Self::NewWindow => "Open a new window",
            Self::ToggleQuickTerminal => "Toggle the quick terminal",
            Self::Quit => "Exit the resident Teal process",
            Self::Service => "Internal service control",
        }
    }

    /// Whether the action is implemented.
    pub const fn is_implemented(self) -> bool {
        !matches!(
            self,
            Self::SshCache
                | Self::ShowFace
                | Self::CrashReport
                | Self::NewWindow
                | Self::ToggleQuickTerminal
        )
    }

    /// Shared by dispatch and group help. The original actions remain aliases.
    fn children(self) -> &'static [(&'static str, Self)] {
        match self {
            Self::Config => &[
                ("show", Self::ShowConfig),
                ("get", Self::ExplainConfig),
                ("edit", Self::EditConfig),
                ("validate", Self::ValidateConfig),
            ],
            Self::List => &[
                ("fonts", Self::ListFonts),
                ("themes", Self::ListThemes),
                ("colors", Self::ListColors),
                ("keybinds", Self::ListKeybinds),
            ],
            _ => &[],
        }
    }

    /// Whether the action is shown in general help.
    pub fn is_listed(self) -> bool {
        help::HELP_ACTIONS.contains(&self)
    }
}

/// Run one action and return its process exit code.
///
/// A `--help`/`-h` anywhere on the command line selects the action's own help
/// text, mirroring upstream. `args` is the full argv without the executable
/// name. Handlers receive only the arguments after command selection.
pub fn run_action(action: Action, args: &[String], help: bool) -> Result<u8> {
    let words = args::command_args(args);
    let (action, args) = match (action.children(), words.split_first()) {
        ([], _) | (_, None) => (action, words.as_slice()),
        (children, Some((name, rest))) => {
            let Some(&(_, child)) = children.iter().find(|(key, _)| key == name) else {
                anyhow::bail!(
                    "unknown +{} command `{name}`. Run `teal +{} --help`.",
                    action.name(),
                    action.name()
                );
            };
            (child, rest)
        }
    };
    let (action, args) = match (action, args) {
        (Action::Ssh, ["--devices", rest @ ..]) => (Action::Device, rest),
        other => other,
    };
    if help {
        return help::run(action, args);
    }

    match action {
        Action::Version => version::run(args),
        Action::Help | Action::Config | Action::List => help::run(action, args),
        Action::ListFonts => list_fonts::run(args),
        Action::ListKeybinds => list_keybinds::run(args),
        Action::ListThemes => list_themes::run(args),
        Action::ListColors => list_colors::run(args),
        Action::Api => api::run(args),
        Action::Quit => quit::run(args),
        Action::Service => service::run(args),
        Action::Profiles => {
            use crate::input::binding::{Action as BindingAction, SplitDirection};

            let direction = match args {
                [] => None,
                ["--split"] => Some(SplitDirection::default()),
                ["--split", direction] => Some(SplitDirection::parse(direction)?),
                [option] if option.starts_with("--split=") => {
                    Some(SplitDirection::parse(&option[8..])?)
                }
                _ => anyhow::bail!("usage: teal +profiles [--split[=DIRECTION]]"),
            };
            for profile in crate::config::profiles::load()? {
                if let Some(direction) = direction {
                    let action = BindingAction::NewSplitProfile(direction, profile.id);
                    println!("{}\t{action}", profile.name);
                    continue;
                }
                let environment = profile.environment.as_ref().map_or("-", |env| env.name());
                let environment = match &profile.environment {
                    Some(crate::config::profiles::Environment::Wsl {
                        distro: Some(distro),
                    }) => {
                        format!("{environment}:{distro}")
                    }
                    _ => environment.to_owned(),
                };
                println!(
                    "{}\t{}\t{}\t{}",
                    profile.id, profile.name, environment, profile.command
                );
            }
            Ok(0)
        }
        Action::EditConfig => edit_config::run(args),
        Action::ShowConfig => show_config::run(args),
        Action::ExplainConfig => explain_config::run(args),
        Action::ValidateConfig => validate_config::run(args),
        Action::Device => device::run(args),
        Action::Ssh if args.is_empty() => help::run(action, args),
        Action::Ssh => {
            let config = crate::config::Config::load();
            let (command, auth) = ssh::parse(args, &config)?;
            match command {
                RemoteCommand::Attach { host, id } => {
                    attach(ssh::target(auth, host)?, id)?;
                }
                RemoteCommand::List { host } => {
                    let output = management(host)?.request("__list", &[])?;
                    std::io::Write::write_all(&mut std::io::stdout(), &output)?;
                }
                RemoteCommand::Edit { host } => edit_sessions::run(Some(host))?,
                RemoteCommand::Kill { host, target } => {
                    let input = match target {
                        Some(name) => format!("{name}\n"),
                        None => "*\n".to_owned(),
                    };
                    management(host)?.request("__kill", input.as_bytes())?;
                }
                RemoteCommand::Stop { host } => {
                    management(host)?.request("__stop", &[])?;
                }
            }
            Ok(0)
        }
        Action::SshCache
        | Action::ShowFace
        | Action::CrashReport
        | Action::NewWindow
        | Action::ToggleQuickTerminal => not_implemented(action),
    }
}

fn attach(target: crate::remote::Target, id: Option<crate::attachment::SessionName>) -> Result<()> {
    if let Ok(token) = std::env::var(crate::session::PANE_TOKEN_ENV) {
        let token: u64 = token.parse()?;
        let id = id.map(|id| id.to_string()).unwrap_or_default();
        let (kind, host) = match target {
            crate::remote::Target::Ssh(host) => ("attach-ssh", host),
            crate::remote::Target::Device(name) => ("attach-device", name),
        };
        crate::control::request(None, &format!("{kind}\n{token}\n{host}\n{id}"))?;
    } else {
        crate::app::run_remote(target, id)?;
    }
    Ok(())
}

fn management(host: &str) -> Result<crate::remote::ssh::Management<'_>> {
    crate::remote::ssh::Management::new(host, crate::config::Config::load().app.ssh_backend)
}

const SSH_USAGE: &str = "usage: teal +ssh <host> [options]\nRun `teal +ssh --help` for options.";

pub(crate) enum RemoteCommand<'a> {
    Attach {
        host: &'a str,
        id: Option<crate::attachment::SessionName>,
    },
    List {
        host: &'a str,
    },
    Edit {
        host: &'a str,
    },
    Stop {
        host: &'a str,
    },
    Kill {
        host: &'a str,
        target: Option<crate::attachment::SessionName>,
    },
}

fn parse_kill_target(target: &str) -> Result<Option<crate::attachment::SessionName>> {
    if target == "*" {
        Ok(None)
    } else {
        Ok(Some(target.parse()?))
    }
}

fn parse_remote_command<'a>(args: &[&'a str]) -> Result<RemoteCommand<'a>> {
    let (command, auth) = parse_remote_options(args)?;
    anyhow::ensure!(auth.is_none(), "--auth is only available with +ssh <host>");
    Ok(command)
}

fn parse_remote_options<'a>(
    args: &[&'a str],
) -> Result<(RemoteCommand<'a>, Option<crate::config::app::SshAuth>)> {
    use crate::config::app::SshAuth;
    let mut host = None;
    let mut auth = None;
    let mut operation = None;
    let mut words = args.iter().copied();
    while let Some(word) = words.next() {
        let Some((name, inline)) = args::split_long(word) else {
            anyhow::ensure!(
                host.replace(word).is_none(),
                "+ssh: unexpected argument `{word}`"
            );
            continue;
        };
        let value = match name {
            "auth" => {
                anyhow::ensure!(auth.is_none(), "specify --auth only once");
                let value = args::value(name, inline, &mut words)?;
                auth = Some(SshAuth::parse(value).map_err(|_| {
                    anyhow::anyhow!("invalid --auth `{value}`; choose auto, device or ssh")
                })?);
                continue;
            }
            // A session name can itself look like a flag.
            "id" | "kill" => Some(
                inline
                    .or_else(|| words.next())
                    .filter(|v| !v.is_empty())
                    .ok_or_else(|| anyhow::anyhow!("--{name} requires a session name"))?,
            ),
            "list" | "edit" | "stop" if inline.is_none() => None,
            "list" | "edit" | "stop" => anyhow::bail!("--{name} takes no value"),
            _ => anyhow::bail!("+ssh: unknown option `--{name}`"),
        };
        if let Some((previous, _)) = operation.replace((name, value)) {
            anyhow::ensure!(previous != name, "specify --{name} only once");
            anyhow::bail!("cannot combine --{previous} and --{name}");
        }
    }
    let host = host.ok_or_else(|| anyhow::anyhow!("+ssh requires a host"))?;
    crate::remote::ssh::validate(host)?;
    let command = match operation {
        None => RemoteCommand::Attach { host, id: None },
        Some(("id", Some(id))) => RemoteCommand::Attach {
            host,
            id: Some(id.parse()?),
        },
        Some(("kill", Some(target))) => RemoteCommand::Kill {
            host,
            target: parse_kill_target(target)?,
        },
        Some(("list", _)) => RemoteCommand::List { host },
        Some(("edit", _)) => RemoteCommand::Edit { host },
        Some(("stop", _)) => RemoteCommand::Stop { host },
        _ => anyhow::bail!("{SSH_USAGE}"),
    };
    Ok((command, auth))
}

pub(crate) fn remote_target<'a>(
    args: &[&'a str],
) -> Result<(&'a str, Option<crate::attachment::SessionName>)> {
    match parse_remote_command(args)? {
        RemoteCommand::Attach { host, id } => Ok((host, id)),
        _ => anyhow::bail!("{SSH_USAGE}"),
    }
}

fn not_implemented(action: Action) -> Result<u8> {
    println!("+{}: not implemented", action.name());
    Ok(1)
}

/// Ask the resident Teal process to reopen its window.
///
/// Returns `Ok(false)` when no resident instance is running, allowing a plain
/// launch to start normally.
pub fn reopen_resident() -> Result<bool> {
    Ok(crate::control::request_resident("reopen")?.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editing_sessions_never_attaches() {
        for args in [["mango", "--edit"], ["--edit", "mango"]] {
            assert!(matches!(
                parse_remote_command(&args),
                Ok(RemoteCommand::Edit { host: "mango" })
            ));
            assert!(remote_target(&args).is_err());
        }
        assert!(parse_remote_command(&["mango", "--edit", "--list"]).is_err());
    }

    #[test]
    fn stop_requires_only_a_host_and_cannot_launch_a_pane() {
        for args in [["mango", "--stop"], ["--stop", "mango"]] {
            assert!(matches!(
                parse_remote_command(&args),
                Ok(RemoteCommand::Stop { host: "mango" })
            ));
            assert!(remote_target(&args).is_err());
        }
        assert!(parse_remote_command(&["--stop"]).is_err());
        assert!(parse_remote_command(&["mango", "--stop", "--list"]).is_err());
        assert!(parse_remote_command(&["mango", "--stop", "first"]).is_err());
    }

    #[test]
    fn parses_ssh_commands() -> Result<()> {
        assert!(matches!(
            parse_remote_command(&["mango"])?,
            RemoteCommand::Attach {
                host: "mango",
                id: None
            }
        ));
        for args in [
            &["mango", "--id", "first"][..],
            &["--id=first", "mango"],
            &["mango", "--id=first"],
            &["--id", "first", "mango"],
        ] {
            let (host, id) = remote_target(args)?;
            assert_eq!(host, "mango");
            assert_eq!(id.unwrap().to_string(), "first");
        }
        assert!(matches!(
            parse_remote_command(&["mango", "--list"])?,
            RemoteCommand::List { host: "mango" }
        ));
        assert!(matches!(
            parse_remote_command(&["mango", "--kill", "*"])?,
            RemoteCommand::Kill {
                host: "mango",
                target: None
            }
        ));
        assert!(matches!(
            parse_remote_command(&["--kill=first", "mango"])?,
            RemoteCommand::Kill { host: "mango", target: Some(name) } if name.to_string() == "first"
        ));
        assert!(parse_remote_command(&["mango", "--kill"]).is_err());
        assert!(remote_target(&["mango", "--auth=ssh"]).is_err());
        Ok(())
    }
}
