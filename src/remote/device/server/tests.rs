use super::*;
use crate::remote::device::{login, stream};
use sshake::{Client, Identity, enrollment};

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a disposable swtpm, Secret Service and XDG config directory"]
fn simulated_tpm_profile() -> Result<()> {
    use crate::remote::device;
    ensure!(std::env::var("TPM2TOOLS_TCTI")?.starts_with("swtpm:"));
    ensure!(std::env::var("TEAL_DISPOSABLE_TEST")? == std::env::var("XDG_CONFIG_HOME")?);
    device::prepare_host()?;
    device::prepare_host()?;
    assert!(device::create("host", &[]).is_err());
    let (sender, _receiver) = std::sync::mpsc::channel();
    let host = Listener::bind(
        "127.0.0.1:0".parse()?,
        SessionEvents::Headless { sender, id: None },
    )?;
    let address = host.address()?;
    let code = BASE64URL_NOPAD.decode(host.command("invite")?.as_bytes())?;
    device::join("home", address, &code)?;
    assert_eq!(device::check("home")?, address);
    assert!(device::delete("home").is_err());
    let connection = device::Profile::load("home")?.connect()?;
    let list = host.command("list")?;
    let id = list
        .split_whitespace()
        .next()
        .context("missing enrollment")?;
    connection.close();
    host.command(&format!("revoke {id}"))?;
    assert!(device::Profile::load("home")?.connect().is_err());
    device::forget("home")?;
    device::delete("home")?;
    assert!(device::delete("host").is_err());
    drop(host);
    Ok(())
}

fn join(address: &str, code: &str) -> Result<Client> {
    let code = BASE64URL_NOPAD.decode(code.as_bytes())?;
    runtime()?.block_on(async {
        let tcp = stream(address, JOIN).await?;
        Ok(enrollment::join(tcp, Identity::generate()?, &code, Default::default()).await?)
    })
}

#[test]
fn password_bootstrap_enrolls_device_for_fast_login() -> Result<()> {
    use sshake::enrollment::bootstrap;
    use sshake::{Client, Identity};
    use zeroize::Zeroizing;

    let dir = tempfile::tempdir()?;
    let registry = Registry::temporary(dir.path().join("registry"))?;
    let host_peer = registry.service.peer().clone();
    let (sender, _receiver) = std::sync::mpsc::channel();
    let host = Listener::start_with_verify(
        "127.0.0.1:0".parse()?,
        SessionEvents::Headless { sender, id: None },
        registry,
        |user, password| {
            if user == "owner" && password == "correct horse" {
                Ok(())
            } else {
                anyhow::bail!("rejected")
            }
        },
    )?;
    let address = host.address()?;
    let tcp = runtime()?.block_on(stream(&address.to_string(), BOOTSTRAP))?;
    let wrong = runtime()?.block_on(bootstrap(
        tcp,
        Identity::generate()?,
        "owner",
        |_| true,
        |_| Ok(Zeroizing::new("wrong".into())),
    ));
    assert!(wrong.is_err());
    assert!(host.command("list")?.is_empty());

    let device = Identity::generate()?;
    let tcp = runtime()?.block_on(stream(&address.to_string(), BOOTSTRAP))?;
    let host_peer_from_bootstrap = runtime()?.block_on(bootstrap(
        tcp,
        device.clone(),
        "owner",
        |_| true,
        |_| Ok(Zeroizing::new("correct horse".into())),
    ))?;
    assert_eq!(host_peer_from_bootstrap, host_peer);
    assert_eq!(host.command("list")?.lines().count(), 1);

    let tcp = runtime()?.block_on(stream(&address.to_string(), LOGIN))?;
    let login = runtime()?.block_on(enrollment::login(tcp, &Client::direct(device, host_peer)?))?;
    let peer = quic::Client::new(&address.to_string(), login).connect()?;
    peer.check()?;
    peer.close();
    Ok(())
}

#[test]
fn invitations_login_and_device_management() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let registry = Registry::temporary(dir.path().join("registry"))?;
    let (sender, _receiver) = std::sync::mpsc::channel();
    let host = Listener::start_with_verify(
        "127.0.0.1:0".parse()?,
        SessionEvents::Headless { sender, id: None },
        registry,
        |_, _| Ok(()),
    )?;
    let address = host.address()?.to_string();
    let cancelled = host.command("invite")?;
    host.command("cancel")?;
    assert!(join(&address, &cancelled).is_err());
    let code = host.command("invite")?;
    let first = join(&address, &code)?;
    assert!(join(&address, &code).is_err());
    let login = |device: &Client| runtime()?.block_on(login(&address, device, None));
    let grant = login(&first)?;
    assert_ne!(grant.id(), first.id());
    let connection = quic::Client::new(&address, grant).connect()?;
    connection.check()?;
    let list = host.command("list")?;
    let id = list.split_whitespace().next().unwrap();
    host.command(&format!("suspend {id}"))?;
    assert!(login(&first).is_err());
    runtime()?.block_on(async {
        timeout(Duration::from_secs(3), async {
            while connection.alive() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
    })?;
    host.command(&format!("resume {id}"))?;
    login(&first)?;
    let second = join(&address, &host.command(&format!("replace {id}"))?)?;
    assert!(login(&first).is_err());
    login(&second)?;
    host.command(&format!("revoke {id}"))?;
    assert!(login(&second).is_err());
    assert!(host.command("list")?.is_empty());
    Ok(())
}
