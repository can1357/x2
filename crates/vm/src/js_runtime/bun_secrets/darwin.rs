//! The login keychain through Security and Core Foundation, loaded with `dlopen` on first use
//! as Bun's `SecretsDarwin.cpp` loads them (x2 links neither framework). Entries are generic
//! passwords keyed by service and account, so Bun's and x2's entries are the same items.

use std::borrow::Cow;
use std::ffi::{CStr, c_char, c_void};
use std::mem;
use std::ptr::{NonNull, null, null_mut};
use std::sync::LazyLock;

use super::{PlatformError, SecretBytes, SetOptions, Text};

type CfRef = *const c_void;
type Status = i32;
const UTF8: u32 = 0x0800_0100;
const OK: Status = 0;
const DUPLICATE: Status = -25299;
const NOT_FOUND: Status = -25300;

const CORE_FOUNDATION: &CStr = c"/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation";
const SECURITY: &CStr = c"/System/Library/Frameworks/Security.framework/Security";

/// `CFDictionaryKeyCallBacks` / `CFDictionaryValueCallBacks`, only passed by address.
#[repr(C)]
struct DictionaryCallbacks {
    _private: [u8; 0],
}

/// The resolved framework functions and constants.
#[allow(non_snake_case, reason = "the Core Foundation and Security names")]
struct Api {
    kCFBooleanTrue: CfRef,
    kCFAllocatorNull: CfRef,
    kCFTypeDictionaryKeyCallBacks: *const DictionaryCallbacks,
    kCFTypeDictionaryValueCallBacks: *const DictionaryCallbacks,
    kSecClass: CfRef,
    kSecClassGenericPassword: CfRef,
    kSecAttrService: CfRef,
    kSecAttrAccount: CfRef,
    kSecAttrAccess: CfRef,
    kSecValueData: CfRef,
    kSecReturnData: CfRef,

    CFRelease: unsafe extern "C" fn(CfRef),
    CFStringCreateWithCString: unsafe extern "C" fn(CfRef, *const c_char, u32) -> CfRef,
    CFDataCreateWithBytesNoCopy: unsafe extern "C" fn(CfRef, *const u8, isize, CfRef) -> CfRef,
    CFDataGetLength: unsafe extern "C" fn(CfRef) -> isize,
    CFDataGetBytePtr: unsafe extern "C" fn(CfRef) -> *const u8,
    CFDictionaryCreate: unsafe extern "C" fn(
        CfRef, *const CfRef, *const CfRef, isize, *const DictionaryCallbacks, *const DictionaryCallbacks,
    ) -> CfRef,
    CFStringGetLength: unsafe extern "C" fn(CfRef) -> isize,
    CFStringGetMaximumSizeForEncoding: unsafe extern "C" fn(isize, u32) -> isize,
    CFStringGetCString: unsafe extern "C" fn(CfRef, *mut c_char, isize, u32) -> u8,

    SecItemAdd: unsafe extern "C" fn(CfRef, *mut CfRef) -> Status,
    SecItemCopyMatching: unsafe extern "C" fn(CfRef, *mut CfRef) -> Status,
    SecItemUpdate: unsafe extern "C" fn(CfRef, CfRef) -> Status,
    SecItemDelete: unsafe extern "C" fn(CfRef) -> Status,
    SecCopyErrorMessageString: unsafe extern "C" fn(Status, *mut c_void) -> CfRef,
    SecAccessCreate: unsafe extern "C" fn(CfRef, CfRef, *mut CfRef) -> Status,
}

// SAFETY: the table holds function pointers and immutable, immortal framework constants,
// usable from any thread.
unsafe impl Send for Api {}
// SAFETY: as above.
unsafe impl Sync for Api {}

/// The resolved table; `None` when a framework or symbol is missing.
static API: LazyLock<Option<Api>> = LazyLock::new(load);

