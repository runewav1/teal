use std::io::{self, Read};

use anyhow::{Context, Result, bail, ensure};

use super::args;
use crate::control;
use crate::input::binding::Action;

pub(super) fn run(argv: &[String]) -> Result<u8> {
    let mut pid = None;
    let mut id = None;
    let mut stdin = false;
    for arg in args::command_args(argv) {
        if let Some(value) = arg.strip_prefix("--pid=") {
            pid = Some(parse_pid(value)?);
        } else if arg == "--stdin" {
            stdin = true;
        } else if arg.starts_with('-') || id.replace(arg).is_some() {
            bail!("usage: teal +action [--pid=PID] <ACTION | --stdin>");
        }
    }

    let input;
    if stdin {
        ensure!(id.is_none(), "use an action argument or --stdin, not both");
        input = read_choice(io::stdin().lock())?;
        if input.is_empty() {
            return Ok(0);
        }
        id = Some(&input);
    }
    execute(pid, id.context("provide a keybind action or --stdin")?)
}

pub(super) fn new_tab(argv: &[String]) -> Result<u8> {
    let mut pid = None;
    for arg in args::command_args(argv) {
        let value = arg.strip_prefix("--pid=").context("expected --pid=PID")?;
        pid = Some(parse_pid(value)?);
    }
    execute(pid, "new_tab")
}

fn execute(pid: Option<u32>, id: &str) -> Result<u8> {
    Action::parse(id).with_context(|| format!("invalid keybind action: {id}"))?;
    if pid.is_none()
        && let Some(path) = std::env::var_os(crate::user_actions::RESULT_ENV)
    {
        crate::user_actions::submit_result(std::path::Path::new(&path), id)?;
        return Ok(0);
    }
    control::request(pid, &format!("exec\n{id}"))?;
    Ok(0)
}

fn read_choice(input: impl Read) -> Result<String> {
    let mut input = input.take((control::MAX_REQUEST + 1) as u64);
    let mut choice = String::new();
    input.read_to_string(&mut choice)?;
    ensure!(
        choice.len() <= control::MAX_REQUEST,
        "action input is too long"
    );
    if choice.ends_with('\n') {
        choice.pop();
        if choice.ends_with('\r') {
            choice.pop();
        }
    }
    ensure!(!choice.contains(['\r', '\n']), "choose only one action");
    Ok(choice)
}

pub(super) fn parse_pid(value: &str) -> Result<u32> {
    let pid = value.parse()?;
    ensure!(pid != 0, "expected a nonzero Teal process ID");
    Ok(pid)
}
