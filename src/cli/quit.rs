//! `+quit`.
//!
//! Exits the whole resident Teal process from the command line. Ordinary quit
//! bindings and window close detach the renderer and leave the resident
//! process alive; this command is the explicit full-process exit.

use anyhow::Result;

use super::args;
use crate::control;

pub(super) fn run(argv: &[&str]) -> Result<u8> {
    let mut pid = None;
    let mut no_persist = false;

    let mut words = argv.iter().copied();
    while let Some(arg) = words.next() {
        match args::split_long(arg) {
            Some(("no-persist", v)) => no_persist = args::flag("no-persist", v)?,
            Some(("pid", v)) => {
                anyhow::ensure!(pid.is_none(), "specify --pid only once");
                pid = Some(args::parse_pid(args::value("pid", v, &mut words)?)?);
            }
            _ => anyhow::bail!("+quit: unexpected argument `{arg}`"),
        }
    }

    anyhow::ensure!(no_persist, "full exit requires `teal +quit --no-persist`");
    control::request_or_resident(pid, "quit-no-persist")?;
    Ok(0)
}
