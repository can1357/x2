//! Dynamic loading of C extension modules: `_imp.create_dynamic`, `_imp.exec_dynamic`, the
//! extension suffixes and the refusal of CPython binaries.
//!
//! Ported from CPython 3.15 `Python/import.c` (`_imp_create_dynamic_impl`,
//! `import_run_extension`, `import_run_modexport`, `exec_builtin_or_dynamic`, the single-phase
//! extensions cache), `Python/importdl.c` (`get_encoded_name`, the hook lookup and the init
//! result checks) and `Python/dynload_shlib.c`.
//!
//! Policy (`docs/adr/0056-capi-extension-abi.md`, `docs/adr/0078-capi-stable-abi-binaries.md`):
//! files ending in [`EXT_SUFFIX`] (`.x2-315-<multiarch>.so`, compiled against `capi/include`)
//! and stable-ABI files (`.abi3-<multiarch>.so`, `.abi3.so`, compiled against any CPython 3
//! headers with `Py_LIMITED_API`; `.abi3t-<multiarch>.so`, `.abi3t.so`, compiled with
//! `Py_TARGET_ABI3T` against an opaque `PyObject`, ADR 0123) are loaded, in CPython's order. A
//! stable-ABI module whose `Py_mod_abi` slot does not declare the stable ABI is refused when its
//! module is created. CPython's version-specific binaries (`.cpython-315-*.so`, and
//! `.cpython-315t-*.so` of its free-threaded build) are refused before `dlopen` with an
//! `ImportError` naming their ABI tag; the
//! import system finds them through [`foreign_extension_suffixes`] after the source loaders, so
//! a pure-Python module of the same name wins. Hooks are looked up as in CPython 3.15: PEP 793
//! `PyModExport_<name>` first, then `PyInit_<name>` (`PyModExportU_`/`PyInitU_` with punycode
//! for non-ASCII names). Library handles are never closed, as in CPython.

use core::ffi::{CStr, c_int, c_void};
use core::sync::atomic::{AtomicI32, Ordering};
use std::cell::RefCell;
use std::ffi::CString;
use std::sync::{Mutex, PoisonError};

use abi::Value;
use objects::{ErrArg, Exc, Gc, Name, PyResult, Raised, Rt, attribute, dict, exceptions, intern};
use objects::{list, repr, string};
use vm::VmThread;
use vm::module::Module;

use crate::ffi::{PyModuleDef, PyObject};
use crate::module::FileAbi;
use crate::{CallScope, mirror, module, refcnt};

/// The platform tag of extension file names (`sys.implementation._multiarch`).
#[cfg(target_os = "macos")]
pub const MULTIARCH: &str = "darwin";
/// The platform tag of extension file names (`sys.implementation._multiarch`).
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub const MULTIARCH: &str = "x86_64-linux-gnu";
/// The platform tag of extension file names (`sys.implementation._multiarch`).
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
pub const MULTIARCH: &str = "aarch64-linux-gnu";

/// The ABI tag of extensions built against `capi/include` (`sysconfig` `SOABI`).
#[cfg(target_os = "macos")]
pub const SOABI: &str = "x2-315-darwin";
/// The ABI tag of extensions built against `capi/include` (`sysconfig` `SOABI`).
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub const SOABI: &str = "x2-315-x86_64-linux-gnu";
/// The ABI tag of extensions built against `capi/include` (`sysconfig` `SOABI`).
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
pub const SOABI: &str = "x2-315-aarch64-linux-gnu";

/// The file name suffix of loadable extension modules (`sysconfig` `EXT_SUFFIX`).
#[cfg(target_os = "macos")]
pub const EXT_SUFFIX: &str = ".x2-315-darwin.so";
/// The file name suffix of loadable extension modules (`sysconfig` `EXT_SUFFIX`).
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub const EXT_SUFFIX: &str = ".x2-315-x86_64-linux-gnu.so";
/// The file name suffix of loadable extension modules (`sysconfig` `EXT_SUFFIX`).
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
pub const EXT_SUFFIX: &str = ".x2-315-aarch64-linux-gnu.so";

/// The suffixes of stable-ABI files, platform-tagged first, as CPython orders them.
///
/// First `abi3` (`.abi3-<SOABI_PLATFORM>.so`, `.abi3.so`; ADR 0078), then the free-threading-agnostic
/// `abi3t` (`.abi3t-<SOABI_PLATFORM>.so`, `.abi3t.so`; PEP 803, ADR 0123), which CPython's
/// default (GIL) build loads too.
#[cfg(target_os = "macos")]
pub const STABLE_SUFFIXES: &[&str] = &[
    ".abi3-darwin.so",
    ".abi3.so",
    ".abi3t-darwin.so",
    ".abi3t.so",
];
/// The suffixes of stable-ABI files, platform-tagged first, as CPython orders them.
///
/// First `abi3` (`.abi3-<SOABI_PLATFORM>.so`, `.abi3.so`; ADR 0078), then the free-threading-agnostic
/// `abi3t` (`.abi3t-<SOABI_PLATFORM>.so`, `.abi3t.so`; PEP 803, ADR 0123), which CPython's
/// default (GIL) build loads too.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub const STABLE_SUFFIXES: &[&str] = &[
    ".abi3-x86_64-linux-gnu.so",
    ".abi3.so",
    ".abi3t-x86_64-linux-gnu.so",
    ".abi3t.so",
];
/// The suffixes of stable-ABI files, platform-tagged first, as CPython orders them.
///
/// First `abi3` (`.abi3-<SOABI_PLATFORM>.so`, `.abi3.so`; ADR 0078), then the free-threading-agnostic
/// `abi3t` (`.abi3t-<SOABI_PLATFORM>.so`, `.abi3t.so`; PEP 803, ADR 0123), which CPython's
/// default (GIL) build loads too.
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
pub const STABLE_SUFFIXES: &[&str] = &[
    ".abi3-aarch64-linux-gnu.so",
    ".abi3.so",
    ".abi3t-aarch64-linux-gnu.so",
    ".abi3t.so",
];

