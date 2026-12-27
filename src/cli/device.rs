use anyhow::{Context, Result, bail};
use data_encoding::{BASE64URL_NOPAD, HEXLOWER};
use zeroize::Zeroizing;

use crate::remote::{Target, device};

pub(super) fn run(args: &[&str]) -> Result<u8> {
    match args {
        ["create", name, handles @ ..] => {
            let id = device::create(name, handles)?;
            println!("{name} {}", HEXLOWER.encode(id.as_bytes()));
        }
        ["serve", address] => super::service::run_owner(Some(address.parse()?))?,
        ["invite" | "cancel" | "list"] | ["replace" | "suspend" | "resume" | "revoke", _] => {
            if matches!(args[0], "invite" | "replace") {
                eprintln!("Private code: grants persistent owner access. Expires in five minutes.");
            }
            let command = format!("device\n{}", args.join(" "));
            let response =
                crate::control::request_service(&command)?.context("service is not running")?;
            if !response.is_empty() {
                println!("{}", response.trim_end());
            }
        }
        ["stop"] => {
            crate::control::request_service("device\nstop")?.context("service is not running")?;
        }
        ["join", name, address] => {
            let address = address.parse()?;
            device::validate(name)?;
            let input = Zeroizing::new(rpassword::prompt_password("Private invitation: ")?);
            let code = Zeroizing::new(BASE64URL_NOPAD.decode(input.trim().as_bytes())?);
            device::join(name, address, &code)?;
        }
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
