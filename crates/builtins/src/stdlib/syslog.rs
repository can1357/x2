//! Native `syslog`: the C library's system logger, as CPython's `syslogmodule.c` drives it.
//!
//! `openlog(3)` keeps the identity pointer it is given, so the last identity is kept alive in
//! process-wide state until the next `openlog()` or `closelog()`. Without an `openlog()` call,
//! the first `syslog()` opens the log with the identity derived from `sys.argv[0]` (its
//! final path component), as CPython does.

use std::ffi::CString;
use std::sync::{Mutex, PoisonError};

use abi::Value;
use objects::string::{self, Str};
use objects::tuple::{self, Tuple};
use objects::{Exc, Gc, MethodDef, NativeFn, PyResult, Rt, int, intern, list, number};
use vm::VmThread;

use super::clinic::{self, Signature};

/// The identity `openlog(3)` was given, and whether the log is open (CPython's `S_ident_o`
/// and `S_log_open`).
static OPENED: Mutex<(bool, Option<CString>)> = Mutex::new((false, None));

const LOG_USER: i64 = 8;
const LOG_INFO: i32 = 6;

/// Whether the running interpreter is the main one: the syslog connection is process state
/// only the main interpreter may change (CPython's `is_main_interpreter`).
fn is_main_interpreter(rt: &mut Rt) -> bool {
    // SAFETY: native module functions receive their VmThread's runtime.
    vm::interpreters::is_main(unsafe { VmThread::from_rt(rt) })
}

fn audit(rt: &mut Rt, event: &str, args: &[Value]) -> PyResult<()> {
    // SAFETY: native module functions receive their VmThread's runtime.
    crate::sys::audit(unsafe { VmThread::from_rt(rt) }, event, args)
}

/// A C `long` argument (`l`).
fn c_long(rt: &mut Rt, value: Value) -> PyResult<i64> {
    let value = number::index(rt, value)?;
    int::to_i64(value).ok_or_else(|| {
        rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C long",
        )
    })
}

/// A C `int` argument converted by `PyArg_Parse` (`i`).
fn c_int(rt: &mut Rt, value: Value) -> PyResult<i32> {
    let value = number::index(rt, value)?;
    match int::to_i64(value).map(i32::try_from) {
        Some(Ok(number)) => Ok(number),
        _ if int::is_negative(value) => {
            Err(rt.raise(Exc::OverflowError, "signed integer is less than minimum"))
        }
        _ => Err(rt.raise(Exc::OverflowError, "signed integer is greater than maximum")),
    }
}

/// The strict UTF-8 bytes of `text` (`PyUnicode_AsUTF8AndSize`: surrogates raise).
fn utf8(rt: &mut Rt, text: Gc<Str>) -> PyResult<Vec<u8>> {
    if string::code_points(text).any(|code| (0xd800..=0xdfff).contains(&code)) {
        let codec = intern::intern_static(rt, "utf-8")?;
        string::encode_builtin(rt, text, codec, Value::MISSING)?;
    }
    Ok(text.to_string().into_bytes())
}

/// CPython's `syslog_get_argv`: the last path component of a non-empty `str`
/// `sys.argv[0]`, or `None`.
fn argv_ident(rt: &mut Rt) -> PyResult<Option<Value>> {
    let Some(argv) = crate::sys::get(rt, "argv")? else {
        return Ok(None);
    };
    let Some(argv) = Gc::<list::List>::downcast(argv) else {
        return Ok(None);
    };
    let Some(script) = list::item_at(argv, 0) else {
        return Ok(None);
    };
    let Some(text) = Gc::<Str>::downcast(script) else {
        return Ok(None);
    };
    let length = string::len(text);
    if length == 0 {
        return Ok(None);
    }
    let slash = string::code_points(text)
        .enumerate()
        .rfind(|&(_, code)| code == u32::from('/'))
        .map(|(index, _)| index);
    match slash {
        Some(index) => string::substring(rt, text, index + 1, length).map(Some),
        None => Ok(Some(script)),
    }
}

