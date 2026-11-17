//! Native `_posixshmem`: POSIX shared memory objects for `multiprocessing.shared_memory`.

use std::ffi::CString;

use abi::Value;
use objects::string::{self, Str};
use objects::{Exc, Gc, MethodDef, NativeFn, PyResult, Rt, intern};
use vm::VmThread;

use super::clinic::{self, Signature};

/// The UTF-8 name of a shared memory object (`PyUnicode_AsUTF8`: strict, no NUL);
/// `argument` names it in the `TypeError` (`argument 1`, or `argument` for a sole
/// positional-only parameter).
fn name(rt: &mut Rt, function: &str, argument: &str, value: Value) -> PyResult<CString> {
    let Some(text) = Gc::<Str>::downcast(value) else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{function}() {argument} must be str, not {}",
                rt.type_name(value)
            ),
        ));
    };
    if string::code_points(text).any(|code| (0xd800..=0xdfff).contains(&code)) {
        let utf8 = intern::intern_static(rt, "utf-8")?;
        string::encode_builtin(rt, text, utf8, Value::MISSING)?;
    }
    CString::new(text.to_string()).map_err(|_| rt.raise(Exc::ValueError, "embedded null character"))
}

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

static SHM_OPEN: Signature = Signature {
    name: "shm_open",
    qualified: "_posixshmem.shm_open",
    params: &["path", "flags", "mode"],
    positional_only: 0,
    positional: 3,
    required: 2,
};

fn shm_open(rt: &mut Rt, _module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [path, flags, mode] = clinic::bind(rt, &SHM_OPEN, args, names)?;
    let c_path = name(rt, "shm_open", "argument 1", path)?;
    let flags = clinic::c_int(rt, flags, 0)?;
    let mode = clinic::c_int(rt, mode, 0o777)?;
    loop {
        // SAFETY: the name is NUL-terminated; the mode is promoted as the variadic C ABI
        // (macOS) and the fixed `mode_t` parameter (Linux) both accept.
        let fd = unsafe { libc::shm_open(c_path.as_ptr(), flags, mode as libc::c_uint) };
        if fd >= 0 {
            return Ok(Value::int(i64::from(fd)).expect("descriptor"));
        }
        let number = errno();
        if number != libc::EINTR {
            return Err(crate::stdlib::posix::fd::raise_errno(rt, number, path));
        }
        // SAFETY: native functions receive their VmThread's runtime.
        unsafe { VmThread::from_rt(rt) }.service_poll()?;
    }
}

static SHM_UNLINK: Signature = Signature {
    name: "shm_unlink",
    qualified: "_posixshmem.shm_unlink",
    params: &["path"],
    positional_only: 1,
    positional: 1,
    required: 1,
};

fn shm_unlink(rt: &mut Rt, _module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [path] = clinic::bind(rt, &SHM_UNLINK, args, names)?;
    let c_path = name(rt, "shm_unlink", "argument", path)?;
    // SAFETY: the name is NUL-terminated.
    if unsafe { libc::shm_unlink(c_path.as_ptr()) } != 0 {
        return Err(crate::stdlib::posix::fd::raise_errno(rt, errno(), path));
    }
    Ok(Value::NONE)
}

static METHODS: &[MethodDef] = &[
    MethodDef::method("shm_open", NativeFn::Keywords(shm_open))
        .with_doc("Open a shared memory object.  Returns a file descriptor (integer)."),
    MethodDef::method("shm_unlink", NativeFn::Keywords(shm_unlink)).with_doc(
        "Remove a shared memory object (similar to unlink()).\n\nRemove a shared memory \
         object name, and, once all processes have\nunmapped the object, de-allocates and \
         destroys the contents of the\nassociated memory region.",
    ),
];

/// Creates the native `_posixshmem` module.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let module = crate::module::new(vm, "_posixshmem")?;
    for def in METHODS {
        crate::module::native(&mut vm.rt, module, def)?;
    }
    let doc = string::from_str(&mut vm.rt, "POSIX shared memory module")?;
    crate::module::add(vm, module, "__doc__", doc)?;
    Ok(module)
}
