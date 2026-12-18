//! `+help` / `--help`.
//!
//! Ports `src/cli/help.zig` and the per-action help dispatch in
//! `src/cli/ghostty.zig`. The upstream help strings are generated from Zig doc
//! comments; Teal keeps a small hand-written table instead.
//!
//! # Divergence from Ghostty
//!
//! - Help text is hand-written and only covers options Teal implements.
//! - There is no `help_strings` comptime table; [`run_action`] matches on
//!   [`Action`].

use std::fmt::Write as _;

use anyhow::Result;

use super::Action;
use super::style::Style;

/// Width of the left-hand name column in help listings.
const COLUMN_WIDTH: usize = 18;

/// Actions shown in general help, in reading order. Stub actions are
/// intentionally omitted until they are implemented.
const HELP_ACTIONS: &[Action] = &[
    Action::Help,
    Action::Version,
    Action::Exec,
    Action::NewTab,
    Action::EditConfig,
    Action::ShowConfig,
    Action::ExplainConfig,
    Action::ValidateConfig,
    Action::ListFonts,
    Action::ListKeybinds,
    Action::ListThemes,
    Action::ListColors,
    Action::ListActions,
    Action::Profiles,
    Action::Service,
    Action::Connect,
    Action::Ssh,
    Action::Quit,
];

/// Print general help.
pub fn run() -> Result<u8> {
    print!("{}", render(Style::stdout()));
    Ok(0)
}

fn render(style: Style) -> String {
    let mut out = String::new();
    out.push_str("Teal terminal emulator\n\n");
    let _ = writeln!(out, "{} teal [+action] [options]", style.bold("Usage:"));
    out.push_str("       teal [options] -e <command> [args...]\n\n");
    out.push_str(
        "Run the Teal terminal emulator or a helper action. Any configuration key\n\
         can be overridden with --<key>=<value> using config-file syntax.\n\n",
    );

    let _ = writeln!(out, "{}", style.bold("Actions:"));
    for &action in HELP_ACTIONS {
        if !action.is_implemented() {
            continue;
        }
        let (plain, styled) = action_name(style, action);
        write_row(&mut out, &plain, &styled, action.summary());
    }

    out.push('\n');
    let _ = writeln!(out, "{}", style.bold("Options:"));
    for (plain, description) in [
        ("-e <command>...", "Run a command in the terminal"),
        ("--<key>=<value>", "Override a configuration option"),
        ("-h, --help", "Show this help or an action's help"),
        ("--version", "Print version and build information"),
    ] {
        write_row(&mut out, plain, &style.bold(plain), description);
    }

    out.push('\n');
    let _ = writeln!(
        out,
        "{}",
        style.dim("Run `teal +<action> --help` for action-specific help.")
    );
    out
}

fn action_name(style: Style, action: Action) -> (String, String) {
    let name = format!("+{}", action.name());
    let mut plain = name.clone();
    let mut styled = style.bold(&name);
    for alias in action.aliases() {
        let alias = format!(", +{alias}");
        plain.push_str(&alias);
        styled.push_str(&style.dim(&alias));
    }
    (plain, styled)
}

fn write_row(out: &mut String, plain: &str, styled: &str, description: &str) {
    let padding = " ".repeat(COLUMN_WIDTH.saturating_sub(plain.chars().count()));
    let _ = writeln!(out, "  {styled}{padding}  {description}");
}

/// Print help for one action.
pub fn run_action(action: Action) -> Result<u8> {
    println!("{}", help_text(action));
    Ok(0)
}

