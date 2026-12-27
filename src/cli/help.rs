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
    Action::Api,
    Action::EditConfig,
    Action::ShowConfig,
    Action::ExplainConfig,
    Action::ValidateConfig,
    Action::ListFonts,
    Action::ListKeybinds,
    Action::ListThemes,
    Action::ListColors,
    Action::Profiles,
    Action::Ssh,
    Action::Device,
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
    let _ = writeln!(out, "{} teal [+command] [options]", style.bold("Usage:"));
    out.push_str("       teal [options] -e <command> [args...]\n\n");
    let _ = writeln!(out, "{}", style.bold("Commands:"));
    for &action in HELP_ACTIONS {
        if !action.is_listed() {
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
        ("-h, --help", "Show general or command help"),
        ("--version", "Print version and build information"),
    ] {
        write_row(&mut out, plain, &style.bold(plain), description);
    }

    out.push('\n');
    let _ = writeln!(
        out,
        "{}",
        style.dim("Run `teal +<command> --help` for command-specific help.")
    );
    out
}

fn action_name(style: Style, action: Action) -> (String, String) {
    let name = format!("+{}", action.name());
    (name.clone(), style.bold(&name))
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

Show general help about Teal and list the available commands.
Recognized as either `+help`, `--help`, or `-h`."
        }
        Action::ListFonts => {
            "\
Usage: teal +list-fonts [options]

List monospaced fonts, or all matching fonts with --family.

Options:
  --family=<name>  Only show families whose name contains <name>
  --style=<name>   Only show faces with a matching style
  --bold           Only show bold (or heavier) faces
  --italic         Only show italic/oblique faces"
        }
        Action::ListKeybinds => {
            "\
Usage: teal +list-keybinds [options]

List single-action bindings. Chains and leader sequences are omitted.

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
        Action::Api => {
            "\
Usage: teal +api [options] [PATH ...]               Read values, e.g. context.cwd
       teal +api [options] list [-q]               List API (-q: names only)
       teal +api [options] describe [NAME ...]     Show schemas
       teal +api [options] call METHOD [JSON | @FILE | -]

  --json                 Machine output; includes schemas with list
  --pid=PID | --service  Choose a resident owner or the headless service
  --target=ID | --self   Select a terminal (actions default to their origin)

  teal +api call terminal.read
  teal +api --json call terminal.search '{\"query\":\"error\"}'"
        }
        Action::EditConfig => {
            "\
Usage: teal +edit-config

Open or create the config using $VISUAL, $EDITOR, or the default editor."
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
With --split, output display-name/action pairs for a picker; the selected ID
is returned to the origin with teal +api call action.submit. The default
direction is auto.

Profile keys:
  command      Required launch command
  name         Display name (defaults to the filename)
  environment  Optional: local, wsl, or remote
  distro       Optional WSL distribution; requires environment = wsl"
        }
        Action::Device => {
            "\
Usage: teal +device host [IP:PORT] [--invite]
       teal +device serve [IP:PORT]
       teal +device check host|NAME
       teal +device invite | cancel | list | stop
       teal +device suspend|resume|revoke|replace DEVICE_ID
       teal +device join NAME [IP:PORT | --stdin]
       teal +device connect NAME [--id SESSION]
       teal +device logout|forget NAME
       teal +device create NAME [PARENT_HEX HANDLE_HEX | --init-parent]
       teal +device delete-key NAME --confirm

On the host run teal +device host once to start the listener in the background.
On a viewer run teal +ssh NAME: the first connection asks for the host ACCOUNT
password after confirming its TPM host fingerprint, enrolls the viewer's TPM
key for permanent owner access, and subsequent connections use fast mTLS.
--invite/--join redeem a legacy private invitation for recovery instead.
Serve stays in the foreground. Both listener forms default to the routed
IPv4 address on TCP and UDP port 4443 (or pass IP:PORT, or HOST:PORT on +ssh).
Teal creates missing TPM keys automatically. On Linux it reuses a compatible
standard owner storage root or creates one; --init-parent requests that
explicitly. Check NAME tests login and QUIC without opening a shell.
Logout disconnects this GUI's panes. Forget removes only the local profile.
Deleting a key is irreversible. Stop ends the whole per-user service."
        }
        Action::Ssh => {
            "\
Usage: teal +ssh HOST [--auth=ssh|device|auto] [--id NAME]
       teal +ssh PROFILE --join [--id NAME]
       teal +ssh HOST --list
       teal +ssh HOST --edit
       teal +ssh HOST --kill <NAME|*>
       teal +ssh HOST --stop

Attach to a remote Teal service or manage its sessions.
With the default ssh-auth = auto, an existing device profile connects with
fast TPM mTLS. With no profile, Teal connects to the host's native listener,
confirms the host fingerprint, prompts for the host account password, enrolls
this viewer, and then connects. If no native listener is reachable, auto uses
SSH as before. --auth=device requires native access with no SSH fallback;
--auth=ssh forces SSH. --join redeems a legacy private invitation instead.
Device login uses TPM and never falls back to SSH after a native authentication
failure or host-key mismatch.
Session management commands always use SSH.

From a Teal pane, attaching replaces that pane; closing the connection
returns to the local shell. From outside Teal, attaching opens a window.
With SSH, HOST is an alias or user@hostname. The Unix target must have teal with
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
When you disconnect, shells that received input or were renamed stay running.
Untouched shells are discarded. New sessions have numeric names.

Drop regular files into an attached pane to copy them to a private temporary
directory on the host. Teal offers the host paths to Kitty drop targets or
pastes quoted paths without pressing Enter. Files last until the session ends.
Requires an updated viewer and service. Up to 64 regular files per drop, of
any type or size, subject to available host storage. Directories and symlinks
are excluded. System OpenSSH needs connection sharing or noninteractive login.

Session management:
  --list       List sessions on HOST
  --edit       Open a local action terminal for HOST without attaching.
               Outside Teal this opens a dedicated editor window.
               Edit name fields, save and exit. Use a waiting editor command
               (editor setting, VISUAL or EDITOR). Deleting a section does
               not end a session. Use the new name with --id or --kill.
               Bind edit_sessions for the focused host or edit_sessions:HOST
               for a specific host. The name * is reserved.
  --kill NAME  End one session
  --kill '*'   End all sessions and leave the service running
  --stop       Stop the SSH user's service and end all its sessions"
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
        Action::ToggleQuickTerminal => {
            "\
Usage: teal +toggle-quick-terminal

Teal's quick terminal is not implemented yet."
        }
        Action::Service => {
            "\
Usage: teal +service edit
Edit this machine's running session names. For a remote host use +ssh HOST --edit."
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
    fn lists_only_public_actions() {
        let text = render(Style::plain());
        for action in Action::ALL {
            if action.is_listed() {
                assert!(
                    text.contains(&format!("+{}", action.name())),
                    "missing action +{}",
                    action.name()
                );
            } else {
                assert!(
                    !text.contains(&format!("+{}", action.name())),
                    "internal or stub action +{} should not be advertised",
                    action.name()
                );
            }
        }
    }

    #[test]
    fn help_stays_plain_when_style_is_disabled() {
        let text = render(Style::plain());
        assert!(!text.contains('\x1b'));
        assert!(text.contains("Usage: teal [+command] [options]"));
        assert!(text.contains("  +ssh"));
        assert!(!text.contains("+service"));
        assert!(!text.contains("+action"));
        assert!(!text.contains("+list-actions"));
    }

    #[test]
    fn styling_is_limited_to_names_and_hint() {
        let text = render(Style::forced());
        assert!(text.contains("\x1b[1m+api\x1b[0m"));
        assert!(text.contains("Query the running owner's API"));
        assert!(
            text.contains("\x1b[2mRun `teal +<command> --help` for command-specific help.\x1b[0m")
        );
    }
}
