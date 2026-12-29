//! `+config edit`.
//!
//! Ports `src/cli/edit_config.zig`.
//!
//! # Divergence from Ghostty
//!
//! - Teal opens the file with `$VISUAL`/`$EDITOR` when either is set and falls
//!   back to the OS opener otherwise. Upstream requires an editor on Unix and
//!   rejects Windows because it uses `execve`.
//! - The process is spawned as a child instead of replacing the CLI process.
//! - The file and its parent directory are created when missing, using a small
//!   template. Upstream relies on `Config.load` to create its default files.

use std::env;
use std::fs;
use std::io;
use std::path::Path;
use std::process::Command;

use anyhow::Result;

use crate::config::file;

/// The template written when the default config file does not exist.
const TEMPLATE: &str = "\
# Teal configuration file
#
# Each non-empty line is `key = value`.
# Run `teal +config show --default` to see every option, or
# `teal +config get <option>` for the effective value.
";

/// Open the configuration file in an editor.
pub fn run(argv: &[&str]) -> Result<u8> {
    anyhow::ensure!(argv.is_empty(), "usage: teal +config edit");
    let Some(path) = file::default_path() else {
        eprintln!("teal: +config edit: could not determine the configuration path");
        return Ok(1);
    };

    if !path.exists() {
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            match fs::create_dir_all(parent) {
                Ok(()) => {}
                Err(err) => {
                    eprintln!(
                        "teal: +config edit: failed to create {}: {err}",
                        parent.display()
                    );
                    return Ok(1);
                }
            }
        }

        if let Err(err) = fs::write(&path, TEMPLATE) {
            eprintln!(
                "teal: +config edit: failed to create {}: {err}",
                path.display()
            );
            return Ok(1);
        }

        println!("Created configuration file: {}", path.display());
    }

    match launch(&path) {
        Ok(()) => Ok(0),
        Err(err) => {
            eprintln!(
                "teal: +config edit: failed to open {}: {err}",
                path.display()
            );
            eprintln!("Edit the file manually at the path above.");
            Ok(1)
        }
    }
}

fn launch(path: &Path) -> io::Result<()> {
    if let Some(editor) = editor_command() {
        return run_shell(&format!(
            "{} \"{}\"",
            editor.to_string_lossy(),
            escape_quotes(&path.display().to_string())
        ));
    }

    open_default(path)
}

fn editor_command() -> Option<std::ffi::OsString> {
    ["VISUAL", "EDITOR"]
        .into_iter()
        .find_map(|name| env::var_os(name).filter(|value| !value.is_empty()))
}

fn escape_quotes(value: &str) -> String {
    value.replace('"', "\\\"")
}

#[cfg(windows)]
fn run_shell(command: &str) -> io::Result<()> {
    let status = Command::new("cmd").arg("/C").arg(command).status()?;
    check_status(status)
}

#[cfg(not(windows))]
fn run_shell(command: &str) -> io::Result<()> {
    let status = Command::new("/bin/sh").arg("-c").arg(command).status()?;
    check_status(status)
}

fn check_status(status: std::process::ExitStatus) -> io::Result<()> {
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!("editor exited with {status}")))
    }
}

#[cfg(windows)]
fn open_default(path: &Path) -> io::Result<()> {
    // `start` is a cmd builtin. The empty argument is the window title, which
    // `start` requires before a quoted path.
    let status = Command::new("cmd")
        .arg("/C")
        .arg("start")
        .arg("")
        .arg(path)
        .status()?;
    check_status(status)
}

#[cfg(target_os = "macos")]
fn open_default(path: &Path) -> io::Result<()> {
    let status = Command::new("open").arg(path).status()?;
    check_status(status)
}

#[cfg(all(not(windows), not(target_os = "macos")))]
fn open_default(path: &Path) -> io::Result<()> {
    let status = Command::new("xdg-open").arg(path).status()?;
    check_status(status)
}
