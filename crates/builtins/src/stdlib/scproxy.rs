//! Native `_scproxy` (macOS): the system proxy configuration `urllib.request` reads.
//!
//! The configuration comes from the `SystemConfiguration` framework
//! (`SCDynamicStoreCopyProxies`), as CPython's `_scproxy.c` reads it. Values of an unexpected
//! Core Foundation type are treated as absent rather than read as the expected type.
//!
//! The frameworks are not linked: the first call `dlopen`s CoreFoundation and
//! `SystemConfiguration` (from the dyld shared cache) and resolves every symbol into a table
//! kept for the life of the process, so a process that never asks for proxies never loads
//! or initialises them (CPython's `_scproxy` is a separate extension, loaded on import).

use core::ffi::{CStr, c_char, c_long, c_void};
use core::{mem, ptr};
use std::sync::LazyLock;

use abi::Value;
use objects::{Exc, Gc, MethodDef, NativeFn, PyResult, Rt, dict, intern, list, string, tuple};
use vm::VmThread;

type CFTypeRef = *const c_void;
type CFIndex = c_long;
type CFTypeID = usize;

/// `kCFNumberSInt32Type`.
const SINT32: c_long = 3;
/// `kCFStringEncodingUTF8`.
const UTF8: u32 = 0x0800_0100;

const CORE_FOUNDATION: &CStr =
    c"/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation";
const SYSTEM_CONFIGURATION: &CStr =
    c"/System/Library/Frameworks/SystemConfiguration.framework/SystemConfiguration";

/// The proxy keys of one protocol: enabled flag, host and port.
#[derive(Clone, Copy)]
struct ProtocolKeys {
    protocol: &'static str,
    enabled: CFTypeRef,
    host: CFTypeRef,
    port: CFTypeRef,
}

/// The resolved framework functions and constants.
struct Api {
    release: unsafe extern "C" fn(CFTypeRef),
    type_id: unsafe extern "C" fn(CFTypeRef) -> CFTypeID,
    dictionary_get: unsafe extern "C" fn(CFTypeRef, CFTypeRef) -> CFTypeRef,
    number_type: unsafe extern "C" fn() -> CFTypeID,
    number_get: unsafe extern "C" fn(CFTypeRef, c_long, *mut c_void) -> u8,
    array_type: unsafe extern "C" fn() -> CFTypeID,
    array_count: unsafe extern "C" fn(CFTypeRef) -> CFIndex,
    array_get: unsafe extern "C" fn(CFTypeRef, CFIndex) -> CFTypeRef,
    string_type: unsafe extern "C" fn() -> CFTypeID,
    string_length: unsafe extern "C" fn(CFTypeRef) -> CFIndex,
    string_pointer: unsafe extern "C" fn(CFTypeRef, u32) -> *const c_char,
    string_copy: unsafe extern "C" fn(CFTypeRef, *mut c_char, CFIndex, u32) -> u8,
    copy_proxies: unsafe extern "C" fn(CFTypeRef) -> CFTypeRef,
    exclude_simple: CFTypeRef,
    exceptions: CFTypeRef,
    protocols: [ProtocolKeys; 4],
}

// SAFETY: the table holds function pointers and Core Foundation constant strings, which are
// immutable, immortal and usable from any thread.
unsafe impl Send for Api {}
// SAFETY: as above.
unsafe impl Sync for Api {}

/// The resolved table, or the loader's error text; loaded on first use.
static API: LazyLock<Result<Api, String>> = LazyLock::new(load);

/// The `dlerror()` text of the last failure.
fn dl_error() -> String {
    // SAFETY: `dlerror` returns null or a NUL-terminated message owned by the loader.
    let message = unsafe { libc::dlerror() };
    if message.is_null() {
        return "unknown dynamic loader error".to_owned();
    }
    // SAFETY: as above.
    unsafe { CStr::from_ptr(message) }
        .to_string_lossy()
        .into_owned()
}

/// `dlopen(path, RTLD_LAZY | RTLD_LOCAL)`; the handle is never closed.
fn open(path: &CStr) -> Result<*mut c_void, String> {
    // SAFETY: a NUL-terminated path; loading a system framework runs only its initialisers.
    let handle = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL) };
    if handle.is_null() {
        Err(dl_error())
    } else {
        Ok(handle)
    }
}

/// The address of `symbol` in `handle`.
fn symbol(handle: *mut c_void, name: &CStr) -> Result<*mut c_void, String> {
    // SAFETY: a live handle and a NUL-terminated name.
    let address = unsafe { libc::dlsym(handle, name.as_ptr()) };
    if address.is_null() {
        Err(dl_error())
    } else {
        Ok(address)
    }
}

/// The value of the data symbol `name`, a `CFStringRef` constant.
fn constant(handle: *mut c_void, name: &CStr) -> Result<CFTypeRef, String> {
    let address = symbol(handle, name)?;
    // SAFETY: the SystemConfiguration `kSCPropNet…` symbols are `const CFStringRef`
    // variables: the address holds the constant.
    Ok(unsafe { address.cast::<CFTypeRef>().read() })
}