/// `dlopen(path, RTLD_LAZY | RTLD_LOCAL)`; the handle is never closed.
fn open(path: &CStr) -> Option<NonNull<c_void>> {
    // SAFETY: a NUL-terminated path; loading a system framework runs only its initialisers.
    NonNull::new(unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL) })
}

fn symbol(handle: NonNull<c_void>, name: &CStr) -> Option<NonNull<c_void>> {
    // SAFETY: a live handle and a NUL-terminated name.
    NonNull::new(unsafe { libc::dlsym(handle.as_ptr(), name.as_ptr()) })
}

/// The value of the `const CFTypeRef` variable `name`.
fn constant(handle: NonNull<c_void>, name: &CStr) -> Option<CfRef> {
    // SAFETY: each constant read here is a `const CF…Ref` variable: the address holds it.
    Some(unsafe { symbol(handle, name)?.cast::<CfRef>().read() })
}

/// Resolves a function symbol as the function pointer type `F`.
///
/// # Safety
/// `F` is an `unsafe extern "C" fn` type matching the C prototype of `name`.
unsafe fn function<F: Copy>(handle: NonNull<c_void>, name: &CStr) -> Option<F> {
    let address = symbol(handle, name)?.as_ptr();
    // SAFETY: caller contract; a function pointer has the size of a data pointer here.
    Some(unsafe { mem::transmute_copy::<*mut c_void, F>(&address) })
}

fn load() -> Option<Api> {
    let cf = open(CORE_FOUNDATION)?;
    let sec = open(SECURITY)?;
    // SAFETY: each type is the documented prototype of the named function.
    unsafe {
        Some(Api {
            kCFBooleanTrue: constant(cf, c"kCFBooleanTrue")?,
            kCFAllocatorNull: constant(cf, c"kCFAllocatorNull")?,
            kCFTypeDictionaryKeyCallBacks: symbol(cf, c"kCFTypeDictionaryKeyCallBacks")?.as_ptr().cast(),
            kCFTypeDictionaryValueCallBacks: symbol(cf, c"kCFTypeDictionaryValueCallBacks")?.as_ptr().cast(),
            kSecClass: constant(sec, c"kSecClass")?,
            kSecClassGenericPassword: constant(sec, c"kSecClassGenericPassword")?,
            kSecAttrService: constant(sec, c"kSecAttrService")?,
            kSecAttrAccount: constant(sec, c"kSecAttrAccount")?,
            kSecAttrAccess: constant(sec, c"kSecAttrAccess")?,
            kSecValueData: constant(sec, c"kSecValueData")?,
            kSecReturnData: constant(sec, c"kSecReturnData")?,
            CFRelease: function(cf, c"CFRelease")?,
            CFStringCreateWithCString: function(cf, c"CFStringCreateWithCString")?,
            CFDataCreateWithBytesNoCopy: function(cf, c"CFDataCreateWithBytesNoCopy")?,
            CFDataGetLength: function(cf, c"CFDataGetLength")?,
            CFDataGetBytePtr: function(cf, c"CFDataGetBytePtr")?,
            CFDictionaryCreate: function(cf, c"CFDictionaryCreate")?,
            CFStringGetLength: function(cf, c"CFStringGetLength")?,
            CFStringGetMaximumSizeForEncoding: function(cf, c"CFStringGetMaximumSizeForEncoding")?,
            CFStringGetCString: function(cf, c"CFStringGetCString")?,
            SecItemAdd: function(sec, c"SecItemAdd")?,
            SecItemCopyMatching: function(sec, c"SecItemCopyMatching")?,
            SecItemUpdate: function(sec, c"SecItemUpdate")?,
            SecItemDelete: function(sec, c"SecItemDelete")?,
            SecCopyErrorMessageString: function(sec, c"SecCopyErrorMessageString")?,
            SecAccessCreate: function(sec, c"SecAccessCreate")?,
        })
    }
}

fn api() -> Result<&'static Api, PlatformError> {
    API.as_ref().ok_or_else(|| PlatformError::platform("Security framework not available"))
}

