//! Native POSIX services for Python's unchanged `os`, `posixpath` and `genericpath`.

use std::borrow::Cow;
use std::ffi::{CStr, CString};

use abi::Value;
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Raised, Rt, TypeFlags, bytes, call, dict,
    int, intern, list, number, string, tuple,
};
use vm::VmThread;

mod descriptors;
mod directories;
pub(crate) mod fd;
mod filesystem;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(not(target_os = "emscripten"))]
mod metadata;
mod paths;
mod platform;
#[cfg(not(target_os = "emscripten"))]
mod process;
mod records;
#[cfg(not(target_os = "emscripten"))]
pub(super) mod spawn;
#[cfg(not(target_os = "emscripten"))]
mod terminal;
#[cfg(not(target_os = "emscripten"))]
mod vectored;

#[cfg(not(target_os = "emscripten"))]
pub use descriptors::ATFORK_STATE;
#[cfg(not(target_os = "emscripten"))]
pub(crate) use descriptors::after_fork_child;
#[cfg(not(target_os = "emscripten"))]
pub use descriptors::{capi_after_fork_child, capi_after_fork_parent, capi_before_fork};
pub use directories::{DIR_ENTRY, SCANDIR_ITERATOR};
pub use records::{
    STAT_RESULT, STATVFS_RESULT, TERMINAL_SIZE, TIMES_RESULT, UNAME_RESULT, WAITID_RESULT,
};
#[cfg(target_os = "linux")]
pub use spawn::SCHED_PARAM;

/// Creates the native `posix` module.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let module = crate::module::new(vm, "posix")?;
    let doc = string::from_str(
        &mut vm.rt,
        "This module provides access to operating system functionality that is\nstandardized by the C Standard and the POSIX standard (a thinly\ndisguised Unix interface).  Refer to the library manual and\ncorresponding Unix manual entries for more information on calls.",
    )?;
    crate::module::add(vm, module, "__doc__", doc)?;
    for &(name, number) in platform::CONSTANTS {
        let value = int::from_i64(&mut vm.rt, number)?;
        crate::module::add(vm, module, name, value)?;
    }
    let error = vm.rt.ty(BuiltinType::OSError).value(&vm.rt);
    crate::module::add(vm, module, "error", error)?;
    let environ = environment(&mut vm.rt)?;
    crate::module::add(vm, module, "environ", environ)?;
    for method in METHODS {
        crate::module::native(&mut vm.rt, module, method)?;
    }
    descriptors::install(vm, module)?;
    records::install(vm, module)?;
    filesystem::install(vm, module)?;
    directories::install(vm, module)?;
    #[cfg(not(target_os = "emscripten"))]
    spawn::install(vm, module)?;
    #[cfg(not(target_os = "emscripten"))]
    process::install(vm, module)?;
    #[cfg(not(target_os = "emscripten"))]
    vectored::install(vm, module)?;
    #[cfg(not(target_os = "emscripten"))]
    metadata::install(vm, module)?;
    #[cfg(not(target_os = "emscripten"))]
    terminal::install(vm, module)?;
    paths::install(vm, module)?;
    #[cfg(target_os = "linux")]
    linux::install(vm, module)?;
    let features = list::from_slice(&mut vm.rt, &[])?;
    let items = Gc::<list::List>::exact(features).expect("list");
    for &name in platform::HAVE_FUNCTIONS {
        let value = string::from_str(&mut vm.rt, name)?;
        list::append(&mut vm.rt, items, value)?;
    }
    crate::module::add(vm, module, "_have_functions", features)?;
    Ok(module)
}

fn audit(rt: &mut Rt, event: &str, args: &[Value]) -> PyResult<()> {
    // SAFETY: native POSIX entry points receive their current VmThread runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    crate::sys::audit(vm, event, args)
}

const fn boolean(value: bool) -> Value {
    Value::from_bool(value)
}

fn index_i64(rt: &mut Rt, value: Value, target: &str) -> PyResult<i64> {
    let value = number::index(rt, value)?;
    int::to_i64(value).ok_or_else(|| {
        rt.raise(
            Exc::OverflowError,
            format!("Python int too large to convert to {target}"),
        )
    })
}

