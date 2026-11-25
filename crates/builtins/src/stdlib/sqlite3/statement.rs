//! `statement.c`: `sqlite3.Statement`, one prepared statement.

use core::cell::Cell;
use core::ffi::c_char;
use core::ptr;
use std::rc::Rc;

use abi::Value;
use objects::{Exc, Gc, MethodDef, PyResult, Rt, dict, native, tuple};

use super::connection;
use super::ffi::{self, Stmt};
use super::util::{self, pending};
use super::{DbError, STATEMENT_TYPE, chain, raise, registered, utf8, with_rt};

/// An owned prepared statement, finalized when its last owner drops it or its connection
/// closes, whichever comes first.
///
/// The `Statement` object owns one reference; a cursor executing or fetching the statement
/// owns another, so collecting the cursor can reset the statement (CPython's
/// `cursor_clear`) whatever order the collector sweeps the two objects in. CPython's
/// reference counting finalizes statements as soon as their cursors go away; the collector
/// here may keep them longer, so closing the connection finalizes the ones still alive
/// ([`Prepared::finalize`]) and the close completes (checkpointing a WAL, releasing locks)
/// instead of waiting for them.
pub(super) struct Prepared(Cell<*mut Stmt>);

impl Prepared {
    /// The prepared statement handle; null for SQL with no statement (only whitespace and
    /// comments) and once finalized.
    pub(super) const fn handle(&self) -> *mut Stmt {
        self.0.get()
    }

    /// `stmt_reset`: `SQLITE_OK` for a null statement.
    pub(super) fn reset(&self) -> i32 {
        let st = self.0.get();
        if st.is_null() {
            return ffi::SQLITE_OK;
        }
        // SAFETY: a live prepared statement.
        unsafe { ffi::sqlite3_reset(st) }
    }

    /// Finalizes the statement now; later uses see no statement. A failing finalize only
    /// repeats the statement's last error, which nobody can receive here.
    pub(super) fn finalize(&self) {
        let st = self.0.replace(ptr::null_mut());
        if !st.is_null() {
            // SAFETY: the statement was prepared by `create`; the null left behind makes
            // this the only finalize.
            unsafe { ffi::sqlite3_finalize(st) };
        }
    }
}

impl Drop for Prepared {
    /// `stmt_dealloc`. A failing finalize cannot be reported here (no Python may run while
    /// the collector sweeps).
    fn drop(&mut self) {
        self.finalize();
    }
}

