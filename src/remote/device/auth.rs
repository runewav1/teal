//! A per-user listener can only grant access to its own OS account.
//! Resolve that account from the process, never from client input or $USER.

use anyhow::{Result, ensure};

pub(super) fn verify(username: &str, password: &str) -> Result<()> {
    let owner = account()?;
    ensure!(matches_owner(&owner, username), "invalid account");
    authistic::verify(&owner, password)?;
    Ok(())
}

fn matches_owner(owner: &str, username: &str) -> bool {
    if cfg!(windows) {
        let short = owner.rsplit('\\').next().unwrap_or(owner);
        short.eq_ignore_ascii_case(username) || owner.eq_ignore_ascii_case(username)
    } else {
        owner == username
    }
}

#[cfg(windows)]
fn account() -> Result<String> {
    use windows::Win32::Security::Authentication::Identity::{GetUserNameExW, NameSamCompatible};
    use windows::core::PWSTR;

    // Preserve the domain so a same-named local account cannot substitute.
    let mut buffer = [0u16; 512];
    let mut len = buffer.len() as u32;
    // SAFETY: len describes the writable UTF-16 buffer, in code units.
    let ok = unsafe {
        GetUserNameExW(
            NameSamCompatible,
            Some(PWSTR(buffer.as_mut_ptr())),
            &mut len,
        )
    };
    ensure!(ok != 0, "cannot identify service account");
    Ok(String::from_utf16(&buffer[..len as usize])?)
}

#[cfg(unix)]
fn account() -> Result<String> {
    use std::{ffi::CStr, mem::MaybeUninit, ptr};
    let mut entry = MaybeUninit::uninit();
    let mut buffer = vec![0; 16384];
    let mut result = ptr::null_mut();
    // SAFETY: getpwuid_r writes the entry and strings into caller-owned
    // storage. Only read the returned entry on success, while both live.
    unsafe {
        let status = libc::getpwuid_r(
            libc::geteuid(),
            entry.as_mut_ptr(),
            buffer.as_mut_ptr(),
            buffer.len(),
            &mut result,
        );
        ensure!(
            status == 0 && !result.is_null(),
            "cannot identify service account"
        );
        Ok(CStr::from_ptr((*result).pw_name).to_str()?.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authentication_is_scoped_to_the_service_account() -> Result<()> {
        let owner = account()?;
        assert!(!owner.is_empty());
        assert!(matches_owner(&owner, &owner));
        assert!(!matches_owner(&owner, ""));
        assert!(!matches_owner(r"HOST\alice", r"OTHER\alice"));
        assert_eq!(matches_owner(r"HOST\alice", "Alice"), cfg!(windows));
        assert_eq!(
            verify(&owner, "")
                .unwrap_err()
                .downcast::<authistic::Error>()?,
            authistic::Error::InvalidInput
        );
        Ok(())
    }
}