/// A non-null retained Core Foundation object (from a Create/Copy operation).
struct Owned {
    api: &'static Api,
    value: NonNull<c_void>,
}

impl Owned {
    fn new(api: &'static Api, value: CfRef) -> Option<Self> {
        NonNull::new(value.cast_mut()).map(|value| Self { api, value })
    }

    fn get(&self) -> CfRef {
        self.value.as_ptr()
    }

    fn string(api: &'static Api, value: &CStr) -> Option<Self> {
        // SAFETY: caller provides a live C string, copied by Core Foundation.
        Self::new(api, unsafe { (api.CFStringCreateWithCString)(null(), value.as_ptr(), UTF8) })
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: `Owned` holds a retained object and releases it exactly once.
        unsafe { (self.api.CFRelease)(self.get()) };
    }
}

fn dictionary<const N: usize>(api: &'static Api, entries: &[(CfRef, CfRef); N]) -> Option<Owned> {
    let keys = entries.map(|(key, _)| key);
    let values = entries.map(|(_, value)| value);
    // SAFETY: keys and values are live CF objects, retained by the standard callbacks.
    Owned::new(api, unsafe {
        (api.CFDictionaryCreate)(null(), keys.as_ptr(), values.as_ptr(), N as isize,
            api.kCFTypeDictionaryKeyCallBacks, api.kCFTypeDictionaryValueCallBacks)
    })
}

fn with_key<T>(
    api: &'static Api, service: &Text, name: &Text,
    run: impl FnOnce([(CfRef, CfRef); 3]) -> Result<T, PlatformError>,
) -> Result<T, PlatformError> {
    let failed = || PlatformError::platform("Failed to create query");
    let service = Owned::string(api, service.c_str()).ok_or_else(failed)?;
    let name = Owned::string(api, name.c_str()).ok_or_else(failed)?;
    run([(api.kSecClass, api.kSecClassGenericPassword), (api.kSecAttrAccount, name.get()), (api.kSecAttrService, service.get())])
}

fn error_message(api: &'static Api, status: Status) -> Option<String> {
    // SAFETY: Apple's error-message API accepts any OSStatus and returns a retained string or null.
    let message = Owned::new(api, unsafe { (api.SecCopyErrorMessageString)(status, null_mut()) })?;
    // SAFETY: `message` remains a live CFString during conversion.
    unsafe {
        let length = (api.CFStringGetMaximumSizeForEncoding)((api.CFStringGetLength)(message.get()), UTF8);
        let size = usize::try_from(length).ok()?.checked_add(1)?;
        let mut bytes = vec![0; size];
        if (api.CFStringGetCString)(message.get(), bytes.as_mut_ptr().cast(), size as isize, UTF8) == 0 {
            return None;
        }
        let text = CStr::from_bytes_until_nul(&bytes).ok()?;
        Some(text.to_string_lossy().into_owned())
    }
}

fn platform_error(api: &'static Api, status: Status) -> PlatformError {
    let code = match status {
        -128 => "ERR_SECRETS_USER_CANCELED",
        -25293 => "ERR_SECRETS_AUTH_FAILED",
        -25308 => "ERR_SECRETS_INTERACTION_NOT_ALLOWED",
        -25315 => "ERR_SECRETS_INTERACTION_REQUIRED",
        -25291 | -25309 => "ERR_SECRETS_ACCESS_DENIED",
        NOT_FOUND => "ERR_SECRETS_NOT_FOUND",
        _ => "ERR_SECRETS_PLATFORM_ERROR",
    };
    let mut message = error_message(api, status).map(Cow::Owned).unwrap_or(Cow::Borrowed(""));
    if matches!(status, -25291 | -25309) && (message.is_empty() || message.contains("Write permissions error")) {
        message = Cow::Borrowed("Keychain access denied. In CI environments, use {allowUnrestrictedAccess: true} option.");
    }
    PlatformError { code, status, message }
}