/// `_imp.extension_suffixes()`: the suffixes the import system loads, in CPython's order: the
/// runtime's own ABI ([`EXT_SUFFIX`]), then the stable ABIs ([`STABLE_SUFFIXES`]).
///
/// An untagged `.so` (which may have been built for CPython) is never loaded.
#[cfg(target_os = "macos")]
pub const EXTENSION_SUFFIXES: &[&str] = &[
    EXT_SUFFIX,
    ".abi3-darwin.so",
    ".abi3.so",
    ".abi3t-darwin.so",
    ".abi3t.so",
];
/// `_imp.extension_suffixes()`: the suffixes the import system loads, in CPython's order: the
/// runtime's own ABI ([`EXT_SUFFIX`]), then the stable ABIs ([`STABLE_SUFFIXES`]).
///
/// An untagged `.so` (which may have been built for CPython) is never loaded.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub const EXTENSION_SUFFIXES: &[&str] = &[
    EXT_SUFFIX,
    ".abi3-x86_64-linux-gnu.so",
    ".abi3.so",
    ".abi3t-x86_64-linux-gnu.so",
    ".abi3t.so",
];
/// `_imp.extension_suffixes()`: the suffixes the import system loads, in CPython's order: the
/// runtime's own ABI ([`EXT_SUFFIX`]), then the stable ABIs ([`STABLE_SUFFIXES`]).
///
/// An untagged `.so` (which may have been built for CPython) is never loaded.
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
pub const EXTENSION_SUFFIXES: &[&str] = &[
    EXT_SUFFIX,
    ".abi3-aarch64-linux-gnu.so",
    ".abi3.so",
    ".abi3t-aarch64-linux-gnu.so",
    ".abi3t.so",
];

/// Suffixes of binaries x2 refuses: CPython's version-specific ones, for its default and its
/// free-threaded build.
///
/// The import system matches them after the source loaders, so that importing such a file
/// raises the refusal.
#[cfg(target_os = "macos")]
pub const FOREIGN_SUFFIXES: &[&str] = &[".cpython-315-darwin.so", ".cpython-315t-darwin.so"];
/// Suffixes of binaries x2 refuses: CPython's version-specific ones, for its default and its
/// free-threaded build.
///
/// The import system matches them after the source loaders, so that importing such a file
/// raises the refusal.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub const FOREIGN_SUFFIXES: &[&str] = &[
    ".cpython-315-x86_64-linux-gnu.so",
    ".cpython-315t-x86_64-linux-gnu.so",
];
/// Suffixes of binaries x2 refuses: CPython's version-specific ones, for its default and its
/// free-threaded build.
///
/// The import system matches them after the source loaders, so that importing such a file
/// raises the refusal.
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
pub const FOREIGN_SUFFIXES: &[&str] = &[
    ".cpython-315-aarch64-linux-gnu.so",
    ".cpython-315t-aarch64-linux-gnu.so",
];

/// `PYTHON_API_VERSION` passed to `PyModule_FromDefAndSpec2`.
const PYTHON_API_VERSION: c_int = 1013;

/// `sys.getdlopenflags()`: CPython's default `RTLD_NOW`.
static DLOPEN_FLAGS: AtomicI32 = AtomicI32::new(libc::RTLD_NOW);

/// A `PyInit_<name>` hook.
pub(crate) type InitHook = unsafe extern "C" fn() -> *mut PyObject;
/// A PEP 793 `PyModExport_<name>` hook (returns a `PySlot` array).
type ExportHook = unsafe extern "C" fn() -> *const c_void;

/// The module dict copy of a loaded single-phase module with `m_size == -1`.
struct CachedCopy {
    /// The file the module was loaded from (`None` for an init function without a file).
    path: Option<String>,
    /// The module's full name.
    name: String,
    /// Index of the copy in `CapiState::roots`.
    root: usize,
    /// The module's definition (static in the extension, which is never unloaded).
    def: *mut PyModuleDef,
}

/// The single-phase modules the process loaded, as (file, full name): refused in every
/// subinterpreter before their init function runs again.
static SINGLE_PHASE: Mutex<Vec<(Option<String>, String)>> = Mutex::new(Vec::new());

/// CPython's `_extensions_cache` for single-phase modules that cannot be re-initialized.
static EXTENSIONS: crate::GilShared<RefCell<Vec<CachedCopy>>> =
    crate::GilShared::new(|| RefCell::new(Vec::new()));
/// The full name of the module whose `PyInit_*` runs (`_PyImport_SwapPackageContext`).
static PACKAGE_CONTEXT: crate::GilShared<RefCell<Option<String>>> =
    crate::GilShared::new(|| RefCell::new(None));

/// `sys.getdlopenflags()`.
pub fn dlopen_flags() -> i32 {
    DLOPEN_FLAGS.load(Ordering::Relaxed)
}

/// `sys.setdlopenflags(flags)`.
pub fn set_dlopen_flags(flags: i32) {
    DLOPEN_FLAGS.store(flags, Ordering::Relaxed);
}

