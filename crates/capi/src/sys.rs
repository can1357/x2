//! The `sys` API (CPython 3.15.2 `Python/sysmodule.c`, `Include/sysmodule.h`,
//! `Include/audit.h`, `Include/cpython/audit.h`).
//!
//! The `sys` namespace is the dict of the interpreter's canonical `sys` module
//! (`VmThread::sys_module`), as CPython's `interp->sysdict`. C audit hooks run before the
//! interpreter's Python hooks: the first `PySys_AddAuditHook` chains a runner in front of the
//! installed audit machinery (`VmThread::set_audit_hook`).

#![expect(non_snake_case, reason = "CPython C API names")]

use core::ffi::{CStr, VaList, c_char, c_int, c_void};
use core::ptr::null_mut;
use std::ffi::CString;

use abi::Value;
use objects::dict::{self, Dict};
use objects::string::{self, Str};
use objects::{Exc, Gc, PyResult, Rt, call, intern, list, tuple};
use vm::VmThread;
use vm::module::Module;

use crate::ffi::PyObject;
use crate::module::{c_bytes, text_value};
use crate::pins::PinKey;
use crate::{CallScope, mirror, refcnt};

use crate::buildvalue::Py_VaBuildValue;
use crate::unicode::PyUnicode_FromWideChar;

/// `Py_AuditHookFunction`.
pub type AuditHookFn = unsafe extern "C" fn(*const c_char, *mut PyObject, *mut c_void) -> c_int;

/// The `sys` namespace (`interp->sysdict`), if the interpreter has a `sys` module.
pub fn sys_dict(vm: &VmThread) -> Option<Gc<Dict>> {
    Gc::<Module>::downcast(vm.sys_module()).map(vm::module::namespace)
}

/// `sys.<name>` or `RuntimeError` (`PySys_GetAttrString` semantics).
pub fn get_required(vm: &mut VmThread, name: &str) -> PyResult<Value> {
    let Some(namespace) = sys_dict(vm) else {
        return Err(vm.rt.raise(Exc::RuntimeError, "no sys module"));
    };
    let key = string::from_str(&mut vm.rt, name)?;
    match dict::lookup(&mut vm.rt, namespace, key)? {
        Some(value) => Ok(value),
        None => Err(vm.rt.raise(Exc::RuntimeError, format!("lost sys.{name}"))),
    }
}

/// A stable pin key for a `sys` attribute name (FNV-1a of its bytes).
fn name_key(name: &[u8]) -> PinKey {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in name {
        hash = (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
    }
    PinKey::Hash(hash.cast_signed())
}

/// `PySys_GetObject`: `sys.<name>` (borrowed) or NULL; never raises (a lookup error is
/// reported as unraisable) and keeps a pending exception.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySys_GetObject(name: *const c_char) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let Some(namespace) = sys_dict(vm) else {
        return null_mut();
    };
    let saved = vm.rt.is_pending().then(|| vm.rt.take_exception());
    let found = (|| -> PyResult<Option<Value>> {
        // SAFETY: NUL-terminated name.
        let key = unsafe { text_value(&mut vm.rt, name) }?;
        dict::lookup(&mut vm.rt, namespace, key)
    })();
    let result = match found {
        Ok(Some(value)) => {
            let sys = vm.sys_module();
            // SAFETY: after init; the sys module lives for the interpreter, so its bound mirror
            // and the pin on it keep the result alive.
            unsafe {
                let owner = mirror::new_ref(&mut vm.rt, sys);
                if owner.is_null() {
                    vm.rt.clear_exception();
                    null_mut()
                } else {
                    let pinned =
                        mirror::borrow_in(&mut vm.rt, owner, name_key(c_bytes(name)), value);
                    refcnt::decref(owner);
                    pinned
                }
            }
        }
        Ok(None) => null_mut(),
        Err(_) => {
            vm.rt
                .report_pending_unraisable(Value::NONE, "Exception ignored in PySys_GetObject()");
            null_mut()
        }
    };
    if vm.rt.is_pending() {
        vm.rt
            .report_pending_unraisable(Value::NONE, "Exception ignored in PySys_GetObject()");
    }
    if let Some(exception) = saved {
        let _ = vm.rt.raise_value(exception);
    }
    result
}