/// Bun's `SecAccessCreate("Bun secrets access", NULL)`: an access object trusting every
/// application, for headless keychains.
fn access(api: &'static Api) -> Option<Owned> {
    let description = Owned::string(api, c"Bun secrets access")?;
    let mut result = null();
    // SAFETY: a live description; a null trusted list means every application.
    if unsafe { (api.SecAccessCreate)(description.get(), null(), &mut result) } == OK {
        Owned::new(api, result)
    } else {
        None
    }
}

pub(super) fn set(service: &Text, name: &Text, password: &Text, options: SetOptions) -> Result<(), PlatformError> {
    let api = api()?;
    let bytes = password.c_str().to_bytes();
    // SAFETY: the pointed-to bytes are live until the resulting CFData and all its local
    // dictionaries have been released; kCFAllocatorNull keeps Core Foundation from freeing them.
    let data = Owned::new(api, unsafe {
        (api.CFDataCreateWithBytesNoCopy)(null(), bytes.as_ptr(), bytes.len() as isize, api.kCFAllocatorNull)
    }).ok_or_else(|| PlatformError::platform("Failed to create query or password data"))?;
    let access = if options.unrestricted { access(api) } else { None };
    with_key(api, service, name, |[class, account, service]| {
        let value = (api.kSecValueData, data.get());
        let attributes = if let Some(access) = &access {
            dictionary(api, &[class, account, service, value, (api.kSecAttrAccess, access.get())])
        } else {
            dictionary(api, &[class, account, service, value])
        }.ok_or_else(|| PlatformError::platform("Failed to create query or password data"))?;
        // SAFETY: the immutable attributes dictionary and every value are alive for the call.
        let mut status = unsafe { (api.SecItemAdd)(attributes.get(), null_mut()) };
        if status == DUPLICATE {
            let query = dictionary(api, &[class, account, service])
                .ok_or_else(|| PlatformError::platform("Failed to create query"))?;
            let update = dictionary(api, &[value])
                .ok_or_else(|| PlatformError::platform("Failed to create update dictionary"))?;
            // SAFETY: both dictionaries hold valid, live Core Foundation attributes.
            status = unsafe { (api.SecItemUpdate)(query.get(), update.get()) };
        }
        match status {
            OK => Ok(()),
            _ => Err(platform_error(api, status)),
        }
    })
}

pub(super) fn get(service: &Text, name: &Text) -> Result<Option<SecretBytes>, PlatformError> {
    let api = api()?;
    with_key(api, service, name, |[class, account, service]| {
        let data = (api.kSecReturnData, api.kCFBooleanTrue);
        let query = dictionary(api, &[class, account, service, data])
            .ok_or_else(|| PlatformError::platform("Failed to create query"))?;
        let mut result = null();
        // SAFETY: the query requests a CFData result; `result` is a writable output slot.
        match unsafe { (api.SecItemCopyMatching)(query.get(), &mut result) } {
            NOT_FOUND => Ok(None),
            OK => Ok(Owned::new(api, result).map(|data| {
                // SAFETY: an owned CFData returned by SecItemCopyMatching. The result buffer
                // may be null when empty. Its contents are immutable and live through the copy.
                unsafe {
                    let size = (api.CFDataGetLength)(data.get()) as usize;
                    if size == 0 {
                        SecretBytes(Vec::new())
                    } else {
                        SecretBytes(std::slice::from_raw_parts((api.CFDataGetBytePtr)(data.get()), size).to_vec())
                    }
                }
            })),
            status => Err(platform_error(api, status)),
        }
    })
}

pub(super) fn delete(service: &Text, name: &Text) -> Result<bool, PlatformError> {
    let api = api()?;
    with_key(api, service, name, |key| {
        let query = dictionary(api, &key).ok_or_else(|| PlatformError::platform("Failed to create query"))?;
        // SAFETY: the immutable dictionary holds only the three identifying attributes.
        match unsafe { (api.SecItemDelete)(query.get()) } {
            OK => Ok(true),
            NOT_FOUND => Ok(false),
            status => Err(platform_error(api, status)),
        }
    })
}