fn integer(rt: &mut Rt, value: Value) -> PyResult<i64> {
    index_i64(rt, value, "C long")
}

fn fd(rt: &mut Rt, value: Value) -> PyResult<libc::c_int> {
    let value = index_i64(rt, value, "C int")?;
    libc::c_int::try_from(value).map_err(|_| {
        rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C int",
        )
    })
}

fn path_descriptor(rt: &mut Rt, value: Value) -> PyResult<libc::c_int> {
    if rt.is_exact(value, BuiltinType::Bool) {
        // SAFETY: native functions receive the runtime of their current VmThread.
        let vm = unsafe { VmThread::from_rt(rt) };
        let category = vm.rt.ty(BuiltinType::RuntimeWarning).value(&vm.rt);
        vm.warn(category, "bool is used as a file descriptor", 1)?;
    }
    let value = number::index(rt, value)?;
    let number = int::to_i64(value);
    if let Some(number) = number.and_then(|number| libc::c_int::try_from(number).ok()) {
        return Ok(number);
    }
    let negative = number.map_or_else(
        || int::to_big(value).sign() == num_bigint::Sign::Minus,
        |number| number < 0,
    );
    Err(rt.raise(
        Exc::OverflowError,
        if negative {
            "fd is less than minimum"
        } else {
            "fd is greater than maximum"
        },
    ))
}

fn dir_fd(rt: &mut Rt, value: Value) -> PyResult<libc::c_int> {
    if value.is_none() || value.is_missing() {
        Ok(libc::AT_FDCWD)
    } else if has_index(rt, value) {
        path_descriptor(rt, value)
    } else {
        Err(rt.raise(
            Exc::TypeError,
            format!(
                "argument should be integer or None, not {}",
                rt.type_name(value)
            ),
        ))
    }
}

/// True for an int or an object with `__index__`; false for an omitted argument.
fn has_index(rt: &Rt, value: Value) -> bool {
    value.is_int_or_bool()
        || (!value.is_missing() && rt.type_of(value).slot(objects::Slot::Index).is_some())
}

const fn default(value: Value, otherwise: Value) -> Value {
    if value.is_missing() { otherwise } else { value }
}

fn bind<const N: usize>(
    rt: &mut Rt,
    name: &str,
    args: &[Value],
    names: Value,
    parameters: [&str; N],
    required: usize,
    max_positional: usize,
) -> PyResult<[Value; N]> {
    let keywords = Gc::<tuple::Tuple>::downcast(names);
    let count = keywords.map_or(0, tuple::len);
    let positional = args.len() - count;
    // Argument Clinic checks the total count before the positional one.
    if args.len() > N {
        let plural = if N == 1 { "" } else { "s" };
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{name}() takes at most {N} argument{plural} ({} given)",
                args.len()
            ),
        ));
    }
    if max_positional == 0 && positional != 0 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("{name}() takes no positional arguments"),
        ));
    }
    if positional > max_positional {
        let quantity = if required == max_positional {
            "exactly"
        } else {
            "at most"
        };
        let plural = if max_positional == 1 { "" } else { "s" };
        return Err(rt.raise(Exc::TypeError, format!(
            "{name}() takes {quantity} {max_positional} positional argument{plural} ({positional} given)")));
    }
    #[expect(
        clippy::needless_range_loop,
        reason = "preserve indexed bounds checks and short-circuit evaluation order"
    )]
    for index in positional..required {
        let present = keywords.is_some_and(|keywords| {
            (0..count).any(|position| {
                crate::module::name_is(tuple::item(keywords, position), parameters[index])
            })
        });
        if !present {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "{name}() missing required argument '{}' (pos {})",
                    parameters[index],
                    index + 1
                ),
            ));
        }
    }
    let mut values = Value::padded::<N>(&args[..positional]);
    for index in 0..count {
        let key = tuple::item(keywords.expect("keyword tuple"), index);
        let Some(slot) = parameters
            .iter()
            .position(|p| crate::module::name_is(key, p))
        else {
            let key = Gc::<string::Str>::downcast(key).expect("keyword str");
            return Err(rt.raise(
                Exc::TypeError,
                format!("{name}() got an unexpected keyword argument '{}'", *key),
            ));
        };
        if !values[slot].is_missing() {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "argument for {name}() given by name ('{}') and position ({})",
                    parameters[slot],
                    slot + 1
                ),
            ));
        }
        values[slot] = args[positional + index];
    }
    for index in 0..required {
        if values[index].is_missing() {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "{name}() missing required argument '{}' (pos {})",
                    parameters[index],
                    index + 1
                ),
            ));
        }
    }
    Ok(values)
}

