use std::fmt::Write;
use std::net::SocketAddr;

use anyhow::{Result, bail};
use serde::Serialize;

use super::{Format, device_usage, matches_id, unique, width};
use crate::remote::device::{self, AccessError, DeviceInfo, Profile};

#[derive(Serialize)]
struct Row {
    id: String,
    #[serde(rename = "type")]
    kind: &'static str,
    status: String,
    user: Option<String>,
    hostname: Option<String>,
    account: String,
    fingerprint: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    address: Option<SocketAddr>,
    #[serde(skip_serializing_if = "Option::is_none")]
    alias: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip)]
    profile: Option<String>,
}

impl Row {
    fn host(p: Profile) -> Result<Self> {
        Ok(Self {
            fingerprint: p.fingerprint()?,
            key: Some(p.key_id()?),
            id: p.id,
            kind: "host",
            status: "unknown".into(),
            user: Some(p.user),
            hostname: Some(p.hostname),
            account: p.account,
            address: Some(p.address),
            alias: Some(p.alias),
            profile: Some(p.name),
            error: None,
        })
    }

    fn client(c: DeviceInfo) -> Self {
        Self {
            id: c.id,
            kind: "client",
            status: c.status,
            user: c.user,
            hostname: c.hostname,
            account: c.account,
            fingerprint: c.fingerprint,
            address: None,
            alias: None,
            key: None,
            profile: None,
            error: None,
        }
    }

    fn label(&self) -> String {
        format!(
            "{}@{}",
            self.user.as_deref().unwrap_or("?"),
            self.hostname.as_deref().unwrap_or("?")
        )
    }

    fn probe(&mut self) {
        let Some(name) = &self.profile else { return };
        if crate::control::request_or_resident(None, &format!("device-check\n{name}"))
            .is_ok_and(|s| s == "connected")
        {
            self.status = "connected".into();
            return;
        }
        match device::check(name) {
            Ok(_) => self.status = "online".into(),
            Err(error) => {
                self.status = failure(&error).into();
                self.error = Some(match error.downcast_ref::<AccessError>() {
                    Some(AccessError::Retired | AccessError::Unknown) => format!(
                        "device key is {}; run `teal +ssh --devices reset {}` to enroll again",
                        self.status, self.id
                    ),
                    _ => format!("{error:#}"),
                });
            }
        }
    }

    fn details(&self) -> String {
        let mut out = format!(
            "ID:           {}\nType:         {}\nStatus:       {}\nUser@host:    {}\nAccount:      {}\n",
            self.id,
            self.kind,
            self.status,
            self.label(),
            self.account
        );
        if let Some(alias) = &self.alias {
            let _ = writeln!(out, "Alias:        {alias}");
        }
        if let Some(address) = self.address {
            let _ = writeln!(out, "Address:      {address}");
        }
        let _ = writeln!(out, "Certificate:  {}", self.fingerprint);
        if let Some(key) = &self.key {
            let _ = writeln!(out, "Local key:    {key}");
        }
        if let Some(error) = &self.error {
            let _ = writeln!(out, "Error:        {error}");
        }
        out
    }
}

fn failure(error: &anyhow::Error) -> &'static str {
    use std::io::ErrorKind;
    match error.downcast_ref::<AccessError>() {
        Some(AccessError::Suspended) => "suspended",
        Some(AccessError::Retired) => "retired",
        Some(AccessError::Unknown) => "unenrolled",
        None if error.is::<tokio::time::error::Elapsed>() => "offline",
        None if error.downcast_ref::<std::io::Error>().is_some_and(|e| {
            matches!(
                e.kind(),
                ErrorKind::ConnectionRefused
                    | ErrorKind::TimedOut
                    | ErrorKind::HostUnreachable
                    | ErrorKind::NetworkUnreachable
            )
        }) =>
        {
            "offline"
        }
        None => "error",
    }
}

fn selected(p: &Profile, target: &str) -> bool {
    matches_id(&p.id, target)
        || p.alias.eq_ignore_ascii_case(target)
        || device::profile_name(target).is_ok_and(|name| name == p.name)
        || target
            .split_once('@')
            .is_some_and(|(user, host)| user == p.account && p.alias.eq_ignore_ascii_case(host))
}

pub(super) fn host(target: &str) -> Result<Profile> {
    unique(
        device::profiles()?
            .into_iter()
            .filter(|p| selected(p, target)),
        "host",
        target,
    )
}

fn clients() -> Result<Vec<DeviceInfo>> {
    match crate::control::request_service("device\nclients")? {
        Some(reply) if !reply.is_empty() => Ok(serde_json::from_str(&reply)?),
        _ => device::offline_clients(),
    }
}

pub(super) fn show(target: &str, check: bool, format: Format) -> Result<()> {
    let mut row = if check {
        Row::host(host(target)?)?
    } else {
        let mut rows = device::profiles()?
            .into_iter()
            .filter(|p| selected(p, target))
            .map(Row::host)
            .collect::<Result<Vec<_>>>()?;
        if super::valid_id(target) {
            rows.extend(
                clients()?
                    .into_iter()
                    .filter(|c| matches_id(&c.id, target))
                    .map(Row::client),
            );
        }
        unique(rows.into_iter(), "device", target)?
    };
    row.probe();
    format.print(&row, |r| {
        if check {
            format!("{}: {}", r.label(), r.status)
        } else {
            r.details()
        }
    })?;
    if check && let Some(error) = row.error {
        bail!("{error}");
    }
    Ok(())
}

pub(super) fn list(args: &[&str], format: Format) -> Result<()> {
    let (mut hosts, mut inbound, mut offline) = (true, true, false);
    for arg in args {
        match *arg {
            "--hosts" if hosts && inbound => inbound = false,
            "--clients" if hosts && inbound => hosts = false,
            "--offline" if !offline => offline = true,
            _ => bail!("{}", device_usage(&["list"])),
        }
    }
    let mut rows = Vec::new();
    if hosts {
        rows = device::profiles()?
            .into_iter()
            .map(Row::host)
            .collect::<Result<_>>()?;
        if !offline && !rows.is_empty() {
            std::thread::scope(|scope| {
                let chunk = rows.len().div_ceil(4);
                for group in rows.chunks_mut(chunk) {
                    scope.spawn(|| group.iter_mut().for_each(Row::probe));
                }
            });
        }
    }
    if inbound {
        let devices = if offline {
            device::offline_clients()?
        } else {
            clients()?
        };
        rows.extend(devices.into_iter().map(Row::client));
    }
    format.print(&rows, |rows| table(rows))
}

fn table(rows: &[Row]) -> String {
    if rows.is_empty() {
        return "No devices found.".into();
    }
    let width = width(rows.iter().map(|r| r.id.as_str()));
    let mut out = format!(
        "{:<width$}  {:<6}  {:<10}  USER@HOST\n",
        "ID", "TYPE", "STATUS"
    );
    for r in rows {
        let _ = writeln!(
            out,
            "{:<width$.width$}  {:<6}  {:<10}  {}",
            r.id,
            r.kind,
            r.status,
            r.label()
        );
    }
    out
}

#[test]
fn network_failures_do_not_imply_revocation() {
    use std::io::ErrorKind;
    for (error, expected) in [
        (AccessError::Suspended.into(), "suspended"),
        (AccessError::Retired.into(), "retired"),
        (AccessError::Unknown.into(), "unenrolled"),
        (std::io::Error::from(ErrorKind::TimedOut).into(), "offline"),
        (
            std::io::Error::from(ErrorKind::UnexpectedEof).into(),
            "error",
        ),
    ] {
        assert_eq!(failure(&error), expected);
    }
}
