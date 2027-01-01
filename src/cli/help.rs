//! Help pages share the same layout in a terminal and in redirected output.

use std::fmt::Write as _;

use anyhow::Result;

use super::{Action, style::Style};

mod device;

pub(super) const HELP_ACTIONS: &[Action] = &[
    Action::Help,
    Action::Version,
    Action::Api,
    Action::Config,
    Action::List,
    Action::Ssh,
    Action::Quit,
];

pub(super) fn run(action: Action) -> Result<u8> {
    print!("{}", render(action, Style::stdout()));
    Ok(0)
}

pub(super) fn run_device(args: &[&str]) -> Result<u8> {
    print!("{}", render_device(args, Style::stdout()));
    Ok(0)
}

/// Concise `usage:` lines for `teal +ssh --devices` arguments.
pub(super) fn device_usage(args: &[&str]) -> String {
    device::usage(args)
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
        super::output::row(&mut self.out, self.style, name, description);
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

fn render(action: Action, style: Style) -> String {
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
            h.usage("+version [--json]");
            h.section("Options:");
            h.row("--json", "Print version and build information as JSON");
        }
        Action::ListFonts => {
            h.usage("+list fonts [options]");
            h.section("Options:");
            h.row("--family <name>", "Match part of a font family name");
            h.row("--style <name>", "Filter by face style");
            h.row("--bold", "Show bold or heavier faces");
            h.row("--italic", "Show italic or oblique faces");
        }
        Action::ListKeybinds => {
            h.usage("+list keybinds [options]");
            h.section("Options:");
            h.row("--default", "Show built-in keybindings");
        }
        Action::ListThemes => {
            h.usage("+list themes [options]");
            h.section("Options:");
            h.row("--path", "Show each theme's file path");
            h.row("--color <mode>", "Filter by background: dark, light or all");
        }
        Action::ListColors => {
            h.usage("+list colors");
            h.text("List X11 color names and RGB values.");
        }
        Action::EditConfig => {
            h.usage("+config edit");
            h.text("Open the configuration file, creating it if needed.");
        }
        Action::ShowConfig => {
            h.usage("+config show [options]");
            h.section("Options:");
            h.row("--all", "Show every effective setting");
            h.row("--default", "Show the built-in defaults");
        }
        Action::ExplainConfig => {
            h.usage("+config get <key>[=<value>]\n+config get --keybind <action>");
            h.text("Read a setting or preview an override without saving it.");
            h.examples(&["+config get font.size", "+config get font.size=14"]);
        }
        Action::ValidateConfig => {
            h.usage("+config validate [path]");
            h.text("Check a file or the current configuration.");
        }
        Action::Api => {
            h.usage("+api [options] [<path>...]\n+api [options] <command> [args...]");
            h.section("Commands:");
            h.row(
                "list [-q]",
                "List available API entries, or only names with -q",
            );
            h.row("describe [name]...", "Show schemas for one or more entries");
            h.row("call <method>", "Call a method with [json | @file | -]");
            h.section("Options:");
            h.row("--json", "Print JSON and include schemas with list");
            h.row("--pid <pid>", "Query a running Teal process");
            h.row("--service", "Query the headless service");
            h.row("--target <id>", "Select a terminal by ID");
            h.row("--self", "Select the calling terminal");
            h.examples(&[
                "+api context.cwd",
                "+api call terminal.read",
                r#"+api --json call terminal.search '{"query":"error"}'"#,
                "+api --json call profile.list",
                r#"+api call pane.float '{"profile":"python"}'"#,
                r#"+api call config.get '{"key":"appearance.theme"}'"#,
            ]);
        }
        Action::Ssh => {
            h.usage("+ssh <host> [options]\n+ssh --devices [command] [options]");
            h.section("Connect:");
            h.row("--id <name>", "Open or resume a named session");
            h.annotated(
                "--auth <mode>",
                "Choose auto, device or ssh",
                "(default: auto)",
            );
            h.section("Sessions (SSH):");
            h.row("--list", "List sessions on the host");
            h.row("--edit", "Rename sessions in your editor");
            h.row("--kill <name>", "End one session, or use '*' to end all");
            h.row("--stop", "Stop the remote service and end all sessions");
            h.section("Devices:");
            h.row("--devices", "List saved hosts and enrolled clients");
            h.row("--devices --help", "Show host setup and device commands");
            h.examples(&["+ssh home", "+ssh ada@lab --id work"]);
        }
        Action::Quit => {
            h.usage("+quit --no-persist [--pid <pid>]");
            h.section("Options:");
            h.row(
                "--no-persist",
                "Exit without saving workspace state (required)",
            );
            h.row("--pid <pid>", "Select a running Teal process");
        }
        Action::Service => {
            h.usage("+service edit");
            h.text("Rename sessions on this machine.");
        }
        Action::NewWindow => {
            h.usage("+new-window");
            h.text(
                "Open a new window in the running Teal process, or start one if none is running.",
            );
        }
        Action::ShowFace | Action::SshCache | Action::CrashReport | Action::ToggleQuickTerminal => {
            h.usage(&format!("+{}", action.name()));
            h.text("This command is not implemented yet.");
        }
    }
    h.out
}