/// `openlog(ident, logoption, facility)` once the arguments are converted; `ident` is
/// `MISSING` when not given.
fn open(rt: &mut Rt, ident: Value, logoption: i64, facility: i64) -> PyResult<Value> {
    let ident = if ident.is_missing() {
        argv_ident(rt)?
    } else {
        Some(ident)
    };
    let c_ident = match ident {
        Some(value) => {
            let text = Gc::<Str>::downcast(value).expect("a str identity");
            let mut bytes = utf8(rt, text)?;
            // `openlog(3)` reads up to the first NUL, as the C string CPython passes.
            if let Some(end) = bytes.iter().position(|&byte| byte == 0) {
                bytes.truncate(end);
            }
            Some(CString::new(bytes).expect("no NUL after truncation"))
        }
        None => None,
    };
    let audit_ident = ident.unwrap_or(Value::NONE);
    let option = int::from_i64(rt, logoption)?;
    let facility_value = int::from_i64(rt, facility)?;
    audit(rt, "syslog.openlog", &[audit_ident, option, facility_value])?;
    let mut opened = OPENED.lock().unwrap_or_else(PoisonError::into_inner);
    let pointer = c_ident
        .as_ref()
        .map_or(core::ptr::null(), |text| text.as_ptr());
    // SAFETY: the identity, if any, stays alive in `OPENED` until the next `openlog` or
    // `closelog`; the C `int` parameters take the C `long`s truncated, as in CPython.
    unsafe { libc::openlog(pointer, logoption as i32, facility as i32) };
    *opened = (true, c_ident);
    Ok(Value::NONE)
}

static OPENLOG: Signature = Signature {
    name: "openlog",
    qualified: "syslog.openlog",
    params: &["ident", "logoption", "facility"],
    positional_only: 0,
    positional: 3,
    required: 0,
};

fn openlog(rt: &mut Rt, _module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [ident, logoption, facility] = clinic::bind(rt, &OPENLOG, args, names)?;
    if !ident.is_missing() && Gc::<Str>::downcast(ident).is_none() {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "openlog() argument 'ident' must be str, not {}",
                rt.arg_type_name(ident)
            ),
        ));
    }
    let logoption = if logoption.is_missing() {
        0
    } else {
        c_long(rt, logoption)?
    };
    let facility = if facility.is_missing() {
        LOG_USER
    } else {
        c_long(rt, facility)?
    };
    if !is_main_interpreter(rt) {
        return Err(rt.raise(
            Exc::RuntimeError,
            "subinterpreter can't use syslog.openlog()",
        ));
    }
    open(rt, ident, logoption, facility)
}

fn syslog(rt: &mut Rt, _module: Value, args: &[Value], names: Value) -> PyResult<Value> {
    if Gc::<Tuple>::downcast(names).is_some_and(|names| tuple::len(names) > 0) {
        return Err(rt.raise(Exc::TypeError, "syslog() takes no keyword arguments"));
    }
    let (priority, message, position) = match *args {
        [message] => (LOG_INFO, message, 1),
        [priority, message] => (c_int(rt, priority)?, message, 2),
        _ => {
            return Err(rt.raise(Exc::TypeError, "syslog.syslog requires 1 to 2 arguments"));
        }
    };
    let Some(text) = Gc::<Str>::downcast(message) else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "syslog() argument {position} must be str, not {}",
                rt.arg_type_name(message)
            ),
        ));
    };
    let bytes = utf8(rt, text)?;
    let Ok(c_message) = CString::new(bytes) else {
        return Err(rt.raise(Exc::ValueError, "embedded null character"));
    };
    let priority_value = Value::int(i64::from(priority)).expect("C int");
    audit(rt, "syslog.syslog", &[priority_value, message])?;
    let is_open = OPENED.lock().unwrap_or_else(PoisonError::into_inner).0;
    if !is_open {
        if !is_main_interpreter(rt) {
            return Err(rt.raise(
                Exc::RuntimeError,
                "subinterpreter can't use syslog.syslog() until the syslog is opened by the main interpreter",
            ));
        }
        open(rt, Value::MISSING, 0, LOG_USER)?;
    }
    // SAFETY: the format is a literal `%s` and the message a NUL-terminated string; the
    // identity `openlog` received is kept alive in `OPENED`.
    unsafe { libc::syslog(priority, c"%s".as_ptr(), c_message.as_ptr()) };
    Ok(Value::NONE)
}

fn closelog(rt: &mut Rt, _module: Value) -> PyResult<Value> {
    if !is_main_interpreter(rt) {
        return Err(rt.raise(
            Exc::RuntimeError,
            "subinterpreter can't use syslog.closelog()",
        ));
    }
    audit(rt, "syslog.closelog", &[])?;
    let mut opened = OPENED.lock().unwrap_or_else(PoisonError::into_inner);
    if opened.0 {
        // SAFETY: closing the log has no preconditions; the identity is released after.
        unsafe { libc::closelog() };
        *opened = (false, None);
    }
    Ok(Value::NONE)
}