/// `PySys_SetObject`: `sys.<name> = v` (borrowed); NULL `v` deletes it; 0 or -1.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySys_SetObject(name: *const c_char, v: *mut PyObject) -> c_int {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let result = (|| -> PyResult<()> {
        let Some(namespace) = sys_dict(vm) else {
            return Err(vm.rt.raise(Exc::RuntimeError, "no sys module"));
        };
        // SAFETY: NUL-terminated name.
        let key = unsafe { text_value(&mut vm.rt, name) }?;
        if v.is_null() {
            if dict::contains(&mut vm.rt, namespace, key)? {
                dict::delitem(&mut vm.rt, namespace, key)?;
            }
            return Ok(());
        }
        let key = match Gc::<Str>::downcast(key) {
            Some(text) => intern::intern(&mut vm.rt, text)?,
            None => key,
        };
        // SAFETY: a valid object.
        let value = unsafe { mirror::value(&mut vm.rt, v) }?;
        dict::setitem(&mut vm.rt, namespace, key, value)
    })();
    mirror::ret_int(result)
}

/// The value of a `sys` attribute name object (`TypeError` unless it is a str).
unsafe fn attr_name(vm: &mut VmThread, name: *mut PyObject) -> PyResult<Value> {
    // SAFETY: a valid object (caller contract).
    let value = unsafe { mirror::value(&mut vm.rt, name) }?;
    if Gc::<Str>::downcast(value).is_none() {
        let shown = vm.rt.type_name(value).to_string();
        return Err(vm.rt.raise(
            Exc::TypeError,
            format!("attribute name must be string, not '{shown}'"),
        ));
    }
    Ok(value)
}

/// `sys.<key>` or `RuntimeError("lost sys.<key>")`.
fn get_attr_value(vm: &mut VmThread, key: Value) -> PyResult<Value> {
    let Some(namespace) = sys_dict(vm) else {
        return Err(vm.rt.raise(Exc::RuntimeError, "no sys module"));
    };
    if let Some(value) = dict::lookup(&mut vm.rt, namespace, key)? {
        Ok(value)
    } else {
        let shown = Gc::<Str>::downcast(key).map_or_default(|text| text.to_string());
        Err(vm.rt.raise(Exc::RuntimeError, format!("lost sys.{shown}")))
    }
}

/// `PySys_GetAttr`: `sys.<name>` (new reference); `RuntimeError` when missing.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySys_GetAttr(name: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    // SAFETY: a valid object.
    let result = unsafe { attr_name(vm, name) }.and_then(|key| get_attr_value(vm, key));
    // SAFETY: after init.
    unsafe { mirror::ret(&mut vm.rt, result) }
}

/// `PySys_GetAttrString`: as `PySys_GetAttr` with a UTF-8 name.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySys_GetAttrString(name: *const c_char) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let result = if sys_dict(vm).is_none() {
        Err(vm.rt.raise(Exc::RuntimeError, "no sys module"))
    } else {
        // SAFETY: NUL-terminated name.
        unsafe { text_value(&mut vm.rt, name) }.and_then(|key| get_attr_value(vm, key))
    };
    // SAFETY: after init.
    unsafe { mirror::ret(&mut vm.rt, result) }
}

/// Stores `sys.<key>` (new reference) or NULL in `*value`; 1 found, 0 missing, -1 error.
unsafe fn optional(vm: &mut VmThread, key: PyResult<Value>, value: *mut *mut PyObject) -> c_int {
    // SAFETY: `value` is writable (caller contract).
    unsafe { *value = null_mut() };
    let Some(namespace) = sys_dict(vm) else {
        return if key.is_err() { -1 } else { 0 };
    };
    let found = key.and_then(|key| dict::lookup(&mut vm.rt, namespace, key));
    match found {
        Ok(Some(found)) => {
            // SAFETY: after init.
            let op = unsafe { mirror::new_ref(&mut vm.rt, found) };
            if op.is_null() {
                return -1;
            }
            // SAFETY: as above.
            unsafe { *value = op };
            1
        }
        Ok(None) => 0,
        Err(_) => -1,
    }
}

