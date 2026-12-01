//! Loading addons: `process.dlopen`, module registration, versions and `napi_run_script`.
//!
//! An addon registers itself either with the `napi_register_module_v1` symbol
//! (`NAPI_MODULE`, `NAPI_MODULE_INIT`) or, in older builds, by calling
//! `napi_module_register` from a static constructor while `dlopen` loads it. Each
//! registration gets an env; its init function's result replaces `module.exports` when it
//! is another value. A library loaded again (already mapped, so its constructors do not run
//! again) replays the registrations it made the first time, as Node and Bun do.

use core::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::CString;
use std::sync::Mutex;

use abi::Value;
use objects::PyResult;
use vm::VmThread;
use vm::js_runtime::napi_api;

use crate::env::{HandleScope, check_arg, get_env, js, napi_env, napi_status, napi_value, preamble, thread_state, value};
use crate::status;

/// `napi_module` (the deprecated registration record).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct NapiModule {
    nm_version: c_int,
    nm_flags: c_uint,
    nm_filename: *const c_char,
    nm_register_func: Option<unsafe extern "C" fn(napi_env, napi_value) -> napi_value>,
    nm_modname: *const c_char,
    nm_priv: *mut c_void,
    reserved: [*mut c_void; 4],
}

// SAFETY: the record is plain data a library's static constructor hands over; its pointers
// are only used on the loading thread.
unsafe impl Send for NapiModule {}

thread_local! {
    /// Registrations made during the running `dlopen` on this thread.
    static PENDING: RefCell<Vec<NapiModule>> = const { RefCell::new(Vec::new()) };
}

/// The registrations each library made when first loaded, by `dlopen` handle.
static REGISTERED: Mutex<Option<HashMap<usize, Vec<NapiModule>>>> = Mutex::new(None);

/// `napi_module_register`: records `module` for the `dlopen` loading it.
///
/// # Safety
/// `module` points to a readable record.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_module_register(module: *mut NapiModule) {
    if module.is_null() {
        return;
    }
    // SAFETY: caller contract.
    let record = unsafe { *module };
    PENDING.with(|pending| pending.borrow_mut().push(record));
}

/// The Node-API version Node assumes for a module that does not declare one.
const DEFAULT_MODULE_VERSION: i32 = 8;

/// `RTLD_LAZY`, `process.dlopen`'s default.
const RTLD_LAZY: i32 = 1;

/// Throws `ERR_DLOPEN_FAILED` with `message`.
fn dlopen_failed(vm: &mut VmThread, message: &str) -> objects::Raised {
    let made = (|| -> PyResult<Value> {
        let failure = napi_api::helper(vm, "codedFailure")?;
        let code = objects::string::from_str(&mut vm.rt, "ERR_DLOPEN_FAILED")?;
        let text = objects::string::from_str(&mut vm.rt, message)?;
        napi_api::call(&mut vm.rt, failure, Value::UNDEFINED, &[code, text])
    })();
    match made {
        Ok(error) => napi_api::throw(&mut vm.rt, error),
        Err(raised) => raised,
    }
}

/// The `file://` URL of `path` (`node_api_get_module_file_name`).
fn file_url(path: &str) -> CString {
    let mut url = String::from("file://");
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~/".contains(&byte) {
            url.push(byte as char);
        } else {
            url.push_str(&format!("%{byte:02X}"));
        }
    }
    CString::new(url).unwrap_or_default()
}

