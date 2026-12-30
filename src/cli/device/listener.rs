use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};

use anyhow::{Context, Result, bail, ensure};

use crate::remote::device;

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
                    );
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

pub(super) fn running() -> Result<Option<SocketAddr>> {
    crate::control::request_service("device\naddress")?
        .filter(|reply| !reply.is_empty())
        .map(|reply| reply.parse().context("invalid listener address"))
        .transpose()
}

pub(super) fn start(options: &[&str], foreground: bool) -> Result<()> {
    if foreground {
        let address = bind_address(options)?;
        device::prepare_host()?;
        eprintln!("Listening on {address} (TCP and UDP)");
        return crate::cli::service::run_owner(Some(address));
    }
    let address = if let Some(address) = running()? {
        ensure!(
            options.is_empty() || bind_address(options)? == address,
            "already listening on {address}"
        );
        address
    } else {
        let address = bind_address(options)?;
        device::prepare_host()?;
        crate::cli::service::start()?;
        crate::control::request_service(&format!("device\nlisten {address}"))?
            .context("service exited during startup")?;
        address
    };
    eprintln!("Listening on {address} (TCP and UDP)");
    Ok(())
}

#[test]
fn listener_requires_a_concrete_address() {
    assert!(bind_address(&["0.0.0.0:4443"]).is_err());
    assert!(bind_address(&["127.0.0.1:0"]).is_err());
}
