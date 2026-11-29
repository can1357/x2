use std::borrow::Cow;
use std::ffi::c_void;
use std::ptr::{NonNull, null, null_mut};

use super::{PlatformError, SecretBytes, SetOptions, Text, wipe};

const CRED_TYPE_GENERIC: u32 = 1;
const CRED_PERSIST_LOCAL_MACHINE: u32 = 2;
const CRED_PERSIST_ENTERPRISE: u32 = 3;
const ERROR_NOT_FOUND: u32 = 1168;
const ERROR_ACCESS_DENIED: u32 = 5;
const ERROR_INVALID_PARAMETER: u32 = 87;

#[repr(C)]
struct Credential {
    flags: u32,
    kind: u32,
    target_name: *const u16,
    comment: *const u16,
    last_written: [u32; 2],
    blob_size: u32,
    blob: *mut u8,
    persist: u32,
    attribute_count: u32,
    attributes: *const c_void,
    target_alias: *const u16,
    user_name: *const u16,
}

#[link(name = "advapi32")]
unsafe extern "system" {
    fn CredReadW(target_name: *const u16, kind: u32, flags: u32, result: *mut *mut Credential) -> i32;
    fn CredWriteW(credential: *const Credential, flags: u32) -> i32;
    fn CredDeleteW(target_name: *const u16, kind: u32, flags: u32) -> i32;
    fn CredFree(memory: *mut c_void);
}

#[link(name = "kernel32")]
unsafe extern "system" {
    safe fn GetLastError() -> u32;
    fn FormatMessageW(flags: u32, source: *const c_void, code: u32, language_id: u32, result: *mut u16, size: u32, arguments: *const c_void) -> u32;
    fn LocalFree(memory: *mut c_void) -> *mut c_void;
}

fn target(service: &Text, name: &Text) -> Vec<u16> {
    service.str().encode_utf16().chain(std::iter::once(u16::from(b'/')))
        .chain(name.str().encode_utf16()).chain(std::iter::once(0)).collect()
}

fn platform_error(status: u32) -> PlatformError {
    let mut output: *mut u16 = null_mut();
    // FORMAT_MESSAGE_ALLOCATE_BUFFER | FROM_SYSTEM | IGNORE_INSERTS; the output argument is
    // a pointer to the Windows-allocated buffer. MAKELANGID(LANG_NEUTRAL, SUBLANG_DEFAULT).
    // SAFETY: a correctly sized and aligned output slot, freed with LocalFree below.
    let size = unsafe { FormatMessageW(0x1300, null(), status, 0x0400, (&mut output as *mut *mut u16).cast(), 0, null()) };
    let message = if let Some(output) = NonNull::new(output) {
        // SAFETY: FormatMessageW initialized `size` UTF-16 units and transferred ownership.
        let mut message = unsafe { String::from_utf16_lossy(std::slice::from_raw_parts(output.as_ptr(), size as usize)) };
        message.truncate(message.trim_end_matches(['\r', '\n']).len());
        // SAFETY: `output` was allocated by FormatMessageW's LocalAlloc.
        unsafe { LocalFree(output.as_ptr().cast()) };
        Cow::Owned(message)
    } else {
        Cow::Borrowed("")
    };
    let code = match status {
        ERROR_ACCESS_DENIED => "ERR_SECRETS_ACCESS_DENIED",
        ERROR_NOT_FOUND => "ERR_SECRETS_NOT_FOUND",
        _ => "ERR_SECRETS_PLATFORM_ERROR",
    };
    PlatformError { code, status: status.cast_signed(), message }
}

pub(super) fn set(service: &Text, name: &Text, password: &Text, options: SetOptions) -> Result<(), PlatformError> {
    let target = target(service, name);
    let user: Vec<_> = name.str().encode_utf16().chain(std::iter::once(0)).collect();
    let password = password.c_str().to_bytes();
    let blob_size = u32::try_from(password.len()).map_err(|_| platform_error(ERROR_INVALID_PARAMETER))?;
    let cred = Credential {
        flags: 0,
        kind: CRED_TYPE_GENERIC,
        target_name: target.as_ptr(),
        comment: null(),
        last_written: [0; 2],
        blob_size,
        blob: password.as_ptr().cast_mut(),
        persist: if options.local { CRED_PERSIST_LOCAL_MACHINE } else { CRED_PERSIST_ENTERPRISE },
        attribute_count: 0,
        attributes: null(),
        target_alias: null(),
        user_name: user.as_ptr(),
    };
    // SAFETY: every input field remains live, and CredWriteW's CREDENTIALW pointers are input
    // only. A zero flag copies the supplied blob and replaces any existing entry entirely.
    if unsafe { CredWriteW(&cred, 0) } == 0 { Err(platform_error(GetLastError())) } else { Ok(()) }
}

pub(super) fn get(service: &Text, name: &Text) -> Result<Option<SecretBytes>, PlatformError> {
    let target = target(service, name);
    let mut credential = null_mut();
    // SAFETY: `target` is NUL-terminated and `credential` is a writable output slot.
    if unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut credential) } == 0 {
        let status = GetLastError();
        return if status == ERROR_NOT_FOUND { Ok(None) } else { Err(platform_error(status)) };
    }
    // SAFETY: on success CredReadW transfers a live allocation that holds the blob.
    unsafe {
        let size = (*credential).blob_size as usize;
        let blob = (*credential).blob;
        let password = if size == 0 || blob.is_null() {
            SecretBytes(Vec::new())
        } else {
            let bytes = std::slice::from_raw_parts_mut(blob, size);
            let password = SecretBytes(bytes.to_vec());
            wipe(bytes);
            password
        };
        CredFree(credential.cast());
        Ok(Some(password))
    }
}

pub(super) fn delete(service: &Text, name: &Text) -> Result<bool, PlatformError> {
    let target = target(service, name);
    // SAFETY: `target` is NUL-terminated and points to the requested generic credential only.
    if unsafe { CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0) } != 0 {
        return Ok(true);
    }
    let status = GetLastError();
    if status == ERROR_NOT_FOUND { Ok(false) } else { Err(platform_error(status)) }
}
