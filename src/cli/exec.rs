use std::borrow::Cow;
use std::collections::BTreeSet;
use std::io::{self, Read};

use anyhow::{Context, Result, bail, ensure};

use super::args;
use crate::control;
use crate::input::binding::Action;
use crate::user_actions::TextTarget;

pub(super) fn run(argv: &[String]) -> Result<u8> {
    let mut pid = None;
    let mut words = Vec::new();
    let mut stdin = false;
    let mut output = None;
    let args = args::command_args(argv);
    if let [arg] = args.as_slice()
        && let Some(name) = arg.strip_prefix("--read=")
    {
        crate::user_actions::read_capture(name)?;
        return Ok(0);
    }
    for arg in args {
        if let Some(value) = arg.strip_prefix("--pid=") {
            pid = Some(parse_pid(value)?);
        } else if arg == "--stdin" {
            stdin = true;
        } else if arg.starts_with('-') {
            let (flag, value) = arg
                .split_once('=')
                .map_or((arg, None), |(k, v)| (k, Some(v)));
            let target = match flag {
                "--paste" => TextTarget::Paste,
                "--copy" => TextTarget::Copy,
                _ => bail!("unknown +action option: {flag}"),
            };
            ensure!(output.is_none(), "choose one text destination");
            output = Some((target, value));
        } else {
            words.push(arg);
        }
    }

    if let Some((target, value)) = output {
        ensure!(
            pid.is_none(),
            "text results belong to the originating pane; omit --pid"
        );
        ensure!(
            words.is_empty() && stdin == value.is_none(),
            "use --paste or --copy with --stdin or =TEXT"
        );
        let path = std::env::var_os(crate::user_actions::RESULT_ENV)
            .context("text results are only available inside an action terminal")?;
        let text = if let Some(text) = value {
            Cow::Borrowed(text)
        } else {
            let mut text = String::new();
            io::stdin()
                .lock()
                .take((crate::user_actions::MAX_TEXT_BYTES + 1) as u64)
                .read_to_string(&mut text)?;
            Cow::Owned(text)
        };
        target.submit(std::path::Path::new(&path), &text)?;
        return Ok(0);
    }

    if stdin {
        ensure!(
            words.is_empty(),
            "use an action argument or --stdin, not both"
        );
        let input = read_choice(io::stdin().lock())?;
        if input.is_empty() {
            return Ok(0);
        }
        return execute(pid, &input);
    }
    ensure!(!words.is_empty(), "provide an action name, ID, or --stdin");
    execute(pid, &words.join(" "))
}

fn execute(pid: Option<u32>, input: &str) -> Result<u8> {
    let id = resolve_id(input, crate::user_actions::installed)?;
    if pid.is_none()
        && let Some(path) = std::env::var_os(crate::user_actions::RESULT_ENV)
    {
        crate::user_actions::submit_result(std::path::Path::new(&path), &id)?;
        return Ok(0);
    }
    control::request(pid, &format!("exec\n{id}"))?;
    Ok(0)
}

fn resolve_id(input: &str, user_actions: impl FnOnce() -> Vec<String>) -> Result<Cow<'_, str>> {
    if Action::parse(input).is_ok() {
        return Ok(Cow::Borrowed(input));
    }
    if let Some((_, id)) = input.split_once('\t') {
        Action::parse(id).with_context(|| format!("invalid action ID in picker row: {id}"))?;
        return Ok(Cow::Borrowed(id));
    }

    let label = input.trim();
    let mut matches = BTreeSet::new();
    for command in crate::input::command::defaults() {
        if command.title.eq_ignore_ascii_case(label) {
            matches.insert(command.action.to_string());
        }
    }
    for name in user_actions() {
        if crate::user_actions::display_name(&name).eq_ignore_ascii_case(label) {
            matches.insert(format!("run_action:{name}"));
        }
    }
    match matches.len() {
        0 => bail!("unknown action: {input}"),
        1 => Ok(Cow::Owned(matches.pop_first().expect("one matching ID"))),
        _ => bail!(
            "ambiguous action name {label:?}; use an ID: {}",
            matches.into_iter().collect::<Vec<_>>().join(", ")
        ),
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_labels_ids_and_picker_rows() {
        for input in [
            "Split Right",
            "split right",
            "new_split:right",
            "Split Right\tnew_split:right",
        ] {
            assert_eq!(resolve_id(input, Vec::new).unwrap(), "new_split:right");
        }
        assert!(resolve_id("Split Right\tnot_an_action", Vec::new).is_err());
    }

    #[test]
    fn tabs_inside_an_action_id_are_kept() {
        assert_eq!(
            resolve_id("text:one\ttwo", Vec::new).unwrap(),
            "text:one\ttwo"
        );
    }

    #[test]
    fn resolves_user_labels_and_rejects_ambiguous_labels() {
        let installed = || vec!["theme-picker".to_owned(), "split-right".to_owned()];
        assert_eq!(
            resolve_id("Theme Picker", installed).unwrap(),
            "run_action:theme-picker"
        );
        assert!(
            resolve_id("Split Right", installed)
                .unwrap_err()
                .to_string()
                .contains("ambiguous")
        );
        assert_eq!(
            resolve_id("Split Right\trun_action:split-right", installed).unwrap(),
            "run_action:split-right"
        );
    }
}
