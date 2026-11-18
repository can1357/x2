//! Shared libraries of optional native modules, opened when the module is first imported
//! (`dlopen`) rather than linked: CPython builds those modules as extension modules, so a
//! process that never imports them never loads (nor relocates) their libraries.
//!
//! `build.rs` names each library by its run-time name (`X2_NDBM_LIBRARY`, `X2_UUID_LIBRARY`).

use core::ffi::{CStr, c_void};
use std::ffi::CString;

/// An opened library, kept for the rest of the process.
pub struct Library(*mut c_void);

// SAFETY: a `dlopen` handle is valid on every thread and the library is never closed.
unsafe impl Send for Library {}
// SAFETY: as above; lookups through the handle are thread-safe (`dlsym`).
unsafe impl Sync for Library {}

/// The message of the last `dlopen`/`dlsym` failure on this thread.
fn last_error(fallback: &str) -> String {
    // SAFETY: `dlerror` returns null or a NUL-terminated message valid until the next call.
    let message = unsafe { libc::dlerror() };
    if message.is_null() {
        fallback.to_owned()
    } else {
        // SAFETY: as above.
        unsafe { CStr::from_ptr(message) }
            .to_string_lossy()
            .into_owned()
    }
}

impl Library {
    /// Opens the shared library `name` (a run-time name such as `libdb-5.3.so`), resolving all
    /// its symbols now; `dlerror`'s message when it cannot.
    pub fn open(name: &str) -> Result<Self, String> {
        let file = CString::new(name).map_err(|_| format!("{name}: embedded null byte"))?;
        // SAFETY: `file` is NUL-terminated; the library's initialisers are the system's.
        let handle = unsafe { libc::dlopen(file.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        if handle.is_null() {
            return Err(last_error(name));
        }
        Ok(Self(handle))
    }

    /// The function `symbol` of the library as a `T`.
    ///
    /// # Safety
    /// `T` is an `unsafe extern "C" fn` pointer type matching the C declaration of `symbol`.
    pub unsafe fn function<T: Copy>(&self, symbol: &CStr) -> Result<T, String> {
        // SAFETY: the handle is open and `symbol` is NUL-terminated.
        let address = unsafe { libc::dlsym(self.0, symbol.as_ptr()) };
        if address.is_null() {
            return Err(last_error(&symbol.to_string_lossy()));
        }
        // SAFETY: the caller's contract: `T` is a function pointer of the symbol's type, the
        // size of a data pointer.
        Ok(unsafe { core::mem::transmute_copy::<*mut c_void, T>(&address) })
    }
}
