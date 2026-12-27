//! Linux PAM through the runtime library. Using an existing system service
//! inherits account lockout, expiry and configured MFA modules.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::mem::MaybeUninit;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use zeroize::Zeroizing;

const PAM_SUCCESS: c_int = 0;
const PAM_PROMPT_ECHO_OFF: c_int = 1;
const PAM_PROMPT_ECHO_ON: c_int = 2;
const PAM_ERROR_MSG: c_int = 3;
const PAM_TEXT_INFO: c_int = 4;
const PAM_CONV_ERR: c_int = 19;

#[repr(C)]
struct PamMessage {
    msg_style: c_int,
    msg: *const c_char,
}

#[repr(C)]
struct PamResponse {
    resp: *mut c_char,
    resp_retcode: c_int,
}

type Conversation =
    unsafe extern "C" fn(c_int, *mut PamMessage, *mut *mut PamResponse, *mut c_void) -> c_int;

#[repr(C)]
struct PamConv {
    conv: Option<Conversation>,
    appdata_ptr: *mut c_void,
}

struct Prompt {
    username: CString,
    password: *const c_char,
}

unsafe extern "C" fn converse(
    count: c_int,
    messages: *mut PamMessage,
    responses: *mut *mut PamResponse,
    data: *mut c_void,
) -> c_int {
    if count < 0 || count > 32 || messages.is_null() || responses.is_null() || data.is_null() {
        return PAM_CONV_ERR;
    }
    // SAFETY: PAM supplies `count` messages and an application-owned context
    // for the duration of this callback.
    let prompt = unsafe { &*(data as *const Prompt) };
    let table = unsafe { libc::calloc(count as usize, std::mem::size_of::<PamResponse>()) }
        as *mut PamResponse;
    if table.is_null() {
        return PAM_CONV_ERR;
    }
    for index in 0..count as usize {
        // SAFETY: index is within the PAM-supplied array.
        let style = unsafe { (*messages.add(index)).msg_style };
        let source = match style {
            PAM_PROMPT_ECHO_OFF => {
                // SAFETY: password points to a NUL-terminated buffered secret
                // owned by the caller for the duration of the PAM transaction.
                unsafe { CStr::from_ptr(prompt.password) }
            }
            PAM_PROMPT_ECHO_ON => prompt.username.as_c_str(),
            PAM_ERROR_MSG | PAM_TEXT_INFO => continue,
            _ => {
                unsafe { free_responses(table, count as usize) };
                return PAM_CONV_ERR;
            }
        };
        let bytes = source.to_bytes_with_nul();
        // SAFETY: libc allocation; copied NUL-terminated bytes are later freed
        // by PAM using free(3).
        let copy = unsafe {
            let ptr = libc::malloc(bytes.len()) as *mut c_char;
            if !ptr.is_null() {
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr as *mut u8, bytes.len());
            }
            ptr
        };
        if copy.is_null() {
            unsafe { free_responses(table, count as usize) };
            return PAM_CONV_ERR;
        }
        // SAFETY: table was zeroed by calloc and index is in bounds.
        unsafe {
            (*table.add(index)).resp = copy;
        }
    }
    // SAFETY: responses points into PAM's stack; ownership of the table is
    // transferred to PAM, which releases it with free(3).
    unsafe {
        *responses = table;
    }
    PAM_SUCCESS
}

unsafe fn free_responses(table: *mut PamResponse, count: usize) {
    // SAFETY: table came from calloc and has `count` entries.
    unsafe {
        for index in 0..count {
            let resp = (*table.add(index)).resp;
            if !resp.is_null() {
                libc::free(resp as *mut c_void);
            }
        }
        libc::free(table as *mut c_void);
    }
}

type PamStart =
    unsafe extern "C" fn(*const c_char, *const c_char, *const PamConv, *mut *mut c_void) -> c_int;
type PamEnd = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type PamAuthenticate = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type PamAccount = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;

struct Library {
    handle: *mut c_void,
    start: PamStart,
    end: PamEnd,
    authenticate: PamAuthenticate,
    account: PamAccount,
}

