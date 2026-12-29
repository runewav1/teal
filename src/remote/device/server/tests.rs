use super::*;
use crate::remote::device::{login, stream};
use sshake::{Client, Identity};

// sshake replies to the viewer before the listener persists the enrollment.
fn enrolled_list(host: &Listener, hostname: &str) -> Result<String> {
    let label = format!("owner@{hostname}");
    for _ in 0..300 {
        let list = host.command("list")?;
        if list.split_whitespace().last() == Some(&label) {
            return Ok(list);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    bail!("missing {label} in device list")
}

#[test]
fn list_distinguishes_duplicate_labels_and_colliding_ids() -> Result<()> {
    let first = "01234567000000000000000000000000";
    let second = "0123456789abcdef0123456789abcdef";
    let list = format_devices(vec![
        (second.into(), "suspended", "owner@pc".into()),
        (first.into(), "active", "owner@pc".into()),
    ])?;
    let ids: Vec<_> = list
        .lines()
        .filter_map(|row| row.split_whitespace().next())
        .collect();
    assert_eq!(ids, ["ID", first, second]);
    Ok(())
}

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
    let host = Listener::start(
        std::env::var("TEAL_TEST_ADDRESS")?.parse()?,
        SessionEvents::Headless { sender, id: None },
        Registry::open()?,
        |user, password| {
            ensure!(user == "owner" && password == "test");
            Ok(())
        },
    )?;
    let address = host.address()?;
    device::FirstContact::connect(&format!("owner@{address}"))?.enroll(
        "home",
        |peer| peer == host.registry.service.peer(),
        |_| Ok(zeroize::Zeroizing::new("test".into())),
    )?;
    assert_eq!(device::check("home")?, address);
    assert!(device::delete("home").is_err());
    let list = enrolled_list(&host, gethostname::gethostname().to_str().unwrap())?;
    assert_eq!(list.lines().count(), 2);
    host.registry.save()?;
    assert!(device::delete("host").is_err());
    drop(host);
    Ok(())
}

#[test]
fn password_bootstrap_enrolls_device_for_fast_login() -> Result<()> {
    use sshake::enrollment::bootstrap;
    use zeroize::Zeroizing;

    let dir = tempfile::tempdir()?;
    let registry = Registry::temporary(dir.path().join("registry"))?;
    let host_peer = registry.service.peer().clone();
    let (sender, _receiver) = std::sync::mpsc::channel();
    let host = Listener::start(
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
        "viewer",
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
        "viewer",
        |_| true,
        |_| Ok(Zeroizing::new("correct horse".into())),
    ))?;
    assert_eq!(host_peer_from_bootstrap, host_peer);
    let first = Client::direct(device, host_peer)?;
    let address = address.to_string();

    let login = |device: &Client| runtime()?.block_on(login(&address, device, None));
    let grant = login(&first)?;
    assert_ne!(grant.id(), first.id());
    let connection = quic::Client::new(&address, grant).connect()?;
    connection.check()?;
    let list = enrolled_list(&host, "viewer")?;
    let service = &host.registry.service;
    let device = service.devices()?[0].id();
    let full = device_id(device);
    let id = &full[..SHORT_ID];
    assert_eq!(
        list.split_whitespace().collect::<Vec<_>>(),
        ["ID", "STATUS", "USER@HOST", id, "active", "owner@viewer"]
    );
    assert_eq!(find(service, &full)?.id(), device);
    assert_eq!(find(service, &id[..4].to_ascii_uppercase())?.id(), device);
    assert!(find(service, &id[..3]).is_err());
    assert!(find(service, "zzzz").is_err());
    assert!(find(service, &format!("{full}0")).is_err());
    let unknown = if id.starts_with("0000") {
        "ffff"
    } else {
        "0000"
    };
    assert!(find(service, unknown).is_err());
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
    host.command(&format!("revoke {id}"))?;
    let labels: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.path().join("registry/labels.json"))?)?;
    assert_eq!(labels, serde_json::json!({}));
    assert!(login(&first).is_err());
    assert!(host.command("list")?.is_empty());
    Ok(())
}
