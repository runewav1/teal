use std::fmt::Write;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};

use anyhow::{Context, Result, bail, ensure};
use data_encoding::HEXLOWER;
use serde::Serialize;

use super::output::Format;
use crate::remote::{Target, device};

pub(super) fn run(args: &[&str]) -> Result<u8> {
    match args {
        [] | ["list"] => request(&["list"])?,
        ["--json"] | ["list", "--json"] | ["--json", "list"] => request(&["list-json"])?,
        ["check"] | ["check", "--json"] | ["--json", "check"] => {
            bail!("usage: teal +ssh --devices check <host> [--json]")
        }
        ["check", name] => check(name, Format::Text)?,
        ["check", name, "--json"] | ["check", "--json", name] | ["--json", "check", name] => {
            check(name, Format::Json)?
        }
        ["create", name, handles @ ..] => {
            let id = device::create(name, handles)?;
            println!("{name} {}", HEXLOWER.encode(id.as_bytes()));
        }
        ["host", options @ ..] => host(options)?,
        ["serve", options @ ..] => {
            let address = bind_address(options)?;
            device::prepare_host()?;
            eprintln!("Listening on {address} (TCP and UDP)");
            super::service::run_owner(Some(address))?;
        }
        ["suspend" | "resume" | "revoke", _] => {
            request(args)?;
        }
        ["stop"] => {
            crate::control::request_service("device\nstop")?.context("service is not running")?;
        }
        ["connect", rest @ ..] => {
            let (name, id) = super::remote_target(rest)?;
            super::attach(Target::Device(device::profile_name(name)?), id)?;
        }
        ["logout", name] => {
            let name = device::profile_name(name)?;
            crate::control::request(None, &format!("device-logout\n{name}"))?;
        }
        ["forget", name] => device::forget(&device::profile_name(name)?)?,
        ["delete-key", "host", "--confirm"] => device::delete("host")?,
        ["delete-key", name, "--confirm"] => device::delete(&device::profile_name(name)?)?,
        [op @ ("suspend" | "resume" | "revoke")] => bail!("usage: teal +ssh --devices {op} <id>"),
        ["delete-key", _] => bail!("deleting a key is permanent. Add --confirm to continue."),
        _ => bail!("invalid device command. Run `teal +ssh --devices --help` for usage."),
    }
    Ok(0)
}

#[derive(Serialize)]
struct Check<'a> {
    name: &'a str,
    address: SocketAddr,
    status: &'static str,
}

fn check(name: &str, format: Format) -> Result<()> {
    let (address, status) = if name == "host" {
        (
            running()?.context("device listener is not running")?,
            "listening",
        )
    } else {
        (device::check(&device::profile_name(name)?)?, "connected")
    };
    let result = Check {
        name,
        address,
        status,
    };
    format.print(&result, |r| {
        format!("{} ({}): {}", r.name, r.address, r.status)
    })
}

/// The registry returns full IDs in ascending order, so collisions are adjacent.
pub(super) fn list(rows: &[device::DeviceInfo], format: Format) -> Result<String> {
    format.render(rows, |rows| {
        const SHORT: usize = 8;
        let Some(first) = rows.first() else {
            return String::new();
        };
        let collision = rows
            .windows(2)
            .any(|pair| pair[0].id[..SHORT] == pair[1].id[..SHORT]);
        let width = if collision { first.id.len() } else { SHORT };
        let mut table = format!("{:<width$}  {:<9}  USER@HOST\n", "ID", "STATUS");
        for row in rows {
            let host = row.hostname.as_deref().unwrap_or("?");
            let _ = writeln!(
                table,
                "{}  {:<9}  {}@{host}",
                &row.id[..width],
                row.status,
                row.account
            );
        }
        table
    })
}

