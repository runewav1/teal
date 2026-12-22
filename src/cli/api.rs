use std::io::{self, Write};

use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;

use crate::api::{ENDPOINT_ENV, Operation, PREFIX, Query};
use crate::control;

pub(super) fn run(argv: &[String]) -> Result<u8> {
    let mut query = Query::default();
    let mut pid = None;
    let mut service = false;
    let mut json = false;
    for arg in super::args::command_args(argv) {
        match arg {
            "--json" => json = true,
            "--service" => service = true,
            "--self" if query.target.is_none() => query.target = Some("self".into()),
            "list" | "describe" if query.paths.is_empty() && query.operation == Operation::Read => {
                query.operation = if arg == "list" {
                    Operation::List
                } else {
                    Operation::Describe
                };
            }
            _ if arg.starts_with("--pid=") => pid = Some(super::exec::parse_pid(&arg[6..])?),
            _ if arg.starts_with("--target=") && query.target.is_none() => {
                query.target = Some(arg[9..].into())
            }
            _ if arg.starts_with('-') => bail!("unknown or conflicting +api option: {arg}"),
            _ => query.paths.push(arg.into()),
        }
    }
    ensure!(!service || pid.is_none(), "choose --pid or --service");
    ensure!(
        query.operation != Operation::List || query.paths.is_empty(),
        "list takes no paths"
    );
    let reply = request(query, pid, service)?;
    let mut out = io::BufWriter::new(io::stdout().lock());
    if json {
        writeln!(out, "{reply}")?;
    } else {
        pretty(&mut out, &serde_json::from_str(&reply)?, 0)?;
    }
    out.flush()?;
    Ok(0)
}

pub(super) fn request(mut query: Query, pid: Option<u32>, mut service: bool) -> Result<String> {
    if !service && pid.is_none() {
        service = std::env::var(ENDPOINT_ENV).as_deref() == Ok("service");
        query.token = std::env::var(crate::session::PANE_TOKEN_ENV)
            .ok()
            .map(|s| s.parse())
            .transpose()?;
    }
    let request = format!("{PREFIX}{}", serde_json::to_string(&query)?);
    ensure!(request.len() <= control::MAX_REQUEST, "API query too long");
    if service {
        control::request_service(&request)?.context("Teal service is not running")
    } else {
        control::request_or_resident(pid, &request)
    }
}

fn pretty(out: &mut impl Write, value: &Value, indent: usize) -> io::Result<()> {
    match value {
        Value::Object(items) if !items.is_empty() => {
            for (key, item) in items {
                write!(out, "{:indent$}{key}:", "")?;
                child(out, item, indent)?;
            }
        }
        Value::Array(items) if !items.is_empty() => {
            for item in items {
                write!(out, "{:indent$}-", "")?;
                child(out, item, indent)?;
            }
        }
        Value::String(text) => writeln!(out, "{}", text.escape_debug())?,
        _ => writeln!(out, "{value}")?,
    }
    Ok(())
}

fn child(out: &mut impl Write, value: &Value, indent: usize) -> io::Result<()> {
    if value.as_object().is_some_and(|o| !o.is_empty())
        || value.as_array().is_some_and(|a| !a.is_empty())
    {
        writeln!(out)?;
    } else {
        write!(out, " ")?;
    }
    pretty(out, value, indent + 2)
}
