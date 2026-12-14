//! `+quit`.
//!
//! Exits the whole resident Teal process from the command line. Ordinary quit
//! bindings and window close detach the renderer and leave the resident
//! process alive; this command is the explicit full-process exit.

use anyhow::Result;

use super::args;
use crate::control;

pub(super) fn run(argv: &[String]) -> Result<u8> {
    let mut pid = None;
    let mut no_persist = false;

    for arg in args::command_args(argv) {
        let Some((name, value)) = args::split_long(arg) else {
            eprintln!("teal: +quit: unexpected argument `{arg}`");
            return Ok(1);
        };

        match name {
            "no-persist" => {
                let Some(value) = args::bool_value(value) else {
                    eprintln!("teal: +quit: invalid value for --no-persist");
                    return Ok(1);
                };
                no_persist = value;
            }
            "pid" => {
                pid = Some(super::exec::parse_pid(value.unwrap_or_default())?);
            }
            _ => {
                eprintln!("teal: +quit: unknown option `--{name}`");
                return Ok(1);
            }
        }
    }

    anyhow::ensure!(no_persist, "full exit requires `teal +quit --no-persist`");
    control::request_or_resident(pid, "quit-no-persist")?;
    Ok(0)
}