fn os_error(rt: &mut Rt, errno: i32, filename: Value, filename2: Value) -> Raised {
    // SAFETY: strerror returns a valid NUL-terminated static thread-local message.
    let message = unsafe { CStr::from_ptr(libc::strerror(errno)) }.to_string_lossy();
    let text = match string::from_str(rt, &message) {
        Ok(value) => value,
        Err(error) => return error,
    };
    let number = match int::from_i64(rt, i64::from(errno)) {
        Ok(value) => value,
        Err(error) => return error,
    };
    let arguments = [number, text, filename, Value::NONE, filename2];
    let count = if !filename2.is_none() {
        5
    } else if !filename.is_none() {
        3
    } else {
        2
    };
    let class = rt.ty(BuiltinType::OSError).value(rt);
    match call::call(rt, class, &arguments[..count], Value::NONE) {
        Ok(exception) => rt.raise_value(exception),
        Err(error) => error,
    }
}

fn last_error(rt: &mut Rt, filename: Value, filename2: Value) -> Raised {
    let errno = std::io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EIO);
    os_error(rt, errno, filename, filename2)
}

fn status(rt: &mut Rt, result: libc::c_int, filename: Value, filename2: Value) -> PyResult<Value> {
    if result == -1 {
        Err(last_error(rt, filename, filename2))
    } else {
        Ok(Value::NONE)
    }
}

/// True for `str` and `bytes` paths; false for an omitted argument.
fn is_path(rt: &Rt, value: Value) -> bool {
    !value.is_missing() && rt.has_type_flags(value, TypeFlags::STR_SUBCLASS)
        || Gc::<bytes::Bytes>::downcast(value).is_some()
}

fn fspath_method(rt: &mut Rt, value: Value) -> PyResult<Option<Value>> {
    objects::slots::lookup_special(rt, value, objects::Name::Fspath)
}

fn fspath_value(rt: &mut Rt, value: Value) -> PyResult<Value> {
    if is_path(rt, value) {
        return Ok(value);
    }
    let Some(method) = fspath_method(rt, value)?.filter(|method| !method.is_none()) else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "expected str, bytes or os.PathLike object, not {}",
                rt.type_name(value)
            ),
        ));
    };
    call_fspath(rt, value, method)
}

fn call_fspath(rt: &mut Rt, value: Value, method: Value) -> PyResult<Value> {
    let result = call::call(rt, method, &[], Value::NONE)?;
    if rt.has_type_flags(result, TypeFlags::STR_SUBCLASS)
        || Gc::<bytes::Bytes>::downcast(result).is_some()
    {
        Ok(result)
    } else {
        Err(rt.raise(
            Exc::TypeError,
            format!(
                "expected {}.__fspath__() to return str or bytes, not {}",
                rt.type_name(value),
                rt.type_name(result)
            ),
        ))
    }
}

fn fspath(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [value] = bind(rt, "fspath", args, names, ["path"], 1, 1)?;
    fspath_value(rt, value)
}

struct Path {
    value: Value,
    c: CString,
    bytes: bool,
}

enum PathOrFd {
    Path(Path),
    Descriptor(i32, Value),
}

fn path_or_fd(rt: &mut Rt, value: Value, function: &str) -> PyResult<PathOrFd> {
    if !is_path(rt, value) && has_index(rt, value) {
        Ok(PathOrFd::Descriptor(path_descriptor(rt, value)?, value))
    } else {
        path(rt, value, function, PathKind::Descriptor).map(PathOrFd::Path)
    }
}