/// The full name of the module whose single-phase `PyInit_*` runs, which `PyModule_Create`
/// uses instead of a short `m_name` (CPython's package context).
pub(crate) fn package_context() -> Option<String> {
    PACKAGE_CONTEXT.with(|context| context.borrow().clone())
}

/// `_imp.extension_suffixes()`: a new list of [`EXTENSION_SUFFIXES`].
pub fn extension_suffixes(rt: &mut Rt) -> PyResult<Value> {
    let result = list::from_slice(rt, &[])?;
    let items = Gc::<list::List>::downcast(result)
        .ok_or_else(|| rt.raise(Exc::SystemError, "list::from_slice returned a non-list"))?;
    for suffix in EXTENSION_SUFFIXES {
        let item = string::from_str(rt, suffix)?;
        list::append(rt, items, item)?;
    }
    Ok(result)
}

/// True when the import system may hand `path` to [`create_dynamic`].
pub fn is_loadable(path: &str) -> bool {
    has_suffix(path, EXTENSION_SUFFIXES)
}

/// The ABI a loadable `path` promises by its suffix: [`FileAbi::Stable`] for
/// [`STABLE_SUFFIXES`] (`abi3` and `abi3t`), [`FileAbi::Own`] otherwise.
fn file_abi(path: &str) -> FileAbi {
    if has_suffix(path, STABLE_SUFFIXES) {
        FileAbi::Stable
    } else {
        FileAbi::Own
    }
}

/// True when `path` is a file name (not just the suffix) ending in one of `suffixes`.
fn has_suffix(path: &str, suffixes: &[&str]) -> bool {
    suffixes
        .iter()
        .any(|suffix| path.len() > suffix.len() && path.ends_with(suffix))
}

/// The suffixes of CPython binaries the import system matches after its source loaders so that
/// [`create_dynamic`] refuses them with an `ImportError` naming their ABI.
pub const fn foreign_extension_suffixes() -> &'static [&'static str] {
    FOREIGN_SUFFIXES
}

/// `_imp.create_dynamic(spec, file=None)`: loads the extension at `spec.origin` and creates its
/// module (single-phase: initialized and in `sys.modules`; multi-phase: created, executed by
/// [`exec_dynamic`]).
pub fn create_dynamic(vm: &mut VmThread, spec: Value) -> PyResult<Value> {
    let name = get_attr(&mut vm.rt, spec, "name")?;
    let Some(name_text) = text(name) else {
        return Err(vm.rt.raise(Exc::TypeError, "module name must be a string"));
    };
    let path = get_attr(&mut vm.rt, spec, "origin")?;
    let Some(path_text) = text(path) else {
        return Err(vm
            .rt
            .raise(Exc::TypeError, "module filename must be a string"));
    };
    if !vm::interpreters::is_main(vm) {
        // A single-phase module never loads in a subinterpreter (ADR 0113 §5, §9).
        if known_single_phase(&name_text, Some(&path_text)) {
            return Err(vm::interpreters::refuse_module(&mut vm.rt, &name_text));
        }
    } else if let Some(module) = reload_cached(vm, name, &name_text, Some(&path_text))? {
        return Ok(module);
    }
    if !is_loadable(&path_text) {
        return Err(refuse(&mut vm.rt, name, &name_text, path, &path_text));
    }
    let (encoded, non_ascii) = encoded_name(&name_text);
    let none = Value::NONE;
    vm.audit("import", &[name, path, none, none, none])?;
    crate::init(vm)?;
    let handle = open_library(&mut vm.rt, name, &name_text, path, &path_text)?;
    let (export_prefix, init_prefix) = if non_ascii {
        ("PyModExportU", "PyInitU")
    } else {
        ("PyModExport", "PyInit")
    };
    let export_name = format!("{export_prefix}_{encoded}");
    let init_name = format!("{init_prefix}_{encoded}");
    let abi = file_abi(&path_text);
    if let Some(symbol) = find_symbol(handle, &export_name) {
        // Rebind the environment imports (ADR 0208) and snapshot writable static data
        // (ADR 0205) before the export hook runs.
        // SAFETY: `symbol` came from `dlsym` on a loaded extension handle.
        let image_base = unsafe {
            crate::image::rebind_environment(symbol.cast_const());
            crate::binding::snapshot_image(symbol.cast_const())
        };
        // SAFETY: by the PEP 793 convention `PyModExport_<name>` has this signature.
        let hook = unsafe { core::mem::transmute::<*mut c_void, ExportHook>(symbol) };
        return run_export(&mut vm.rt, hook, spec, name, abi, image_base);
    }
    if let Some(symbol) = find_symbol(handle, &init_name) {
        // Rebind the environment imports (ADR 0208) and snapshot writable static data
        // (ADR 0205) before `PyInit_*` runs.
        // SAFETY: `symbol` came from `dlsym` on a loaded extension handle.
        let image_base = unsafe {
            crate::image::rebind_environment(symbol.cast_const());
            crate::binding::snapshot_image(symbol.cast_const())
        };
        // SAFETY: by the C API convention `PyInit_<name>` has this signature.
        let hook = unsafe { core::mem::transmute::<*mut c_void, InitHook>(symbol) };
        let origin = Some(Origin {
            path,
            text: &path_text,
            abi,
        });
        return run_init(
            vm,
            hook,
            spec,
            name,
            &name_text,
            origin,
            non_ascii,
            image_base,
        );
    }
    let message = format!(
        "dynamic module does not define module export function ({export_name} or {init_name})"
    );
    Err(import_error(&mut vm.rt, &message, name, path))
}

