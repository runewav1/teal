//! Command-line interface and helper actions.
//!
//! This ports the action dispatch in `src/cli/ghostty.zig` plus the commands
//! under `src/cli/` that Teal's current configuration and font layers can
//! support. [`args`] ports the argument semantics of `src/cli/args.zig` and the
//! `+action` detection of `src/cli/action.zig`.
//!
//! Every action is invoked as `teal +<action>`. `--version` always maps to
//! [`Action::Version`] and `--help`/`-h` fall back to [`Action::Help`] unless a
//! `+action` is present.
//!
//! # Divergence from Ghostty
//!
//! - Help text and command documentation are hand-written instead of being
//!   generated from Zig doc comments.
//! - There is no pager or terminal UI. Output is always the plain listing that
//!   upstream emits when stdout is not a TTY.
//! - Live action control uses the GUI's private local IPC endpoint on Windows
//!   (named pipe) and Unix (runtime-directory socket).
//! - SSH terminfo management, crash reporting and renderer diagnostic commands remain
//!   stubs.
//! - `+edit-config` uses the OS default opener when `$VISUAL`/`$EDITOR` is
//!   unset. Upstream always requires an editor on Unix and rejects Windows.

pub mod args;

mod edit_config;
mod exec;
mod explain_config;
mod help;
mod list_actions;
mod list_colors;
mod list_fonts;
mod list_keybinds;
mod list_themes;
mod quit;
mod service;
mod show_config;
mod style;
mod validate_config;
mod version;

use anyhow::Result;

/// A special command selected by `+action` or a shorthand flag.
///
/// The declaration order matches `cli/ghostty.zig`; [`Action::ALL`] is used for
/// detection and name lookup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Action {
    /// Output the version and exit.
    Version,
    /// Output help information for the CLI or a configuration key.
    Help,
    /// List available fonts.
    ListFonts,
    /// List available keybinds.
    ListKeybinds,
    /// List available themes.
    ListThemes,
    /// List named RGB colors.
    ListColors,
    /// List keybind actions.
    ListActions,
    /// List configured terminal profiles.
    Profiles,
    /// Run a binding action in a running window.
    Exec,
    /// Attach to a paired Teal service over QUIC.
    Connect,
    /// Attach a GUI to a remote Teal service over SSH.
    Ssh,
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
    /// Use IPC to open a new tab.
    NewTab,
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
        Self::ListFonts,
        Self::ListKeybinds,
        Self::ListThemes,
        Self::ListColors,
        Self::ListActions,
        Self::Profiles,
        Self::Exec,
        Self::Connect,
        Self::Ssh,
        Self::SshCache,
        Self::EditConfig,
        Self::ShowConfig,
        Self::ExplainConfig,
        Self::ValidateConfig,
        Self::ShowFace,
        Self::CrashReport,
        Self::NewWindow,
        Self::NewTab,
        Self::ToggleQuickTerminal,
        Self::Quit,
        Self::Service,
    ];

    /// The `+action` spelling without the leading `+`.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Version => "version",
            Self::Help => "help",
            Self::ListFonts => "list-fonts",
            Self::ListKeybinds => "list-keybinds",
            Self::ListThemes => "list-themes",
            Self::ListColors => "list-colors",
            Self::ListActions => "list-actions",
            Self::Profiles => "profiles",
            Self::Exec => "action",
            Self::Ssh => "ssh",
            Self::Connect => "connect",
            Self::SshCache => "ssh-cache",
            Self::EditConfig => "edit-config",
            Self::ShowConfig => "show-config",
            Self::ExplainConfig => "explain-config",
            Self::ValidateConfig => "validate-config",
            Self::ShowFace => "show-face",
            Self::CrashReport => "crash-report",
            Self::NewWindow => "new-window",
            Self::NewTab => "new-tab",
            Self::ToggleQuickTerminal => "toggle-quick-terminal",
            Self::Quit => "quit",
            Self::Service => "service",
        }
    }

    /// Parse an action name, without the leading `+`.
    pub fn from_name(name: &str) -> Option<Self> {
        if name == "s" {
            return Some(Self::Service);
        }
        if name == "exec" {
            return Some(Self::Exec);
        }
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
            Self::ListFonts => "List installed fonts",
            Self::ListKeybinds => "List effective keybindings",
            Self::ListThemes => "List installed themes",
            Self::ListColors => "List X11 named colors",
            Self::ListActions => "List available keybind actions",
            Self::Profiles => "List terminal profiles",
            Self::Exec => "Run an action in a running Teal window",
            Self::Connect => "Attach to a paired service over QUIC",
            Self::Ssh => "Attach to a remote service over SSH",
            Self::SshCache => "Manage the SSH terminfo cache",
            Self::EditConfig => "Open the configuration file in an editor",
            Self::ShowConfig => "Print the effective configuration",
            Self::ExplainConfig => "Explain a configuration option or keybind action",
            Self::ValidateConfig => "Validate the configuration",
            Self::ShowFace => "Show which font face a codepoint uses",
            Self::CrashReport => "List or view crash reports",
            Self::NewWindow => "Open a new window",
            Self::NewTab => "Open a tab in a running Teal window",
            Self::ToggleQuickTerminal => "Toggle the quick terminal",
            Self::Quit => "Exit the resident Teal process",
            Self::Service => "Manage hosted sessions and remote access",
        }
    }

    /// Additional `+action` spellings accepted for this action.
    pub const fn aliases(self) -> &'static [&'static str] {
        match self {
            Self::Exec => &["exec"],
            Self::Service => &["s"],
            _ => &[],
        }
    }

    /// Whether the action is implemented and should be listed in help.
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
}

