//! Help pages share the same layout in a terminal and in redirected output.

use std::fmt::Write as _;

use anyhow::Result;

use super::{Action, style::Style};

pub(super) const HELP_ACTIONS: &[Action] = &[
    Action::Help,
    Action::Version,
    Action::Api,
    Action::Config,
    Action::List,
    Action::Profiles,
    Action::Ssh,
    Action::Quit,
];

pub(super) fn run(action: Action, args: &[&str]) -> Result<u8> {
    print!("{}", render(action, args, Style::stdout()));
    Ok(0)
}

struct Help {
    out: String,
    style: Style,
}

impl Help {
    fn usage(&mut self, forms: &str) {
        let usage = self.style.bold("Usage:");
        for (index, form) in forms.lines().enumerate() {
            let prefix = if index == 0 { &usage } else { "      " };
            let _ = writeln!(self.out, "{prefix} teal {form}");
        }
    }

    fn section(&mut self, title: &str) {
        let _ = writeln!(self.out, "\n{}", self.style.bold(title));
    }

    fn row(&mut self, name: &str, description: &str) {
        // Measure the plain label before applying ANSI styling.
        let padding = 18usize.saturating_sub(name.chars().count());
        let name = self.style.bold(name);
        let _ = writeln!(self.out, "  {name}{:padding$}  {description}", "");
    }

    fn text(&mut self, text: &str) {
        let _ = writeln!(self.out, "\n{text}");
    }

    fn note(&mut self, text: &str) {
        self.text(&self.style.dim(text));
    }

    fn annotated(&mut self, name: &str, description: &str, hint: &str) {
        self.row(name, &format!("{description} {}", self.style.dim(hint)));
    }

    fn examples(&mut self, commands: &[&str]) {
        self.section("Examples:");
        for command in commands {
            let _ = writeln!(self.out, "  teal {command}");
        }
    }
}

