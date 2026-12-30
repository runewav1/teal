//! Discover owner storage without shelling out to tpm2-tools. The caller
//! serializes discovery and persistence with other Teal key operations.

use std::str::FromStr;

use anyhow::{Context as _, Result, bail, ensure};
use keyring::Entry;
use sshake::{Peer, tpm::Key};
use tss_esapi::{
    Context, WrapperErrorKind,
    constants::CapabilityType,
    handles::{PersistentTpmHandle, TpmHandle},
    interface_types::{
        algorithm::HashingAlgorithm,
        dynamic_handles::Persistent,
        ecc::EccCurve,
        key_bits::RsaKeyBits,
        resource_handles::{Hierarchy, Provision},
        session_handles::AuthSession,
    },
    structures::{CapabilityData, Public, RsaExponent, SymmetricDefinitionObject},
    tcti_ldr::TctiNameConf,
    utils::create_restricted_decryption_rsa_public,
};
use zeroize::Zeroizing;

const SRK: u32 = 0x8100_0001;
const FIRST: u32 = 0x8100_0000;
const LAST: u32 = 0x817f_ffff;

// One Secret Service item owns the authorization, certificate and wrapped
// blob. A persistent key instead starts with its 0x81xxxxxx child handle.
const WRAPPED: &[u8; 4] = b"TWK1";

enum Storage {
    Persistent(u32),
    Wrapped { parent: u32, blob: Vec<u8> },
}

pub(super) struct Record {
    pub(super) peer: Peer,
    secret: Zeroizing<[u8; 32]>,
    storage: Storage,
}

impl Record {
    pub(super) fn parse(data: &[u8]) -> Result<Self> {
        let wrapped = data.starts_with(WRAPPED);
        let data = data.strip_prefix(WRAPPED).unwrap_or(data);
        let (handle, data) = data
            .split_first_chunk::<4>()
            .context("missing TPM handle")?;
        let handle = u32::from_be_bytes(*handle);
        ensure!((FIRST..=LAST).contains(&handle), "invalid owner TPM handle");
        let (secret, data) = data
            .split_first_chunk::<32>()
            .context("missing TPM authorization")?;
        let (storage, cert) = if wrapped {
            let (len, rest) = data
                .split_first_chunk::<2>()
                .context("missing TPM blob size")?;
            let (blob, cert) = rest
                .split_at_checked(u16::from_be_bytes(*len).into())
                .context("truncated TPM blob")?;
            ensure!(!blob.is_empty(), "empty TPM blob");
            (
                Storage::Wrapped {
                    parent: handle,
                    blob: blob.to_vec(),
                },
                cert,
            )
        } else {
            (Storage::Persistent(handle), data)
        };
        Ok(Self {
            peer: Peer::from_der(cert)?,
            secret: Zeroizing::new(*secret),
            storage,
        })
    }

    pub(super) fn locator(&self, _name: &str) -> String {
        match self.storage {
            Storage::Persistent(handle) => format!("{handle:#010x}"),
            Storage::Wrapped { parent, .. } => format!("parent:{parent:#010x}"),
        }
    }

    pub(super) fn storage(&self) -> &'static str {
        match self.storage {
            Storage::Persistent(_) => "persistent",
            Storage::Wrapped { .. } => "wrapped",
        }
    }

    pub(super) fn open(&self, _name: &str) -> Result<Key, sshake::Error> {
        match &self.storage {
            Storage::Persistent(handle) => Key::open(*handle, &self.secret),
            Storage::Wrapped { parent, blob } => Key::open_wrapped(*parent, &self.secret, blob),
        }
    }

    pub(super) fn remove(&self, _name: &str) -> Result<(), sshake::Error> {
        // Removing the credential itself disposes of a wrapped key. The
        // shared storage parent must never be passed to eviction.
        match self.storage {
            Storage::Persistent(handle) => Key::delete_matching(handle, &self.peer),
            Storage::Wrapped { .. } => Ok(()),
        }
    }
}

fn encode(parent: u32, secret: &[u8; 32], blob: &[u8], peer: &Peer) -> Result<Zeroizing<Vec<u8>>> {
    let len = u16::try_from(blob.len()).context("oversized TPM blob")?;
    let mut data = Zeroizing::new(Vec::with_capacity(42 + blob.len() + peer.as_der().len()));
    data.extend(WRAPPED);
    data.extend(parent.to_be_bytes());
    data.extend(secret);
    data.extend(len.to_be_bytes());
    data.extend(blob);
    data.extend(peer.as_der());
    Ok(data)
}

pub(super) fn provision(entry: &Entry, args: &[&str]) -> Result<Peer> {
    let parent = select(args)?;
    let mut secret = Zeroizing::new([0; 32]);
    getrandom::fill(&mut *secret).map_err(|_| anyhow::anyhow!("random source unavailable"))?;
    let (key, blob) = Key::create_wrapped(parent, &secret)
        .with_context(|| format!("cannot create wrapped key under TPM parent {parent:#010x}"))?;
    let identity = key.issue()?;
    let peer = identity.peer();
    entry.set_secret(&encode(parent, &secret, &blob, peer)?)?;
    Ok(peer.clone())
}

