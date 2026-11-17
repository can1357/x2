//! `pwd`: the Unix password database (CPython's `Modules/pwdmodule.c`).

use core::ffi::{CStr, c_char, c_int};
use std::ffi::CString;

use abi::Value;
use objects::structseq::{self, StructSeqField, StructSeqSpec};
use objects::{
    Exc, Gc, MethodDef, NativeFn, PyResult, Raised, Rt, TypeFlags, bytes, intern, list, repr,
    string,
};
use vm::{TypeKey, VmThread};

use super::posixsubprocess::{id_converter, id_value, internal};

/// Registry identity of `pwd.struct_passwd`.
pub static STRUCT_PASSWD: TypeKey = TypeKey::new("pwd.struct_passwd");

const MODULE_DOC: &str = "This module provides access to the Unix password database.\nIt is available on all Unix versions.\n\nPassword database entries are reported as 7-tuples containing the following\nitems from the password database (see `<pwd.h>'), in order:\npw_name, pw_passwd, pw_uid, pw_gid, pw_gecos, pw_dir, pw_shell.\nThe uid and gid items are integers, all others are strings. An\nexception is raised if the entry asked for cannot be found.";

static FIELDS: &[StructSeqField] = &[
    StructSeqField::named("pw_name", Some("user name")),
    StructSeqField::named("pw_passwd", Some("password")),
    StructSeqField::named("pw_uid", Some("user id")),
    StructSeqField::named("pw_gid", Some("group id")),
    StructSeqField::named("pw_gecos", Some("real name")),
    StructSeqField::named("pw_dir", Some("home directory")),
    StructSeqField::named("pw_shell", Some("shell program")),
];

static METHODS: &[MethodDef] = &[
    MethodDef::method("getpwuid", NativeFn::OneArg(getpwuid)).with_doc(
        "getpwuid($module, uidobj, /)\n--\n\nReturn the password database entry for the given numeric user ID.\n\nSee `help(pwd)` for more on password database entries.",
    ),
    MethodDef::method("getpwnam", NativeFn::OneArg(getpwnam)).with_doc(
        "getpwnam($module, name, /)\n--\n\nReturn the password database entry for the given user name.\n\nSee `help(pwd)` for more on password database entries.",
    ),
    MethodDef::method("getpwall", NativeFn::NoArgs(getpwall)).with_doc(
        "getpwall($module, /)\n--\n\nReturn a list of all available password database entries, in arbitrary order.\n\nSee help(pwd) for more on password database entries.",
    ),
];

/// Creates `pwd`.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let module = crate::module::new(vm, "pwd")?;
    let doc = string::from_str(&mut vm.rt, MODULE_DOC)?;
    crate::module::add(vm, module, "__doc__", doc)?;
    let ty = if let Some(ty) = vm.registered_type(&STRUCT_PASSWD) {
        ty
    } else {
        let ty = structseq::new_type(
            &mut vm.rt,
            &StructSeqSpec {
                name: "struct_passwd",
                module: "pwd",
                doc: Some(
                    "pwd.struct_passwd: Results from getpw*() routines.\n\nThis object may be accessed either as a tuple of\n  (pw_name,pw_passwd,pw_uid,pw_gid,pw_gecos,pw_dir,pw_shell)\nor via the object attributes as named in the above tuple.",
                ),
                fields: FIELDS,
                n_in_sequence: FIELDS.len(),
                constructible: true,
            },
        )?;
        vm.register_type(&STRUCT_PASSWD, ty);
        ty
    };
    let value = ty.value(&vm.rt);
    crate::module::add(vm, module, "struct_passwd", value)?;
    for method in METHODS {
        crate::module::native(&mut vm.rt, module, method)?;
    }
    Ok(module)
}

/// A C string field decoded with the filesystem encoding, or `None` for a null pointer.
pub(crate) fn fs_string(rt: &mut Rt, value: *const c_char) -> PyResult<Value> {
    if value.is_null() {
        return Ok(Value::NONE);
    }
    // SAFETY: the database returned a NUL-terminated string valid until the next call.
    let data = unsafe { CStr::from_ptr(value) }.to_bytes();
    let errors = intern::intern_static(rt, "surrogateescape")?;
    bytes::decode(rt, data, Value::MISSING, errors)
}

/// A `str` argument encoded with the filesystem encoding (`PyUnicode_EncodeFSDefault`),
/// rejecting embedded NULs as `PyBytes_AsStringAndSize` does.
pub(crate) fn fs_name(rt: &mut Rt, name: Value) -> PyResult<CString> {
    let text = Gc::<string::Str>::downcast(name).ok_or_else(|| internal(rt, "name"))?;
    let errors = intern::intern_static(rt, "surrogateescape")?;
    let data = string::encode(rt, text, Value::MISSING, errors)?;
    CString::new(data).map_err(|_| rt.raise(Exc::ValueError, "embedded null byte"))
}

/// The buffer size `getpw*_r`/`getgr*_r` start with.
pub(crate) fn initial_buffer(name: c_int) -> usize {
    // SAFETY: sysconf only reads a configuration value.
    let size = unsafe { libc::sysconf(name) };
    usize::try_from(size)
        .ok()
        .filter(|&size| size > 0)
        .unwrap_or(1024)
}

