use std::borrow::Cow;
use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::ptr::{NonNull, null, null_mut};
use std::sync::LazyLock;

use super::{PlatformError, SecretBytes, SetOptions, Text, wipe};

#[repr(C)]
#[derive(Clone, Copy)]
struct SecretAttribute {
    name: *const c_char,
    kind: c_int,
}

#[repr(C)]
struct SecretSchema {
    name: *const c_char,
    flags: c_int,
    attributes: [SecretAttribute; 32],
    reserved: c_int,
    reserved_pointers: [*mut c_void; 7],
}

// SAFETY: every pointer in the static schema is null or points to an immutable C string.
unsafe impl Sync for SecretSchema {}

static SCHEMA: SecretSchema = SecretSchema {
    name: c"com.oven-sh.bun.Secret".as_ptr(),
    flags: 0,
    attributes: {
        let mut attributes = [SecretAttribute { name: null(), kind: 0 }; 32];
        attributes[0].name = c"service".as_ptr();
        attributes[1].name = c"account".as_ptr();
        attributes
    },
    reserved: 0,
    reserved_pointers: [null_mut(); 7],
};

#[repr(C)]
struct GError {
    domain: c_uint,
    code: c_int,
    message: *const c_char,
}

struct Api {
    store: unsafe extern "C" fn(*const SecretSchema, *const c_char, *const c_char, *const c_char, *mut c_void, *mut *mut GError, ...) -> c_int,
    lookup: unsafe extern "C" fn(*const SecretSchema, *mut c_void, *mut *mut GError, ...) -> *mut c_char,
    clear: unsafe extern "C" fn(*const SecretSchema, *mut c_void, *mut *mut GError, ...) -> c_int,
    free_password: unsafe extern "C" fn(*mut c_char),
    free_error: unsafe extern "C" fn(*mut GError),
}

struct Library(NonNull<c_void>);

impl Drop for Library {
    fn drop(&mut self) {
        // SAFETY: the one successful dlopen reference represented by `self` is ours.
        unsafe { libc::dlclose(self.0.as_ptr()) };
    }
}

impl Library {
    /// `F` must be the C function-pointer type for `symbol`.
    unsafe fn load<F: Copy>(&self, symbol: &CStr) -> Option<F> {
        // SAFETY: `self` owns a live libsecret loader handle; symbol is NUL-terminated.
        let address = NonNull::new(unsafe { libc::dlsym(self.0.as_ptr(), symbol.as_ptr()) })?;
        // SAFETY: caller specifies the matching C function type, with pointer size and ABI.
        Some(unsafe { std::mem::transmute_copy(&address.as_ptr()) })
    }
}

static API: LazyLock<Option<Api>> = LazyLock::new(|| {
    // SAFETY: the platform loader takes a live C string; a null handle is reported as absent.
    let library = Library(NonNull::new(unsafe {
        libc::dlopen(c"libsecret-1.so.0".as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL)
    })?);
    // SAFETY: these types match libsecret and GLib's public C declarations. dlsym on libsecret
    // can also resolve g_error_free from its GLib dependency.
    let api = unsafe {
        Api {
            store: library.load(c"secret_password_store_sync")?,
            lookup: library.load(c"secret_password_lookup_sync")?,
            clear: library.load(c"secret_password_clear_sync")?,
            free_password: library.load(c"secret_password_free")?,
            free_error: library.load(c"g_error_free")?,
        }
    };
    // Keep the library loaded for the lifetime of the cached function pointers.
    std::mem::forget(library);
    Some(api)
});

fn api() -> Result<&'static Api, PlatformError> {
    API.as_ref().ok_or_else(|| PlatformError::platform("libsecret not available"))
}

fn error(api: &Api, raw: NonNull<GError>) -> PlatformError {
    // SAFETY: GLib has returned an owned GError and its NUL-terminated message.
    let (status, message) = unsafe {
        let error = raw.as_ref();
        let message = CStr::from_ptr(error.message).to_string_lossy().into_owned();
        let status = error.code;
        (api.free_error)(raw.as_ptr());
        (status, message)
    };
    PlatformError { code: "ERR_SECRETS_PLATFORM_ERROR", status, message: Cow::Owned(message) }
}

pub(super) fn set(service: &Text, name: &Text, password: &Text, _: SetOptions) -> Result<(), PlatformError> {
    let api = api()?;
    let label = CString::new(format!("{}/{}", service.str(), name.str())).expect("validated label");
    let mut raw = null_mut();
    // SAFETY: the schema and each string outlive the call. Null collection selects the default
    // collection; attribute pairs are named by the schema and end with a null pointer.
    let stored = unsafe {
        (api.store)(&SCHEMA, null(), label.as_ptr(), password.c_str().as_ptr(), null_mut(), &mut raw,
            c"service".as_ptr(), service.c_str().as_ptr(), c"account".as_ptr(), name.c_str().as_ptr(), null::<c_char>())
    };
    if let Some(raw) = NonNull::new(raw) {
        let mut failure = error(api, raw);
        if failure.message.is_empty() {
            failure.message = Cow::Borrowed("Failed to store password");
        }
        Err(failure)
    } else if stored == 0 {
        Err(PlatformError::platform("Failed to store password"))
    } else {
        Ok(())
    }
}

pub(super) fn get(service: &Text, name: &Text) -> Result<Option<SecretBytes>, PlatformError> {
    let api = api()?;
    let mut raw = null_mut();
    // SAFETY: the schema and strings outlive the call; `raw` is a writable result slot.
    let password = unsafe {
        (api.lookup)(&SCHEMA, null_mut(), &mut raw,
            c"service".as_ptr(), service.c_str().as_ptr(), c"account".as_ptr(), name.c_str().as_ptr(), null::<c_char>())
    };
    let value = NonNull::new(password).map(|password| {
        // SAFETY: libsecret returns an owned, writable, NUL-terminated allocation; after the
        // copy, destroy the native buffer before delivering the result to JavaScript.
        unsafe {
            let size = CStr::from_ptr(password.as_ptr()).to_bytes().len();
            let bytes = std::slice::from_raw_parts_mut(password.as_ptr().cast(), size);
            let value = SecretBytes(bytes.to_vec());
            wipe(bytes);
            (api.free_password)(password.as_ptr());
            value
        }
    });
    if let Some(raw) = NonNull::new(raw) { Err(error(api, raw)) } else { Ok(value) }
}

pub(super) fn delete(service: &Text, name: &Text) -> Result<bool, PlatformError> {
    let api = api()?;
    let mut raw = null_mut();
    // SAFETY: the schema and strings outlive the call; the variadic list ends in null.
    let deleted = unsafe {
        (api.clear)(&SCHEMA, null_mut(), &mut raw,
            c"service".as_ptr(), service.c_str().as_ptr(), c"account".as_ptr(), name.c_str().as_ptr(), null::<c_char>())
    };
    if let Some(raw) = NonNull::new(raw) { Err(error(api, raw)) } else { Ok(deleted != 0) }
}
