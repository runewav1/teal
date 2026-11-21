//! Mina entry point.
//!
//! Special actions (`+command`, `--help`, `--version`) run through the CLI
//! layer and exit. Otherwise the terminal launches with the default
//! configuration plus any `--key=value` overrides.

use std::io::Write;

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();

    let parsed = match mina::cli::args::parse(&args) {
        Ok(parsed) => parsed,
        Err(err) => {
            eprintln!("mina: {err}");
            std::process::exit(1);
        }
    };

    if let Some(action) = parsed.action {
        let code = mina::cli::run_action(action, &args, parsed.help)?;
        flush();
        std::process::exit(code.into());
    }

    // In the GUI path these are recoverable: report them and keep starting.
    for diagnostic in &parsed.diagnostics {
        eprintln!("mina: {diagnostic}");
    }

    let command = match &parsed.command {
        Some(command) if command.is_empty() => {
            eprintln!("mina: -e requires a command; ignoring");
            None
        }
        Some(command) => Some(command.clone()),
        None => None,
    };

    let mut config = mina::config::Config::load();
    config.load_cli_args(&parsed.config_args);
    // CLI `--config-file=` paths were just queued.
    config.load_pending_includes();
    config.finalize();
    match command {
        Some(command) => mina::app::run_with_config_command(config, Some(command)),
        None => mina::app::run_with_config(config),
    }
}

fn flush() {
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
}