fn render_device(args: &[&str], style: Style) -> String {
    let mut h = Help {
        out: String::new(),
        style,
    };
    device::render(&mut h, args);
    h.out
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEVICE_PAGES: &[&[&str]] = &[
        &[],
        &["list"],
        &["show"],
        &["host"],
        &["serve"],
        &["stop"],
        &["check"],
        &["check", "host"],
        &["check", "device"],
        &["suspend"],
        &["resume"],
        &["revoke"],
        &["connect"],
        &["logout"],
        &["forget"],
        &["reset"],
        &["keys"],
        &["keys", "list"],
        &["keys", "show"],
        &["keys", "create"],
        &["keys", "delete"],
    ];

    fn check_layout(plain: &str, styled: &str) {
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
    }

    #[test]
    fn lists_only_public_actions() {
        let text = render(Action::Help, Style::plain());
        for &action in Action::ALL {
            assert_eq!(
                text.contains(&format!("+{}", action.name())),
                action.is_listed()
            );
        }
        assert!(text.contains("Usage: teal [+command] [options]"));
        assert!(text.contains("  +ssh"));
        assert!(!text.contains("+device"));
    }

    #[test]
    fn styling_preserves_plain_layout() {
        for &action in Action::ALL {
            check_layout(
                &render(action, Style::plain()),
                &render(action, Style::forced()),
            );
        }
        for args in DEVICE_PAGES {
            check_layout(
                &render_device(args, Style::plain()),
                &render_device(args, Style::forced()),
            );
        }
    }

    #[test]
    fn hints_are_dim_but_consequences_stay_visible() {
        let text = render_device(&[], Style::forced());
        assert!(text.contains("List saved hosts and enrolled clients \x1b[2m(default)\x1b[0m"));
        assert!(text.contains("On the client:"));
        assert!(!text.contains("viewer"));
        assert!(text.contains("\x1b[1mrevoke <id>\x1b[0m"));
        assert!(text.contains("  Permanently remove the enrollment\n"));
    }

    #[test]
    fn device_usage_matches_help_signatures() {
        assert_eq!(
            device_usage(&["suspend"]),
            "usage: teal +ssh --devices suspend <id>"
        );
        assert_eq!(
            device_usage(&["--devices", "check"]),
            "usage: teal +ssh --devices check host [--json]\n\
             usage: teal +ssh --devices check <id|host> [--json]"
        );
        assert_eq!(
            device_usage(&["keys", "create", "work"]),
            "usage: teal +ssh --devices keys create <name> [--init-parent]\n\
             usage: teal +ssh --devices keys create <name> --parent <hex>"
        );
        for args in DEVICE_PAGES {
            let usage = device_usage(args);
            assert!(usage.starts_with("usage: teal +ssh --devices "), "{args:?}");
            assert!(!usage.ends_with('\n'), "{args:?}");
        }
    }
}
