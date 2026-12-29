use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};

use anyhow::{Context, Result, bail, ensure};
use data_encoding::HEXLOWER;

use crate::remote::{Target, device};

pub(super) fn run(args: &[&str], help: bool) -> Result<u8> {
    if help {
        return super::help::device(args.first().copied());
    }
    match args {
        [] => request(&["list"])?,
        ["create", name, handles @ ..] => {
            let id = device::create(name, handles)?;
            println!("{name} {}", HEXLOWER.encode(id.as_bytes()));
        }
        ["host", options @ ..] => host(options)?,
        ["serve", options @ ..] => {
            let address = bind_address(options)?;
            device::prepare_host()?;
            eprintln!("Listening on {address} (TCP and UDP); leave this terminal open.");
            super::service::run_owner(Some(address))?;
        }
        ["check", "host"] => {
            let address = running()?.context("device listener is not running")?;
            println!("Device listener running on {address} (TCP and UDP)");
        }
        ["check", name] => {
            let address = device::check(&device::profile_name(name)?)?;
            println!("{name} at {address}: TPM login and authenticated QUIC request succeeded");
        }
        ["list"] | ["suspend" | "resume" | "revoke", _] => {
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
    eprintln!("Teal is listening on {address}. Allow TCP and UDP from your viewers.");
    eprintln!("Your first teal +ssh connection can now log in with the host account password.");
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
    fn listener_requires_a_concrete_address() {
        assert!(bind_address(&["0.0.0.0:4443"]).is_err());
        assert!(bind_address(&["127.0.0.1:0"]).is_err());
    }
}