impl Library {
    fn load() -> Result<Self> {
        // SAFETY: dlopen loads a process-local handle; all symbols are checked
        // before being called through their documented C signatures.
        unsafe {
            let handle = libc::dlopen(c"libpam.so.0".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
            if handle.is_null() {
                bail!("system PAM library libpam.so.0 is unavailable");
            }
            let start = match symbol::<PamStart>(handle, c"pam_start") {
                Ok(symbol) => symbol,
                Err(error) => {
                    libc::dlclose(handle);
                    return Err(error);
                }
            };
            let end = match symbol::<PamEnd>(handle, c"pam_end") {
                Ok(symbol) => symbol,
                Err(error) => {
                    libc::dlclose(handle);
                    return Err(error);
                }
            };
            let authenticate = match symbol::<PamAuthenticate>(handle, c"pam_authenticate") {
                Ok(symbol) => symbol,
                Err(error) => {
                    libc::dlclose(handle);
                    return Err(error);
                }
            };
            let account = match symbol::<PamAccount>(handle, c"pam_acct_mgmt") {
                Ok(symbol) => symbol,
                Err(error) => {
                    libc::dlclose(handle);
                    return Err(error);
                }
            };
            Ok(Self {
                handle,
                start,
                end,
                authenticate,
                account,
            })
        }
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        // SAFETY: handle came from dlopen and is closed once.
        unsafe {
            libc::dlclose(self.handle);
        }
    }
}

unsafe fn symbol<T: Copy>(handle: *mut c_void, name: &CStr) -> Result<T> {
    // SAFETY: caller passes a valid dlopen handle and a NUL-terminated name.
    let address = unsafe { libc::dlsym(handle, name.as_ptr()) };
    if address.is_null() {
        bail!("system PAM library lacks {}", name.to_string_lossy());
    }
    // SAFETY: function pointer symbols matching T were resolved.
    Ok(unsafe { std::mem::transmute_copy(&address) })
}

fn service() -> Result<CString> {
    for name in ["system-auth", "common-auth", "login"] {
        let path = format!("/etc/pam.d/{name}");
        if Path::new(&path).is_file() {
            return CString::new(name).context("invalid PAM service name");
        }
    }
    bail!("no usable system PAM configuration found")
}

pub(super) fn verify(username: &str, password: &str) -> Result<()> {
    ensure!(
        !username.contains('\0') && !password.contains('\0'),
        "invalid username or password"
    );
    let username = CString::new(username).map_err(|_| anyhow::anyhow!("invalid username"))?;
    let mut secret = Zeroizing::new(password.as_bytes().to_vec());
    secret.push(0);
    let service = service()?;
    let mut prompt = Prompt {
        username: username.clone(),
        password: secret.as_ptr() as *const c_char,
    };
    let conversation = PamConv {
        conv: Some(converse),
        appdata_ptr: &mut prompt as *mut _ as *mut c_void,
    };
    let library = Library::load()?;
    let mut handle = MaybeUninit::<*mut c_void>::uninit();
    // SAFETY: all pointers remain valid for the call; conversation appdata
    // outlives PAM operations below.
    let result = unsafe {
        (library.start)(
            service.as_ptr(),
            username.as_ptr(),
            &conversation,
            handle.as_mut_ptr(),
        )
    };
    if result != PAM_SUCCESS {
        bail!("system authentication unavailable (PAM {result})");
    }
    // SAFETY: pam_start succeeded and initialized a valid handle.
    let handle = unsafe { handle.assume_init() };
    // SAFETY: handle and conversation remain valid for PAM calls.
    let mut status = unsafe { (library.authenticate)(handle, 0) };
    if status == PAM_SUCCESS {
        // SAFETY: same active handle; account checks reject expired/locked
        // accounts after the password itself was accepted.
        status = unsafe { (library.account)(handle, 0) };
    }
    // SAFETY: ends the PAM transaction exactly once.
    unsafe {
        let _ = (library.end)(handle, status);
    }
    if status == PAM_SUCCESS {
        Ok(())
    } else {
        bail!("invalid username or password")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pam_runtime_and_service_are_available() -> Result<()> {
        let _library = Library::load()?;
        let _service = service()?;
        Ok(())
    }
}