/// `pysqlite_Statement`.
pub(super) struct Statement {
    /// The prepared statement.
    prepared: Rc<Prepared>,
    // Only bun:sqlite sets these. Column names are immutable even to Python callers.
    columns: Cell<Value>,
    template: Cell<Value>,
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

// SAFETY: both managed edges are traced; destruction only finalizes the owned statement.
unsafe impl native::NativeObject for Statement {
    fn trace(&self, tracer: &mut gc::Tracer) {
        tracer.value(self.columns.get());
        tracer.value(self.template.get());
    }
}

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
fn compile(rt: &mut Rt, owner: Value, sql: Value) -> PyResult<(*mut Stmt, Vec<u8>, usize)> {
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
    Ok((st, text, consumed))
}

pub(super) fn create(rt: &mut Rt, owner: Value, sql: Value) -> PyResult<Value> {
    let (st, text, consumed) = compile(rt, owner, sql)?;
    if lstrip_sql(&text[consumed..]).is_some() {
        let _ = raise(
            rt,
            DbError::ProgrammingError,
            "You can only execute one statement at a time.",
        );
        return Err(finalize_failed(rt, st));
    }
    allocate(rt, owner, st, &text)
}

fn allocate(rt: &mut Rt, owner: Value, st: *mut Stmt, text: &[u8]) -> PyResult<Value> {
    let prepared = Rc::new(Prepared(Cell::new(st)));
    connection::connection(&owner).register_statement(&prepared);
    let payload = Statement {
        prepared,
        is_dml: is_dml(text),
        columns: Cell::new(Value::NONE),
        template: Cell::new(Value::UNBOUND),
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

/// The JS SQLite API prepares one statement at a time even for a script. SQLite itself
/// identifies the tail (including trigger bodies) and assigns the bind indexes.
pub(super) fn bun_prepare(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (owner, sql) = (args[0], args[1]);
    if !super::instance_of(rt, owner, &super::CONNECTION_TYPE) {
        return Err(rt.raise(objects::Exc::TypeError, "expected a SQLite connection"));
    }
    if objects::Gc::<objects::string::Str>::downcast(sql).is_none() {
        return Err(rt.raise(objects::Exc::TypeError, "expected a SQL string"));
    }
    connection::check_thread_connection(rt, &owner)?;
    let (st, text, consumed) = compile(rt, owner, sql)?;
    if st.is_null() {
        return Ok(Value::NONE);
    }
    abi::rooted(rt, 4, |rt, fields| {
        fields.set(0, allocate(rt, owner, st, &text[..consumed])?);
        fields.set(1, super::str_from_utf8(rt, &text[consumed..text.len() - 1])?);
        // SAFETY: the rooted statement owns `st`; names live until it changes.
        unsafe {
            let count = ffi::sqlite3_bind_parameter_count(st);
            fields.set(2, abi::rooted(rt, count as usize, |rt, names| {
                for i in 0..count {
                    names.set(i as usize, super::str_or_none(rt, ffi::sqlite3_bind_parameter_name(st, i + 1))?);
                }
                objects::list::from_slice(rt, names)
            })?);
            refresh_columns(rt, fields[0])?;
            fields.set(3, Value::from_bool(ffi::sqlite3_stmt_readonly(st) != 0));
        }
        objects::list::from_slice(rt, fields)
    })
}

/// Prepare-v2 may replace the SQLite bytecode (and column names, including on an
/// empty SELECT) on the first step. Leave the cached layout alone on ordinary resets.
pub(super) fn refresh_columns(rt: &mut Rt, owner: Value) -> PyResult<()> {
    let stmt = statement(&owner).expect("prepared statement");
    let st = stmt.handle();
    const REPREPARE: i32 = 5; // SQLITE_STMTSTATUS_REPREPARE
    // SAFETY: called at prepare or after a successful step, with a live statement.
    if !stmt.columns.get().is_none() && unsafe { ffi::sqlite3_stmt_status(st, REPREPARE, 0) } == 0 {
        return Ok(());
    }
    let count = unsafe { ffi::sqlite3_column_count(st) } as usize;
    if let Some(names) = Gc::<tuple::Tuple>::exact(stmt.columns.get())
        && tuple::len(names) == count
        && tuple::as_slice(&names).iter().enumerate().all(|(i, &key)| {
            // A parameter-sensitive query plan may be recompiled on every execution
            // without changing any column. Compare spellings, not SQLite's pointers.
            let ptr = unsafe { ffi::sqlite3_column_name(st, i as i32) };
            !ptr.is_null() && unsafe { core::ffi::CStr::from_ptr(ptr) }.to_str().is_ok_and(|name| {
                objects::string::code_points(Gc::exact(key).expect("column name"))
                    .eq(name.chars().map(u32::from))
            })
        })
    {
        unsafe { ffi::sqlite3_stmt_status(st, REPREPARE, 1) };
        return Ok(());
    }
    let names = abi::rooted(rt, count, |rt, names| {
        for i in 0..count {
            let ptr = unsafe { ffi::sqlite3_column_name(st, i as i32) };
            if ptr.is_null() { return Err(rt.raise(Exc::MemoryError, objects::ErrArg::Empty)); }
            names.set(i, unsafe { super::str_or_none(rt, ptr) }?);
        }
        tuple::from_slice(rt, names)
    })?;
    super::store(rt, owner, &stmt.columns, names);
    stmt.template.set(Value::UNBOUND);
    unsafe { ffi::sqlite3_stmt_status(st, REPREPARE, 1) };
    Ok(())
}

pub(super) fn bun_columns(rt: &mut Rt, _: Value, owner: Value) -> PyResult<Value> {
    statement(&owner).map(|stmt| stmt.columns.get())
        .filter(|names| !names.is_none())
        .ok_or_else(|| rt.raise(Exc::TypeError, "expected a Bun SQLite statement"))
}

/// No per-row property definitions. A duplicate alias cannot use a dense template:
/// insert in column order so its final occurrence wins without changing key order.
pub(super) fn row_object(rt: &mut Rt, owner: Value, values: &[Value]) -> PyResult<Value> {
    let stmt = statement(&owner).expect("prepared statement");
    let names = Gc::<tuple::Tuple>::exact(stmt.columns.get())
        .ok_or_else(|| rt.raise(Exc::TypeError, "expected Bun column metadata"))?;
    let keys = tuple::as_slice(&names);
    if keys.len() != values.len() { return Err(rt.raise(Exc::ValueError, "SQLite row layout changed")); }
    if stmt.template.get().is_unbound() {
        let template = dict::try_literal_template(rt, keys.iter().copied())?.unwrap_or(Value::NONE);
        super::store(rt, owner, &stmt.template, template);
    }
    if let Some(template) = Gc::downcast(stmt.template.get()) {
        return dict::from_literal_template(rt, template, values);
    }
    let row = dict::with_capacity(rt, keys.len())?;
    for (&key, &value) in keys.iter().zip(values) { dict::setitem(rt, row, key, value)?; }
    Ok(row.value(rt))
}

/// Finalize a statement not currently owned by a cursor.
pub(super) fn bun_finalize(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let Some(stmt) = statement(&value) else {
        return Err(rt.raise(objects::Exc::TypeError, "expected a SQLite statement"));
    };
    if Rc::strong_count(&stmt.prepared) != 1 {
        return Err(raise(rt, DbError::ProgrammingError, "statement is in use"));
    }
    stmt.prepared.finalize();
    Ok(Value::NONE)
}

/// `Statement` has no Python-visible methods.
pub(super) static METHODS: &[MethodDef] = &[];

/// The statement handle of the `Statement` `value` (null for none).
pub(super) fn handle_of(value: &Value) -> *mut Stmt {
    statement(value).map_or(ptr::null_mut(), Statement::handle)
}