#[derive(Clone, Copy)]
enum PathKind {
    Plain,
    Descriptor,
    Directory,
}

fn path(rt: &mut Rt, value: Value, function: &str, kind: PathKind) -> PyResult<Path> {
    path_named(rt, value, function, "path", kind)
}

fn path_named(
    rt: &mut Rt,
    value: Value,
    function: &str,
    argument: &str,
    kind: PathKind,
) -> PyResult<Path> {
    let value = if is_path(rt, value) {
        value
    } else if let Some(method) = fspath_method(rt, value)?.filter(|method| !method.is_none()) {
        call_fspath(rt, value, method)?
    } else {
        let accepted = match kind {
            PathKind::Plain => "string, bytes or os.PathLike",
            PathKind::Descriptor => "string, bytes, os.PathLike or integer",
            PathKind::Directory => "string, bytes, os.PathLike, integer or None",
        };
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{function}: {argument} should be {accepted}, not {}",
                rt.type_name(value)
            ),
        ));
    };
    let is_bytes = Gc::<bytes::Bytes>::downcast(value).is_some();
    let data = if let Some(text) = Gc::<string::Str>::downcast(value) {
        let errors = intern::intern_static(rt, "surrogateescape")?;
        string::encode(rt, text, Value::MISSING, errors)?
    } else {
        bytes::as_vec(value).expect("bytes path")
    };
    let c = CString::new(data).map_err(|_| {
        rt.raise(
            Exc::ValueError,
            if is_bytes {
                "embedded null byte"
            } else {
                "embedded null character"
            },
        )
    })?;
    Ok(Path {
        value,
        c,
        bytes: is_bytes,
    })
}

fn decode_path(rt: &mut Rt, data: &[u8]) -> PyResult<Value> {
    let errors = intern::intern_static(rt, "surrogateescape")?;
    bytes::decode(rt, data, Value::MISSING, errors)
}

fn path_output(rt: &mut Rt, data: &[u8], source: &Path) -> PyResult<Value> {
    if source.bytes {
        bytes::from_bytes(rt, data)
    } else {
        decode_path(rt, data)
    }
}

/// Resolves `raw` against this interpreter's private cwd when one is set, `directory` is
/// `AT_FDCWD`, and `raw` is a non-empty relative path (ADR 0207). Paths relative to an
/// explicit `dir_fd` stay relative to that fd, and empty paths stay empty so the kernel still
/// reports `ENOENT`.
pub(super) fn resolve_at<'a>(rt: &mut Rt, raw: &'a CStr, directory: libc::c_int) -> Cow<'a, CStr> {
    if directory != libc::AT_FDCWD {
        return Cow::Borrowed(raw);
    }
    let raw_bytes = raw.to_bytes();
    if raw_bytes.is_empty() || raw_bytes[0] == b'/' {
        return Cow::Borrowed(raw);
    }
    // SAFETY: native POSIX entry points receive the executing interpreter's runtime.
    let Some(cwd) = unsafe { VmThread::from_rt(rt) }.private_cwd() else {
        return Cow::Borrowed(raw);
    };
    let cwd_bytes = bytes::as_bytes(&cwd);
    let mut joined = Vec::with_capacity(cwd_bytes.len() + 1 + raw_bytes.len());
    joined.extend_from_slice(cwd_bytes);
    if cwd_bytes != b"/" {
        joined.push(b'/');
    }
    joined.extend_from_slice(raw_bytes);
    Cow::Owned(CString::new(joined).expect("valid POSIX path bytes"))
}

/// Resolves an owned `CString` against this interpreter's private cwd if set (ADR 0207).
pub(crate) fn resolve_path_cstring(rt: &mut Rt, raw: CString) -> CString {
    match resolve_at(rt, &raw, libc::AT_FDCWD) {
        Cow::Borrowed(_) => raw,
        Cow::Owned(resolved) => resolved,
    }
}

/// This interpreter's private cwd as a `CString`, or `None` when using the process cwd.
pub(crate) fn private_cwd_cstring(rt: &mut Rt) -> Option<CString> {
    // SAFETY: native POSIX entry points receive the executing interpreter's runtime.
    let cwd = unsafe { VmThread::from_rt(rt) }.private_cwd()?;
    Some(CString::new(bytes::as_bytes(&cwd)).expect("valid private cwd"))
}