/// `PySys_GetOptionalAttr`: `sys.<name>` into `*value` (new reference); 1, 0 or -1.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySys_GetOptionalAttr(
    name: *mut PyObject,
    value: *mut *mut PyObject,
) -> c_int {
    // SAFETY: exported-function contract; valid name; writable `value`.
    unsafe {
        let vm = crate::vm();
        let key = attr_name(vm, name);
        if key.is_err() {
            *value = null_mut();
            return -1;
        }
        optional(vm, key, value)
    }
}

/// `PySys_GetOptionalAttrString`: as `PySys_GetOptionalAttr` with a UTF-8 name.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySys_GetOptionalAttrString(
    name: *const c_char,
    value: *mut *mut PyObject,
) -> c_int {
    // SAFETY: exported-function contract; NUL-terminated name; writable `value`.
    unsafe {
        let vm = crate::vm();
        if sys_dict(vm).is_none() {
            *value = null_mut();
            return 0;
        }
        let key = text_value(&mut vm.rt, name);
        optional(vm, key, value)
    }
}

/// `PySys_GetXOptions`: `sys._xoptions` (borrowed; created when missing).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySys_GetXOptions() -> *mut PyObject {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let result = (|| -> PyResult<Value> {
        let Some(namespace) = sys_dict(vm) else {
            return Err(vm.rt.raise(Exc::RuntimeError, "no sys module"));
        };
        let key = intern::intern_static(&mut vm.rt, "_xoptions")?;
        if let Some(options) = dict::lookup(&mut vm.rt, namespace, key)?
            && Gc::<Dict>::downcast(options).is_some()
        {
            return Ok(options);
        }
        let options = dict::new(&mut vm.rt)?;
        dict::setitem(&mut vm.rt, namespace, key, options)?;
        Ok(options)
    })();
    match result {
        Ok(options) => {
            // SAFETY: after init; sys keeps the dict alive, so its bound mirror stays.
            let op = unsafe { mirror::new_ref(&mut vm.rt, options) };
            if !op.is_null() {
                // SAFETY: borrowed result.
                unsafe { refcnt::decref(op) };
            }
            op
        }
        Err(_) => null_mut(),
    }
}

// ---------------------------------------------------------------------------------------------
// Writing to sys.stdout / sys.stderr.

/// The C-level stream of a `sys` stream name.
#[derive(Clone, Copy)]
enum Stream {
    Stdout,
    Stderr,
}

impl Stream {
    const fn name(self) -> &'static str {
        match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
        }
    }

    const fn fd(self) -> c_int {
        match self {
            Self::Stdout => 1,
            Self::Stderr => 2,
        }
    }

    /// `fputs(text, fp)` (unbuffered here).
    fn fputs(self, text: &[u8]) {
        let mut rest = text;
        while !rest.is_empty() {
            // SAFETY: writes from a live buffer to a standard descriptor.
            let written = unsafe { libc::write(self.fd(), rest.as_ptr().cast(), rest.len()) };
            let Ok(written) = usize::try_from(written) else {
                return;
            };
            if written == 0 {
                return;
            }
            rest = &rest[written..];
        }
    }
}

/// `sys_pyfile_write_unicode`: `file.write(text)`.
fn write_text(vm: &mut VmThread, file: PyResult<Value>, text: Value) -> PyResult<()> {
    let file = file?;
    let write = intern::intern_static(&mut vm.rt, "write")?;
    let method = objects::attribute::getattr(&mut vm.rt, file, write)?;
    call::call(&mut vm.rt, method, &[text], Value::NONE)?;
    Ok(())
}

/// `sys_pyfile_write`: `file.write(str(bytes))` with CPython's UTF-8 decoding.
fn write_bytes(vm: &mut VmThread, file: PyResult<Value>, bytes: &[u8]) -> PyResult<()> {
    let text = if let Ok(text) = core::str::from_utf8(bytes) {
        string::from_str(&mut vm.rt, text)?
    } else {
        let owned = CString::new(bytes).unwrap_or_default();
        // SAFETY: NUL-terminated; the decoder raises CPython's UnicodeDecodeError.
        unsafe { text_value(&mut vm.rt, owned.as_ptr()) }?
    };
    write_text(vm, file, text)
}

