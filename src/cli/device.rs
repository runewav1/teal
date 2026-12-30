use std::io::Write;

use anyhow::{Context, Result, bail, ensure};

use super::{help::device_usage, output::Format};
use crate::remote::{Target, device};

mod inventory;
mod keys;
mod listener;

pub(super) fn connection(
    args: &[&str],
) -> Result<(Target, Option<crate::attachment::SessionName>)> {
    let (name, id) = super::remote_target(args)
        .map_err(|_| anyhow::anyhow!("{}", device_usage(&["connect"])))?;
    Ok((Target::Device(inventory::host(name)?.name), id))
}

pub(super) fn run(args: &[&str]) -> Result<u8> {
    if let ["connect", rest @ ..] = args {
        let (target, id) = connection(rest)?;
        super::attach(target, id)?;
        return Ok(0);
    }
    let mut words = args.to_vec();
    words.retain(|arg| *arg != "--json");
    let json = words.len() < args.len();
    ensure!(args.len() - words.len() <= 1, "{}", device_usage(&words));
    let format = if json { Format::Json } else { Format::Text };
    match words.as_slice() {
        ["logout" | "forget" | "reset" | "host" | "serve", target, ..]
            if target.starts_with('-') =>
        {
            bail!("{}", device_usage(&words))
        }
        ["keys", rest @ ..] => keys::run(rest, format)?,
        ["check", "host"] => {
            let addresses = listener::running()?.context("device listener is not running")?;
            format.print(
                &serde_json::json!({"addresses":addresses,"status":"listening"}),
                |_| {
                    let addresses = addresses
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!("host ({addresses}): listening")
                },
            )?;
        }
        [op @ ("check" | "show"), name] if !name.starts_with('-') => {
            inventory::show(name, *op == "check", format)?
        }
        ["list", options @ ..] => inventory::list(options, format)?,
        [] | ["--hosts" | "--clients" | "--offline", ..] => inventory::list(&words, format)?,
        _ if json => bail!("{}", device_usage(&words)),
        [op @ ("host" | "serve"), options @ ..] => listener::start(options, *op == "serve")?,
        [op @ ("suspend" | "resume" | "revoke"), id] if valid_id(id) && id.len() <= 32 => {
            crate::control::request_service(&format!("device\n{op} {id}"))?
                .context("service is not running")?;
        }
        ["stop"] => {
            crate::control::request_service("device\nstop")?.context("service is not running")?;
        }
        ["logout", name] => {
            let profile = inventory::host(name)?;
            crate::control::request_or_resident(None, &format!("device-logout\n{}", profile.name))?;
        }
        ["forget", name] => device::forget(&inventory::host(name)?, false)?,
        ["forget", name, "--delete-key", "--confirm"] => {
            device::forget(&inventory::host(name)?, true)?
        }
        ["reset", name] | ["reset", name, "--confirm"] => {
            let profile = inventory::host(name)?;
            if words.len() == 2 {
                eprint!(
                    "Replace the local key for {}@{} ({}) and enroll again? [y/N] ",
                    profile.account, profile.alias, profile.address
                );
                std::io::stderr().flush()?;
                let mut answer = String::new();
                std::io::stdin().read_line(&mut answer)?;
                ensure!(
                    matches!(answer.trim().to_ascii_lowercase().as_str(), "yes" | "y"),
                    "reset cancelled"
                );
            }
            profile.reset()?;
            super::attach(Target::Device(profile.name), None)?;
        }
        _ => bail!("{}", device_usage(args)),
    }
    Ok(0)
}

fn valid_id(value: &str) -> bool {
    value.len() >= 4 && value.bytes().all(|c| c.is_ascii_hexdigit())
}

fn matches_id(id: &str, selector: &str) -> bool {
    valid_id(selector)
        && id
            .get(..selector.len())
            .is_some_and(|s| s.eq_ignore_ascii_case(selector))
}

fn unique<T>(mut matches: impl Iterator<Item = T>, kind: &str, selector: &str) -> Result<T> {
    let result = matches.next().with_context(|| {
        format!(
            "unknown {kind} `{selector}`; run `teal +ssh --devices{}`",
            if kind == "key" { " keys" } else { "" }
        )
    })?;
    ensure!(
        matches.next().is_none(),
        "ambiguous {kind} `{selector}`; use a longer ID"
    );
    Ok(result)
}

fn width<'a>(ids: impl Iterator<Item = &'a str>) -> usize {
    let mut ids: Vec<_> = ids.collect();
    ids.sort_unstable();
    if ids
        .windows(2)
        .any(|pair| pair[0].get(..8) == pair[1].get(..8))
    {
        ids.first().map_or(8, |id| id.len())
    } else {
        8
    }
}

#[test]
fn ids_must_be_unique_across_rows() {
    let ids = ["abcd12340000", "ffff00000000", "abcd12341111"];
    assert_eq!(width(ids.into_iter()), 12);
    assert_eq!(width(ids[..2].iter().copied()), 8);
    assert!(!matches_id(ids[0], "abc"));
    assert!(matches_id(ids[0], "ABCD"));
    assert!(
        unique(
            ids.iter().filter(|id| matches_id(id, "abcd")),
            "device",
            "abcd"
        )
        .is_err()
    );
}
