use std::io::{self, Read, Write};

use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;

use crate::api::{ENDPOINT_ENV, Operation, PREFIX, Query};
use crate::control;

pub(super) fn run(argv: &[String]) -> Result<u8> {
    let mut query = Query::default();
    let mut pid = None;
    let mut service = false;
    let mut json = false;
    let mut quiet = false;
    let mut call = false;
    for arg in super::args::command_args(argv) {
        match arg {
            "--json" => json = true,
            "--service" => service = true,
            "-q" => quiet = true,
            "--self" if query.target.is_none() => query.target = Some("self".into()),
            "call" if !call && query.paths.is_empty() && query.operation == Operation::Read => {
                call = true
            }
            "-" if call => query.paths.push(arg.into()),
            "list" | "describe"
                if !call && query.paths.is_empty() && query.operation == Operation::Read =>
            {
                query.operation = if arg == "list" {
                    Operation::List
                } else {
                    Operation::Describe
                };
            }
            _ if arg.starts_with("--pid=") => pid = Some(super::args::parse_pid(&arg[6..])?),
            _ if arg.starts_with("--target=") && query.target.is_none() => {
                query.target = Some(arg[9..].into())
            }
            _ if arg.starts_with('-') => bail!("unknown or conflicting +api option: {arg}"),
            _ => query.paths.push(arg.into()),
        }
    }
    ensure!(!service || pid.is_none(), "choose --pid or --service");
    ensure!(
        !quiet || (!json && query.operation == Operation::List),
        "use -q with list without --json"
    );
    ensure!(
        query.operation != Operation::List || query.paths.is_empty(),
        "list takes no paths"
    );
    if call {
        let mut words = std::mem::take(&mut query.paths).into_iter();
        let method = words.next().context("expected a method name after call")?;
        let source = words.next();
        ensure!(
            words.next().is_none(),
            "expected a single JSON argument object"
        );
        let mut args = arguments(source.as_deref())?;
        if let Some(target) = query.target.take() {
            ensure!(
                method.starts_with("terminal.") && method != "terminal.list",
                "target requires a single-terminal method"
            );
            ensure!(args.get("id").is_none(), "choose either a target or an id");
            args["id"] = Value::String(target);
        }
        query.operation = Operation::Call { method, args };
    } else if json && query.operation == Operation::List {
        query.operation = Operation::Describe;
    }
    let reply = request(query, pid, service)?;
    let mut out = io::BufWriter::new(io::stdout().lock());
    if quiet {
        let names: serde_json::Map<String, Value> = serde_json::from_str(&reply)?;
        for name in names.keys() {
            writeln!(out, "{name}")?;
        }
    } else if json {
        writeln!(out, "{reply}")?;
    } else {
        pretty(&mut out, &serde_json::from_str(&reply)?, 0)?;
    }
    out.flush()?;
    Ok(0)
}

fn arguments(source: Option<&str>) -> Result<Value> {
    let mut text = String::new();
    let mut read = |input: &mut dyn Read| -> Result<()> {
        input
            .take(control::MAX_REQUEST as u64 + 1)
            .read_to_string(&mut text)?;
        ensure!(text.len() <= control::MAX_REQUEST, "API arguments too long");
        Ok(())
    };
    match source {
        None => return Ok(serde_json::json!({})),
        Some("-") => read(&mut io::stdin().lock())?,
        Some(path) if path.starts_with('@') => read(&mut std::fs::File::open(&path[1..])?)?,
        Some(inline) => text.push_str(inline),
    }
    let value: Value = serde_json::from_str(&text).context("invalid method arguments")?;
    ensure!(value.is_object(), "expected a JSON argument object");
    Ok(value)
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