/// `sys_write`: printf-formats at most 1000 bytes into `sys.<stream>`, falling back to the C
/// stream; never raises and keeps a pending exception.
unsafe fn sys_write(stream: Stream, format: *const c_char, args: VaList<'_>) {
    let mut buffer: [c_char; 1001] = [0; 1001];
    // SAFETY: a buffer of the given size; `format` and `args` come from the C caller.
    let written =
        unsafe { crate::format::PyOS_vsnprintf(buffer.as_mut_ptr(), buffer.len(), format, args) };
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let saved = vm.rt.is_pending().then(|| vm.rt.take_exception());
    // SAFETY: PyOS_vsnprintf NUL-terminates.
    let text = unsafe { CStr::from_ptr(buffer.as_ptr()) }.to_bytes();
    let file = get_required(vm, stream.name());
    if file.is_err() {
        vm.rt.clear_exception();
    }
    if write_bytes(vm, file, text).is_err() {
        vm.rt.clear_exception();
        stream.fputs(text);
    }
    if written < 0 || usize::try_from(written).is_ok_and(|written| written >= buffer.len()) {
        let truncated = b"... truncated";
        if write_bytes(vm, file, truncated).is_err() {
            vm.rt.clear_exception();
            stream.fputs(truncated);
        }
    }
    if let Some(exception) = saved {
        let _ = vm.rt.raise_value(exception);
    }
}

/// `sys_format`: `PyUnicode_FromFormatV` into `sys.<stream>`, falling back to the C stream;
/// never raises and keeps a pending exception.
unsafe fn sys_format(stream: Stream, format: *const c_char, args: VaList<'_>) {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let saved = vm.rt.is_pending().then(|| vm.rt.take_exception());
    // SAFETY: `format` and `args` come from the C caller.
    match unsafe { crate::format::format_v(&mut vm.rt, format, args) } {
        Ok(message) => {
            let file = get_required(vm, stream.name());
            if write_text(vm, file, message).is_err() {
                vm.rt.clear_exception();
                if let Some(text) = Gc::<Str>::downcast(message) {
                    stream.fputs(text.to_string().as_bytes());
                }
            }
        }
        Err(_) => vm.rt.clear_exception(),
    }
    if let Some(exception) = saved {
        let _ = vm.rt.raise_value(exception);
    }
}

/// `PySys_WriteStdout`: printf-style write to `sys.stdout` (at most 1000 bytes).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySys_WriteStdout(format: *const c_char, args: ...) {
    // SAFETY: forwarded C contract.
    unsafe { sys_write(Stream::Stdout, format, args) }
}

/// `PySys_WriteStderr`: printf-style write to `sys.stderr` (at most 1000 bytes).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySys_WriteStderr(format: *const c_char, args: ...) {
    // SAFETY: forwarded C contract.
    unsafe { sys_write(Stream::Stderr, format, args) }
}

/// `PySys_FormatStdout`: `PyUnicode_FromFormat`-style write to `sys.stdout`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySys_FormatStdout(format: *const c_char, args: ...) {
    // SAFETY: forwarded C contract.
    unsafe { sys_format(Stream::Stdout, format, args) }
}

/// `PySys_FormatStderr`: `PyUnicode_FromFormat`-style write to `sys.stderr`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySys_FormatStderr(format: *const c_char, args: ...) {
    // SAFETY: forwarded C contract.
    unsafe { sys_format(Stream::Stderr, format, args) }
}

// ---------------------------------------------------------------------------------------------
// Audit hooks.