/// `_imp.exec_dynamic(module)`: runs the `Py_mod_exec` slots of a multi-phase module once
/// (CPython's `exec_builtin_or_dynamic`); 0 for anything else.
pub fn exec_dynamic(vm: &mut VmThread, module_value: Value) -> PyResult<Value> {
    let zero = Value::int(0).ok_or_else(|| vm.rt.raise(Exc::SystemError, "int 0"))?;
    if Gc::<Module>::downcast(module_value).is_none() || !crate::is_bound(&vm.rt) {
        return Ok(zero);
    }
    // SAFETY: the C API is initialized and this runs on the interpreter thread.
    let op = unsafe { mirror::new_ref(&mut vm.rt, module_value) };
    if op.is_null() {
        return Err(vm.rt.raised());
    }
    let scope = CallScope::enter(&mut vm.rt);
    // SAFETY: `op` is a module object; the exported functions run inside the scope.
    let status = unsafe {
        if module::PyModule_GetState(op).is_null() {
            module::PyModule_Exec(op)
        } else {
            0
        }
    };
    // SAFETY: `op` is the reference `new_ref` returned.
    unsafe { refcnt::decref(op) };
    drop(scope);
    if status < 0 {
        return Err(vm.rt.raised());
    }
    Value::int(i64::from(status)).ok_or_else(|| vm.rt.raise(Exc::SystemError, "exec status"))
}

/// `import_find_extension`: a fresh module from the dict copy of a single-phase module with
/// `m_size == -1` that was loaded from `path` before, put into `sys.modules`.
fn reload_cached(
    vm: &mut VmThread,
    name: Value,
    name_text: &str,
    path: Option<&str>,
) -> PyResult<Option<Value>> {
    let root = EXTENSIONS.with(|cache| {
        cache
            .borrow()
            .iter()
            .find(|entry| entry.path.as_deref() == path && entry.name == name_text)
            .map(|entry| (entry.root, entry.def))
    });
    let Some((root, def)) = root else {
        return Ok(None);
    };
    // SAFETY: an entry exists only after `crate::init`; this runs on the interpreter thread.
    let Some(copy) = (unsafe { crate::state() }).roots.get(root).copied() else {
        return Ok(None);
    };
    let module_object = vm::module::new(&mut vm.rt, name)?;
    let namespace = vm::module::namespace(module_object);
    dict::update_mapping(&mut vm.rt, namespace, copy)?;
    let module_value = module_object.value(&vm.rt);
    publish(vm, name, module_value)?;
    // SAFETY: `def` is the definition cached with the copy; the C API is initialized.
    unsafe { module::record_single_phase(&mut vm.rt, module_value, def) }?;
    Ok(Some(module_value))
}

/// The `ImportError` for a file that is not built for this runtime.
fn refuse(rt: &mut Rt, name: Value, name_text: &str, path: Value, path_text: &str) -> Raised {
    let base = path_text.rsplit('/').next().unwrap_or(path_text);
    let tag = base
        .find('.')
        .zip(base.rfind('.'))
        .filter(|&(first, last)| last > first && &base[last..] == ".so")
        .map(|(first, last)| &base[first + 1..last]);
    let message = match tag {
        Some(tag) => {
            // `cpython-315t-<multiarch>`: CPython's free-threaded build.
            let free_threaded = tag
                .split('-')
                .nth(1)
                .is_some_and(|version| version.ends_with('t'));
            let build = if free_threaded {
                " (free-threaded CPython; x2 runs Python under a GIL)"
            } else {
                ""
            };
            format!(
                "{path_text}: cannot load extension module {name_text} built for the \
                 unsupported ABI '{tag}'{build}: x2 loads only extension modules built against \
                 its own headers ({SOABI}) or for the stable ABI (abi3, abi3t), see \
                 importlib.machinery.EXTENSION_SUFFIXES; build the package from source with x2"
            )
        }
        None => format!(
            "{path_text}: cannot load extension module {name_text} with an untagged or \
             unknown ABI (suffix '{}'): x2 loads only extension modules built against its \
             own headers ({SOABI}) or for the stable ABI (abi3, abi3t), see \
             importlib.machinery.EXTENSION_SUFFIXES",
            base.find('.').map_or("", |dot| &base[dot..])
        ),
    };
    import_error(rt, &message, name, path)
}

/// `dlopen` with `sys.getdlopenflags()` (and `RTLD_LOCAL` unless `RTLD_GLOBAL` is asked for);
/// the `ImportError` carries `dlerror()`'s text, as in CPython.
fn open_library(
    rt: &mut Rt,
    name: Value,
    name_text: &str,
    path: Value,
    path_text: &str,
) -> PyResult<*mut c_void> {
    let Ok(file) = CString::new(path_text) else {
        let message = format!("{path_text}: embedded null character in path of {name_text}");
        return Err(import_error(rt, &message, name, path));
    };
    let mut flags = dlopen_flags();
    if flags & libc::RTLD_GLOBAL == 0 {
        flags |= libc::RTLD_LOCAL;
    }
    // SAFETY: `file` is NUL-terminated; dlopen has no other preconditions.
    let handle = unsafe { libc::dlopen(file.as_ptr(), flags) };
    if !handle.is_null() {
        return Ok(handle);
    }
    // SAFETY: dlerror returns null or a NUL-terminated string valid until the next dl call.
    let error = unsafe { libc::dlerror() };
    let message = if error.is_null() {
        "dlopen() failed".to_owned()
    } else {
        // SAFETY: non-null result of dlerror, read before any other dl call.
        unsafe { CStr::from_ptr(error) }
            .to_string_lossy()
            .into_owned()
    };
    Err(import_error(rt, &message, name, path))
}