fn setlogmask(rt: &mut Rt, _module: Value, mask: Value) -> PyResult<Value> {
    let mask = c_long(rt, mask)?;
    let audit_mask = int::from_i64(rt, mask)?;
    audit(rt, "syslog.setlogmask", &[audit_mask])?;
    // SAFETY: `setlogmask` has no preconditions; the C `int` takes the `long` truncated.
    let previous = unsafe { libc::setlogmask(mask as i32) };
    Ok(Value::int(i64::from(previous)).expect("C int"))
}

/// `LOG_MASK(pri)`: `1 << pri` in C `int` arithmetic (the shift count taken modulo 32, as
/// the hardware does). CPython 3.14.6's `LOG_MASK(-1)` reports CPython's `SystemError`.
fn log_mask(rt: &mut Rt, _module: Value, priority: Value) -> PyResult<Value> {
    let priority = c_long(rt, priority)?;
    if priority == -1 {
        return Err(rt.raise(Exc::SystemError, "error return without exception set"));
    }
    let mask = 1i32.wrapping_shl(priority as u32);
    Ok(Value::int(i64::from(mask)).expect("C int"))
}

/// `LOG_UPTO(pri)`: `(1 << (pri + 1)) - 1` in C `int` arithmetic.
fn log_upto(rt: &mut Rt, _module: Value, priority: Value) -> PyResult<Value> {
    let priority = c_long(rt, priority)?;
    let mask = 1i32
        .wrapping_shl(priority.wrapping_add(1) as u32)
        .wrapping_sub(1);
    Ok(Value::int(i64::from(mask)).expect("C int"))
}

static METHODS: &[MethodDef] = &[
    MethodDef::method("openlog", NativeFn::Keywords(openlog)),
    MethodDef::method("syslog", NativeFn::Keywords(syslog)),
    MethodDef::method("closelog", NativeFn::NoArgs(closelog)),
    MethodDef::method("setlogmask", NativeFn::OneArg(setlogmask)),
    MethodDef::method("LOG_MASK", NativeFn::OneArg(log_mask)),
    MethodDef::method("LOG_UPTO", NativeFn::OneArg(log_upto)),
];

/// The names both platforms define (the values are the same on macOS and Linux).
const CONSTANTS: &[(&str, i64)] = &[
    ("LOG_EMERG", 0),
    ("LOG_ALERT", 1),
    ("LOG_CRIT", 2),
    ("LOG_ERR", 3),
    ("LOG_WARNING", 4),
    ("LOG_NOTICE", 5),
    ("LOG_INFO", 6),
    ("LOG_DEBUG", 7),
    ("LOG_PID", 1),
    ("LOG_CONS", 2),
    ("LOG_ODELAY", 4),
    ("LOG_NDELAY", 8),
    ("LOG_NOWAIT", 16),
    ("LOG_PERROR", 32),
    ("LOG_KERN", 0),
    ("LOG_USER", 8),
    ("LOG_MAIL", 16),
    ("LOG_DAEMON", 24),
    ("LOG_AUTH", 32),
    ("LOG_SYSLOG", 40),
    ("LOG_LPR", 48),
    ("LOG_NEWS", 56),
    ("LOG_UUCP", 64),
    ("LOG_CRON", 72),
    ("LOG_AUTHPRIV", 80),
    ("LOG_FTP", 88),
    ("LOG_LOCAL0", 128),
    ("LOG_LOCAL1", 136),
    ("LOG_LOCAL2", 144),
    ("LOG_LOCAL3", 152),
    ("LOG_LOCAL4", 160),
    ("LOG_LOCAL5", 168),
    ("LOG_LOCAL6", 176),
    ("LOG_LOCAL7", 184),
];

/// The facilities only macOS defines.
#[cfg(target_os = "macos")]
const PLATFORM_CONSTANTS: &[(&str, i64)] = &[
    ("LOG_NETINFO", 96),
    ("LOG_REMOTEAUTH", 104),
    ("LOG_INSTALL", 112),
    ("LOG_RAS", 120),
    ("LOG_LAUNCHD", 192),
];

/// The facilities only macOS defines.
#[cfg(not(target_os = "macos"))]
const PLATFORM_CONSTANTS: &[(&str, i64)] = &[];

/// Creates the native `syslog` module.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    let module = crate::module::new(vm, "syslog")?;
    for def in METHODS {
        crate::module::native(&mut vm.rt, module, def)?;
    }
    for &(name, value) in CONSTANTS.iter().chain(PLATFORM_CONSTANTS) {
        crate::module::add(vm, module, name, Value::int(value).expect("small constant"))?;
    }
    Ok(module)
}
