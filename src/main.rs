//! Teal entry point.
//!
//! Special actions (`+command`, `--help`, `--version`) run through the CLI
//! layer and exit. Otherwise the terminal launches with the default
//! configuration plus any `--key=value` overrides.

use std::io::Write;

#[cfg(windows)]
mod console;

#[cfg(windows)]
use console::Output;
#[cfg(not(windows))]
struct Output;

#[cfg(not(windows))]
impl Output {
    fn prepare() -> Self {
        Self
    }
    fn release_desktop(&mut self) {}
}

fn main() {
    // Use the console subsystem so Windows shells wait for CLI output and
    // receive the real exit status. Attaching after launch races the prompt.
    let mut output = Output::prepare();
    let code = match run(&mut output) {
        Ok(code) => code,
        Err(error) => {
            let _ = std::io::stdout().flush();
            eprintln!("teal: {error:#}");
            1
        }
    };
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    drop(output);
    if code != 0 {
        std::process::exit(code);
    }
}

fn run(output: &mut Output) -> anyhow::Result<i32> {
    #[cfg(windows)]
    {
        let mut args = std::env::args_os().skip(1);
        if args
            .next()
            .is_some_and(|arg| arg == teal::editor::BATCH_SWITCH)
        {
            return teal::editor::run_batch(args);
        }
        configure_conpty();
    }

    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();

    let parsed = teal::cli::args::parse(&args)?;

    if let Some(action) = parsed.action {
        return teal::cli::run_action(action, &args, parsed.help).map(i32::from);
    }

    output.release_desktop();

    // A plain `teal` launch reopens the resident workspace. Explicit config
    // overrides or a `-e` command start their own process so those arguments
    // are not silently dropped.
    let plain_launch =
        parsed.config_args.is_empty() && parsed.command.is_none() && parsed.diagnostics.is_empty();
    if plain_launch && teal::cli::reopen_resident()? {
        return Ok(0);
    }

    // In the GUI path these are recoverable: report them and keep starting.
    for diagnostic in &parsed.diagnostics {
        eprintln!("teal: {diagnostic}");
    }

    let command = match &parsed.command {
        Some(command) if command.is_empty() => {
            eprintln!("teal: -e requires a command; ignoring");
            None
        }
        Some(command) => Some(command.clone()),
        None => None,
    };

    teal::app::run_with_config_args(&parsed.config_args, command)?;
    Ok(0)
}

/// Load the ConPTY host bundled next to `teal.exe`.
///
/// Release zips put `teal.exe`, `OpenConsole.exe`, and `conpty.dll` in the
/// same directory, so the app directory is always the loader directory. If the
/// pair is missing (a plain `cargo build`), portable-pty falls back to the
/// Windows inbox conhost.
#[cfg(windows)]
fn configure_conpty() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let Some(directory) = exe.parent() else {
        return;
    };
    portable_pty::win::set_openconsole_directory(directory.to_owned());
}