/// `dlsym(handle, symbol)`, or `None` when the library does not define it.
fn find_symbol(handle: *mut c_void, symbol: &str) -> Option<*mut c_void> {
    let symbol = CString::new(symbol).ok()?;
    // SAFETY: `handle` came from dlopen; `symbol` is NUL-terminated.
    let address = unsafe { libc::dlsym(handle, symbol.as_ptr()) };
    (!address.is_null()).then_some(address)
}

/// `import_run_modexport`: calls the PEP 793 hook and creates the module from its slots
/// (`abi`: what the file's suffix promises, checked against the `Py_mod_abi` slot).
fn run_export(
    rt: &mut Rt,
    hook: ExportHook,
    spec: Value,
    name: Value,
    abi: FileAbi,
    image_base: Option<usize>,
) -> PyResult<Value> {
    // SAFETY: the C API is initialized (create_dynamic called `crate::init`).
    let spec_op = unsafe { mirror::new_ref(rt, spec) };
    if spec_op.is_null() {
        return Err(rt.raised());
    }
    let scope = CallScope::enter(rt);
    // SAFETY: the hook takes no arguments; exported functions it calls use the scope.
    let slots = unsafe { hook() };
    let result = if slots.is_null() {
        if rt.is_pending() {
            Err(rt.raised())
        } else {
            repr_text(rt, name).and_then(|shown| {
                let message = format!(
                    "module export hook for module {shown} failed without setting an exception"
                );
                Err(rt.raise(Exc::SystemError, ErrArg::Text(message.into())))
            })
        }
    } else if rt.is_pending() {
        repr_text(rt, name).and_then(|shown| {
            let message =
                format!("module export hook for module {shown} raised unreported exception");
            Err(raise_from_cause(rt, &message))
        })
    } else {
        // SAFETY: `slots` is the hook's slot array; `spec_op` is a live reference.
        let created = unsafe { module::from_slots(rt, slots.cast(), spec_op, abi, image_base) };
        // SAFETY: a result of an exported function inside the scope.
        unsafe { mirror::from_result(rt, created) }
    };
    // SAFETY: `spec_op` is the reference `new_ref` returned.
    unsafe { refcnt::decref(spec_op) };
    drop(scope);
    result
}

/// `_PyImport_CreateModuleFromInitfunc` (CPython's `create_builtin` with an explicit init
/// function): the module `initfunc` creates for `spec`, without a file.
///
/// A single-phase module with `m_size == -1` is created once and copied on later imports; the
/// result is in `sys.modules` (single-phase) or still to be executed (multi-phase).
pub(crate) fn create_from_initfunc(
    vm: &mut VmThread,
    initfunc: InitHook,
    spec: Value,
    name: Value,
) -> PyResult<Value> {
    let Some(name_text) = text(name) else {
        return Err(vm.rt.raise(Exc::TypeError, "module name must be a string"));
    };
    crate::init(vm)?;
    if !vm::interpreters::is_main(vm) {
        if known_single_phase(&name_text, None) {
            return Err(vm::interpreters::refuse_module(&mut vm.rt, &name_text));
        }
    } else if let Some(module) = reload_cached(vm, name, &name_text, None)? {
        return Ok(module);
    }
    run_init(vm, initfunc, spec, name, &name_text, None, false, None)
}

/// The file an extension module was loaded from: `spec.origin`, its text and the ABI its suffix
/// promises.
struct Origin<'a> {
    /// `spec.origin`, set as the single-phase module's `__file__`.
    path: Value,
    /// Its text, the key of the single-phase cache.
    text: &'a str,
    /// What the file's suffix promises, checked against a multi-phase `Py_mod_abi` slot.
    abi: FileAbi,
}

/// What an init function returned once its result passed CPython's checks.
enum Initialized {
    /// A multi-phase definition (`PyModuleDef_Init`'s result), still to be turned into a
    /// module.
    Definition(*mut PyModuleDef),
    /// A single-phase module and its definition.
    Module(Value, *mut PyModuleDef),
}

