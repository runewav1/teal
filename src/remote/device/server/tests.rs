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
    device::create("host", &["81000001", "81000002"])?;
    device::create("home", &["81000001", "81000003"])?;
    let (sender, _receiver) = std::sync::mpsc::channel();
    let host = Listener::start(
        "127.0.0.1:0".parse()?,
        SessionEvents::Headless { sender, id: None },
        Registry::open()?,
    )?;
    let address = host.endpoint.lock().unwrap().as_ref().unwrap().address()?;
    let code = BASE64URL_NOPAD.decode(host.command("invite")?.as_bytes())?;
    device::join("home", address, &code)?;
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
fn invitations_login_and_device_management() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let registry = Registry::temporary(dir.path().join("registry"))?;
    let (sender, _receiver) = std::sync::mpsc::channel();
    let host = Listener::start(
        "127.0.0.1:0".parse()?,
        SessionEvents::Headless { sender, id: None },
        registry,
    )?;
    let address = host
        .endpoint
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .address()?
        .to_string();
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
