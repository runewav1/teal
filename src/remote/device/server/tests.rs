use std::collections::BTreeMap;
use std::path::Path;

use super::*;
use crate::remote::device::{DeviceInfo, login, stream};
use data_encoding::HEXLOWER;
use sshake::enrollment::{DeviceName, DeviceStatus};
use sshake::{Client, Identity};

// sshake replies to the viewer before the listener persists the enrollment.
fn enrolled_device(
    host: &Listener,
    user: &str,
    hostname: &str,
    status: &str,
) -> Result<DeviceInfo> {
    for _ in 0..300 {
        let mut devices = host.devices()?;
        if devices.len() == 1
            && devices[0].user.as_deref() == Some(user)
            && devices[0].hostname.as_deref() == Some(hostname)
            && devices[0].status == status
        {
            return Ok(devices.pop().unwrap());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    bail!("missing {user}@{hostname} ({status}) in device list")
}

fn registry_files(path: &Path) -> Result<BTreeMap<String, Vec<u8>>> {
    let mut files = BTreeMap::new();
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            files.insert(
                entry.file_name().to_string_lossy().into_owned(),
                std::fs::read(entry.path())?,
            );
        }
    }
    Ok(files)
}

fn query_status_at(address: SocketAddr, device: &Client) -> Result<DeviceStatus> {
    let address = address.to_string();
    let tcp = runtime()?.block_on(stream(&address, STATUS))?;
    Ok(runtime()?.block_on(sshake::enrollment::status(tcp, device))?)
}

fn query_status(host: &Listener, device: &Client) -> Result<DeviceStatus> {
    query_status_at(host.addresses()?[0], device)
}