/// Runs the C audit hooks, then the audit machinery installed before them.
fn run_audit_hooks(vm: &mut VmThread, event: &str, args: &[Value]) -> PyResult<()> {
    let (hooks, previous) = {
        // SAFETY: installed only by PySys_AddAuditHook after init, on the interpreter thread.
        let state = unsafe { crate::state() };
        (
            state.modules.audit_hooks.clone(),
            state.modules.previous_audit,
        )
    };
    if !hooks.is_empty() {
        let event_c = CString::new(event).unwrap_or_default();
        let payload = tuple::from_slice(&mut vm.rt, args)?;
        // SAFETY: after init.
        let payload_op = unsafe { mirror::try_new_ref(&mut vm.rt, payload) }?;
        let mut failed = false;
        for (hook, data) in hooks {
            let status = {
                let _scope = CallScope::enter(&mut vm.rt);
                // SAFETY: the registered hook with its own data pointer.
                unsafe { hook(event_c.as_ptr(), payload_op, data as *mut c_void) }
            };
            if status < 0 {
                failed = true;
                break;
            }
        }
        // SAFETY: our reference.
        unsafe { refcnt::decref(payload_op) };
        if failed {
            if !vm.rt.is_pending() {
                let _ = vm
                    .rt
                    .raise(Exc::SystemError, "error return without exception set");
            }
            return Err(vm.rt.raised());
        }
    }
    match previous {
        Some(previous) => previous(vm, event, args),
        None => Ok(()),
    }
}

/// Raises an audit event with argument values; the caller's pending exception is kept on
/// success.
fn audit_values(vm: &mut VmThread, event: *const c_char, args: &[Value]) -> c_int {
    // SAFETY: NUL-terminated event name (C API contract).
    let event = String::from_utf8_lossy(unsafe { c_bytes(event) }).into_owned();
    let saved = vm.rt.is_pending().then(|| vm.rt.take_exception());
    match vm.audit(&event, args) {
        Ok(()) => {
            if let Some(exception) = saved {
                let _ = vm.rt.raise_value(exception);
            }
            0
        }
        Err(_) => -1,
    }
}

/// `PySys_Audit`: raises audit event `event` with arguments built by `Py_BuildValue(argFormat,
/// ...)` (a non-tuple result becomes a 1-tuple); 0, or -1 when a hook raised.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySys_Audit(
    event: *const c_char,
    argFormat: *const c_char,
    args: ...
) -> c_int {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let saved = vm.rt.is_pending().then(|| vm.rt.take_exception());
    // SAFETY: NUL-terminated format or null.
    let values = if argFormat.is_null() || unsafe { *argFormat } == 0 {
        Ok(Vec::new())
    } else {
        // SAFETY: the C caller's format and arguments.
        let built = unsafe { Py_VaBuildValue(argFormat, args) };
        // SAFETY: re-derived after the exported call; a new reference or null.
        let vm = unsafe { crate::vm() };
        // SAFETY: as above.
        unsafe { mirror::from_result(&mut vm.rt, built) }.map(|value| {
            match Gc::<tuple::Tuple>::downcast(value) {
                Some(items) => (0..tuple::len(items))
                    .map(|index| tuple::item(items, index))
                    .collect(),
                None => vec![value],
            }
        })
    };
    // SAFETY: as above.
    let vm = unsafe { crate::vm() };
    let status = match values {
        Ok(values) => audit_values(vm, event, &values),
        Err(_) => -1,
    };
    if status == 0
        && let Some(exception) = saved
    {
        let _ = vm.rt.raise_value(exception);
    }
    status
}

/// `PySys_AuditTuple`: raises audit event `event` with the items of `args` (NULL: none);
/// `TypeError` for a non-tuple.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySys_AuditTuple(event: *const c_char, args: *mut PyObject) -> c_int {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    if args.is_null() {
        return audit_values(vm, event, &[]);
    }
    // SAFETY: a valid object.
    let Ok(value) = (unsafe { mirror::value(&mut vm.rt, args) }) else {
        return -1;
    };
    let Some(items) = Gc::<tuple::Tuple>::downcast(value) else {
        let shown = vm.rt.type_name(value).to_string();
        let _ = vm
            .rt
            .raise(Exc::TypeError, format!("args must be tuple, got {shown}"));
        return -1;
    };
    let values: Vec<Value> = (0..tuple::len(items))
        .map(|index| tuple::item(items, index))
        .collect();
    audit_values(vm, event, &values)
}