/// [`vm::js_runtime::NapiHooks::load_addon`]: `process.dlopen(module, filename, flags)`.
pub(crate) fn load_addon(vm: &mut VmThread, module: Value, filename: &str, flags: i32) -> PyResult<()> {
    let thread = thread_state(vm);
    thread.init_lifetime()?;
    crate::work::thread_loop(thread)?;
    let Ok(path) = CString::new(filename) else {
        return Err(dlopen_failed(vm, &format!("Cannot load native addon {filename}: the path contains a NUL byte")));
    };
    // Native code reads the C locale the interpreter's start-up sets.
    vm::program::ensure_ctype_locale(vm);
    // An addon on any thread may call `uv_default_loop()`; the loop is initialized first.
    vm::js_runtime::event_loop::init_default();
    let outer = PENDING.with(|pending| core::mem::take(&mut *pending.borrow_mut()));
    // SAFETY: a NUL-terminated path; the library stays loaded for the process.
    let handle = unsafe { libc::dlopen(path.as_ptr(), if flags == 0 { RTLD_LAZY } else { flags }) };
    let mut registered = PENDING.with(|pending| core::mem::replace(&mut *pending.borrow_mut(), outer));
    if handle.is_null() {
        // SAFETY: `dlerror` describes the failure of this thread's last `dlopen`.
        let error = unsafe { libc::dlerror() };
        let message = if error.is_null() {
            format!("Cannot load native addon {filename}")
        } else {
            // SAFETY: a NUL-terminated message.
            unsafe { CStr::from_ptr(error) }.to_string_lossy().into_owned()
        };
        return Err(dlopen_failed(vm, &message));
    }
    {
        let mut map = REGISTERED.lock().expect("addon registrations");
        let map = map.get_or_insert_with(HashMap::new);
        if registered.is_empty() {
            if let Some(earlier) = map.get(&(handle as usize)) {
                registered.clone_from(earlier);
            }
        } else {
            map.insert(handle as usize, registered.clone());
        }
    }
    let url = file_url(filename);
    if !registered.is_empty() {
        for record in registered {
            let Some(init) = record.nm_register_func else { continue };
            initialize(vm, module, init, DEFAULT_MODULE_VERSION, url.clone())?;
        }
        return Ok(());
    }
    // SAFETY: symbol lookups in the loaded library.
    let (init, version) = unsafe {
        (libc::dlsym(handle, c"napi_register_module_v1".as_ptr()), libc::dlsym(handle, c"node_api_module_get_api_version_v1".as_ptr()))
    };
    if init.is_null() {
        return Err(dlopen_failed(vm, &format!("Module did not self-register: '{filename}'.")));
    }
    // SAFETY: the Node-API entry points' documented signatures.
    let init: unsafe extern "C" fn(napi_env, napi_value) -> napi_value = unsafe { core::mem::transmute(init) };
    let version = if version.is_null() {
        DEFAULT_MODULE_VERSION
    } else {
        // SAFETY: as above.
        let version: unsafe extern "C" fn() -> i32 = unsafe { core::mem::transmute(version) };
        // SAFETY: the addon's own version query.
        unsafe { version() }
    };
    initialize(vm, module, init, version, url)
}

/// Runs a module's init with a new env: `exports` is `module.exports`, and another result
/// replaces it.
fn initialize(
    vm: &mut VmThread,
    module: Value,
    init: unsafe extern "C" fn(napi_env, napi_value) -> napi_value,
    version: i32,
    url: CString,
) -> PyResult<()> {
    let thread = thread_state(vm);
    let env = thread.new_env(version, url);
    // SAFETY: just made, on this thread.
    let env = unsafe { &mut *env };
    let scope = HandleScope::open(env);
    let module_handle = env.push(module);
    let exports_key = objects::string::from_str(&mut vm.rt, "exports")?;
    let key_handle = env.push(exports_key);
    let exports = napi_api::get(&mut vm.rt, module, exports_key)?;
    let exports_handle = env.push(exports);
    // SAFETY: the addon's init with a live env and handle.
    let result = unsafe { init(env, exports_handle) };
    if let Some(exception) = env.take_pending() {
        drop(scope);
        return Err(napi_api::throw(&mut vm.rt, exception));
    }
    if !result.is_null() {
        // SAFETY: live handles.
        let (value, module, exports, key) = unsafe { (*result, *module_handle, *exports_handle, *key_handle) };
        if !napi_api::strict_equals(value, exports) {
            napi_api::set(&mut vm.rt, module, key, value)?;
        }
    }
    drop(scope);
    Ok(())
}

/// `node_api_get_module_file_name`: the module's `file://` URL.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn node_api_get_module_file_name(env: napi_env, result: *mut *const c_char) -> napi_status {
    let env = get_env!(env);
    check_arg!(env, result);
    // SAFETY: valid out-pointer; the name lives as long as the env.
    unsafe { *result = env.filename.as_ptr() };
    env.ok()
}

/// `napi_node_version`.
#[repr(C)]
pub struct NodeVersion {
    major: u32,
    minor: u32,
    patch: u32,
    release: *const c_char,
}

// SAFETY: immutable static data.
unsafe impl Sync for NodeVersion {}

/// The Node.js version x2 reports, as Bun 1.4.4 does.
static NODE_VERSION: NodeVersion = NodeVersion { major: 26, minor: 3, patch: 0, release: c"node".as_ptr() };

/// `napi_get_node_version`.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_get_node_version(env: napi_env, version: *mut *const NodeVersion) -> napi_status {
    let env = get_env!(env);
    check_arg!(env, version);
    // SAFETY: valid out-pointer.
    unsafe { *version = &raw const NODE_VERSION };
    env.ok()
}

/// `napi_run_script`: evaluates the string `script` in the global scope.
///
/// # Safety
/// Node-API calling contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn napi_run_script(env: napi_env, script: napi_value, result: *mut napi_value) -> napi_status {
    let env = preamble!(env);
    check_arg!(env, result);
    let script = value!(env, script);
    if !script.is_str() {
        return env.set(status::STRING_EXPECTED);
    }
    let value = js!(env, crate::object::helper_call(env, "runScript", &[script]));
    // SAFETY: valid out-pointer.
    unsafe { env.put(result, value) };
    env.ok()
}