#[cfg(target_os = "linux")]
fn simulated_verify(username: &str, password: &str) -> Result<String> {
    let local = super::super::auth::local_name()?;
    ensure!(username == local.user() && password == "test");
    Ok(local.user().to_owned())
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
    let listen: SocketAddr = std::env::var("TEAL_TEST_ADDRESS")?.parse()?;
    let host = Listener::start(
        &[listen],
        SessionEvents::Headless { sender, id: None },
        Registry::open()?,
        simulated_verify,
    )?;
    let address = host.addresses()?[0];
    let local = super::super::auth::local_name()?;
    device::FirstContact::connect(&format!("{}@{address}", local.user()))?.enroll(
        "home",
        |peer| peer == host.registry.service.peer(),
        |_| Ok(zeroize::Zeroizing::new("test".into())),
    )?;
    assert_eq!(device::check("home")?, address);
    assert!(device::delete("home", &"0".repeat(64)).is_err());
    let enrolled = enrolled_device(&host, local.user(), local.hostname(), "enrolled")?;
    assert_eq!(enrolled.account, local.user());
    let original = device::Profile::load("home")?;
    assert!(
        original
            .reset_with(|_| panic!("active device prompted"))
            .is_err()
    );
    host.command(&format!("suspend {}", enrolled.id))?;
    assert!(
        original
            .reset_with(|_| panic!("suspended device prompted"))
            .is_err()
    );
    host.command(&format!("revoke {}", enrolled.id))?;
    let keys = device::inventory()?;
    assert_eq!(keys.len(), 2);
    for (key, _) in &keys {
        assert_eq!(key.storage, "wrapped");
        assert!(key.locator.starts_with("parent:"));
        assert!(matches!(key.algorithm, Some("ECDSA P-256" | "RSA-2048")));
    }
    assert!(
        original
            .reset_with(|_| Ok(zeroize::Zeroizing::new("wrong".into())))
            .is_err()
    );
    assert!(device::Profile::load("home")? == original);
    assert_eq!(device::inventory()?, keys);
    original.reset_with(|_| Ok(zeroize::Zeroizing::new("test".into())))?;
    let replacement = device::Profile::load("home")?;
    assert_eq!(original.server, replacement.server);
    assert_ne!(original.id, replacement.id);
    assert_ne!(original.key_id()?, replacement.key_id()?);
    assert!(device::keys::peer(&original.key)?.is_none());
    assert_eq!(device::check("home")?, address);
    device::forget(&replacement, true)?;
    assert!(device::keys::peer(&replacement.key)?.is_none());
    assert_eq!(device::inventory()?.len(), 1);
    let parent = keys[0].0.locator.strip_prefix("parent:").unwrap();
    let id = device::create("spare", &["--parent", parent])?;
    device::delete("spare", &id)?;
    host.registry.save()?;
    assert!(device::delete("host", &"0".repeat(64)).is_err());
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
        &["127.0.0.1:0".parse()?],
        SessionEvents::Headless { sender, id: None },
        registry,
        |user, password| {
            if user == "alice" && password == "correct horse" {
                Ok(r"HOST\alice".to_owned())
            } else {
                anyhow::bail!("rejected")
            }
        },
    )?;
    let address = host.addresses()?[0];
    let registry_path = dir.path().join("registry");
    let unknown = Identity::generate()?;
    let unknown_client = Client::direct(unknown, host_peer.clone())?;
    let before = registry_files(&registry_path)?;
    assert_eq!(query_status(&host, &unknown_client)?, DeviceStatus::Unknown);
    assert_eq!(registry_files(&registry_path)?, before);

    let client_name = DeviceName::new("viewer", "laptop")?;
    let tcp = runtime()?.block_on(stream(&address.to_string(), BOOTSTRAP))?;
    let wrong = runtime()?.block_on(bootstrap(
        tcp,
        Identity::generate()?,
        "alice",
        &client_name,
        |_| true,
        |_| Ok(Zeroizing::new("wrong".into())),
    ));
    assert!(wrong.is_err());
    assert!(host.devices()?.is_empty());

    let identity = Identity::generate()?;
    let tcp = runtime()?.block_on(stream(&address.to_string(), BOOTSTRAP))?;
    let enrollment = runtime()?.block_on(bootstrap(
        tcp,
        identity.clone(),
        "alice",
        &client_name,
        |_| true,
        |_| Ok(Zeroizing::new("correct horse".into())),
    ))?;
    assert_eq!(enrollment.host, host_peer);
    assert_eq!(enrollment.name, super::super::auth::local_name()?);
    let first = Client::direct(identity.clone(), host_peer)?;
    let address = address.to_string();

    let login = |device: &Client| runtime()?.block_on(login(&address, device, None));
    let grant = login(&first)?;
    assert_ne!(grant.id(), first.id());
    let connection = quic::Client::new(&address, grant).connect()?;
    connection.check()?;
    let enrolled = enrolled_device(&host, "viewer", "laptop", "connected")?;
    let service = &host.registry.service;
    let device = service.devices()?[0].id();
    let full = device_id(device);
    let id = &full[..8];
    let fingerprint = HEXLOWER.encode(identity.peer().id().as_bytes());
    assert_eq!(enrolled.id, full);
    assert_eq!(enrolled.id, device_id(enrollment.id));
    assert_eq!(enrolled.account, r"HOST\alice");
    assert_eq!(enrolled.user.as_deref(), Some("viewer"));
    assert_eq!(enrolled.hostname.as_deref(), Some("laptop"));
    assert_eq!(enrolled.fingerprint, fingerprint);
    assert_eq!(enrolled.fingerprint.len(), 64);
    assert_eq!(enrolled.status, "connected");
    let labels: serde_json::Value =
        serde_json::from_slice(&std::fs::read(registry_path.join("labels.json"))?)?;
    assert_eq!(
        labels,
        serde_json::json!({ full.clone(): { "user": "viewer", "hostname": "laptop" } })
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

    let before = registry_files(&registry_path)?;
    assert_eq!(query_status(&host, &first)?, DeviceStatus::Active(device));
    assert_eq!(registry_files(&registry_path)?, before);

    host.command(&format!("suspend {id}"))?;
    enrolled_device(&host, "viewer", "laptop", "suspended")?;
    assert_eq!(
        query_status(&host, &first)?,
        DeviceStatus::Suspended(device)
    );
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
    enrolled_device(&host, "viewer", "laptop", "enrolled")?;
    assert_eq!(query_status(&host, &first)?, DeviceStatus::Active(device));
    login(&first)?;
    host.command(&format!("revoke {id}"))?;
    assert_eq!(query_status(&host, &first)?, DeviceStatus::Retired);
    let labels: serde_json::Value =
        serde_json::from_slice(&std::fs::read(registry_path.join("labels.json"))?)?;
    assert_eq!(labels, serde_json::json!({}));
    assert!(login(&first).is_err());
    assert!(host.devices()?.is_empty());
    Ok(())
}