fn bind_address(options: &[&str]) -> Result<SocketAddr> {
    match options {
        [address] => {
            let address: SocketAddr = address.parse().context("expected IP:PORT")?;
            ensure!(
                !address.ip().is_unspecified()
                    && !address.ip().is_multicast()
                    && address.port() != 0,
                "specify a local unicast IP and a nonzero port"
            );
            Ok(address)
        }
        [] => {
            if let Some(ip) = routed_ipv4() {
                return Ok(SocketAddr::new(ip.into(), device::DEFAULT_PORT));
            }
            let mut addresses: Vec<_> = if_addrs::get_if_addrs()?
                .into_iter()
                .filter(|interface| interface.is_oper_up())
                .filter_map(|interface| match interface.ip() {
                    IpAddr::V4(ip) if lan_ip(ip) => Some((
                        SocketAddr::new(ip.into(), device::DEFAULT_PORT),
                        interface.name,
                    )),
                    _ => None,
                })
                .collect();
            addresses.sort_unstable_by_key(|(address, _)| *address);
            addresses.dedup_by_key(|(address, _)| *address);
            match addresses.as_slice() {
                [(only, _)] => Ok(*only),
                [] => bail!("no LAN IPv4 interface found; specify IP:PORT"),
                _ => {
                    let choices = addresses
                        .iter()
                        .map(|(addr, name)| format!("{name}={addr}"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    bail!(
                        "multiple IPv4 interfaces; choose one with teal +ssh --devices host IP:PORT: {choices}"
                    )
                }
            }
        }
        _ => bail!("expected an optional IP:PORT"),
    }
}

fn routed_ipv4() -> Option<Ipv4Addr> {
    // UDP connect only asks the OS which source address it would route.
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).ok()?;
    match socket.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if lan_ip(ip) => Some(ip),
        _ => None,
    }
}

fn lan_ip(ip: Ipv4Addr) -> bool {
    !ip.is_unspecified()
        && !ip.is_loopback()
        && !ip.is_link_local()
        && !ip.is_multicast()
        && !ip.is_broadcast()
}

fn running() -> Result<Option<SocketAddr>> {
    crate::control::request_service("device\naddress")?
        .filter(|reply| !reply.is_empty())
        .map(|reply| reply.parse().context("invalid listener address"))
        .transpose()
}

fn host(options: &[&str]) -> Result<()> {
    let address = if let Some(address) = running()? {
        ensure!(
            options.is_empty() || bind_address(options)? == address,
            "already listening on {address}"
        );
        address
    } else {
        let address = bind_address(options)?;
        device::prepare_host()?;
        super::service::start()?;
        crate::control::request_service(&format!("device\nlisten {address}"))?
            .context("service exited during startup")?;
        address
    };
    eprintln!("Listening on {address} (TCP and UDP)");
    Ok(())
}

fn request(args: &[&str]) -> Result<()> {
    let command = format!("device\n{}", args.join(" "));
    let response = crate::control::request_service(&command)?.context("service is not running")?;
    if !response.is_empty() {
        println!("{}", response.trim_end());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_output_keeps_full_ids_in_json_and_on_collision() -> Result<()> {
        let row = |id: &str| device::DeviceInfo {
            id: id.into(),
            status: "active",
            account: "owner".into(),
            hostname: Some("pc".into()),
        };
        let first = "01234567000000000000000000000000";
        let second = "0123456789abcdef0123456789abcdef";
        let mut rows = [row(first), row(second)];
        assert_eq!(list(&[], Format::Json)?, "[]");
        assert!(list(&[], Format::Text)?.is_empty());
        let one = list(&rows[..1], Format::Text)?;
        assert_eq!(
            one,
            "ID        STATUS     USER@HOST\n01234567  active     owner@pc\n"
        );
        let both = list(&rows, Format::Text)?;
        assert!(both.contains(first) && both.contains(second));
        let json: serde_json::Value = serde_json::from_str(&list(&rows[..1], Format::Json)?)?;
        assert_eq!(
            json,
            serde_json::json!([{
                "id": first, "status": "active", "account": "owner", "hostname": "pc"
            }])
        );
        rows[0].hostname = None;
        assert!(list(&rows, Format::Text)?.contains("owner@?"));
        let json: serde_json::Value = serde_json::from_str(&list(&rows, Format::Json)?)?;
        assert_eq!(json[0].get("hostname"), Some(&serde_json::Value::Null));
        Ok(())
    }

    #[test]
    fn listener_requires_a_concrete_address() {
        assert!(bind_address(&["0.0.0.0:4443"]).is_err());
        assert!(bind_address(&["127.0.0.1:0"]).is_err());
    }
}
