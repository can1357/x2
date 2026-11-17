//! `util.c`: SQLite result codes to DB-API exceptions, and `int` to SQLite `INTEGER`.

use core::ffi::{CStr, c_int};

use abi::Value;
use objects::{ErrArg, Exc, Gc, PyResult, Raised, Rt, Type, attribute, call, int, string};

use super::constants::ERROR_CODES;
use super::ffi::{self, Db};
use super::{DbError, name, registered_error, str_from_utf8};

/// What `get_exception_class` decides for a result code.
enum Class {
    /// `SQLITE_OK`: nothing to raise; a pending exception is cleared.
    Ok,
    /// `SQLITE_NOMEM`: `MemoryError`.
    NoMemory,
    /// Raise the exception class with the code and message.
    Raise(Gc<Type>),
}

/// `get_exception_class`.
fn exception_class(rt: &mut Rt, code: c_int) -> Class {
    let error = match code {
        ffi::SQLITE_OK => return Class::Ok,
        ffi::SQLITE_NOMEM => return Class::NoMemory,
        ffi::SQLITE_INTERNAL | ffi::SQLITE_NOTFOUND => DbError::InternalError,
        ffi::SQLITE_ERROR
        | ffi::SQLITE_PERM
        | ffi::SQLITE_ABORT
        | ffi::SQLITE_BUSY
        | ffi::SQLITE_LOCKED
        | ffi::SQLITE_READONLY
        | ffi::SQLITE_INTERRUPT
        | ffi::SQLITE_IOERR
        | ffi::SQLITE_FULL
        | ffi::SQLITE_CANTOPEN
        | ffi::SQLITE_PROTOCOL
        | ffi::SQLITE_EMPTY
        | ffi::SQLITE_SCHEMA => DbError::OperationalError,
        ffi::SQLITE_CORRUPT => DbError::DatabaseError,
        ffi::SQLITE_TOOBIG => DbError::DataError,
        ffi::SQLITE_CONSTRAINT | ffi::SQLITE_MISMATCH => DbError::IntegrityError,
        ffi::SQLITE_MISUSE | ffi::SQLITE_RANGE => DbError::InterfaceError,
        _ => DbError::DatabaseError,
    };
    Class::Raise(registered_error(rt, error))
}

/// `pysqlite_error_name`: the constant naming a result code.
pub(super) fn error_name(code: c_int) -> Option<&'static str> {
    ERROR_CODES
        .iter()
        .find(|&&(_, value)| value == code)
        .map(|&(name, _)| name)
}

/// `raise_exception`: raises `class(message)` carrying `sqlite_errorcode` and
/// `sqlite_errorname`; a failure while building it is raised instead.
fn raise_exception(rt: &mut Rt, class: Gc<Type>, code: c_int, message: &CStr) -> Raised {
    let built = (|| {
        let text = str_from_utf8(rt, message.to_bytes())?;
        let class = class.value(rt);
        let exception = call::call(rt, class, &[text], Value::NONE)?;
        let value = int::from_i64(rt, i64::from(code))?;
        let attribute = name(rt, "sqlite_errorcode")?;
        attribute::setattr(rt, exception, attribute, value)?;
        let error_name = string::from_str(rt, error_name(code).unwrap_or("unknown"))?;
        let attribute = name(rt, "sqlite_errorname")?;
        attribute::setattr(rt, exception, attribute, error_name)?;
        Ok(exception)
    })();
    match built {
        Ok(exception) => rt.raise_value(exception),
        Err(raised) => raised,
    }
}

/// `set_error_from_code`: raises the exception for `code` with `sqlite3_errstr`'s message;
/// `SQLITE_OK` raises nothing and clears any pending exception.
pub(super) fn set_error_from_code(rt: &mut Rt, code: c_int) {
    match exception_class(rt, code) {
        Class::Ok => rt.clear_exception(),
        Class::NoMemory => {
            let _ = rt.raise(Exc::MemoryError, ErrArg::Empty);
        }
        Class::Raise(class) => {
            // SAFETY: `sqlite3_errstr` returns a static, NUL-terminated English message.
            let message = unsafe { CStr::from_ptr(ffi::sqlite3_errstr(code)) };
            let _ = raise_exception(rt, class, code, message);
        }
    }
}

/// `set_error_from_db`: raises the exception for the connection's last error (with its
/// extended code and message) and returns the primary code; `SQLITE_OK` raises nothing and
/// clears any pending exception.
pub(super) fn set_error_from_db(rt: &mut Rt, db: *mut Db) -> c_int {
    // SAFETY: `db` is an open connection handle.
    let code = unsafe { ffi::sqlite3_errcode(db) };
    match exception_class(rt, code) {
        Class::Ok => rt.clear_exception(),
        Class::NoMemory => {
            let _ = rt.raise(Exc::MemoryError, ErrArg::Empty);
        }
        Class::Raise(class) => {
            // SAFETY: as above.
            let extended = unsafe { ffi::sqlite3_extended_errcode(db) };
            // SAFETY: `sqlite3_errmsg` returns a NUL-terminated UTF-8 message owned by `db`,
            // valid until the next call on it; it is copied before any.
            let message = unsafe { CStr::from_ptr(ffi::sqlite3_errmsg(db)) }.to_owned();
            let _ = raise_exception(rt, class, extended, &message);
        }
    }
    code
}

/// The pending exception as an error; a `SystemError` when C code "failed" without one, as
/// CPython reports a `NULL` return with no exception set.
pub(super) fn pending(rt: &mut Rt) -> Raised {
    if rt.is_pending() {
        rt.raised()
    } else {
        rt.raise(Exc::SystemError, "error return without exception set")
    }
}

/// `_pysqlite_long_as_int64`: an `int` as SQLite's 64-bit `INTEGER`.
pub(super) fn long_as_int64(rt: &mut Rt, value: Value) -> PyResult<i64> {
    let exact = int::to_exact(rt, value)?;
    int::to_i64(exact).ok_or_else(|| {
        rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to SQLite INTEGER",
        )
    })
}