fn select(args: &[&str]) -> Result<u32> {
    let tcti = match TctiNameConf::from_environment_variable() {
        Err(tss_esapi::Error::WrapperError(WrapperErrorKind::ParamsMissing)) => {
            TctiNameConf::from_str("device:/dev/tpmrm0")?
        }
        result => result?,
    };
    let mut ctx = Context::new(tcti).context("cannot open TPM 2.0; check /dev/tpmrm0 access")?;
    if let ["--parent", value] = args {
        let parent = u32::from_str_radix(value.trim_start_matches("0x"), 16)?;
        ensure!(
            (FIRST..=LAST).contains(&parent)
                && occupied(&mut ctx, parent)?
                && storage(&mut ctx, parent)?,
            "invalid TPM storage parent"
        );
        return Ok(parent);
    }
    ensure!(
        matches!(args, [] | ["--init-parent"]),
        "expected --init-parent or --parent <hex>"
    );
    // Prefer standard storage roots. Never try signing keys, endorsement
    // keys or a series of passwords against unrelated TPM objects.
    let taken = occupied(&mut ctx, SRK)?;
    if args.is_empty() {
        if taken && storage(&mut ctx, SRK)? {
            return Ok(SRK);
        }
        let ecc = 0x8100_0009;
        if occupied(&mut ctx, ecc)? && storage(&mut ctx, ecc)? {
            return Ok(ecc);
        }
    }
    ensure!(
        !taken,
        "TPM storage root slot occupied; specify a compatible --parent <hex>"
    );
    init_parent(&mut ctx)?;
    Ok(SRK)
}

fn occupied(ctx: &mut Context, id: u32) -> Result<bool> {
    let (CapabilityData::Handles(page), _) = ctx.get_capability(CapabilityType::Handles, id, 1)?
    else {
        bail!("TPM did not return persistent handles")
    };
    Ok(page
        .into_inner()
        .into_iter()
        .any(|handle| u32::from(handle) == id))
}

fn storage(ctx: &mut Context, id: u32) -> Result<bool> {
    let handle = ctx.tr_from_tpm_public(TpmHandle::Persistent(PersistentTpmHandle::new(id)?))?;
    let (public, _, _) = ctx.read_public(handle.into())?;
    let attr = public.object_attributes();
    let supported = match &public {
        Public::Rsa { parameters, .. } => matches!(
            parameters.key_bits(),
            RsaKeyBits::Rsa2048 | RsaKeyBits::Rsa3072 | RsaKeyBits::Rsa4096
        ),
        Public::Ecc { parameters, .. } => matches!(
            parameters.ecc_curve(),
            EccCurve::NistP256 | EccCurve::NistP384 | EccCurve::NistP521
        ),
        _ => false,
    };
    Ok(supported
        && matches!(
            public.name_hashing_algorithm(),
            HashingAlgorithm::Sha256 | HashingAlgorithm::Sha384 | HashingAlgorithm::Sha512
        )
        && attr.sensitive_data_origin()
        && attr.restricted()
        && attr.decrypt()
        && !attr.sign_encrypt()
        && attr.user_with_auth()
        && attr.fixed_tpm()
        && attr.fixed_parent())
}

/// An owner storage root outlives individual applications. Only create it
/// when no compatible storage key exists; `keys delete` never evicts it.
fn init_parent(ctx: &mut Context) -> Result<()> {
    let template = create_restricted_decryption_rsa_public(
        SymmetricDefinitionObject::AES_128_CFB,
        RsaKeyBits::Rsa2048,
        RsaExponent::default(),
    )?;
    ctx.execute_with_session(Some(AuthSession::Password), |ctx| {
        let primary = ctx.create_primary(Hierarchy::Owner, template, None, None, None, None)?;
        ctx.evict_control(
            Provision::Owner,
            primary.key_handle.into(),
            Persistent::Persistent(PersistentTpmHandle::new(SRK)?),
        )?;
        tss_esapi::Result::Ok(())
    })
    .context("cannot provision TPM storage root")?;
    Ok(())
}

#[test]
fn wrapped_record_keeps_the_parent_separate_from_owned_handles() -> Result<()> {
    let identity = sshake::Identity::generate()?;
    let blob = b"opaque TPM data";
    let data = encode(SRK, &[7; 32], blob, identity.peer())?;
    let record = Record::parse(&data)?;
    assert_eq!(record.peer, *identity.peer());
    assert_eq!(record.storage(), "wrapped");
    assert_eq!(record.locator("sample"), "parent:0x81000001");
    assert_eq!(*record.secret, [7; 32]);
    assert!(
        matches!(&record.storage, Storage::Wrapped { parent: SRK, blob: bytes } if bytes == blob)
    );
    for n in [0, 4, 8, 40, 42, 42 + blob.len()] {
        assert!(Record::parse(&data[..n]).is_err());
    }
    let mut corrupt = data;
    corrupt[40..42].copy_from_slice(&u16::MAX.to_be_bytes());
    assert!(Record::parse(&corrupt).is_err());
    assert!(Record::parse(&encode(0, &[7; 32], blob, identity.peer())?).is_err());
    Ok(())
}
