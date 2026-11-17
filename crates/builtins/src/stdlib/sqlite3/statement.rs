//! `statement.c`: `sqlite3.Statement`, one prepared statement.

use core::ffi::c_char;
use core::ptr;
use std::rc::Rc;

use abi::Value;
use objects::{MethodDef, PyResult, Rt, native};

use super::connection;
use super::ffi::{self, Stmt};
use super::util::{self, pending};
use super::{DbError, STATEMENT_TYPE, chain, raise, registered, utf8, with_rt};

/// An owned prepared statement, finalized when its last owner drops it.
///
/// The `Statement` object owns one reference; a cursor executing or fetching the statement
/// owns another, so collecting the cursor can reset the statement (CPython's
/// `cursor_clear`) whatever order the collector sweeps the two objects in.
pub(super) struct Prepared(*mut Stmt);

impl Prepared {
    /// The prepared statement handle; null for SQL with no statement (only whitespace and
    /// comments).
    pub(super) const fn handle(&self) -> *mut Stmt {
        self.0
    }

    /// `stmt_reset`: `SQLITE_OK` for a null statement.
    pub(super) fn reset(&self) -> i32 {
        if self.0.is_null() {
            return ffi::SQLITE_OK;
        }
        // SAFETY: a live prepared statement.
        unsafe { ffi::sqlite3_reset(self.0) }
    }
}

impl Drop for Prepared {
    /// `stmt_dealloc`. A failing finalize cannot be reported here (no Python may run while
    /// the collector sweeps); `sqlite3_finalize` only reports the statement's last error.
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the statement was prepared by `create` and is finalized once.
            unsafe { ffi::sqlite3_finalize(self.0) };
        }
    }
}

/// `pysqlite_Statement`.
pub(super) struct Statement {
    /// The prepared statement.
    prepared: Rc<Prepared>,
    /// Whether the statement is `INSERT`, `UPDATE`, `DELETE` or `REPLACE`.
    pub(super) is_dml: bool,
}

impl Statement {
    /// The prepared statement handle.
    pub(super) fn handle(&self) -> *mut Stmt {
        self.prepared.handle()
    }

    /// A new reference to the prepared statement.
    pub(super) fn prepared(&self) -> Rc<Prepared> {
        Rc::clone(&self.prepared)
    }
}

// SAFETY: no GC references; destruction finalizes only the owned statement.
unsafe impl native::NativeObject for Statement {}

/// The `Statement` payload of `value`.
pub(super) fn statement(value: &Value) -> Option<&Statement> {
    native::get::<Statement>(value)
}

/// `sqlite3_reset` of the statement (`stmt_reset`): `SQLITE_OK` for a null statement.
pub(super) fn reset(value: Value) -> i32 {
    statement(&value).map_or(ffi::SQLITE_OK, |statement| statement.prepared.reset())
}

/// `lstrip_sql`: the offset of the first byte of `sql` that is not whitespace or inside a
/// comment, if any.
fn lstrip_sql(sql: &[u8]) -> Option<usize> {
    let byte = |index: usize| sql.get(index).copied().unwrap_or(0);
    let mut pos = 0;
    while byte(pos) != 0 {
        match byte(pos) {
            b' ' | b'\t' | b'\x0c' | b'\n' | b'\r' => {}
            b'-' if byte(pos + 1) == b'-' => {
                pos += 2;
                while byte(pos) != 0 && byte(pos) != b'\n' {
                    pos += 1;
                }
                if byte(pos) == 0 {
                    return None;
                }
                // The loop's increment steps over the newline, as CPython's `continue` does.
            }
            b'/' if byte(pos + 1) == b'*' => {
                pos += 2;
                while byte(pos) != 0 && (byte(pos) != b'*' || byte(pos + 1) != b'/') {
                    pos += 1;
                }
                if byte(pos) == 0 {
                    return None;
                }
                pos += 1;
            }
            _ => return Some(pos),
        }
        pos += 1;
    }
    None
}

/// Whether `sql` starts (after whitespace and comments) a DML statement.
fn is_dml(sql: &[u8]) -> bool {
    lstrip_sql(sql).is_some_and(|start| {
        let rest = &sql[start..];
        ["insert", "update", "delete", "replace"]
            .iter()
            .any(|keyword| {
                rest.len() >= keyword.len()
                    && rest[..keyword.len()].eq_ignore_ascii_case(keyword.as_bytes())
            })
    })
}

/// `pysqlite_statement_create`: prepares the `str` `sql` on the connection `owner`.
pub(super) fn create(rt: &mut Rt, owner: Value, sql: Value) -> PyResult<Value> {
    let mut text = utf8(rt, sql)?;
    let db = connection::connection(&owner).db();
    // SAFETY: an open connection; a negative limit only queries.
    let max_length = unsafe { ffi::sqlite3_limit(db, ffi::SQLITE_LIMIT_SQL_LENGTH, -1) };
    if text.len() > max_length as usize {
        return Err(raise(rt, DbError::DataError, "query string is too large"));
    }
    if text.contains(&0) {
        return Err(raise(
            rt,
            DbError::ProgrammingError,
            "the query contains a null character",
        ));
    }
    let size = text.len();
    text.push(0);
    let mut st: *mut Stmt = ptr::null_mut();
    let mut tail: *const c_char = ptr::null();
    // SAFETY: `text` is NUL-terminated and `size + 1` bytes long; outputs are valid.
    let code = with_rt(rt, || unsafe {
        ffi::sqlite3_prepare_v2(
            db,
            text.as_ptr().cast(),
            (size + 1) as i32,
            &raw mut st,
            &raw mut tail,
        )
    });
    if code != ffi::SQLITE_OK {
        util::set_error_from_db(rt, db);
        return Err(pending(rt));
    }
    // SAFETY: `tail` points into `text`, at or before its NUL.
    let consumed = unsafe { tail.cast::<u8>().offset_from(text.as_ptr()) } as usize;
    if lstrip_sql(&text[consumed..]).is_some() {
        let _ = raise(
            rt,
            DbError::ProgrammingError,
            "You can only execute one statement at a time.",
        );
        return Err(finalize_failed(rt, st));
    }
    let payload = Statement {
        prepared: Rc::new(Prepared(st)),
        is_dml: is_dml(&text),
    };
    let ty = registered(rt, &STATEMENT_TYPE);
    native::alloc(rt, ty, payload)
}

/// The `error:` exit of `pysqlite_statement_create`: finalizes `st`, chaining
/// `InternalError` to the pending exception when that fails.
fn finalize_failed(rt: &mut Rt, st: *mut Stmt) -> objects::Raised {
    // SAFETY: a statement prepared above and not yet owned by a `Statement`.
    if unsafe { ffi::sqlite3_finalize(st) } != ffi::SQLITE_OK {
        let earlier = rt.take_exception();
        let _ = raise(rt, DbError::InternalError, "cannot finalize statement");
        chain(rt, earlier);
    }
    pending(rt)
}

/// `Statement` has no Python-visible methods.
pub(super) static METHODS: &[MethodDef] = &[];

/// The statement handle of the `Statement` `value` (null for none).
pub(super) fn handle_of(value: &Value) -> *mut Stmt {
    statement(value).map_or(ptr::null_mut(), Statement::handle)
}