/// `PySys_AddAuditHook`: adds a C audit hook (after raising `sys.addaudithook`, whose
/// `RuntimeError` silently refuses the hook); 0 or -1.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySys_AddAuditHook(
    hook: Option<AuditHookFn>,
    userData: *mut c_void,
) -> c_int {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    if vm.audit("sys.addaudithook", &[]).is_err() {
        if vm.rt.catch(Exc::RuntimeError) {
            return 0;
        }
        return -1;
    }
    let Some(hook) = hook else {
        return 0;
    };
    let previous = vm.audit_hook();
    // SAFETY: after init, on the interpreter thread.
    let state = unsafe { crate::state() };
    state.modules.audit_hooks.push((hook, userData as usize));
    if !state.modules.audit_installed {
        state.modules.audit_installed = true;
        state.modules.previous_audit = previous;
        vm.set_audit_hook(Some(run_audit_hooks));
    }
    vm.mark_audit_callbacks();
    0
}

// ---------------------------------------------------------------------------------------------
// Embedding-era setters kept by the 3.15 headers (deprecated) and the stable ABI.

/// A str value of a NUL-terminated wide string.
unsafe fn wide_value(rt: &mut Rt, text: *const libc::wchar_t) -> PyResult<Value> {
    // SAFETY: NUL-terminated wide string (caller contract).
    let op = unsafe { PyUnicode_FromWideChar(text, -1) };
    // SAFETY: a new reference or null.
    unsafe { mirror::from_result(rt, op) }
}

/// The wide string `text` as Rust text (lone surrogates replaced).
unsafe fn wide_text(text: *const libc::wchar_t) -> String {
    let mut out = String::new();
    let mut cursor = text;
    // SAFETY: NUL-terminated wide string (caller contract).
    while unsafe { *cursor } != 0 {
        // SAFETY: as above.
        let unit = unsafe { *cursor };
        out.push(
            u32::try_from(unit)
                .ok()
                .and_then(char::from_u32)
                .unwrap_or('\u{fffd}'),
        );
        cursor = cursor.wrapping_add(1);
    }
    out
}

/// `_PyPathConfig_ComputeSysPath0` for `PySys_SetArgvEx`: the directory of the script
/// (symlinks resolved), the working directory for `-m`, empty for `-c`.
fn sys_path0(arg0: &str) -> String {
    match arg0 {
        "-c" => String::new(),
        "-m" => std::env::current_dir().map_or_default(|dir| dir.to_string_lossy().into_owned()),
        _ => {
            let mut path = std::path::PathBuf::from(arg0);
            while let Ok(target) = std::fs::read_link(&path) {
                path = match path.parent() {
                    Some(parent) if target.is_relative() => parent.join(target),
                    _ => target,
                };
            }
            let full = std::fs::canonicalize(&path).unwrap_or(path);
            full.parent()
                .map_or_default(|dir| dir.to_string_lossy().into_owned())
        }
    }
}

/// `PySys_SetArgvEx`: sets `sys.argv` from wide strings (`['']` when empty) and, with
/// `updatepath`, prepends the script directory to `sys.path` (deprecated).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySys_SetArgvEx(
    argc: c_int,
    argv: *mut *mut libc::wchar_t,
    updatepath: c_int,
) {
    // SAFETY: exported-function contract; `argv` holds `argc` NUL-terminated wide strings.
    let vm = unsafe { crate::vm() };
    let count = usize::try_from(argc).unwrap_or(0);
    let result = (|| -> PyResult<()> {
        let mut items = Vec::with_capacity(count.max(1));
        let mut first = String::new();
        if count == 0 || argv.is_null() {
            items.push(string::from_str(&mut vm.rt, "")?);
        } else {
            for index in 0..count {
                // SAFETY: `index < argc`.
                let entry = unsafe { *argv.add(index) };
                if index == 0 {
                    // SAFETY: NUL-terminated.
                    first = unsafe { wide_text(entry) };
                }
                // SAFETY: as above.
                items.push(unsafe { wide_value(&mut vm.rt, entry) }?);
            }
        }
        let Some(namespace) = sys_dict(vm) else {
            return Err(vm.rt.raise(Exc::RuntimeError, "no sys module"));
        };
        let argv_list = list::from_slice(&mut vm.rt, &items)?;
        let key = intern::intern_static(&mut vm.rt, "argv")?;
        dict::setitem(&mut vm.rt, namespace, key, argv_list)?;
        if updatepath != 0 {
            let path0 = string::from_str(&mut vm.rt, &sys_path0(&first))?;
            let key = intern::intern_static(&mut vm.rt, "path")?;
            if let Some(path) =
                dict::lookup(&mut vm.rt, namespace, key)?.and_then(Gc::<list::List>::downcast)
            {
                list::insert(&mut vm.rt, path, 0, path0)?;
            }
        }
        Ok(())
    })();
    if result.is_err() {
        crate::fatal("PySys_SetArgvEx: can't assign sys.argv");
    }
}