/// Resolves a function symbol as the function pointer type `F`.
///
/// # Safety
/// `F` is an `unsafe extern "C" fn` type matching the C prototype of `name`.
unsafe fn function<F: Copy>(handle: *mut c_void, name: &CStr) -> Result<F, String> {
    let address = symbol(handle, name)?;
    // SAFETY: caller contract: `F` is a function pointer type of the symbol's prototype, and
    // a function pointer has the size of a data pointer on the supported targets.
    Ok(unsafe { mem::transmute_copy::<*mut c_void, F>(&address) })
}

fn load() -> Result<Api, String> {
    let cf = open(CORE_FOUNDATION)?;
    let sc = open(SYSTEM_CONFIGURATION)?;
    let protocol = |protocol, enabled, host, port| -> Result<ProtocolKeys, String> {
        Ok(ProtocolKeys {
            protocol,
            enabled: constant(sc, enabled)?,
            host: constant(sc, host)?,
            port: constant(sc, port)?,
        })
    };
    // SAFETY: each type below is the documented prototype of the named Core Foundation or
    // SystemConfiguration function.
    unsafe {
        Ok(Api {
            release: function(cf, c"CFRelease")?,
            type_id: function(cf, c"CFGetTypeID")?,
            dictionary_get: function(cf, c"CFDictionaryGetValue")?,
            number_type: function(cf, c"CFNumberGetTypeID")?,
            number_get: function(cf, c"CFNumberGetValue")?,
            array_type: function(cf, c"CFArrayGetTypeID")?,
            array_count: function(cf, c"CFArrayGetCount")?,
            array_get: function(cf, c"CFArrayGetValueAtIndex")?,
            string_type: function(cf, c"CFStringGetTypeID")?,
            string_length: function(cf, c"CFStringGetLength")?,
            string_pointer: function(cf, c"CFStringGetCStringPtr")?,
            string_copy: function(cf, c"CFStringGetCString")?,
            copy_proxies: function(sc, c"SCDynamicStoreCopyProxies")?,
            exclude_simple: constant(sc, c"kSCPropNetProxiesExcludeSimpleHostnames")?,
            exceptions: constant(sc, c"kSCPropNetProxiesExceptionsList")?,
            protocols: [
                protocol(
                    "http",
                    c"kSCPropNetProxiesHTTPEnable",
                    c"kSCPropNetProxiesHTTPProxy",
                    c"kSCPropNetProxiesHTTPPort",
                )?,
                protocol(
                    "https",
                    c"kSCPropNetProxiesHTTPSEnable",
                    c"kSCPropNetProxiesHTTPSProxy",
                    c"kSCPropNetProxiesHTTPSPort",
                )?,
                protocol(
                    "ftp",
                    c"kSCPropNetProxiesFTPEnable",
                    c"kSCPropNetProxiesFTPProxy",
                    c"kSCPropNetProxiesFTPPort",
                )?,
                protocol(
                    "gopher",
                    c"kSCPropNetProxiesGopherEnable",
                    c"kSCPropNetProxiesGopherProxy",
                    c"kSCPropNetProxiesGopherPort",
                )?,
            ],
        })
    }
}

/// The framework table, loaded on first use; `OSError` with the loader's message if a
/// framework or symbol is missing.
fn api(rt: &mut Rt) -> PyResult<&'static Api> {
    match &*API {
        Ok(api) => Ok(api),
        Err(message) => Err(rt.raise(Exc::OSError, message.as_str())),
    }
}

/// The system proxy dictionary, released on drop.
struct Proxies {
    api: &'static Api,
    dictionary: CFTypeRef,
}

impl Proxies {
    fn copy(api: &'static Api) -> Option<Self> {
        // SAFETY: a null store asks for the current configuration; the result is owned.
        let dictionary = unsafe { (api.copy_proxies)(ptr::null()) };
        (!dictionary.is_null()).then_some(Self { api, dictionary })
    }

    /// The value for `key`, if present and of type `type_id`.
    fn get(&self, key: CFTypeRef, type_id: CFTypeID) -> Option<CFTypeRef> {
        // SAFETY: a live dictionary and a framework constant key.
        let value = unsafe { (self.api.dictionary_get)(self.dictionary, key) };
        // SAFETY: a non-null dictionary value is a live CF object.
        (!value.is_null() && unsafe { (self.api.type_id)(value) } == type_id).then_some(value)
    }
}

impl Drop for Proxies {
    fn drop(&mut self) {
        // SAFETY: owned by this wrapper (the result of a Copy function).
        unsafe { (self.api.release)(self.dictionary) };
    }
}

