//! Teal entry point.
//!
//! Special actions (`+command`, `--help`, `--version`) run through the CLI
//! layer and exit. Otherwise the terminal launches with the default
//! configuration plus any `--key=value` overrides.

#![cfg_attr(windows, windows_subsystem = "windows")]

use std::io::Write;

fn main() -> anyhow::Result<()> {
    #[cfg(windows)]
    {
        attach_parent_console();
        let mut args = std::env::args_os().skip(1);
        if args
            .next()
            .is_some_and(|arg| arg == teal::editor::BATCH_SWITCH)
        {
            let code = teal::editor::run_batch(args)?;
            flush();
            std::process::exit(code);
        }
        configure_conpty();
    }

    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();

    let parsed = match teal::cli::args::parse(&args) {
        Ok(parsed) => parsed,
        Err(err) => {
            eprintln!("teal: {err}");
            std::process::exit(1);
        }
    };

    if let Some(action) = parsed.action {
        let code = teal::cli::run_action(action, &args, parsed.help)?;
        flush();
        std::process::exit(code.into());
    }

    // A plain `teal` launch reopens the resident workspace. Explicit config
    // overrides or a `-e` command start their own process so those arguments
    // are not silently dropped.
    let plain_launch =
        parsed.config_args.is_empty() && parsed.command.is_none() && parsed.diagnostics.is_empty();
    if plain_launch && teal::cli::reopen_resident()? {
        flush();
        return Ok(());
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

    teal::app::run_with_config_args(&parsed.config_args, command)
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

#[cfg(windows)]
fn attach_parent_console() {
    use windows::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE,
        STD_OUTPUT_HANDLE, SetConsoleCtrlHandler, SetStdHandle,
    };

    // SAFETY: These calls use standard-handle slots and borrowed process handles.
    // Run before any Rust stdio or worker threads use the handles.
    unsafe {
        let inherited = [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE].map(|slot| {
            (
                slot,
                GetStdHandle(slot)
                    .ok()
                    .filter(|handle| !handle.is_invalid()),
            )
        });
        // Explorer has no console to attach to. Only join an existing console;
        // never allocate one for a desktop launch.
        if AttachConsole(ATTACH_PARENT_PROCESS).is_ok() {
            // Keep any files or pipes supplied by the launcher.
            for (slot, handle) in inherited {
                if let Some(handle) = handle {
                    let _ = SetStdHandle(slot, handle);
                }
            }
        }
        // A background launcher can leave an inheritable ignore-Ctrl+C flag
        // set. Clear it so ConPTY clients can receive CTRL_C_EVENT.
        let _ = SetConsoleCtrlHandler(None, false);
    }
}

fn flush() {
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
}
