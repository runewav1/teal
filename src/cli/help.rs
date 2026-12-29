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
        write_row(
            &mut out,
            style,
            &format!("+{}", action.name()),
            action.summary(),
        );
    }

    out.push('\n');
    let _ = writeln!(out, "{}", style.bold("Options:"));
    for (plain, description) in [
        ("-e <command>...", "Run a command in the terminal"),
        ("--<key>=<value>", "Override a configuration option"),
        ("-h, --help", "Show general or command help"),
        ("--version", "Print version and build information"),
    ] {
        write_row(&mut out, style, plain, description);
    }

    out.push('\n');
    let _ = writeln!(
        out,
        "{}",
        style.dim("Run `teal +<command> --help` for command-specific help.")
    );
    out
}

fn write_row(out: &mut String, style: Style, plain: &str, description: &str) {
    let styled = style.bold(plain);
    let padding = " ".repeat(COLUMN_WIDTH.saturating_sub(plain.chars().count()));
    let _ = writeln!(out, "  {styled}{padding}  {description}");
}

pub(super) fn device(command: Option<&str>) -> Result<u8> {
    let usage = Style::stdout().bold("Usage:");
    match command {
        Some("create") => println!(
            "{usage} teal +ssh --devices create <name> [--init-parent]
       teal +ssh --devices create <name> <parent-hex> <handle-hex>

On Linux, use --init-parent to initialize the TPM storage parent."
        ),
        Some("delete-key") => println!(
            "{usage} teal +ssh --devices delete-key <name> --confirm\n\n\
             Permanently delete a TPM key. Forget its profile first."
        ),
        Some("connect") => println!(
            "{usage} teal +ssh --devices connect <host> [--id <name>]\n\n\
             Use a saved profile. For first-time setup, run `teal +ssh <host>`."
        ),
        _ => return run_action(Action::Device),
    }
    Ok(0)
}

fn remote_help(action: Action, style: Style) -> String {
    let usage = if action == Action::Ssh {
        "teal +ssh <host> [options]\n       teal +ssh --devices [command]"
    } else {
        "teal +ssh --devices [command]"
    };
    let mut out = format!("{} {usage}\n", style.bold("Usage:"));
    let mut section = |title: &str, rows: &[(&str, &str)]| {
        let _ = writeln!(out, "\n{}", style.bold(title));
        for &(name, description) in rows {
            write_row(&mut out, style, name, description);
        }
    };
    if action == Action::Ssh {
        section(
            "Connect:",
            &[
                ("--id <name>", "Open or resume a named session"),
                ("--auth=<mode>", "Choose auto (default), device or ssh"),
            ],
        );
        section(
            "Sessions (SSH):",
            &[
                ("--list", "List sessions on the host"),
                ("--edit", "Rename sessions in your editor"),
                ("--kill <name>", "End one session, or use '*' to end all"),
                ("--stop", "Stop the remote service and end all sessions"),
            ],
        );
        section(
            "Devices:",
            &[
                ("--devices", "List devices enrolled on this machine"),
                ("--devices --help", "Show host setup and device commands"),
            ],
        );
        section(
            "Examples:",
            &[
                ("teal +ssh home", "Connect using an SSH alias"),
                ("teal +ssh ada@lab", "Connect as ada on lab"),
            ],
        );
        out.push_str(
            "\nAuto tries device login first. A rejected login never falls back to SSH.\n",
        );
    } else {
        section(
            "On the host:",
            &[
                (
                    "host [ip:port]",
                    "Start listening in the background (port 4443)",
                ),
                ("serve [ip:port]", "Listen in the foreground"),
                ("check host", "Show the listener address"),
                ("list", "List enrolled devices (default)"),
                ("suspend <id>", "Disconnect a device and block login"),
                ("resume <id>", "Allow the device to log in again"),
                ("revoke <id>", "Permanently remove the enrollment"),
                ("stop", "Stop the entire local service"),
            ],
        );
        section(
            "On the viewer:",
            &[
                ("connect <host>", "Connect using a saved device profile"),
                ("check <host>", "Test device login without opening a shell"),
                ("logout <host>", "Disconnect this app's panes from the host"),
                ("forget <host>", "Remove the local profile and keep its key"),
            ],
        );
        section(
            "TPM keys:",
            &[
                ("create <name>", "Create a key manually (see create --help)"),
                (
                    "delete-key <name>",
                    "Permanently delete a key (requires --confirm)",
                ),
            ],
        );
        out.push_str(
            "\nEnroll with `teal +ssh <host>` on the viewer. Keys are created automatically.\n",
        );
        out.push_str(
            "Use a unique ID prefix (4+ hex digits). Hostnames are supplied by viewers.\n",
        );
    }
    out
}

/// Print help for one action.
pub fn run_action(action: Action) -> Result<u8> {
    let text = match action {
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
        Action::Device | Action::Ssh => {
            print!("{}", remote_help(action, Style::stdout()));
            return Ok(0);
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
    };
    println!("{text}");
    Ok(0)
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
