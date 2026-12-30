use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};

use anyhow::{Context, Result, bail, ensure};

use crate::remote::device;

const DEFAULT: &str = "DEFAULT";

fn parse_address(input: &str) -> Result<SocketAddr> {
    let address = match input.parse::<IpAddr>() {
        Ok(ip) => SocketAddr::new(ip, device::DEFAULT_PORT),
        Err(_) => input.parse::<SocketAddr>().context("expected IP[:PORT]")?,
    };
    ensure!(
        !address.ip().is_unspecified() && !address.ip().is_multicast() && address.port() != 0,
        "specify a local unicast IP and a nonzero port"
    );
    Ok(address)
}

fn default_address() -> Result<SocketAddr> {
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
        [] => bail!("no LAN IPv4 interface found; specify ADDRESS"),
        _ => {
            let choices = addresses
                .iter()
                .map(|(addr, name)| format!("{name}={addr}"))
                .collect::<Vec<_>>()
                .join(", ");
            bail!(
                "multiple IPv4 interfaces; choose one with teal +ssh --devices host ADDRESS: {choices}"
            );
        }
    }
}

fn resolve(options: &[&str]) -> Result<Vec<SocketAddr>> {
    resolve_with(options, default_address)
}

fn resolve_with(
    options: &[&str],
    mut default: impl FnMut() -> Result<SocketAddr>,
) -> Result<Vec<SocketAddr>> {
    let options: &[&str] = if options.is_empty() {
        &[DEFAULT]
    } else {
        options
    };
    let mut addresses = Vec::new();
    let mut resolved_default = None;
    for option in options {
        let address = if *option == DEFAULT {
            match resolved_default {
                Some(address) => address,
                None => {
                    let address = default()?;
                    resolved_default = Some(address);
                    address
                }
            }
        } else {
            parse_address(option)?
        };
        if !addresses.contains(&address) {
            addresses.push(address);
        }
    }
    Ok(addresses)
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

pub(super) fn running() -> Result<Option<Vec<SocketAddr>>> {
    let Some(reply) = crate::control::request_service("device\naddress")? else {
        return Ok(None);
    };
    let reply = reply.trim();
    if reply.is_empty() {
        return Ok(None);
    }
    serde_json::from_str(reply)
        .context("invalid listener addresses")
        .map(Some)
}

pub(super) fn start(options: &[&str], foreground: bool) -> Result<()> {
    let addresses = resolve(options)?;
    if foreground {
        device::prepare_host()?;
        return crate::cli::service::run_owner(&addresses);
    }
    if running()?.is_none() {
        device::prepare_host()?;
        crate::cli::service::start()?;
    }
    let request = format!(
        "device\nlisten {}",
        addresses
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(" ")
    );
    let reply =
        crate::control::request_service(&request)?.context("service exited during startup")?;
    let current: Vec<SocketAddr> =
        serde_json::from_str(&reply).context("invalid listener addresses")?;
    for address in current {
        eprintln!("Listening on {address} (TCP and UDP)");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn address(value: &str) -> SocketAddr {
        value.parse().unwrap()
    }

    fn unexpected_default() -> Result<SocketAddr> {
        bail!("default address should not be resolved")
    }

    #[test]
    fn default_resolves_lazily_and_deduplicates() -> Result<()> {
        let default = address("192.168.1.5:4443");
        let mut calls = 0;
        let resolved = resolve_with(&[], || {
            calls += 1;
            Ok(default)
        })?;
        assert_eq!(resolved, [default]);
        assert_eq!(calls, 1);

        calls = 0;
        let resolved = resolve_with(
            &["DEFAULT", "100.64.0.2", "192.168.1.5:4443", "DEFAULT"],
            || {
                calls += 1;
                Ok(default)
            },
        )?;
        assert_eq!(resolved, [default, address("100.64.0.2:4443")]);
        assert_eq!(calls, 1);
        assert_eq!(
            resolve_with(&["100.64.0.2"], unexpected_default)?,
            [address("100.64.0.2:4443")]
        );
        Ok(())
    }

    #[test]
    fn explicit_addresses_accept_bare_ips_and_ports() -> Result<()> {
        let resolved = resolve_with(
            &[
                "127.0.0.1:5000",
                "100.64.0.2",
                "::1",
                "127.0.0.1:5000",
                "[::1]:4443",
            ],
            unexpected_default,
        )?;
        assert_eq!(
            resolved,
            [
                address("127.0.0.1:5000"),
                address("100.64.0.2:4443"),
                address("[::1]:4443"),
            ]
        );
        Ok(())
    }

    #[test]
    fn rejects_invalid_addresses() {
        for invalid in [
            "0.0.0.0",
            "0.0.0.0:4443",
            "::",
            "[::]:4443",
            "224.0.0.1",
            "239.1.2.3:4443",
            "ff02::1",
            "127.0.0.1:0",
            "not-an-address",
            "127.0.0.1:99999",
            "default",
        ] {
            assert!(
                resolve_with(&[invalid], unexpected_default).is_err(),
                "{invalid}"
            );
        }
    }
}
