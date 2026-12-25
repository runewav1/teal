use anyhow::{Context, Result, ensure};
use data_encoding::BASE64URL_NOPAD;
use sshake::{Expiration, Service};
use std::time::Duration;

pub(crate) const TRANSITION: Duration = Duration::from_secs(30);

pub(crate) fn encode(kind: &str, bytes: &[u8]) -> String {
    format!("sshake1:{kind}:{}", BASE64URL_NOPAD.encode(bytes))
}

fn decode(token: &str) -> Result<(&str, Vec<u8>)> {
    let (kind, data) = token
        .strip_prefix("sshake1:")
        .and_then(|s| s.split_once(':'))
        .context("invalid sshake message")?;
    ensure!(
        data.len() <= BASE64URL_NOPAD.encode_len(sshake::MAX_MESSAGE),
        "oversize sshake message"
    );
    Ok((kind, BASE64URL_NOPAD.decode(data.as_bytes())?))
}

pub(crate) fn accept(service: &Service, token: &str, lifetime: Option<Duration>) -> Result<String> {
    let (kind, request) = decode(token)?;
    let expiration = lifetime.map_or(Expiration::Never, Expiration::After);
    // Each service belongs to one OS account. Only its private control socket
    // accepts bootstrap requests; never take an account name from the wire.
    service.remove_expired();
    let response = match kind {
        "pair" => service.accept_over_ssh("owner", &request, expiration)?.1,
        "prepare" => service.prepare_over_ssh("owner", &request, expiration, TRANSITION)?,
        _ => anyhow::bail!("unknown bootstrap request"),
    };
    let seconds = lifetime.map_or(0, |d| d.as_secs());
    Ok(encode(&seconds.to_string(), &response))
}

pub(crate) fn response(token: &str) -> Result<(Option<Duration>, Vec<u8>)> {
    let (seconds, bytes) = decode(token)?;
    let seconds: u64 = seconds.parse()?;
    Ok(((seconds != 0).then(|| Duration::from_secs(seconds)), bytes))
}