fn render(action: Action, args: &[&str], style: Style) -> String {
    let mut h = Help {
        out: String::new(),
        style,
    };
    match action {
        Action::Help => {
            h.out.push_str("Teal terminal emulator\n\n");
            h.usage("[+command] [options]\n[options] -e <command> [args...]");
            h.section("Commands:");
            for &command in HELP_ACTIONS {
                h.row(&format!("+{}", command.name()), command.summary());
            }
            h.section("Options:");
            h.row("-e <command>...", "Run a command in the terminal");
            h.row("--<key>=<value>", "Override a configuration option");
            h.row("-h, --help", "Show general or command help");
            h.row("--version", "Print version and build information");
            h.note("Run `teal +<command> --help` for command-specific help.");
        }
        Action::Config | Action::List => {
            let name = action.name();
            h.usage(&format!("+{name} <command> [options]"));
            h.section("Commands:");
            for &(command, child) in action.children() {
                h.row(command, child.summary());
            }
            h.note(&format!("Run `teal +{name} <command> --help` for options."));
        }
        Action::Version => {
            h.usage("+version");
            h.text("Print version and build information.");
            h.note("Also available as `teal --version`.");
        }
        Action::ListFonts => {
            h.usage("+list fonts [options]");
            h.section("Options:");
            h.row("--family=<name>", "Match part of a font family name");
            h.row("--style=<name>", "Filter by face style");
            h.row("--bold", "Show bold or heavier faces");
            h.row("--italic", "Show italic or oblique faces");
            h.note("Without --family, only monospaced fonts are listed.");
        }
        Action::ListKeybinds => {
            h.usage("+list keybinds [options]");
            h.section("Options:");
            h.row("--default", "Show built-in keybindings");
            h.note("Only single actions are listed. Chains and leader sequences are omitted.");
        }
        Action::ListThemes => {
            h.usage("+list themes [options]");
            h.section("Options:");
            h.row("--path", "Show each theme's file path");
            h.row("--color=<mode>", "Filter by background: dark, light or all");
            h.note("Teal checks your config's themes folder and TEAL_RESOURCES_DIR/themes.");
        }
        Action::ListColors => {
            h.usage("+list colors");
            h.text("List X11 color names and RGB values.");
        }
        Action::EditConfig => {
            h.usage("+config edit");
            h.text("Open the configuration file, creating it if needed.");
            h.note("Teal checks $VISUAL, then $EDITOR, then the system default.");
        }
        Action::ShowConfig => {
            h.usage("+config show [options]");
            h.section("Options:");
            h.row("--all", "Show every effective setting");
            h.row("--default", "Show the built-in defaults");
            h.note("Without options, Teal shows only settings that differ from the defaults.");
        }
        Action::ExplainConfig => {
            h.usage("+config get <key>[=<value>]\n+config get --keybind=<action>");
            h.text("Read a setting or preview an override without saving it.");
            h.examples(&["+config get font-size", "+config get font-size=14"]);
        }
        Action::ValidateConfig => {
            h.usage("+config validate [path]");
            h.text("Check a file or the current configuration.");
            h.note("Success is silent. Errors go to stderr with exit status 1.");
        }
        Action::Api => {
            h.usage("+api [options] [<path>...]\n+api [options] <command> [args...]");
            h.section("Commands:");
            h.row("list [-q]", "List API entries, or just their names with -q");
            h.row("describe [name]...", "Show schemas for one or more entries");
            h.row(
                "call <method>",
                "Call a method with optional JSON arguments",
            );
            h.section("Options:");
            h.row("--json", "Print JSON and include schemas with list");
            h.row("--pid=<pid>", "Query a running Teal process");
            h.row("--service", "Query the headless service");
            h.row("--target=<id>", "Select a terminal by ID");
            h.row("--self", "Select the calling terminal");
            h.examples(&[
                "+api context.cwd",
                "+api call terminal.read",
                r#"+api --json call terminal.search '{"query":"error"}'"#,
            ]);
            h.note("Pass JSON after the method, use @file, or read from stdin with -.");
        }
        Action::Profiles => {
            h.usage("+profiles [--split[=<direction>]]");
            h.text("List profiles from the profiles/ folder in your configuration directory.");
            h.section("Options:");
            h.annotated(
                "--split",
                "Print name and action pairs for a picker",
                "(default: auto)",
            );
            h.section("Profile keys:");
            h.row("command", "Launch command (required)");
            h.row("name", "Display name, defaulting to the filename");
            h.row("environment", "Choose local, wsl or remote");
            h.row("distro", "Select a distribution for wsl");
            h.note("Columns: ID (filename), display name, environment and command, split by tabs.");
        }
        Action::Ssh => {
            h.usage("+ssh <host> [options]\n+ssh --devices [command]");
            h.section("Connect:");
            h.row("--id <name>", "Open or resume a named session");
            h.annotated(
                "--auth=<mode>",
                "Choose auto, device or ssh",
                "(default: auto)",
            );
            h.section("Sessions (SSH):");
            h.row("--list", "List sessions on the host");
            h.row("--edit", "Rename sessions in your editor");
            h.row("--kill <name>", "End one session, or use '*' to end all");
            h.row("--stop", "Stop the remote service and end all sessions");
            h.section("Devices:");
            h.row("--devices", "List devices enrolled on this machine");
            h.row("--devices --help", "Show host setup and device commands");
            h.examples(&["+ssh home", "+ssh ada@lab --id work"]);
            h.note("Auto tries device login first. A rejected login never falls back to SSH.");
        }
        Action::Device => device(&mut h, args.first().copied()),
        Action::Quit => {
            h.usage("+quit --no-persist [--pid=<pid>]");
            h.section("Options:");
            h.row(
                "--no-persist",
                "Exit without saving workspace state (required)",
            );
            h.row("--pid=<pid>", "Select a running Teal process");
            h.note("Closing a window normally leaves the workspace running.");
        }
        Action::Service => {
            h.usage("+service edit");
            h.text("Rename sessions on this machine.");
            h.note("For a remote host, use `teal +ssh <host> --edit`.");
        }
        Action::ShowFace
        | Action::SshCache
        | Action::CrashReport
        | Action::NewWindow
        | Action::ToggleQuickTerminal => {
            h.usage(&format!("+{}", action.name()));
            h.text("This command is not implemented yet.");
        }
    }
    h.out
}

