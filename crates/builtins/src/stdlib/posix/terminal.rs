//! Terminals: `ttyname`, foreground process groups, pseudo-terminal masters
//! (`posix_openpt`, `grantpt`, `unlockpt`, `ptsname`), `login_tty`, and the
//! `PyOS_InputHook` probes `_inputhook`/`_is_inputhook_installed` (x2 never installs one).

use super::*;
use crate::stdlib::clinic::{self, Signature};

/// Installs the terminal services.
pub(super) fn install(vm: &mut VmThread, module: Value) -> PyResult<()> {
    for method in METHODS {
        crate::module::native(&mut vm.rt, module, method)?;
    }
    Ok(())
}

fn ttyname(rt: &mut Rt, _: Value, descriptor: Value) -> PyResult<Value> {
    let descriptor = fd(rt, descriptor)?;
    let mut buffer = [0 as libc::c_char; 1024];
    // SAFETY: the buffer is writable for its length.
    let error = unsafe { libc::ttyname_r(descriptor, buffer.as_mut_ptr(), buffer.len()) };
    if error != 0 {
        return Err(os_error(rt, error, Value::NONE, Value::NONE));
    }
    // SAFETY: ttyname_r NUL-terminated the name on success.
    let name = unsafe { CStr::from_ptr(buffer.as_ptr()) }
        .to_bytes()
        .to_vec();
    decode_path(rt, &name)
}

fn tcgetpgrp(rt: &mut Rt, _: Value, descriptor: Value) -> PyResult<Value> {
    let descriptor = fd(rt, descriptor)?;
    // SAFETY: scalar argument.
    let group = unsafe { libc::tcgetpgrp(descriptor) };
    if group < 0 {
        return Err(last_error(rt, Value::NONE, Value::NONE));
    }
    int::from_i64(rt, i64::from(group))
}

static TCSETPGRP: Signature = Signature {
    name: "tcsetpgrp",
    qualified: "posix.tcsetpgrp",
    params: &["fd", "pgid"],
    positional_only: 2,
    positional: 2,
    required: 2,
};

fn tcsetpgrp(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [descriptor, group] = clinic::bind(rt, &TCSETPGRP, args, names)?;
    let descriptor = fd(rt, descriptor)?;
    let group = fd(rt, group)?;
    // SAFETY: scalar arguments.
    let result = unsafe { libc::tcsetpgrp(descriptor, group) };
    status(rt, result, Value::NONE, Value::NONE)
}

fn posix_openpt(rt: &mut Rt, _: Value, flags: Value) -> PyResult<Value> {
    let flags = fd(rt, flags)?;
    // SAFETY: scalar argument.
    let descriptor = unsafe { libc::posix_openpt(flags) };
    if descriptor < 0 {
        return Err(last_error(rt, Value::NONE, Value::NONE));
    }
    // New descriptors are non-inheritable (PEP 446).
    if let Err(error) = super::fd::set_cloexec(rt, descriptor) {
        // SAFETY: the descriptor was just opened here.
        unsafe { libc::close(descriptor) };
        return Err(error);
    }
    int::from_i64(rt, i64::from(descriptor))
}

fn grantpt(rt: &mut Rt, _: Value, descriptor: Value) -> PyResult<Value> {
    let descriptor = crate::stdlib::posix::fd::file_descriptor(rt, descriptor)?;
    // grantpt may run a helper; CPython restores SIGCHLD's default around it.
    // SAFETY: setting and restoring a signal disposition.
    let saved = unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) };
    // SAFETY: scalar argument.
    let result = unsafe { libc::grantpt(descriptor) };
    let error = std::io::Error::last_os_error()
        .raw_os_error()
        .unwrap_or(libc::EIO);
    // SAFETY: restores the disposition saved above.
    unsafe { libc::signal(libc::SIGCHLD, saved) };
    if result == -1 {
        return Err(os_error(rt, error, Value::NONE, Value::NONE));
    }
    Ok(Value::NONE)
}

fn unlockpt(rt: &mut Rt, _: Value, descriptor: Value) -> PyResult<Value> {
    let descriptor = crate::stdlib::posix::fd::file_descriptor(rt, descriptor)?;
    // SAFETY: scalar argument.
    let result = unsafe { libc::unlockpt(descriptor) };
    status(rt, result, Value::NONE, Value::NONE)
}

fn ptsname(rt: &mut Rt, _: Value, descriptor: Value) -> PyResult<Value> {
    let descriptor = crate::stdlib::posix::fd::file_descriptor(rt, descriptor)?;
    #[cfg(target_os = "linux")]
    let name = {
        let mut buffer = [0 as libc::c_char; 128];
        // SAFETY: the buffer is writable for its length.
        let error = unsafe { libc::ptsname_r(descriptor, buffer.as_mut_ptr(), buffer.len()) };
        if error != 0 {
            return Err(os_error(rt, error, Value::NONE, Value::NONE));
        }
        // SAFETY: ptsname_r NUL-terminated the name on success.
        unsafe { CStr::from_ptr(buffer.as_ptr()) }
            .to_bytes()
            .to_vec()
    };
    #[cfg(not(target_os = "linux"))]
    let name = {
        // SAFETY: ptsname returns null or a NUL-terminated name valid until the next call.
        let name = unsafe { libc::ptsname(descriptor) };
        if name.is_null() {
            return Err(last_error(rt, Value::NONE, Value::NONE));
        }
        // SAFETY: as above.
        unsafe { CStr::from_ptr(name) }.to_bytes().to_vec()
    };
    decode_path(rt, &name)
}

fn login_tty(rt: &mut Rt, _: Value, descriptor: Value) -> PyResult<Value> {
    let descriptor = crate::stdlib::posix::fd::file_descriptor(rt, descriptor)?;
    // SAFETY: scalar argument.
    let result = unsafe { libc::login_tty(descriptor) };
    status(rt, result, Value::NONE, Value::NONE)
}

/// `_inputhook()`: runs `PyOS_InputHook` if installed; x2 installs none, so `0`.
fn inputhook(rt: &mut Rt, _: Value) -> PyResult<Value> {
    int::from_i64(rt, 0)
}

/// `_is_inputhook_installed()`: always `False` (x2 installs no input hook).
const fn is_inputhook_installed(_: &mut Rt, _: Value) -> PyResult<Value> {
    Ok(Value::FALSE)
}

static METHODS: &[MethodDef] = &[
    MethodDef::method("ttyname", NativeFn::OneArg(ttyname)),
    MethodDef::method("tcgetpgrp", NativeFn::OneArg(tcgetpgrp)),
    MethodDef::method("tcsetpgrp", NativeFn::Keywords(tcsetpgrp)),
    MethodDef::method("posix_openpt", NativeFn::OneArg(posix_openpt)),
    MethodDef::method("grantpt", NativeFn::OneArg(grantpt)),
    MethodDef::method("unlockpt", NativeFn::OneArg(unlockpt)),
    MethodDef::method("ptsname", NativeFn::OneArg(ptsname)),
    MethodDef::method("login_tty", NativeFn::OneArg(login_tty)),
    MethodDef::method("_inputhook", NativeFn::NoArgs(inputhook)),
    MethodDef::method(
        "_is_inputhook_installed",
        NativeFn::NoArgs(is_inputhook_installed),
    ),
];