#[test]
fn binds_multiple_addresses_and_adds_in_order() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let registry = Registry::temporary(dir.path().join("registry"))?;
    let (sender, _receiver) = std::sync::mpsc::channel();
    let events = SessionEvents::Headless { sender, id: None };
    let ephemeral: SocketAddr = "127.0.0.1:0".parse()?;
    let mut host = Listener::start(&[ephemeral, ephemeral], events.clone(), registry, |_, _| {
        bail!("rejected")
    })?;
    let initial = host.addresses()?;
    assert_eq!(initial.len(), 2);
    assert_ne!(initial[0], initial[1]);
    let unknown = Client::direct(Identity::generate()?, host.registry.service.peer().clone())?;
    host.add_ephemeral(&[ephemeral, initial[0]], events)?;
    let all = host.addresses()?;
    assert_eq!(all.len(), 3);
    assert_eq!(&all[..2], initial.as_slice());
    for address in all {
        assert_eq!(query_status_at(address, &unknown)?, DeviceStatus::Unknown);
    }
    Ok(())
}

#[test]
fn bindings_share_enrollment_and_status() -> Result<()> {
    use sshake::enrollment::bootstrap;
    use zeroize::Zeroizing;

    let dir = tempfile::tempdir()?;
    let registry = Registry::temporary(dir.path().join("registry"))?;
    let (sender, _receiver) = std::sync::mpsc::channel();
    let events = SessionEvents::Headless { sender, id: None };
    let mut host = Listener::start(
        &["127.0.0.1:0".parse()?],
        events.clone(),
        registry,
        |user, password| {
            ensure!(user == "alice" && password == "secret");
            Ok(r"HOST\alice".to_owned())
        },
    )?;
    let first = host.addresses()?[0];
    let second: SocketAddr = "127.0.0.1:0".parse()?;
    host.add_ephemeral(&[second], events)?;
    let second = host.addresses()?[1];
    let identity = Identity::generate()?;
    let tcp = runtime()?.block_on(stream(&second.to_string(), BOOTSTRAP))?;
    let enrollment = runtime()?.block_on(bootstrap(
        tcp,
        identity.clone(),
        "alice",
        &DeviceName::new("viewer", "laptop")?,
        |_| true,
        |_| Ok(Zeroizing::new("secret".into())),
    ))?;
    let client = Client::direct(identity, host.registry.service.peer().clone())?;
    for address in [first, second] {
        assert_eq!(
            query_status_at(address, &client)?,
            DeviceStatus::Active(enrollment.id)
        );
    }
    assert_eq!(host.devices()?.len(), 1);
    Ok(())
}

#[test]
fn invalid_add_leaves_listener_unchanged() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let registry = Registry::temporary(dir.path().join("registry"))?;
    let (sender, _receiver) = std::sync::mpsc::channel();
    let events = SessionEvents::Headless { sender, id: None };
    let mut host = Listener::start(
        &["127.0.0.1:0".parse()?],
        events.clone(),
        registry,
        |_, _| bail!("rejected"),
    )?;
    let initial = host.addresses()?;
    assert!(host.add(&[], events.clone()).is_err());
    for invalid in ["127.0.0.1:0", "0.0.0.0:4242", "224.0.0.1:4242"] {
        assert!(host.add(&[invalid.parse()?], events.clone()).is_err());
    }
    assert_eq!(host.addresses()?, initial);

    let occupied = std::net::TcpListener::bind("127.0.0.1:0")?;
    let blocked = occupied.local_addr()?;
    let staged: SocketAddr = "127.0.0.1:0".parse()?;
    assert!(
        host.add_ephemeral(&[staged, blocked], events.clone())
            .is_err()
    );
    assert_eq!(host.addresses()?, initial);
    host.add_ephemeral(&[staged], events)?;
    let all = host.addresses()?;
    assert_eq!(&all[..1], initial.as_slice());
    assert_eq!(all.len(), 2);
    assert_ne!(all[0], all[1]);
    Ok(())
}