fn device(h: &mut Help, command: Option<&str>) {
    match command {
        Some("create") => {
            h.usage("+ssh --devices create <name> [--init-parent]\n+ssh --devices create <name> <parent-hex> <handle-hex>");
            h.note("On Linux, use --init-parent to initialize the TPM storage parent.");
        }
        Some("delete-key") => {
            h.usage("+ssh --devices delete-key <name> --confirm");
            h.text("Permanently delete a TPM key. Forget its profile first.");
        }
        Some("connect") => {
            h.usage("+ssh --devices connect <host> [--id <name>]");
            h.text("Connect using a saved device profile.");
            h.note("For first-time setup, run `teal +ssh <host>`.");
        }
        _ => {
            h.usage("+ssh --devices [command]");
            h.section("On the host:");
            h.annotated(
                "host [ip:port]",
                "Listen in the background",
                "(default port: 4443)",
            );
            h.row("serve [ip:port]", "Listen in the foreground");
            h.row("check host", "Show the listener address");
            h.annotated("list", "List enrolled devices", "(default)");
            h.row("suspend <id>", "Disconnect a device and block login");
            h.row("resume <id>", "Allow the device to log in again");
            h.row("revoke <id>", "Permanently remove the enrollment");
            h.row("stop", "Stop the entire local service");
            h.section("On the viewer:");
            h.row("connect <host>", "Connect using a saved device profile");
            h.row("check <host>", "Test device login without opening a shell");
            h.row("logout <host>", "Disconnect this app's panes from the host");
            h.row("forget <host>", "Remove the local profile and keep its key");
            h.section("TPM keys:");
            h.annotated(
                "create <name>",
                "Create a key manually",
                "(see create --help)",
            );
            h.row(
                "delete-key <name>",
                "Permanently delete a key (requires --confirm)",
            );
            h.note("Enroll with `teal +ssh <host>` on the viewer. Keys are created automatically.\nUse a unique ID prefix (4+ hex digits). Hostnames are supplied by viewers.");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_only_public_actions() {
        let text = render(Action::Help, &[], Style::plain());
        for &action in Action::ALL {
            assert_eq!(
                text.contains(&format!("+{}", action.name())),
                action.is_listed()
            );
        }
        assert!(text.contains("Usage: teal [+command] [options]"));
        assert!(text.contains("  +ssh"));
    }

    #[test]
    fn styling_preserves_plain_layout() {
        let check = |action, args: &[&str]| {
            let plain = render(action, args, Style::plain());
            let styled = render(action, args, Style::forced());
            assert!(!plain.contains('\x1b'));
            assert!(plain.ends_with('\n') && !plain.ends_with("\n\n"));
            assert!(
                plain
                    .lines()
                    .all(|line| line.len() < 80 && line.trim_end() == line),
                "{plain}"
            );
            assert!(styled.contains("\x1b[1mUsage:\x1b[0m"));
            let stripped = styled
                .replace("\x1b[1m", "")
                .replace("\x1b[2m", "")
                .replace("\x1b[0m", "");
            assert_eq!(stripped, plain);
        };
        for &action in Action::ALL {
            check(action, &[]);
        }
        for command in ["create", "connect", "delete-key"] {
            check(Action::Device, &[command]);
        }
    }

    #[test]
    fn hints_are_dim_but_consequences_stay_visible() {
        let text = render(Action::Device, &[], Style::forced());
        assert!(text.contains("\x1b[2mEnroll with"));
        assert!(text.contains("List enrolled devices \x1b[2m(default)\x1b[0m"));
        assert!(text.contains("\x1b[1mrevoke <id>\x1b[0m"));
        assert!(text.contains("  Permanently remove the enrollment\n"));
    }
}