/// `PySys_SetArgv`: `PySys_SetArgvEx(argc, argv, !isolated)` (deprecated).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySys_SetArgv(argc: c_int, argv: *mut *mut libc::wchar_t) {
    // SAFETY: exported-function contract.
    let isolated = vm::program::flags(unsafe { crate::vm() }).isolated;
    // SAFETY: forwarded contract.
    unsafe { PySys_SetArgvEx(argc, argv, c_int::from(!isolated)) }
}

/// `PySys_SetPath`: `sys.path` from a `:`-separated wide string (stable ABI).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySys_SetPath(path: *const libc::wchar_t) {
    // SAFETY: exported-function contract; NUL-terminated wide string.
    let vm = unsafe { crate::vm() };
    // SAFETY: as above.
    let text = unsafe { wide_text(path) };
    let result = (|| -> PyResult<()> {
        let mut items = Vec::new();
        for entry in text.split(':') {
            items.push(string::from_str(&mut vm.rt, entry)?);
        }
        let value = list::from_slice(&mut vm.rt, &items)?;
        let Some(namespace) = sys_dict(vm) else {
            return Err(vm.rt.raise(Exc::RuntimeError, "no sys module"));
        };
        let key = intern::intern_static(&mut vm.rt, "path")?;
        dict::setitem(&mut vm.rt, namespace, key, value)
    })();
    if result.is_err() {
        crate::fatal("PySys_SetPath: can't assign sys.path");
    }
}

// ---------------------------------------------------------------------------------------------
// Warning and -X options (removed from the 3.13 API, kept in the stable ABI).

/// `get_warnoptions`: `sys.warnoptions`, replaced by a new empty list when missing or not a
/// list.
fn warn_options(vm: &mut VmThread) -> PyResult<Gc<list::List>> {
    let Some(namespace) = sys_dict(vm) else {
        return Err(vm.rt.raise(Exc::RuntimeError, "no sys module"));
    };
    let key = intern::intern_static(&mut vm.rt, "warnoptions")?;
    if let Some(options) =
        dict::lookup(&mut vm.rt, namespace, key)?.and_then(Gc::<list::List>::downcast)
    {
        return Ok(options);
    }
    let options = list::from_slice(&mut vm.rt, &[])?;
    dict::setitem(&mut vm.rt, namespace, key, options)?;
    Gc::<list::List>::downcast(options).ok_or_else(|| {
        vm.rt
            .raise(Exc::SystemError, "list::from_slice made no list")
    })
}

/// `sys.warnoptions` when it is a list; errors are cleared (`PySys_GetOptionalAttr` + clear).
fn existing_warn_options(vm: &mut VmThread) -> Option<Gc<list::List>> {
    let namespace = sys_dict(vm)?;
    let found = intern::intern_static(&mut vm.rt, "warnoptions")
        .and_then(|key| dict::lookup(&mut vm.rt, namespace, key));
    let Ok(options) = found else {
        vm.rt.clear_exception();
        return None;
    };
    options.and_then(Gc::<list::List>::downcast)
}

/// `PySys_ResetWarnOptions`: empties `sys.warnoptions` (when it is a list); never raises.
#[unsafe(no_mangle)]
pub extern "C" fn PySys_ResetWarnOptions() {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    if let Some(options) = existing_warn_options(vm) {
        let cleared = list::from_slice(&mut vm.rt, &[]).and_then(|empty| {
            list::set_slice(
                &mut vm.rt,
                options,
                Value::NONE,
                Value::NONE,
                Value::NONE,
                empty,
            )
        });
        if cleared.is_err() {
            vm.rt.clear_exception();
        }
    }
}

