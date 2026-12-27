//! Discover owner storage without shelling out to tpm2-tools. The caller
//! serializes discovery and persistence with other Teal key operations.

use std::collections::BTreeSet;
use std::str::FromStr;

use anyhow::{Context as _, Result, bail, ensure};
use tss_esapi::{
    Context,
    constants::CapabilityType,
    handles::{PersistentTpmHandle, TpmHandle},
    interface_types::{
        dynamic_handles::Persistent,
        key_bits::RsaKeyBits,
        resource_handles::{Hierarchy, Provision},
        session_handles::AuthSession,
    },
    structures::{CapabilityData, Public, RsaExponent, SymmetricDefinitionObject},
    tcti_ldr::TctiNameConf,
    utils::create_restricted_decryption_rsa_public,
};

const SRK: u32 = 0x8100_0001;
const FIRST: u32 = 0x8100_0000;
const LAST: u32 = 0x817f_ffff;

pub(super) fn select(args: &[&str]) -> Result<(u32, u32)> {
    let tcti = TctiNameConf::from_environment_variable()
        .or_else(|_| TctiNameConf::from_str("device:/dev/tpmrm0"))?;
    let mut ctx = Context::new(tcti).context("cannot open TPM 2.0; check /dev/tpmrm0 access")?;
    let used = handles(&mut ctx)?;
    if let [parent, child] = args {
        let parse = |s: &str| u32::from_str_radix(s.trim_start_matches("0x"), 16);
        let (parent, child) = (parse(parent)?, parse(child)?);
        ensure!(
            used.contains(&parent) && storage(&mut ctx, parent)?,
            "invalid TPM storage parent"
        );
        ensure!(
            (FIRST..=LAST).contains(&child) && !used.contains(&child),
            "expected an unused owner persistent handle"
        );
        return Ok((parent, child));
    }
    ensure!(
        matches!(args, [] | ["--init-parent"]),
        "expected --init-parent or PARENT_HEX HANDLE_HEX"
    );
    // Prefer standard storage roots. Never try signing keys, endorsement
    // keys or a series of passwords against unrelated TPM objects.
    let parent = if args == ["--init-parent"] {
        ensure!(
            !used.contains(&SRK),
            "TPM storage root slot already occupied"
        );
        init_parent(&mut ctx)?;
        SRK
    } else {
        let mut parent = None;
        for id in [SRK, 0x8100_0009] {
            if used.contains(&id) && storage(&mut ctx, id)? {
                parent = Some(id);
                break;
            }
        }
        if let Some(parent) = parent {
            parent
        } else if !used.contains(&SRK) {
            init_parent(&mut ctx)?;
            SRK
        } else {
            bail!(
                "standard TPM storage slots are occupied by incompatible objects; pass an existing compatible PARENT_HEX and an unused child handle"
            );
        }
    };
    // Stay clear of the commonly assigned low handles.
    let child = (0x8101_1000..=LAST)
        .find(|id| !used.contains(id))
        .context("no free TPM handle")?;
    Ok((parent, child))
}

fn handles(ctx: &mut Context) -> Result<BTreeSet<u32>> {
    let mut used = BTreeSet::new();
    let mut start = FIRST;
    loop {
        let (CapabilityData::Handles(page), more) =
            ctx.get_capability(CapabilityType::Handles, start, 64)?
        else {
            bail!("TPM did not return persistent handles")
        };
        for handle in page.into_inner() {
            let id = u32::from(handle);
            if id > LAST {
                return Ok(used);
            }
            ensure!(id >= start, "out-of-order TPM handles");
            used.insert(id);
        }
        if !more {
            return Ok(used);
        }
        let last = *used.last().context("empty TPM handle page")?;
        ensure!(last >= start, "incomplete TPM handle page");
        start = last + 1;
    }
}

fn storage(ctx: &mut Context, id: u32) -> Result<bool> {
    let handle = ctx.tr_from_tpm_public(TpmHandle::Persistent(PersistentTpmHandle::new(id)?))?;
    let (public, _, _) = ctx.read_public(handle.into())?;
    let attr = public.object_attributes();
    Ok(matches!(public, Public::Rsa { .. } | Public::Ecc { .. })
        && attr.restricted()
        && attr.decrypt()
        && !attr.sign_encrypt()
        && attr.user_with_auth()
        && attr.fixed_tpm()
        && attr.fixed_parent())
}

/// An owner storage root outlives individual applications. Only create it
/// when no compatible storage key exists; Teal's delete-key never evicts it.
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
