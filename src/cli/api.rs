use std::io::{self, Read, Write};

use anyhow::{Context, Result, bail, ensure};

use super::args;
use crate::api::{ENDPOINT_ENV, Operation, Query, format};
use crate::control;

pub(super) fn run(argv: &[&str]) -> Result<u8> {
    let mut query = Query::default();
    let mut pid = None;
    let mut service = false;
    let mut json = false;
    let mut quiet = false;
    let mut call = false;
    let mut words = argv.iter().copied();
    while let Some(arg) = words.next() {
        match args::split_long(arg) {
            Some(("pid", v)) => {
                ensure!(pid.is_none(), "specify --pid only once");
                pid = Some(args::parse_pid(args::value("pid", v, &mut words)?)?);
                continue;
            }
            Some(("target", v)) => {
                ensure!(
                    query.target.is_none(),
                    "select one terminal with --target or --self"
                );
                query.target = Some(args::value("target", v, &mut words)?.into());
                continue;
            }
            _ => {}
        }
        match arg {
            "--json" => json = true,
            "--service" => service = true,
            "-q" => quiet = true,
            "--self" => {
                ensure!(
                    query.target.is_none(),
                    "select one terminal with --target or --self"
                );
                query.target = Some("self".into());
            }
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
            _ if arg.starts_with('-') => bail!("+api: unknown option `{arg}`"),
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
        let text = arguments(source)?;
        query.operation = format::json::call(method, &text, query.target.take())?;
    } else if json && query.operation == Operation::List {
        query.operation = Operation::Describe;
    }
    let capture = format::pretty::Capture::for_operation(&query.operation);
    let reply = request(query, pid, service)?;
    let mut out = io::BufWriter::new(io::stdout().lock());
    if json {
        writeln!(out, "{reply}")?;
    } else if let Some(capture) = capture {
        capture.write(&mut out, &mut io::stderr().lock(), &reply)?;
    } else {
        format::pretty::write(&mut out, &reply, quiet)?;
    }
    out.flush()?;
    Ok(0)
}

fn arguments(source: Option<String>) -> Result<String> {
    let mut text = String::new();
    let mut read = |input: &mut dyn Read| -> Result<()> {
        input
            .take(control::MAX_REQUEST as u64 + 1)
            .read_to_string(&mut text)?;
        ensure!(text.len() <= control::MAX_REQUEST, "API arguments too long");
        Ok(())
    };
    match source {
        None => return Ok("{}".into()),
        Some(arg) if arg == "-" => read(&mut io::stdin().lock())?,
        Some(path) if path.starts_with('@') => read(&mut std::fs::File::open(&path[1..])?)?,
        Some(inline) => return Ok(inline),
    }
    Ok(text)
}

pub(super) fn request(query: Query, pid: Option<u32>, service: bool) -> Result<String> {
    let summary = query.summary();
    debug!(Api, "client request: {summary}");
    let result = request_inner(query, pid, service);
    match &result {
        Ok(reply) => debug!(Api, "client reply: {summary}: {} bytes", reply.len()),
        Err(error) => debug!(Api, "client error: {summary}: {error:#}"),
    }
    result
}

fn request_inner(mut query: Query, pid: Option<u32>, mut service: bool) -> Result<String> {
    if !service && pid.is_none() {
        if query.target.is_none()
            && !query.discovery()
            && let Some(reply) = query.resolve_local()?
        {
            return Ok(reply);
        }
        service = std::env::var(ENDPOINT_ENV).as_deref() == Ok("service");
        query.token = std::env::var(crate::session::PANE_TOKEN_ENV)
            .ok()
            .map(|s| s.parse())
            .transpose()?;
    }
    let request = query.encode()?;
    ensure!(request.len() <= control::MAX_REQUEST, "API query too long");
    if service {
        control::request_service(&request)?.context("Teal service is not running")
    } else if query.discovery()
        && query.target.is_none()
        && pid.is_none()
        && std::env::var_os(control::PID_ENV).is_none()
    {
        // Prefer the full live catalog. Only absence, never an owner error,
        // permits discovery to fall back to the local entries.
        match control::request_resident(&request)? {
            Some(reply) => Ok(reply),
            None => query.resolve_local()?.context("no local API entries"),
        }
    } else {
        control::request_or_resident(pid, &request)
    }
}