/// Run one action and return its process exit code.
///
/// A `--help`/`-h` anywhere on the command line selects the action's own help
/// text, mirroring upstream. `args` is the full argv without the executable
/// name; each command skips the `+action` token itself.
pub fn run_action(action: Action, args: &[String], help: bool) -> Result<u8> {
    if help && action != Action::Help {
        return help::run_action(action);
    }

    match action {
        Action::Version => version::run(),
        Action::Help => help::run(),
        Action::ListFonts => list_fonts::run(args),
        Action::ListKeybinds => list_keybinds::run(args),
        Action::ListThemes => list_themes::run(args),
        Action::ListColors => list_colors::run(args),
        Action::ListActions => list_actions::run(args),
        Action::Exec => exec::run(args),
        Action::NewTab => exec::new_tab(args),
        Action::Quit => quit::run(args),
        Action::Service => service::run(args),
        Action::Profiles => {
            use crate::input::binding::{Action as BindingAction, SplitDirection};

            let options = args::command_args(args);
            let direction = match options.as_slice() {
                [] => None,
                ["--split"] => Some(SplitDirection::default()),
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
        Action::Ssh | Action::Connect => {
            let args = args::command_args(args);
            let (host, id) = remote_target(&args)?;
            if let Ok(token) = std::env::var(crate::session::PANE_TOKEN_ENV) {
                let token: u64 = token.parse()?;
                let id = id.map(|id| id.to_string()).unwrap_or_default();
                crate::control::request(
                    None,
                    &format!("attach-{}\n{token}\n{host}\n{id}", action.name()),
                )?;
            } else {
                let target = if action == Action::Connect {
                    crate::remote::Target::Quic(host.into())
                } else {
                    crate::remote::Target::Ssh(host.into())
                };
                crate::app::run_remote(target, id)?;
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

pub(crate) fn remote_target<'a>(
    args: &[&'a str],
) -> Result<(&'a str, Option<crate::attachment::SessionName>)> {
    let target = match args {
        [host] => (host, None),
        [host, "--id", id] | ["--id", id, host] => (host, Some(id.parse()?)),
        [host, flag] if flag.starts_with("--id=") => (host, Some(flag[5..].parse()?)),
        _ => anyhow::bail!(
            "usage: teal +ssh HOST [--id NAME] or teal +connect HOST:PORT [--id NAME]"
        ),
    };
    anyhow::ensure!(
        !target.0.chars().any(char::is_control),
        "invalid remote address"
    );
    Ok((*target.0, target.1))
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