/// `PySys_AddWarnOptionUnicode`: appends `option` to `sys.warnoptions` (created when
/// missing); errors are cleared.
///
/// # Safety
/// `option` is a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySys_AddWarnOptionUnicode(option: *mut PyObject) {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    let result = (|| -> PyResult<()> {
        let options = warn_options(vm)?;
        // SAFETY: a valid object (caller contract).
        let value = unsafe { mirror::value(&mut vm.rt, option) }?;
        list::append(&mut vm.rt, options, value)
    })();
    if result.is_err() {
        vm.rt.clear_exception();
    }
}

/// `PySys_AddWarnOption`: `PySys_AddWarnOptionUnicode` of a wide string.
///
/// # Safety
/// `s` is a NUL-terminated wide string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySys_AddWarnOption(s: *const libc::wchar_t) {
    // SAFETY: NUL-terminated wide string (caller contract).
    let unicode = unsafe { PyUnicode_FromWideChar(s, -1) };
    if unicode.is_null() {
        return;
    }
    // SAFETY: a new reference, released after use.
    unsafe {
        PySys_AddWarnOptionUnicode(unicode);
        refcnt::decref(unicode);
    }
}

/// `PySys_HasWarnOptions`: 1 when `sys.warnoptions` is a non-empty list; never raises.
#[unsafe(no_mangle)]
pub extern "C" fn PySys_HasWarnOptions() -> c_int {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    c_int::from(existing_warn_options(vm).is_some_and(|options| list::len(options) > 0))
}

/// `_PySys_AddXOptionWithError`: `sys._xoptions[name] = value` for `name=value` (`True`
/// without `=`).
unsafe fn add_xoption(vm: &mut VmThread, s: *const libc::wchar_t) -> PyResult<()> {
    let Some(namespace) = sys_dict(vm) else {
        return Err(vm.rt.raise(Exc::RuntimeError, "no sys module"));
    };
    let key = intern::intern_static(&mut vm.rt, "_xoptions")?;
    let existing = dict::lookup(&mut vm.rt, namespace, key)?.and_then(Gc::<Dict>::downcast);
    let options = if let Some(options) = existing {
        options
    } else {
        let options = dict::new(&mut vm.rt)?;
        dict::setitem(&mut vm.rt, namespace, key, options)?;
        Gc::<Dict>::downcast(options)
            .ok_or_else(|| vm.rt.raise(Exc::SystemError, "dict::new made no dict"))?
    };
    let mut length = 0usize;
    // SAFETY: NUL-terminated wide string (caller contract).
    while unsafe { *s.add(length) } != 0 {
        length += 1;
    }
    // SAFETY: as above; `length` units precede the NUL.
    let units = unsafe { core::slice::from_raw_parts(s, length) };
    let wide = |rt: &mut Rt, part: &[libc::wchar_t]| -> PyResult<Value> {
        let size =
            crate::ffi::Py_ssize_t::try_from(part.len()).unwrap_or(crate::ffi::Py_ssize_t::MAX);
        // SAFETY: `part.len()` readable units.
        let op = unsafe { PyUnicode_FromWideChar(part.as_ptr(), size) };
        // SAFETY: a new reference or null.
        unsafe { mirror::from_result(rt, op) }
    };
    let (name, value) = match units
        .iter()
        .position(|&unit| unit == libc::wchar_t::from(b'='))
    {
        Some(split) => (
            wide(&mut vm.rt, &units[..split])?,
            wide(&mut vm.rt, &units[split + 1..])?,
        ),
        None => (wide(&mut vm.rt, units)?, Value::TRUE),
    };
    dict::setitem(&mut vm.rt, options, name, value)
}

/// `PySys_AddXOption`: adds a `-X` option to `sys._xoptions`; errors are cleared.
///
/// # Safety
/// `s` is a NUL-terminated wide string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PySys_AddXOption(s: *const libc::wchar_t) {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    // SAFETY: caller contract.
    if unsafe { add_xoption(vm, s) }.is_err() {
        vm.rt.clear_exception();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path0_follows_cpython_rules() {
        assert_eq!(sys_path0("-c"), "");
        assert_eq!(
            sys_path0("/tmp/w6_missing_dir/script.py"),
            "/tmp/w6_missing_dir"
        );
        assert!(matches!(name_key(b"maxsize"), PinKey::Hash(_)));
        assert_eq!(Stream::Stdout.name(), "stdout");
    }
}
