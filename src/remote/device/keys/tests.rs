use std::fs;
use std::sync::Arc;

use sshake::Identity;

use super::*;

fn encoded_record(identity: &Identity) -> Vec<u8> {
    let mut data = Vec::new();
    #[cfg(target_os = "linux")]
    {
        data.extend_from_slice(&0x8101_1000u32.to_be_bytes());
        data.extend_from_slice(&[7; 32]);
    }
    data.extend_from_slice(identity.peer().as_der());
    data
}

fn mock_entry(name: &str, secret: Option<&[u8]>) -> Entry {
    let entry = Entry {
        inner: keyring_core::Entry::new_with_credential(Arc::new(keyring_core::mock::Cred {
            specifiers: (SERVICE.to_string(), name.to_string()),
            inner: Default::default(),
        })),
    };
    if let Some(secret) = secret {
        entry.set_secret(secret).unwrap();
    }
    entry
}

#[test]
fn rotated_keys_have_one_unambiguous_owner() {
    let suffix = "01".repeat(16);
    let key = format!("mango.{suffix}");
    assert_eq!(owner(&key).unwrap(), "mango");
    assert!(validate(&key).is_err());
    assert!(owner(&format!("host.{suffix}")).is_err());
    assert!(owner(&format!("{key}.{suffix}")).is_err());
    assert!(owner("mango.123").is_err());
}

#[test]
fn discovers_only_valid_key_lock_files() -> Result<()> {
    let dir = tempfile::tempdir()?;
    for file in [
        "lock-alpha",
        "lock-beta_2",
        "lock-gamma-3",
        "profile-alpha.json",
        "lock-Bad",
        "lock-",
        "lock-has space",
        "lifecycle.lock",
    ] {
        fs::write(dir.path().join(file), [])?;
    }
    fs::create_dir(dir.path().join("lock-directory"))?;
    let names = key_names(dir.path())?.into_iter().collect::<Vec<_>>();
    assert_eq!(names, ["alpha", "beta_2", "gamma-3"]);
    Ok(())
}

#[test]
fn parses_records_and_reports_locator() -> Result<()> {
    let identity = Identity::generate()?;
    let record = Record::parse(&encoded_record(&identity))?;
    assert_eq!(record.peer.as_der(), identity.peer().as_der());
    assert_eq!(
        record.peer.key_fingerprint()?,
        identity.peer().key_fingerprint()?
    );
    #[cfg(windows)]
    assert_eq!(record.locator("sample"), "Teal.Device.v1.sample");
    #[cfg(target_os = "linux")]
    {
        assert_eq!(record.storage(), "persistent");
        assert_eq!(record.locator("sample"), "0x81011000");
    }
    Ok(())
}

#[test]
fn malformed_records_are_errors() {
    assert!(Record::parse(&[]).is_err());
    assert!(Record::parse(&[0; 8]).is_err());
    assert!(Record::parse(b"not a certificate").is_err());
}

#[test]
fn fingerprints_require_exact_lowercase_hex() -> Result<()> {
    let fingerprint = Identity::generate()?.peer().key_fingerprint()?;
    let hex = HEXLOWER.encode(&fingerprint);
    assert_eq!(parse_fingerprint(&hex)?, fingerprint);
    let mut uppercase = hex.clone().into_bytes();
    uppercase[0] = b'A';
    assert!(parse_fingerprint(&String::from_utf8(uppercase)?).is_err());
    assert!(parse_fingerprint(&hex[..62]).is_err());
    assert!(parse_fingerprint(&format!("{hex}00")).is_err());
    assert!(parse_fingerprint(&format!("g{}", &hex[1..])).is_err());
    Ok(())
}

#[test]
fn deletion_checks_expected_fingerprint() -> Result<()> {
    let identity = Identity::generate()?;
    let other = Identity::generate()?;
    let record = Record::parse(&encoded_record(&identity))?;
    let expected = HEXLOWER.encode(&identity.peer().key_fingerprint()?);
    verify_expected(&record, &expected)?;
    let other = HEXLOWER.encode(&other.peer().key_fingerprint()?);
    assert!(verify_expected(&record, &other).is_err());
    assert!(verify_expected(&record, &expected.to_ascii_uppercase()).is_err());
    Ok(())
}

#[test]
fn classifies_inventory_states() {
    let expected = [1; 32];
    assert_eq!(classify(expected, Probe::Opened(expected)), "available");
    assert_eq!(classify(expected, Probe::Opened([2; 32])), "mismatch");
    assert_eq!(classify(expected, Probe::Missing), "missing");
    assert_eq!(classify(expected, Probe::Unavailable), "unavailable");
}

#[test]
fn key_info_serializes_public_fields() -> Result<()> {
    let info = KeyInfo {
        id: "00".repeat(32),
        name: "sample".into(),
        backend: "test".into(),
        storage: "wrapped",
        algorithm: Some("RSA-2048"),
        locator: "locator".into(),
        status: "available".into(),
    };
    let value = serde_json::to_value(&info)?;
    assert_eq!(value["id"], info.id);
    assert_eq!(value["name"], "sample");
    assert_eq!(value["backend"], "test");
    assert_eq!(value["storage"], "wrapped");
    assert_eq!(value["algorithm"], "RSA-2048");
    assert_eq!(value["locator"], "locator");
    assert_eq!(value["status"], "available");
    Ok(())
}

#[test]
fn peer_reads_certificate_from_ownership_record() -> Result<()> {
    let identity = Identity::generate()?;
    let data = encoded_record(&identity);
    let entry = mock_entry("sample", Some(&data));
    let peer = peer_from_entry(&entry, "sample")?.context("expected an ownership record")?;
    assert_eq!(peer.as_der(), identity.peer().as_der());
    Ok(())
}

#[test]
fn missing_record_is_none_but_corrupt_record_is_error() -> Result<()> {
    let missing = mock_entry("missing", None);
    assert!(peer_from_entry(&missing, "missing")?.is_none());
    let corrupt = mock_entry("corrupt", Some(b"not a certificate"));
    assert!(peer_from_entry(&corrupt, "corrupt").is_err());
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires a disposable swtpm with a storage parent at 0x81000001"]
fn persistent_host_survives_wrapped_client_cleanup() -> Result<()> {
    use sshake::tpm::Key;

    ensure!(std::env::var("TPM2TOOLS_TCTI")?.starts_with("swtpm:"));
    const HANDLE: u32 = 0x8100_0003;
    let secret = [7; 32];
    let mut host = Key::create_under(0x8100_0001, &secret)?;
    host.persist(HANDLE)?;
    let peer = host.issue()?.peer().clone();
    let host = mock_entry(
        HOST,
        Some(&[&HANDLE.to_be_bytes()[..], &secret, peer.as_der()].concat()),
    );
    let host = stored(&host, HOST)?.unwrap();
    assert_eq!(host.storage(), "persistent");
    assert_eq!(host.peer, peer);
    let client = mock_entry("client", None);
    linux::provision(&client, &[])?;
    let wrapped = stored(&client, "client")?.unwrap();
    assert_eq!(wrapped.storage(), "wrapped");
    drop_key("client", &wrapped)?;
    client.delete_credential()?;
    assert!(stored(&client, "client")?.is_none());
    host.open(HOST)?.restore(peer)?;
    drop_key(HOST, &host)?;
    Ok(())
}