/// `_PyImport_RunModInitFunc`: calls an init function under the package context and checks
/// its result.
fn call_init(
    vm: &mut VmThread,
    hook: InitHook,
    name_text: &str,
    non_ascii: bool,
) -> PyResult<Initialized> {
    let previous = PACKAGE_CONTEXT.with(|context| context.replace(Some(name_text.to_owned())));
    let scope = CallScope::enter(&mut vm.rt);
    // SAFETY: the hook takes no arguments; exported functions it calls use the scope.
    let result = unsafe { hook() };
    PACKAGE_CONTEXT.with(|context| context.replace(previous));
    let rt = &mut vm.rt;
    if result.is_null() {
        drop(scope);
        if rt.is_pending() {
            return Err(rt.raised());
        }
        let message = format!("initialization of {name_text} failed without raising an exception");
        return Err(rt.raise(Exc::SystemError, ErrArg::Text(message.into())));
    }
    if rt.is_pending() {
        // CPython does not release the result here either.
        drop(scope);
        let message = format!("initialization of {name_text} raised unreported exception");
        return Err(raise_from_cause(rt, &message));
    }
    // SAFETY: a non-null object returned by the init hook.
    let ob_type = unsafe { (*result).ob_type };
    if ob_type.is_null() {
        drop(scope);
        let message = format!("init function of {name_text} returned uninitialized object");
        return Err(rt.raise(Exc::SystemError, ErrArg::Text(message.into())));
    }
    if ob_type == (&raw mut module::PyModuleDef_Type).cast() {
        drop(scope);
        return Ok(Initialized::Definition(result.cast()));
    }
    if non_ascii {
        // SAFETY: the init hook returned a new reference.
        unsafe { refcnt::decref(result) };
        drop(scope);
        let message = format!("initialization of {name_text} did not return PyModuleDef");
        return Err(rt.raise(Exc::SystemError, ErrArg::Text(message.into())));
    }
    // SAFETY: `result` is a live object.
    let def = unsafe { module::PyModule_GetDef(result) };
    // SAFETY: the init hook returned a new reference, consumed here.
    let module_value = unsafe { mirror::steal(rt, result) };
    drop(scope);
    let module_value = module_value?;
    if Gc::<Module>::downcast(module_value).is_none() {
        let message = format!("initialization of {name_text} did not return an extension module");
        return Err(rt.raise(Exc::SystemError, ErrArg::Text(message.into())));
    }
    if def.is_null() {
        rt.clear_exception();
        let message =
            format!("initialization of {name_text} did not return a valid extension module");
        return Err(rt.raise(Exc::SystemError, ErrArg::Text(message.into())));
    }
    Ok(Initialized::Module(module_value, def))
}

/// `PyModule_FromDefAndSpec` for a multi-phase definition an init function returned (`abi`:
/// what the file's suffix promises).
fn create_from_definition(
    rt: &mut Rt,
    def: *mut PyModuleDef,
    spec: Value,
    abi: FileAbi,
    image_base: Option<usize>,
) -> PyResult<Value> {
    // SAFETY: the C API is initialized.
    let spec_op = unsafe { mirror::new_ref(rt, spec) };
    if spec_op.is_null() {
        return Err(rt.raised());
    }
    let scope = CallScope::enter(rt);
    // SAFETY: `def` is a PyModuleDef (its type says so); `spec_op` is live.
    let created = unsafe {
        module::from_def_and_spec(rt, def, spec_op, PYTHON_API_VERSION, abi, image_base)
    };
    // SAFETY: a result of an exported function inside the scope.
    let module_value = unsafe { mirror::from_result(rt, created) };
    // SAFETY: `spec_op` is the reference `new_ref` returned.
    unsafe { refcnt::decref(spec_op) };
    drop(scope);
    module_value
}

/// `_PyImport_FixupExtensionObject` for a single-phase module: `__file__` (failure ignored)
/// and, for `m_size == -1`, the dict copy later imports reuse. The process remembers the module
/// as single-phase ([`SINGLE_PHASE`]).
fn fix_up_single_phase(
    rt: &mut Rt,
    module_value: Value,
    def: *mut PyModuleDef,
    name_text: &str,
    origin: Option<(Value, &str)>,
) -> PyResult<()> {
    if let Some((path, _)) = origin
        && set_attr(rt, module_value, "__file__", path).is_err()
    {
        rt.clear_exception();
    }
    let path_text = origin.map(|(_, text)| text);
    SINGLE_PHASE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push((path_text.map(str::to_owned), name_text.to_owned()));
    // SAFETY: `def` is the module's definition, which the extension keeps alive.
    if unsafe { (*def).m_size } == -1 {
        let module_object = Gc::<Module>::downcast(module_value)
            .ok_or_else(|| rt.raise(Exc::SystemError, "single-phase module"))?;
        let copy = dict::copy(rt, vm::module::namespace(module_object))?;
        // SAFETY: the C API is initialized; this runs on the interpreter thread.
        let root = unsafe { crate::add_root(copy) };
        EXTENSIONS.with(|cache| {
            let mut cache = cache.borrow_mut();
            cache.retain(|entry| entry.path.as_deref() != path_text || entry.name != name_text);
            cache.push(CachedCopy {
                path: path_text.map(str::to_owned),
                name: name_text.to_owned(),
                root,
                def,
            });
        });
    }
    Ok(())
}

/// `import_run_extension`: calls an init function and turns its result into a module
/// (multi-phase: created from the definition; single-phase: fixed up, cached and put into
/// `sys.modules`). In a subinterpreter the init function runs in the main interpreter
/// ([`run_init_in_main`]).
#[expect(
    clippy::too_many_arguments,
    reason = "mirrors CPython's import_run_extension with the snapshotted image base"
)]
fn run_init(
    vm: &mut VmThread,
    hook: InitHook,
    spec: Value,
    name: Value,
    name_text: &str,
    origin: Option<Origin<'_>>,
    non_ascii: bool,
    image_base: Option<usize>,
) -> PyResult<Value> {
    let abi = origin.as_ref().map_or(FileAbi::Own, |origin| origin.abi);
    if !vm::interpreters::is_main(vm) {
        let path_text = origin.as_ref().map(|origin| origin.text);
        return run_init_in_main(
            vm, hook, spec, name_text, path_text, non_ascii, abi, image_base,
        );
    }
    match call_init(vm, hook, name_text, non_ascii)? {
        Initialized::Definition(def) => {
            create_from_definition(&mut vm.rt, def, spec, abi, image_base)
        }
        Initialized::Module(module_value, def) => {
            if let Some(base) = image_base {
                crate::binding::mark_image_used(base);
            }
            let origin = origin.as_ref().map(|origin| (origin.path, origin.text));
            fix_up_single_phase(&mut vm.rt, module_value, def, name_text, origin)?;
            publish(vm, name, module_value)?;
            // SAFETY: `def` is the module's definition (checked non-null); the C API is
            // initialized.
            unsafe { module::record_single_phase(&mut vm.rt, module_value, def) }?;
            Ok(module_value)
        }
    }
}