/// Calls a reentrant `get*_r` lookup, growing its buffer on `ERANGE`, and builds the
/// result from the entry; `Ok(None)` when there is no such entry.
pub(crate) fn lookup<T>(
    rt: &mut Rt,
    size_name: c_int,
    mut call: impl FnMut(*mut T, *mut c_char, usize, *mut *mut T) -> c_int,
    build: fn(&mut Rt, &T) -> PyResult<Value>,
) -> PyResult<Option<Value>> {
    let mut size = initial_buffer(size_name);
    loop {
        let mut buffer = vec![0 as c_char; size];
        let mut entry = core::mem::MaybeUninit::<T>::uninit();
        let mut result: *mut T = core::ptr::null_mut();
        let status = call(
            entry.as_mut_ptr(),
            buffer.as_mut_ptr(),
            size,
            &raw mut result,
        );
        if status == libc::ERANGE {
            size = size.saturating_mul(2);
            continue;
        }
        if result.is_null() {
            if status == libc::ENOMEM {
                return Err(rt.raise(Exc::MemoryError, objects::ErrArg::Empty));
            }
            return Ok(None);
        }
        // SAFETY: a non-null result points at the initialised entry, whose strings live in
        // `buffer`, alive until the end of this iteration.
        return build(rt, unsafe { &*result }).map(Some);
    }
}

/// `pwd.struct_passwd` for one database entry.
fn entry(rt: &mut Rt, entry: &libc::passwd) -> PyResult<Value> {
    let mut values = [Value::NONE; 7];
    values[0] = fs_string(rt, entry.pw_name)?;
    values[1] = fs_string(rt, entry.pw_passwd)?;
    values[2] = id_value(rt, entry.pw_uid)?;
    values[3] = id_value(rt, entry.pw_gid)?;
    values[4] = fs_string(rt, entry.pw_gecos)?;
    values[5] = fs_string(rt, entry.pw_dir)?;
    values[6] = fs_string(rt, entry.pw_shell)?;
    // SAFETY: native module calls receive their VmThread's runtime.
    let vm = unsafe { VmThread::from_rt(rt) };
    let ty = vm
        .registered_type(&STRUCT_PASSWD)
        .ok_or_else(|| internal(&mut vm.rt, "pwd.struct_passwd"))?;
    structseq::new(&mut vm.rt, ty, &values)
}

/// `KeyError(message)`.
pub(crate) fn not_found(rt: &mut Rt, message: String) -> Raised {
    match string::from_str(rt, &message) {
        Ok(text) => rt.raise(Exc::KeyError, text),
        Err(error) => error,
    }
}

/// `KeyError("<function>(): name not found: <repr(name)>")`.
pub(crate) fn name_not_found(rt: &mut Rt, function: &str, name: Value) -> Raised {
    match repr::repr(rt, name) {
        Ok(text) => {
            let Some(text) = Gc::<string::Str>::downcast(text) else {
                return internal(rt, "repr()");
            };
            not_found(rt, format!("{function}(): name not found: {}", *text))
        }
        Err(error) => error,
    }
}

fn getpwuid(rt: &mut Rt, _: Value, uid: Value) -> PyResult<Value> {
    let uid = match id_converter(rt, uid, "uid") {
        Ok(uid) => uid,
        Err(_) if rt.pending_matches(Exc::OverflowError) => {
            let _ = rt.take_exception();
            return Err(not_found(rt, "getpwuid(): uid not found".to_owned()));
        }
        Err(error) => return Err(error),
    };
    let found = lookup(
        rt,
        libc::_SC_GETPW_R_SIZE_MAX,
        // SAFETY: every pointer is valid storage of the advertised size.
        |entry, buffer, size, result| unsafe {
            libc::getpwuid_r(uid as libc::uid_t, entry, buffer, size, result)
        },
        entry,
    )?;
    found.ok_or_else(|| {
        let number = if uid == u32::MAX {
            "-1".to_owned()
        } else {
            uid.to_string()
        };
        not_found(rt, format!("getpwuid(): uid not found: {number}"))
    })
}

fn getpwnam(rt: &mut Rt, _: Value, name: Value) -> PyResult<Value> {
    if !rt.has_type_flags(name, TypeFlags::STR_SUBCLASS) {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "getpwnam() argument must be str, not {}",
                crate::stdlib::posixsubprocess::argument_type(rt, name)
            ),
        ));
    }
    let encoded = fs_name(rt, name)?;
    let found = lookup(
        rt,
        libc::_SC_GETPW_R_SIZE_MAX,
        // SAFETY: every pointer is valid storage of the advertised size; the name is
        // NUL-terminated.
        |entry, buffer, size, result| unsafe {
            libc::getpwnam_r(encoded.as_ptr(), entry, buffer, size, result)
        },
        entry,
    )?;
    match found {
        Some(value) => Ok(value),
        None => Err(name_not_found(rt, "getpwnam", name)),
    }
}

fn getpwall(rt: &mut Rt, _: Value) -> PyResult<Value> {
    let result = list::from_slice(rt, &[])?;
    let items = Gc::<list::List>::exact(result).ok_or_else(|| internal(rt, "list"))?;
    // SAFETY: the interpreter is single-threaded around these non-reentrant iterators.
    unsafe { libc::setpwent() };
    let outcome = (|| {
        loop {
            // SAFETY: as above; the entry stays valid until the next getpwent.
            let found = unsafe { libc::getpwent() };
            if found.is_null() {
                return Ok(());
            }
            // SAFETY: getpwent returned a valid entry.
            let value = entry(rt, unsafe { &*found })?;
            list::append(rt, items, value)?;
        }
    })();
    // SAFETY: closes the iteration started above.
    unsafe { libc::endpwent() };
    outcome.map(|()| result)
}