/// `cfnum_to_int32`.
fn int32(api: &Api, number: CFTypeRef) -> i32 {
    let mut value = 0i32;
    // SAFETY: `number` is a live CFNumber; the destination holds an `SInt32`.
    unsafe { (api.number_get)(number, SINT32, (&raw mut value).cast()) };
    value
}

/// `cfstring_to_pystring`: the UTF-8 text of a `CFString` (`None` if it cannot be converted).
fn cf_text(api: &Api, value: CFTypeRef) -> Option<String> {
    // SAFETY: `value` is a live CFString.
    let direct = unsafe { (api.string_pointer)(value, UTF8) };
    if !direct.is_null() {
        // SAFETY: a non-null result is a NUL-terminated buffer owned by the string.
        return Some(
            unsafe { CStr::from_ptr(direct) }
                .to_string_lossy()
                .into_owned(),
        );
    }
    // SAFETY: as above.
    let length = unsafe { (api.string_length)(value) };
    let size = usize::try_from(length).unwrap_or(0) * 4 + 1;
    let mut buffer = vec![0u8; size];
    // SAFETY: the buffer holds `size` bytes.
    let ok = unsafe { (api.string_copy)(value, buffer.as_mut_ptr().cast(), size as CFIndex, UTF8) };
    if ok == 0 {
        return None;
    }
    CStr::from_bytes_until_nul(&buffer)
        .ok()
        .map(|text| text.to_string_lossy().into_owned())
}

fn set(rt: &mut Rt, target: Value, key: &'static str, value: Value) -> PyResult<()> {
    let target = Gc::<dict::Dict>::exact(target).expect("result dictionary");
    let key = intern::intern_static(rt, key)?;
    dict::setitem(rt, target, key, value)
}

fn get_proxy_settings(rt: &mut Rt, _module: Value) -> PyResult<Value> {
    let api = api(rt)?;
    let Some(proxies) = Proxies::copy(api) else {
        return Ok(Value::NONE);
    };
    let result = dict::new(rt)?;
    // SAFETY: type identifiers have no preconditions.
    let (number, array, cf_string) =
        unsafe { ((api.number_type)(), (api.array_type)(), (api.string_type)()) };
    let simple = proxies
        .get(api.exclude_simple, number)
        .is_some_and(|value| int32(api, value) != 0);
    set(rt, result, "exclude_simple", Value::from_bool(simple))?;
    if let Some(hosts) = proxies.get(api.exceptions, array) {
        // SAFETY: `hosts` is a live CFArray.
        let count = unsafe { (api.array_count)(hosts) };
        let texts: Vec<Option<String>> = (0..count)
            .map(|index| {
                // SAFETY: `index` is inside the array.
                let item = unsafe { (api.array_get)(hosts, index) };
                // SAFETY: a non-null array element is a live CF object.
                let is_string = !item.is_null() && unsafe { (api.type_id)(item) } == cf_string;
                if is_string { cf_text(api, item) } else { None }
            })
            .collect();
        // The new strings are rooted by the list while the next ones are allocated.
        let items = list::from_slice(rt, &[])?;
        let items = Gc::<list::List>::exact(items).expect("list");
        for text in &texts {
            let value = match text {
                Some(text) => string::from_str(rt, text)?,
                None => Value::NONE,
            };
            list::append(rt, items, value)?;
        }
        let values: Vec<Value> = (0..list::len(items))
            .filter_map(|index| list::item_at(items, index))
            .collect();
        let items = tuple::from_slice(rt, &values)?;
        set(rt, result, "exceptions", items)?;
    }
    Ok(result)
}

fn get_proxies(rt: &mut Rt, _module: Value) -> PyResult<Value> {
    let api = api(rt)?;
    let Some(proxies) = Proxies::copy(api) else {
        return Ok(Value::NONE);
    };
    let result = dict::new(rt)?;
    // SAFETY: type identifiers have no preconditions.
    let (number, cf_string) = unsafe { ((api.number_type)(), (api.string_type)()) };
    for keys in api.protocols {
        if proxies
            .get(keys.enabled, number)
            .is_none_or(|value| int32(api, value) == 0)
        {
            continue;
        }
        let Some(host) = proxies.get(keys.host, cf_string) else {
            continue;
        };
        let Some(host) = cf_text(api, host) else {
            continue;
        };
        let url = match proxies.get(keys.port, number) {
            Some(port) => format!("http://{host}:{}", int32(api, port)),
            None => format!("http://{host}"),
        };
        let url = string::from_str(rt, &url)?;
        set(rt, result, keys.protocol, url)?;
    }
    Ok(result)
}

static METHODS: &[MethodDef] = &[
    MethodDef::method("_get_proxy_settings", NativeFn::NoArgs(get_proxy_settings)),
    MethodDef::method("_get_proxies", NativeFn::NoArgs(get_proxies)),
];

/// Creates the native `_scproxy` module.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let module = crate::module::new(vm, "_scproxy")?;
    for def in METHODS {
        crate::module::native(&mut vm.rt, module, def)?;
    }
    Ok(module)
}