/// What the init function of a module a subinterpreter imports did in the main interpreter.
enum InMain {
    /// It returned this multi-phase definition (an exposed address).
    Definition(usize),
    /// It made a single-phase module (fixed up and cached in the main interpreter).
    SinglePhase,
    /// It failed; the exception was reported as unraisable in the main interpreter.
    Failed,
}

/// CPython's `import_run_extension` from a subinterpreter (ADR 0113 §5): the init function runs
/// with the main interpreter active, the subinterpreter refuses a single-phase result and
/// creates a multi-phase module itself.
#[expect(
    clippy::too_many_arguments,
    reason = "mirrors CPython's import_run_extension with the snapshotted image base"
)]
fn run_init_in_main(
    vm: &mut VmThread,
    hook: InitHook,
    spec: Value,
    name_text: &str,
    path_text: Option<&str>,
    non_ascii: bool,
    abi: FileAbi,
    image_base: Option<usize>,
) -> PyResult<Value> {
    let name_owned = name_text.to_owned();
    let path_owned = path_text.map(str::to_owned);
    let entered = vm::interpreters::enter_main(vm, move |main| {
        init_in_main(main, hook, &name_owned, path_owned.as_deref(), non_ascii)
    });
    match entered {
        Ok(InMain::Definition(def)) => {
            let def = core::ptr::with_exposed_provenance_mut::<PyModuleDef>(def);
            create_from_definition(&mut vm.rt, def, spec, abi, image_base)
        }
        Ok(InMain::SinglePhase) => Err(vm::interpreters::refuse_module(&mut vm.rt, name_text)),
        Ok(InMain::Failed) => Err(vm.rt.raise(
            Exc::ImportError,
            "failed to import from subinterpreter due to exception",
        )),
        Err(error) => {
            let message = format!("cannot run the init function of {name_text}: {error:?}");
            Err(vm.rt.raise(Exc::ImportError, ErrArg::Text(message.into())))
        }
    }
}

/// The main-interpreter half of [`run_init_in_main`].
fn init_in_main(
    vm: &mut VmThread,
    hook: InitHook,
    name_text: &str,
    path_text: Option<&str>,
    non_ascii: bool,
) -> InMain {
    let outcome = crate::init(vm).and_then(|()| call_init(vm, hook, name_text, non_ascii));
    let outcome = match outcome {
        Ok(Initialized::Definition(def)) => Ok(InMain::Definition(def.expose_provenance())),
        Ok(Initialized::Module(module_value, def)) => {
            let path = match path_text {
                Some(text) => string::from_str(&mut vm.rt, text).map(|path| Some((path, text))),
                None => Ok(None),
            };
            path.and_then(|origin| {
                fix_up_single_phase(&mut vm.rt, module_value, def, name_text, origin)
            })
            .map(|()| InMain::SinglePhase)
        }
        Err(raised) => Err(raised),
    };
    outcome.unwrap_or_else(|_| {
        vm.rt.report_pending_unraisable(
            Value::NONE,
            "Exception while importing from subinterpreter",
        );
        InMain::Failed
    })
}

/// Whether the process loaded `name` from `path` as a single-phase module, which no
/// subinterpreter may load (CPython's extensions cache lookup before the init function runs).
fn known_single_phase(name_text: &str, path_text: Option<&str>) -> bool {
    SINGLE_PHASE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .any(|(path, name)| path.as_deref() == path_text && name == name_text)
}

/// `sys.modules[name] = module`.
fn publish(vm: &mut VmThread, name: Value, module_value: Value) -> PyResult<()> {
    let modules = vm.modules();
    let Some(table) = Gc::<dict::Dict>::downcast(modules) else {
        return Err(vm.rt.raise(Exc::RuntimeError, "unable to get sys.modules"));
    };
    dict::setitem(&mut vm.rt, table, name, module_value)
}

/// `get_encoded_name`: the hook suffix of the last component of `name` (ASCII as is, else
/// punycode with `-` replaced by `_`) and whether it was non-ASCII.
fn encoded_name(name: &str) -> (String, bool) {
    let last = name.rsplit('.').next().unwrap_or(name);
    if last.is_ascii() {
        return (last.to_owned(), false);
    }
    (punycode(last).replace('-', "_"), true)
}

/// RFC 3492 Punycode, as CPython's `punycode` codec writes it (basic code points, `-` when
/// there are any, then the encoded insertions).
fn punycode(text: &str) -> String {
    const BASE: u64 = 36;
    let points: Vec<u64> = text.chars().map(|c| u64::from(u32::from(c))).collect();
    let mut output: String = text.chars().filter(char::is_ascii).collect();
    let basic = output.len() as u64;
    let mut handled = basic;
    if basic > 0 {
        output.push('-');
    }
    let (mut n, mut delta, mut bias) = (128_u64, 0_u64, 72_u64);
    let total = points.len() as u64;
    while handled < total {
        let Some(next) = points.iter().copied().filter(|&point| point >= n).min() else {
            break;
        };
        delta += (next - n) * (handled + 1);
        n = next;
        for &point in &points {
            if point < n {
                delta += 1;
            }
            if point == n {
                let mut q = delta;
                let mut k = BASE;
                loop {
                    let t = if k <= bias {
                        1
                    } else if k >= bias + 26 {
                        26
                    } else {
                        k - bias
                    };
                    if q < t {
                        break;
                    }
                    output.push(punycode_digit(t + (q - t) % (BASE - t)));
                    q = (q - t) / (BASE - t);
                    k += BASE;
                }
                output.push(punycode_digit(q));
                bias = punycode_adapt(delta, handled + 1, handled == basic);
                delta = 0;
                handled += 1;
            }
        }
        delta += 1;
        n += 1;
    }
    output
}

