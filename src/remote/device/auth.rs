//! Verify the host account's OS login before enrolling a first device.
//! Passwords stay in zeroizing buffers and are never persisted by Teal.

#[cfg(any(windows, not(any(windows, target_os = "linux"))))]
use anyhow::bail;
use anyhow::{Context, Result, ensure};

#[cfg(target_os = "linux")]
mod pam;

pub(super) fn username() -> Result<String> {
    #[cfg(windows)]
    let name = std::env::var("USERNAME").context("cannot determine the host account name")?;
    #[cfg(unix)]
    let name = {
        use std::ffi::CStr;
        std::env::var("USER")
            .ok()
            .filter(|name| !name.is_empty())
            .or_else(|| {
                // SAFETY: getpwuid returns a process-static entry; copy the
                // account name before any other libc call can replace it.
                unsafe {
                    let entry = libc::getpwuid(libc::geteuid());
                    if entry.is_null() || (*entry).pw_name.is_null() {
                        return None;
                    }
                    CStr::from_ptr((*entry).pw_name)
                        .to_str()
                        .ok()
                        .map(str::to_owned)
                }
            })
            .context("cannot determine the host account name")?
    };
    #[cfg(not(any(windows, unix)))]
    let name = std::env::var("USERNAME").context("cannot determine the host account name")?;
    ensure!(
        !name.is_empty() && !name.chars().any(char::is_control),
        "invalid host account name"
    );
    Ok(name)
}

pub(super) fn verify(username: &str, password: &str) -> Result<()> {
    let owner = self::username()?;
    let matches = if cfg!(windows) {
        owner.eq_ignore_ascii_case(username)
    } else {
        owner == username
    };
    ensure!(matches, "invalid username or password");
    ensure!(!password.contains('\0'), "invalid username or password");
    verify_password(&owner, password)
}

#[cfg(windows)]
fn verify_password(username: &str, password: &str) -> Result<()> {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{LOGON32_LOGON_NETWORK, LOGON32_PROVIDER_DEFAULT, LogonUserW};
    use windows::core::PCWSTR;

    let mut user: Vec<u16> = username.encode_utf16().chain(std::iter::once(0)).collect();
    let mut secret = zeroize::Zeroizing::new(
        password
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect::<Vec<_>>(),
    );
    let domain = [b'.' as u16, 0];
    let mut token = HANDLE::default();
    // SAFETY: all three UTF-16 buffers are NUL-terminated and outlive the call.
    let result = unsafe {
        LogonUserW(
            PCWSTR::from_raw(user.as_ptr()),
            PCWSTR::from_raw(domain.as_ptr()),
            PCWSTR::from_raw(secret.as_ptr()),
            LOGON32_LOGON_NETWORK,
            LOGON32_PROVIDER_DEFAULT,
            &mut token,
        )
    };
    // Wipe the temporary UTF-16 copy as well as the caller's zeroizing buffer.
    secret.fill(0);
    user.fill(0);
    match result {
        Ok(()) => {
            // SAFETY: LogonUserW returned a valid token that Teal only needs to
            // verify and immediately release.
            unsafe {
                let _ = CloseHandle(token);
            }
            Ok(())
        }
        Err(_) => bail!("invalid username or password"),
    }
}

#[cfg(target_os = "linux")]
fn verify_password(username: &str, password: &str) -> Result<()> {
    pam::verify(username, password)
}

#[cfg(not(any(windows, target_os = "linux")))]
fn verify_password(_username: &str, _password: &str) -> Result<()> {
    bail!("system authentication is not supported on this platform")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_host_account_name_is_accepted() -> Result<()> {
        let owner = username()?;
        assert!(verify(&owner, "\0").is_err());
        assert!(verify("", "unused").is_err());
        Ok(())
    }
}
