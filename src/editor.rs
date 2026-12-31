//! Preferred editor commands inside a terminal pane.

use std::ffi::OsStr;
#[cfg(windows)]
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use portable_pty::CommandBuilder;

#[cfg(windows)]
pub const BATCH_SWITCH: &str = "--teal-internal-editor-batch";

pub(crate) fn command(line: &str, file: &Path, path: Option<&OsStr>) -> Result<CommandBuilder> {
    let args = crate::session::split_command_line(line);
    let (program, args) = args.split_first().context("empty editor command")?;
    anyhow::ensure!(!program.is_empty(), "empty editor executable");
    // The config loader unwraps an entirely quoted value. Recover a lone
    // full path containing spaces before treating it as a command with args.
    let (program, args) = if let Some(whole) = resolve(Path::new(line), path) {
        (whole, &[][..])
    } else {
        (
            resolve(Path::new(program), path)
                .with_context(|| format!("editor executable '{program}' was not found"))?,
            args,
        )
    };
    #[cfg(windows)]
    let mut builder = if has_extension(&program, "cmd") || has_extension(&program, "bat") {
        // ConPTY starts a native process with CreateProcessW. Let Rust's
        // Windows Command implementation launch and quote the batch wrapper.
        let mut builder = CommandBuilder::new(std::env::current_exe()?);
        builder.arg(BATCH_SWITCH);
        builder.arg(program);
        builder
    } else {
        CommandBuilder::new(program)
    };
    #[cfg(not(windows))]
    let mut builder = CommandBuilder::new(program);
    builder.args(args);
    builder.arg(file);
    Ok(builder)
}

fn resolve(program: &Path, path: Option<&OsStr>) -> Option<PathBuf> {
    if program.is_absolute() || program.components().count() > 1 {
        return candidate(std::path::absolute(program).ok()?);
    }
    std::env::split_paths(path?)
        .filter(|dir| dir.is_absolute())
        .find_map(|dir| candidate(dir.join(program)))
}

/// Whether `path` itself is the executable. Windows additionally probes the
/// executable extensions `CreateProcess` would try for an extensionless name.
#[cfg(windows)]
fn candidate(path: PathBuf) -> Option<PathBuf> {
    if path.extension().is_some() {
        return path.is_file().then_some(path);
    }
    ["com", "exe", "bat", "cmd"]
        .into_iter()
        .map(|ext| path.with_extension(ext))
        .find(|path| path.is_file())
}

#[cfg(not(windows))]
fn candidate(path: PathBuf) -> Option<PathBuf> {
    path.is_file().then_some(path)
}

#[cfg(windows)]
fn has_extension(path: &Path, name: &str) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case(name))
}

/// Run the batch launcher inside the same console and propagate its exit code.
#[cfg(windows)]
pub fn run_batch(args: impl Iterator<Item = OsString>) -> Result<i32> {
    use windows::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT, SetConsoleCtrlHandler};
    use windows::core::BOOL;

    unsafe extern "system" fn handle_ctrl(event: u32) -> BOOL {
        BOOL::from(matches!(event, CTRL_C_EVENT | CTRL_BREAK_EVENT))
    }
    let mut args = args;
    let program = args.next().context("missing editor batch file")?;
    let path = Path::new(&program);
    anyhow::ensure!(
        has_extension(path, "cmd") || has_extension(path, "bat"),
        "expected a batch file"
    );
    // Keep waiting if Ctrl+C is handled by the editor. The child does not
    // inherit custom console handlers.
    unsafe { SetConsoleCtrlHandler(Some(handle_ctrl), true)? };
    let status = std::process::Command::new(&program)
        .args(args)
        .status()
        .with_context(|| format!("could not launch editor {}", path.display()))?;
    Ok(status.code().unwrap_or(1))
}