/// This interpreter's private environment as `KEY=VALUE` `CString`s, or `None` when using the
/// process environment (ADR 0207).
pub(crate) fn private_env_cstrings(rt: &mut Rt) -> Option<Vec<CString>> {
    // SAFETY: native POSIX entry points receive the executing interpreter's runtime.
    let env = unsafe { VmThread::from_rt(rt) }.private_env()?;
    let mut out = Vec::new();
    let mut cursor = 0;
    while let Some((key, value)) = dict::next_item(env, &mut cursor) {
        if let (Some(k), Some(v)) = (
            Gc::<bytes::Bytes>::downcast(key),
            Gc::<bytes::Bytes>::downcast(value),
        ) {
            let kb = bytes::as_bytes(&k);
            let vb = bytes::as_bytes(&v);
            let mut entry = Vec::with_capacity(kb.len() + 1 + vb.len());
            entry.extend_from_slice(kb);
            entry.push(b'=');
            entry.extend_from_slice(vb);
            if let Ok(cstring) = CString::new(entry) {
                out.push(cstring);
            }
        }
    }
    Some(out)
}

/// Looks up `name` in this interpreter's private environment (`None` if private env is unset
/// or the key is absent).
#[cfg(not(target_os = "emscripten"))]
pub(super) fn private_env_lookup(rt: &mut Rt, name: &[u8]) -> PyResult<Option<Vec<u8>>> {
    // SAFETY: native POSIX entry points receive the executing interpreter's runtime.
    let Some(env) = unsafe { VmThread::from_rt(rt) }.private_env() else {
        return Ok(None);
    };
    let key = bytes::from_bytes(rt, name)?;
    let Some(value) = dict::lookup(rt, env, key)? else {
        return Ok(None);
    };
    Ok(Gc::<bytes::Bytes>::downcast(value).map(|b| bytes::as_bytes(&b).to_vec()))
}

/// Copies a `dict` of `bytes -> bytes` into a fresh `dict`.
fn copy_bytes_dict(rt: &mut Rt, source: Gc<dict::Dict>) -> PyResult<Value> {
    let copy = dict::new(rt)?;
    let target = Gc::<dict::Dict>::exact(copy).expect("dict");
    let mut cursor = 0;
    while let Some((key, value)) = dict::next_item(source, &mut cursor) {
        dict::setitem(rt, target, key, value)?;
    }
    Ok(copy)
}

/// Copies the host process's current environment (`std::env::vars_os()`) into a `dict` of
/// `bytes -> bytes`.
fn process_environment(rt: &mut Rt) -> PyResult<Value> {
    use std::os::unix::ffi::OsStrExt;
    let value = dict::new(rt)?;
    let mapping = Gc::<dict::Dict>::exact(value).expect("dict");
    for (key, content) in std::env::vars_os() {
        let key = bytes::from_bytes(rt, key.as_bytes())?;
        let content = bytes::from_bytes(rt, content.as_bytes())?;
        dict::setitem(rt, mapping, key, content)?;
    }
    Ok(value)
}

fn environment(rt: &mut Rt) -> PyResult<Value> {
    // SAFETY: native POSIX entry points receive the executing interpreter's runtime.
    if let Some(env) = unsafe { VmThread::from_rt(rt) }.private_env() {
        return copy_bytes_dict(rt, env);
    }
    process_environment(rt)
}

fn create_environ(rt: &mut Rt, _: Value) -> PyResult<Value> {
    environment(rt)
}

fn environment_bytes(rt: &mut Rt, value: &Path) -> PyResult<Value> {
    if value.bytes {
        Ok(value.value)
    } else {
        bytes::from_bytes(rt, value.c.as_bytes())
    }
}

