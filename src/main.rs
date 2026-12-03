//! Mina entry point.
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
        configure_conpty();
    }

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

    let config = mina::config::Config::load_with_cli_args(&parsed.config_args);
    match command {
        Some(command) => mina::app::run_with_config_command(config, Some(command)),
        None => mina::app::run_with_config(config),
    }
}

/// Prefer a sideloaded Windows Terminal `conpty.dll` + `OpenConsole.exe` when
/// `MINA_CONPTY=openconsole`. The host forwards DCS/APC sequences that the
/// inbox conhost drops, which Kitty graphics and Sixel need. Without the
/// variable, or when the DLL is missing, the inbox ConPTY is used.
#[cfg(windows)]
fn configure_conpty() {
    let sideload = std::env::var("MINA_CONPTY").is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "openconsole" | "sideload"
        )
    });
    portable_pty::win::set_sideload_openconsole(sideload);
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
