//! The shared libcrypto x2's own crypto (`internal:openssl`: Web Crypto's AES and RSA,
//! node:crypto's ciphers) loads on first use where the build found no static archives
//! (`cfg(x2_openssl_dlopen)`, ADR 0225). x2 does not link it, so no process maps, relocates or
//! initializes it before an operation needs it, and a process that imports `_ssl` shares the
//! copy `_ssl` links.
//!
//! The library is the one the build's probe loaded, by its path; a binary on a machine
//! without that path loads it by file name through the loader's search path.

use core::ffi::c_void;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// Loads the shared libcrypto.
///
/// # Errors
/// The loader's message when no candidate loads, for the `RuntimeError` of the first
/// operation.
///
/// # Safety
/// Runs the library's initializers, which must be OpenSSL's.
pub(crate) unsafe fn open() -> Result<*mut c_void, String> {
    let path = Path::new(env!("X2_OPENSSL_IMAGE"));
    // SAFETY: forwarded caller contract.
    unsafe { load(path) }.or_else(|error| match path.file_name() {
        // A copied binary: the library by name, wherever the loader finds it.
        Some(name) if path.is_absolute() && !path.exists() => {
            // SAFETY: forwarded caller contract.
            unsafe { load(Path::new(name)) }.map_err(|_| error)
        }
        _ => Err(error),
    })
}

/// `dlopen(path)`: the handle, never closed.
///
/// # Safety
/// As for [`open`].
unsafe fn load(path: &Path) -> Result<*mut c_void, String> {
    let name = CString::new(path.as_os_str().as_bytes()).map_err(|_| format!("{}: invalid path", path.display()))?;
    // SAFETY: `name` is a NUL-terminated path; the image is OpenSSL (caller contract).
    let handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    if !handle.is_null() {
        return Ok(handle);
    }
    // SAFETY: `dlerror` returns null or a NUL-terminated message owned by the loader.
    let message = unsafe { libc::dlerror() };
    Err(if message.is_null() {
        format!("cannot load {}", path.display())
    } else {
        // SAFETY: as above.
        unsafe { core::ffi::CStr::from_ptr(message) }.to_string_lossy().into_owned()
    })
}

#[cfg(test)]
mod tests {
    use super::load;
    use std::path::Path;

    #[test]
    fn a_missing_image_reports_the_loaders_message() {
        let path = Path::new("/nonexistent/x2-openssl-test.so");
        // SAFETY: the path names no image, so nothing is loaded.
        let error = unsafe { load(path) }.expect_err("no image there");
        assert!(error.contains("x2-openssl-test.so"), "{error}");
    }
}