fn putenv(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let name = fspath_value(rt, args[0])?;
    let name = path(rt, name, "putenv", PathKind::Plain)?;
    let value = fspath_value(rt, args[1])?;
    let value = path(rt, value, "putenv", PathKind::Plain)?;
    if name.c.as_bytes().contains(&b'=') {
        return Err(rt.raise(Exc::ValueError, "illegal environment variable name"));
    }
    let encoded_name = environment_bytes(rt, &name)?;
    let encoded_value = environment_bytes(rt, &value)?;
    audit(rt, "os.putenv", &[encoded_name, encoded_value])?;
    // SAFETY: native POSIX entry points receive the executing interpreter's runtime.
    if let Some(env) = unsafe { VmThread::from_rt(rt) }.private_env() {
        dict::setitem(rt, env, encoded_name, encoded_value)?;
        return Ok(Value::NONE);
    }
    // SAFETY: both C strings are NUL-terminated and setenv copies their bytes.
    let result = unsafe { libc::setenv(name.c.as_ptr(), value.c.as_ptr(), 1) };
    status(rt, result, Value::NONE, Value::NONE)
}

fn unsetenv(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let value = fspath_value(rt, value)?;
    let name = path(rt, value, "unsetenv", PathKind::Plain)?;
    let encoded_name = environment_bytes(rt, &name)?;
    audit(rt, "os.unsetenv", &[encoded_name])?;
    // SAFETY: native POSIX entry points receive the executing interpreter's runtime.
    if let Some(env) = unsafe { VmThread::from_rt(rt) }.private_env() {
        let _ = dict::delitem_if(rt, env, encoded_name, |_, _| true)?;
        return Ok(Value::NONE);
    }
    // SAFETY: name remains a NUL-terminated string after the audit hook returns.
    let result = unsafe { libc::unsetenv(name.c.as_ptr()) };
    status(rt, result, Value::NONE, Value::NONE)
}

/// Validates a `str -> str` mapping for `_x2.private_os_state(environ=...)` and builds a
/// `dict` of filesystem-encoded `bytes -> bytes`.
fn build_private_env(rt: &mut Rt, mapping: Value) -> PyResult<Value> {
    let getitem = intern::intern_static(rt, "__getitem__")?;
    if objects::attribute::getattr_opt(rt, mapping, getitem)?.is_none() {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "private_os_state: environ must be a mapping or None, not {}",
                rt.type_name(mapping)
            ),
        ));
    }
    let keys_attr = intern::intern_static(rt, "keys")?;
    let keys_method = objects::attribute::getattr(rt, mapping, keys_attr)?;
    let keys_iter = call::call(rt, keys_method, &[], Value::NONE)?;
    let keys_tuple = objects::typeops::sequence_tuple(rt, keys_iter)?;
    let keys = Gc::<tuple::Tuple>::downcast(keys_tuple).expect("keys tuple");
    let errors = intern::intern_static(rt, "surrogateescape")?;
    let out = dict::new(rt)?;
    let target = Gc::<dict::Dict>::exact(out).expect("dict");
    for index in 0..tuple::len(keys) {
        let key_obj = tuple::item(keys, index);
        let value_obj = objects::container::getitem(rt, mapping, key_obj)?;
        let Some(key_str) = Gc::<string::Str>::downcast(key_obj) else {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "private_os_state: environ keys must be str, not {}",
                    rt.type_name(key_obj)
                ),
            ));
        };
        let Some(value_str) = Gc::<string::Str>::downcast(value_obj) else {
            return Err(rt.raise(
                Exc::TypeError,
                format!(
                    "private_os_state: environ values must be str, not {}",
                    rt.type_name(value_obj)
                ),
            ));
        };
        let key_bytes = string::encode(rt, key_str, Value::MISSING, errors)?;
        if key_bytes.contains(&0) {
            return Err(rt.raise(Exc::ValueError, "embedded null character"));
        }
        if key_bytes.is_empty() || key_bytes.contains(&b'=') {
            return Err(rt.raise(Exc::ValueError, "illegal environment variable name"));
        }
        let value_bytes = string::encode(rt, value_str, Value::MISSING, errors)?;
        if value_bytes.contains(&0) {
            return Err(rt.raise(Exc::ValueError, "embedded null character"));
        }
        let k = bytes::from_bytes(rt, &key_bytes)?;
        let v = bytes::from_bytes(rt, &value_bytes)?;
        dict::setitem(rt, target, k, v)?;
    }
    Ok(out)
}