/// The Punycode bias adaptation (RFC 3492 §6.1).
const fn punycode_adapt(delta: u64, points: u64, first: bool) -> u64 {
    let mut delta = if first { delta / 700 } else { delta / 2 };
    delta += delta / points;
    let mut k = 0;
    while delta > 455 {
        delta /= 35;
        k += 36;
    }
    k + 36 * delta / (delta + 38)
}

/// The Punycode digit for `value` (`a`-`z`, then `0`-`9`).
fn punycode_digit(value: u64) -> char {
    let value = u8::try_from(value).unwrap_or(0);
    if value < 26 {
        char::from(b'a' + value)
    } else {
        char::from(b'0' + (value - 26))
    }
}

/// The text of a `str` value.
fn text(value: Value) -> Option<String> {
    Gc::<string::Str>::downcast(value).map(|text| text.to_string())
}

/// `repr(value)` as text.
fn repr_text(rt: &mut Rt, value: Value) -> PyResult<String> {
    let shown = repr::repr(rt, value)?;
    Ok(text(shown).unwrap_or_default())
}

/// `getattr(object, key)` with an interned key.
fn get_attr(rt: &mut Rt, object: Value, key: &'static str) -> PyResult<Value> {
    let key = intern::intern_static(rt, key)?;
    attribute::getattr(rt, object, key)
}

/// `setattr(object, key, value)` with an interned key.
fn set_attr(rt: &mut Rt, object: Value, key: &'static str, value: Value) -> PyResult<()> {
    let key = intern::intern_static(rt, key)?;
    attribute::setattr(rt, object, key, value)
}

/// Raises `ImportError(message, name=name, path=path)` (`PyErr_SetImportError`).
fn import_error(rt: &mut Rt, message: &str, name: Value, path: Value) -> Raised {
    let built = (|| -> PyResult<Value> {
        let message = string::from_str(rt, message)?;
        let class = rt.ty(Exc::ImportError.builtin());
        let exception = exceptions::materialize(rt, class, ErrArg::Value(message))?;
        set_attr(rt, exception, "name", name)?;
        set_attr(rt, exception, "path", path)?;
        Ok(exception)
    })();
    match built {
        Ok(exception) => rt.raise_value(exception),
        Err(raised) => raised,
    }
}

/// `_PyErr_FormatFromCause(SystemError, message)`: a `SystemError` whose `__cause__` (and
/// `__context__`) is the pending exception.
fn raise_from_cause(rt: &mut Rt, message: &str) -> Raised {
    let cause = rt.take_exception();
    let built = (|| -> PyResult<Value> {
        let message = string::from_str(rt, message)?;
        let class = rt.ty(Exc::SystemError.builtin());
        let exception = exceptions::materialize(rt, class, ErrArg::Value(message))?;
        for field in [Name::Cause, Name::Context] {
            if let Some(result) = exceptions::set_chain_field(rt, exception, field, cause) {
                result?;
            }
        }
        Ok(exception)
    })();
    match built {
        Ok(exception) => rt.raise_value(exception),
        Err(raised) => raised,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hook_names_match_cpython_punycode() {
        // Expected values: `name.encode("punycode")` on CPython 3.15.2.
        assert_eq!(encoded_name("pkg.spam"), ("spam".to_owned(), false));
        assert_eq!(encoded_name("é"), ("9ca".to_owned(), true));
        assert_eq!(encoded_name("pkg.aé-b"), ("a_b_bma".to_owned(), true));
        assert_eq!(encoded_name("ünïcödé"), ("ncd_dma1a7bzb".to_owned(), true));
        assert_eq!(encoded_name("Привет"), ("r0a2bjk3bp".to_owned(), true));
        assert_eq!(
            encoded_name("日本語モジュール"),
            ("yck6dky8f0671bo4bc84j".to_owned(), true)
        );
    }

    #[test]
    fn own_and_stable_suffixes_load() {
        assert_eq!(EXTENSION_SUFFIXES[0], EXT_SUFFIX);
        assert_eq!(&EXTENSION_SUFFIXES[1..], STABLE_SUFFIXES);
        assert_eq!(STABLE_SUFFIXES[0], format!(".abi3-{MULTIARCH}.so"));
        assert_eq!(STABLE_SUFFIXES[2], format!(".abi3t-{MULTIARCH}.so"));
        assert_eq!(STABLE_SUFFIXES[3], ".abi3t.so");
        assert!(is_loadable(&format!("/x/spam{EXT_SUFFIX}")));
        assert!(file_abi(&format!("/x/spam{EXT_SUFFIX}")) == FileAbi::Own);
        for suffix in STABLE_SUFFIXES {
            assert!(is_loadable(&format!("/x/spam{suffix}")));
            assert!(file_abi(&format!("/x/spam{suffix}")) == FileAbi::Stable);
            assert!(!is_loadable(suffix));
        }
        assert!(!is_loadable(EXT_SUFFIX));
        assert!(!is_loadable("/x/spam.so"));
        for suffix in FOREIGN_SUFFIXES {
            assert!(!is_loadable(&format!("/x/spam{suffix}")));
        }
    }
}
