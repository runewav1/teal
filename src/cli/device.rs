use std::io::{IsTerminal, Read};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};

use anyhow::{Context, Result, bail, ensure};
use data_encoding::{BASE64URL_NOPAD, HEXLOWER};
use zeroize::Zeroizing;

use crate::remote::{Target, device};

pub(super) fn run(args: &[&str]) -> Result<u8> {
    match args {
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
            let address = device::check(name)?;
            println!("{name} at {address}: TPM login and authenticated QUIC request succeeded");
        }
        ["invite" | "cancel" | "list"] | ["replace" | "suspend" | "resume" | "revoke", _] => {
            request(args)?;
        }
        ["stop"] => {
            crate::control::request_service("device\nstop")?.context("service is not running")?;
        }
        ["join", name, "--stdin"] => {
            let input = std::io::stdin();
            ensure!(
                !input.is_terminal(),
                "omit --stdin to use the hidden prompt"
            );
            let mut text = Zeroizing::new(String::new());
            input.lock().take(16385).read_to_string(&mut text)?;
            enroll(name, None, &text)?;
        }
        ["join", name] => join(name, None)?,
        ["join", name, address] => join(name, Some(address.parse()?))?,
        ["connect", rest @ ..] => {
            let (name, id) = super::remote_target(rest)?;
            device::validate(name)?;
            super::attach(Target::Device((*name).into()), id)?;
        }
        ["logout", name] => {
            device::validate(name)?;
            crate::control::request(None, &format!("device-logout\n{name}"))?;
        }
        ["forget", name] => device::forget(name)?,
        ["delete-key", name, "--confirm"] => device::delete(name)?,
        _ => bail!("see teal +device --help"),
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
                return Ok(SocketAddr::new(ip.into(), 4443));
            }
            let mut addresses: Vec<_> = if_addrs::get_if_addrs()?
                .into_iter()
                .filter(|interface| interface.is_oper_up())
                .filter_map(|interface| match interface.ip() {
                    IpAddr::V4(ip) if lan_ip(ip) => {
                        Some((SocketAddr::new(ip.into(), 4443), interface.name))
                    }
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
                        "multiple IPv4 interfaces; choose one with teal +device host IP:PORT: {choices}"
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
    let (options, invite) = match options {
        [rest @ .., "--invite"] => (rest, true),
        _ => (options, false),
    };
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
    if invite {
        request(&["invite"])?;
    } else {
        eprintln!("Your first teal +ssh connection can now log in with the host account password.");
    }
    Ok(())
}

fn request(args: &[&str]) -> Result<()> {
    let address = if matches!(args[0], "invite" | "replace") {
        Some(running()?.context("start the host with teal +device host")?)
    } else {
        None
    };
    let command = format!("device\n{}", args.join(" "));
    let response = Zeroizing::new(
        crate::control::request_service(&command)?.context("service is not running")?,
    );
    if let Some(address) = address {
        eprintln!(
            "Private invitation: grants persistent owner access. Within five minutes, run teal +ssh NAME --join on the viewer and paste this line:"
        );
        println!("teal1:{address}/{}", response.trim_end());
    } else if !response.is_empty() {
        println!("{}", response.trim_end());
    }
    Ok(())
}

pub(super) fn join(name: &str, address: Option<SocketAddr>) -> Result<()> {
    device::validate(name)?;
    let input = Zeroizing::new(rpassword::prompt_password("Private invitation: ")?);
    enroll(name, address, &input)
}

fn enroll(name: &str, address: Option<SocketAddr>, input: &str) -> Result<()> {
    let (address, code) = invitation(input, address)?;
    device::join(name, address, &code)?;
    eprintln!("Enrolled {name} at {address}. Reconnect with teal +ssh {name} --auth=device");
    Ok(())
}

fn invitation(
    text: &str,
    explicit: Option<SocketAddr>,
) -> Result<(SocketAddr, Zeroizing<Vec<u8>>)> {
    ensure!(text.len() <= 16384, "invitation too long");
    let text = text.trim();
    let (address, encoded) = if let Some(token) = text.strip_prefix("teal1:") {
        let (address, code) = token.split_once('/').context("incomplete invitation")?;
        let address: SocketAddr = address.parse().context("invalid invitation address")?;
        ensure!(
            explicit.is_none_or(|expected| expected == address),
            "invitation address mismatch"
        );
        (address, code)
    } else {
        (
            explicit.context("legacy invitation requires teal +device join NAME IP:PORT")?,
            text,
        )
    };
    let code = Zeroizing::new(
        BASE64URL_NOPAD
            .decode(encoded.as_bytes())
            .context("invalid invitation encoding")?,
    );
    ensure!(!code.is_empty(), "empty invitation");
    Ok((address, code))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invitations_bind_the_supplied_destination() -> Result<()> {
        let address = "[::1]:4443".parse()?;
        let token = "teal1:[::1]:4443/AQID";
        assert_eq!(invitation(token, None)?.0, address);
        assert_eq!(&**invitation("AQID", Some(address))?.1, &[1, 2, 3]);
        assert!(invitation(token, Some("127.0.0.1:4443".parse()?)).is_err());
        assert!(invitation("AQID", None).is_err());
        assert!(bind_address(&["0.0.0.0:4443"]).is_err());
        Ok(())
    }
}