/// `_x2.private_os_state(*, cwd=None, environ=None)` (ADR 0207): installs (or resets) this
/// subinterpreter's private working directory and environment without mutating process libc
/// state.
pub(crate) fn set_private_os_state(
    vm: &mut VmThread,
    cwd_arg: Value,
    environ_arg: Value,
) -> PyResult<()> {
    if vm::interpreters::is_main(vm) {
        return Err(vm
            .rt
            .raise(Exc::RuntimeError, "private_os_state() is only supported in subinterpreters"));
    }
    let cwd_bytes = if cwd_arg.is_missing() || cwd_arg.is_none() {
        filesystem::process_cwd(&mut vm.rt)?
    } else {
        let parsed = path(&mut vm.rt, cwd_arg, "private_os_state", PathKind::Plain)?;
        let resolved = resolve_at(&mut vm.rt, &parsed.c, libc::AT_FDCWD).into_owned();
        filesystem::validate_directory(&mut vm.rt, &resolved, parsed.value)?
    };
    let env_value = if environ_arg.is_missing() || environ_arg.is_none() {
        process_environment(&mut vm.rt)?
    } else {
        build_private_env(&mut vm.rt, environ_arg)?
    };
    let cwd_value = bytes::from_bytes(&mut vm.rt, &cwd_bytes)?;
    vm.set_private_cwd(cwd_value);
    vm.set_private_env(env_value);
    // If `posix` is already imported in this interpreter, update `posix.environ` in place so
    // `os.environ` and `os.environb` (whose `_data` is `posix.environ`) immediately reflect it.
    let env_dict = Gc::<dict::Dict>::exact(env_value).expect("dict");
    if let Some(modules) = Gc::<dict::Dict>::exact(vm.modules()) {
        let posix_name = intern::intern_static(&mut vm.rt, "posix")?;
        if let Some(posix_mod) = dict::lookup(&mut vm.rt, modules, posix_name)? {
            let env_attr = intern::intern_static(&mut vm.rt, "environ")?;
            if let Some(posix_env) =
                objects::attribute::getattr_opt(&mut vm.rt, posix_mod, env_attr)?
                && let Some(posix_dict) = Gc::<dict::Dict>::exact(posix_env)
            {
                dict::clear(&mut vm.rt, posix_dict);
                let mut cursor = 0;
                while let Some((key, value)) = dict::next_item(env_dict, &mut cursor) {
                    dict::setitem(&mut vm.rt, posix_dict, key, value)?;
                }
            }
        }
    }
    // Drop non-absolute keys from `sys.path_importer_cache` so relative `sys.path` entries
    // re-resolve against the new private cwd.
    let sys = vm.sys_module();
    if !sys.is_none() && !sys.is_unbound() {
        let cache_attr = intern::intern_static(&mut vm.rt, "path_importer_cache")?;
        if let Some(cache) = objects::attribute::getattr_opt(&mut vm.rt, sys, cache_attr)?
            && let Some(cache_dict) = Gc::<dict::Dict>::exact(cache)
        {
            let mut relative_keys = Vec::new();
            let mut cursor = 0;
            while let Some((key, _)) = dict::next_item(cache_dict, &mut cursor) {
                if let Some(text) = Gc::<string::Str>::downcast(key) {
                    let s = text.to_string();
                    if !s.starts_with('/') {
                        relative_keys.push(key);
                    }
                }
            }
            for key in relative_keys {
                let _ = dict::delitem_if(&mut vm.rt, cache_dict, key, |_, _| true)?;
            }
        }
    }
    Ok(())
}

static METHODS: &[MethodDef] = &[
    MethodDef::method("fspath", NativeFn::Keywords(fspath)),
    MethodDef::method("_create_environ", NativeFn::NoArgs(create_environ)),
    MethodDef::method(
        "putenv",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: putenv,
        },
    ),
    MethodDef::method("unsetenv", NativeFn::OneArg(unsetenv)),
];