/// The help text for one action.
pub const fn help_text(action: Action) -> &'static str {
    match action {
        Action::Version => {
            "\
Usage: teal +version

Show the version and build information for Teal.
Recognized as either `+version` or `--version`."
        }
        Action::Help => {
            "\
Usage: teal +help

Show general help about Teal and list the available actions.
Recognized as either `+help`, `--help`, or `-h`."
        }
        Action::ListFonts => {
            "\
Usage: teal +list-fonts [options]

List the fonts available through Teal's system font discovery.

When executed with no options, monospaced fonts are listed, sorted by
family name and then face name. With `--family`, matching families are
listed in discovery order.

Options:
  --family=<name>  Only show families whose name contains <name>
  --style=<name>   Only show faces with a matching style
  --bold           Only show bold (or heavier) faces
  --italic         Only show italic/oblique faces"
        }
        Action::ListKeybinds => {
            "\
Usage: teal +list-keybinds [options]

List the effective keybindings in `keybind = trigger=action` form.

Only single-action leaf bindings are representable. Chained actions and
leader sequences are omitted.

Options:
  --default  List the built-in defaults instead of the loaded config
  --docs     Accepted for compatibility; documentation is not printed
  --plain    Accepted for compatibility; output is always plain"
        }
        Action::ListThemes => {
            "\
Usage: teal +list-themes [options]

List themes from the user theme directory (~/.teal/themes on Windows) and
TEAL_RESOURCES_DIR/themes.

Options:
  --path                 Show the full path to each theme
  --plain                Accepted for compatibility; output is always plain
  --color=<all|dark|light>
                         Filter themes by background luminance"
        }
        Action::ListColors => {
            "\
Usage: teal +list-colors [options]

List the X11 named RGB colors.

Options:
  --plain  Accepted for compatibility; output is always plain"
        }
        Action::ListActions => {
            "\
Usage: teal +list-actions [options]

List named actions available for keybindings.
User actions are listed as run_action:<name> from ~/.teal/actions/<name>/.
Use run.ps1 or run.exe on Windows, or run.sh or an executable run on Unix.

Options:
  --docs       Include each command's title and description
  --ids        Print executable IDs, including arguments such as new_split:right
  --format=picker
               Print one row per action: display label, tab, executable ID
  --available  Query the running window for actions available now
  --pid=PID    Select the running Teal process (defaults to the calling pane's Teal)"
        }
        Action::Exec => {
            "\
Usage: teal +action [--pid=PID] <ACTION | --stdin>
       teal +action --paste --stdin
       teal +action --paste=TEXT

Run an action in a running Teal window. +exec is an alias.
Use an ID (new_split:right) or a display label (Split Right).
With --stdin, read one ID, display label, or --format=picker row; empty input does nothing.
By default the action uses the calling pane's Teal process and that window's current focus.
Inside an action terminal, it submits one result for the originating pane on successful exit.
Use --paste to return UTF-8 text (up to 1 MiB) without submitting it.
Text with line breaks or tabs requires bracketed paste in the originating application.
Scripts can use TEAL_EXE, TEAL_ACTION_SHELL, and TEAL_ACTION_CWD (when known).
In PowerShell, use a pipeline or pipe a direct submission to Out-Null so it finishes before the script exits."
        }
        Action::EditConfig => {
            "\
Usage: teal +edit-config

Open the default configuration file with $VISUAL, $EDITOR, or the OS
default editor. The file and its parent directory are created when
missing.

This command does not reload a running Teal instance."
        }
        Action::ShowConfig => {
            "\
Usage: teal +show-config [options]

Print the effective configuration in a valid configuration file format.

Options:
  --default       Show the built-in defaults instead of the loaded config
  --changes-only  Only show values that differ from the defaults (default: true)
  --docs          Accepted for compatibility; documentation is not printed
  --no-pager      Accepted for compatibility; there is no pager"
        }
        Action::ExplainConfig => {
            "\
Usage: teal +explain-config <option>[=<value>]
       teal +explain-config --option=<option>
       teal +explain-config --keybind=<action>

Report the effective value of a configuration option. When a value is
given (`font-size=14`), it is applied first, so the resulting value is
the one that would take effect with that override.

Options:
  --option=<name>   Look up a configuration option
  --keybind=<name>  Explain a keybind action instead
  --no-pager        Accepted for compatibility; there is no pager"
        }
        Action::ValidateConfig => {
            "\
Usage: teal +validate-config [options]

Load and finalize the configuration and print any diagnostics. Exits
with status 1 when at least one diagnostic was produced.

Options:
  --config-file=<path>  Validate a specific file instead of the default"
        }
        Action::ShowFace => {
            "\
Usage: teal +show-face <codepoint>

Not implemented yet. The font layer does not expose codepoint-to-face
diagnostics through the CLI."
        }
        Action::Profiles => {
            "\
Usage: teal +profiles [--split[=DIRECTION]]

List terminal profiles from the profiles/ folder in Teal's user config
directory. Each UTF-8 file is one profile; its filename is its ID.
Output columns: ID, display name, environment, command (tab-separated).
With --split, output display-name/action pairs for a picker whose selection
is passed to teal +action --stdin. The default direction is auto.

Profile keys:
  command      Required launch command
  name         Display name (defaults to the filename)
  environment  Optional: local, wsl, or remote
  distro       Optional WSL distribution; requires environment = wsl"
        }
        Action::Connect => {
            "\
Usage: teal +connect HOST:PORT [--id NAME]

Attach to a paired Teal service over QUIC (UDP). Use [IPv6]:PORT for IPv6.
Run teal +service identity on each machine. Exchange the public identities
over a trusted channel. Authorizing a client grants shell access as your user.

On the host:
  teal +service authorize CLIENT_IDENTITY
  teal +service listen IP:PORT
On the client:
  teal +service trust HOST:PORT SERVER_IDENTITY
  teal +connect HOST:PORT

Use --id to take over a named session. Without it, a busy session stays
attached and Teal can create a new one. Run the command again to reconnect."
        }
        Action::Ssh => {
            "\
Usage: teal +ssh HOST [--id NAME]

Attach to a remote Teal service over SSH. From a Teal pane, this
attaches in that pane; closing the connection returns to the local shell.
From outside Teal, this opens a standalone window.
HOST is an SSH alias or user@hostname. The Unix target must have teal with
bridge support on the SSH command path. The remote bridge starts the service
as the SSH user if needed. No sudo is required.
Teal uses embedded SSH by default. Set ssh-backend = openssh in Teal's
config for system SSH, including jump hosts and advanced OpenSSH options.
The embedded client reads ~/.ssh/config and verifies ~/.ssh/known_hosts.
It supports key files, agents, passwords and keyboard-interactive login.
In a Teal pane, type your response to the hidden prompt and press Enter,
or press Esc to cancel. Standalone launches use SSH_ASKPASS or a terminal.
The initial snapshot must arrive within two minutes. Remote shell startup
scripts must keep stdout clear for the binary attachment stream.
Without --id, Teal starts a new PTY when any session has a viewer or no session
is running. Otherwise it resumes the most recently created running session.
Use --id with a session name from teal +service list on the target.
Closing the window disconnects the viewer and leaves the remote shell running."
        }
        Action::SshCache => {
            "\
Usage: teal +ssh-cache [options]

Not implemented yet. Teal has no SSH terminfo cache."
        }
        Action::CrashReport => {
            "\
Usage: teal +crash-report [options]

Not implemented yet. Teal has no crash reporter."
        }
        Action::NewWindow => {
            "\
Usage: teal +new-window

Opening a new window over IPC is not implemented yet."
        }
        Action::NewTab => {
            "\
Usage: teal +new-tab [--pid=PID]

Open a tab in the running Teal window. Equivalent to teal +action new_tab."
        }
        Action::ToggleQuickTerminal => {
            "\
Usage: teal +toggle-quick-terminal

Teal's quick terminal is not implemented yet."
        }
        Action::Service => {
            "\
Usage: teal +service COMMAND
Alias: teal +s

Local: start | status | stop | new | list | kill NAME | kill -A
SSH relay: connect HOST [--id NAME]
Native QUIC: identity | authorize CLIENT_IDENTITY | authorized | revoke FINGERPRINT
             listen IP:PORT | unlisten | trust HOST:PORT SERVER_IDENTITY | untrust HOST:PORT

Listening is opt-in until unlisten or service shutdown. Use unlisten before
changing authorized clients. This disconnects native viewers and keeps PTYs
alive. Authorization grants shell access. See teal +connect --help for pairing.

Start, inspect, or stop a local headless Teal process.
Stopping the service ends all of its PTYs.
Use new to start another PTY and list to show active session names.
Use kill NAME to end one session or kill -A to end all sessions and keep
the service running. A name beginning with a dash must follow kill --.
Default names are user@hostname::N. Rename by editing the matching line in
sessions/HOST/USER/list under the service host's Teal config directory.
Keep line order and count intact: the line number identifies the session.
Exited sessions become blank slots. Keep those lines to avoid reusing IDs.

Connect opens the binary attachment protocol on stdin/stdout using ssh-backend.
The Unix target needs teal with bridge support on its SSH command path.
Connect starts the remote user's service if needed. On Unix, if SSH and
desktop sessions see different services, set TEAL_RUNTIME_DIR to the same
private, user-owned directory in both environments."
        }
        Action::Quit => {
            "\
Usage: teal +quit --no-persist [--pid=PID]

Exit the running Teal process. Ordinary quit bindings and closing the window
only detach the renderer and keep the resident workspace alive.

Options:
  --no-persist  Exit without saving workspace state
  --pid=PID     Select a running Teal process (defaults to the calling pane's
                Teal when run inside one, otherwise the resident instance)"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_only_implemented_actions() {
        let text = render(Style::plain());
        for action in Action::ALL {
            if action.is_implemented() {
                assert!(
                    text.contains(&format!("+{}", action.name())),
                    "missing action +{}",
                    action.name()
                );
            } else {
                assert!(
                    !text.contains(&format!("+{}", action.name())),
                    "stub action +{} should not be advertised",
                    action.name()
                );
            }
        }
    }

    #[test]
    fn help_stays_plain_when_style_is_disabled() {
        let text = render(Style::plain());
        assert!(!text.contains('\x1b'));
        assert!(text.contains("Usage: teal [+action] [options]"));
        assert!(text.contains("  +service, +s"));
    }

    #[test]
    fn styling_is_limited_to_names_aliases_and_hint() {
        let text = render(Style::forced());
        assert!(text.contains("\x1b[1m+action\x1b[0m\x1b[2m, +exec\x1b[0m"));
        assert!(text.contains("Run an action in a running Teal window"));
        assert!(
            text.contains("\x1b[2mRun `teal +<action> --help` for action-specific help.\x1b[0m")
        );
    }
}
