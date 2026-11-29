//! `cursor.c`: `sqlite3.Cursor`, statement execution, parameter binding and row fetching.

use core::cell::{Cell, RefCell};
use core::ffi::{CStr, c_char, c_int, c_void};
use core::ptr;
use std::collections::VecDeque;
use std::rc::Rc;

use abi::{Value, rooted};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Raised, Rt, Type, TypeFlags, attribute,
    buffer, bytes, call, container, dict, float, int, list, native, number, tuple,
};

use super::clinic::{self, Signature};
use super::connection::{
    self, Autocommit, Connection, check_thread, check_thread_connection, raw_bytes,
};
use super::ffi::{self, SqlValue, Stmt};
use super::statement::{self, Prepared, handle_of};
use super::util::{self, long_as_int64, pending};
use super::{
    BASE_TYPE_ADAPTED, CONNECTION_TYPE, DbError, PARSE_COLNAMES, PARSE_DECLTYPES,
    PREPARE_PROTOCOL_TYPE, bad_argument, callback_tracebacks, chain, converters, docs,
    format_from_cause, instance_of, microprotocols, name, raise, registered, state, store,
    str_from_utf8, utf8, with_rt,
};

/// `__doc__` of the type.
pub(super) const DOC: &str = "SQLite database cursor class.";

/// `pysqlite_Cursor`.
struct Cursor {
    /// The connection (`None` before `__init__`).
    connection: Cell<Value>,
    description: Cell<Value>,
    /// The converters of the current statement's columns (a list), or `None`.
    row_cast_map: Cell<Value>,
    arraysize: Cell<u32>,
    lastrowid: Cell<Value>,
    rowcount: Cell<i64>,
    row_factory: Cell<Value>,
    /// The `Statement` being executed or fetched, or `None`.
    statement: Cell<Value>,
    /// The prepared statement of `statement`, reset when the cursor is collected.
    prepared: RefCell<Option<Rc<Prepared>>>,
    /// The rows of a statement that writes, stepped to the end at `execute` ([`save_rows`]);
    /// `None` while rows come from the prepared statement.
    saved: RefCell<Option<Saved>>,
    closed: Cell<bool>,
    locked: Cell<bool>,
    initialized: Cell<bool>,
}

impl Drop for Cursor {
    /// `cursor_clear`: resets the statement a collected cursor leaves pending, so it holds no
    /// table lock. A failure cannot be reported (no Python may run while the collector
    /// sweeps).
    fn drop(&mut self) {
        if let Some(prepared) = self.prepared.get_mut().take() {
            prepared.reset();
        }
    }
}

// SAFETY: every Python edge is traced; destruction resets only the Rust-owned prepared
// statement, which stays valid whether or not its `Statement` was swept first.
unsafe impl native::NativeObject for Cursor {
    fn trace(&self, tracer: &mut gc::Tracer) {
        for value in [
            self.connection.get(),
            self.description.get(),
            self.row_cast_map.get(),
            self.lastrowid.get(),
            self.row_factory.get(),
            self.statement.get(),
        ] {
            tracer.value(value);
        }
    }
}

/// The rows a writing statement (DML with `RETURNING`, a `PRAGMA` that sets) returned,
/// copied out of SQLite so that the statement could be reset at once.
struct Saved {
    /// The rows not fetched yet; never empty.
    rows: VecDeque<SavedRow>,
    /// `sqlite3_changes` when the statement finished.
    changes: i64,
}

/// One row: protected copies of its column values (`sqlite3_value_dup`).
struct SavedRow(Vec<*mut SqlValue>);

impl Drop for SavedRow {
    fn drop(&mut self) {
        for &value in &self.0 {
            // SAFETY: a value `sqlite3_value_dup` returned, freed once (null is a no-op).
            unsafe { ffi::sqlite3_value_free(value) };
        }
    }
}

/// Where [`fetch_one_row`] reads the columns of the current row.
enum Columns<'a> {
    /// A statement that just returned `SQLITE_ROW`.
    Live(*mut Stmt),
    /// A row [`save_rows`] copied.
    Saved(&'a SavedRow),
}

impl Columns<'_> {
    /// The number of columns of the row.
    fn count(&self) -> c_int {
        match self {
            // SAFETY: a statement on a row.
            Self::Live(st) => unsafe { ffi::sqlite3_data_count(*st) },
            Self::Saved(row) => row.0.len() as c_int,
        }
    }

    /// The `SQLITE_*` type of `column`.
    fn kind(&self, column: c_int) -> c_int {
        match self {
            // SAFETY: a valid column of the current row.
            Self::Live(st) => unsafe { ffi::sqlite3_column_type(*st, column) },
            // SAFETY: a protected value of the row.
            Self::Saved(row) => unsafe { ffi::sqlite3_value_type(row.0[column as usize]) },
        }
    }

    /// `column` as an integer.
    fn int64(&self, column: c_int) -> i64 {
        match self {
            // SAFETY: as in `kind`.
            Self::Live(st) => unsafe { ffi::sqlite3_column_int64(*st, column) },
            // SAFETY: as in `kind`.
            Self::Saved(row) => unsafe { ffi::sqlite3_value_int64(row.0[column as usize]) },
        }
    }

    /// `column` as a float.
    fn double(&self, column: c_int) -> f64 {
        match self {
            // SAFETY: as in `kind`.
            Self::Live(st) => unsafe { ffi::sqlite3_column_double(*st, column) },
            // SAFETY: as in `kind`.
            Self::Saved(row) => unsafe { ffi::sqlite3_value_double(row.0[column as usize]) },
        }
    }

    /// `column` as NUL-terminated UTF-8 text, valid until the row changes.
    fn text(&self, column: c_int) -> *const u8 {
        match self {
            // SAFETY: as in `kind`.
            Self::Live(st) => unsafe { ffi::sqlite3_column_text(*st, column) },
            // SAFETY: as in `kind`.
            Self::Saved(row) => unsafe { ffi::sqlite3_value_text(row.0[column as usize]) },
        }
    }

    /// `column` as bytes, valid until the row changes.
    fn blob(&self, column: c_int) -> *const c_void {
        match self {
            // SAFETY: as in `kind`.
            Self::Live(st) => unsafe { ffi::sqlite3_column_blob(*st, column) },
            // SAFETY: as in `kind`.
            Self::Saved(row) => unsafe { ffi::sqlite3_value_blob(row.0[column as usize]) },
        }
    }

    /// The length of the last `text` or `blob` of `column`.
    fn bytes(&self, column: c_int) -> c_int {
        match self {
            // SAFETY: as in `kind`.
            Self::Live(st) => unsafe { ffi::sqlite3_column_bytes(*st, column) },
            // SAFETY: as in `kind`.
            Self::Saved(row) => unsafe { ffi::sqlite3_value_bytes(row.0[column as usize]) },
        }
    }
}

fn cursor(value: &Value) -> &Cursor {
    native::get::<Cursor>(value).expect("a sqlite3.Cursor")
}

/// The `description` of the cursor `value` (`Row.__new__`).
pub(super) fn description_of(value: Value) -> Value {
    cursor(&value).description.get()
}

/// Sets the cursor's `row_factory` (`Connection.cursor`).
pub(super) fn set_row_factory(rt: &Rt, value: Value, factory: Value) {
    store(rt, value, &cursor(&value).row_factory, factory);
}

/// Sets the cursor's current statement (`None` for none) and its prepared statement.
fn set_statement(rt: &Rt, this: Value, statement: Value) {
    let cur = cursor(&this);
    store(rt, this, &cur.statement, statement);
    let prepared = statement::statement(&statement).map(statement::Statement::prepared);
    drop(cur.prepared.replace(prepared));
    drop(cur.saved.take());
}

/// The connection of the cursor `value` (`None` before `__init__`).
fn owner_of(value: Value) -> Value {
    cursor(&value).connection.get()
}

fn new(rt: &mut Rt, class: Value, _: &[Value], _: Value) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(class).expect("constructor receives its class");
    native::alloc(
        rt,
        class,
        Cursor {
            connection: Cell::new(Value::NONE),
            description: Cell::new(Value::NONE),
            row_cast_map: Cell::new(Value::NONE),
            arraysize: Cell::new(0),
            lastrowid: Cell::new(Value::NONE),
            rowcount: Cell::new(0),
            row_factory: Cell::new(Value::NONE),
            statement: Cell::new(Value::NONE),
            prepared: RefCell::new(None),
            saved: RefCell::new(None),
            closed: Cell::new(false),
            locked: Cell::new(false),
            initialized: Cell::new(false),
        },
    )
}

/// `check_cursor_locked`.
fn check_cursor_locked(rt: &mut Rt, this: Value) -> PyResult<()> {
    if cursor(&this).locked.get() {
        return Err(raise(
            rt,
            DbError::ProgrammingError,
            "Recursive use of cursors not allowed.",
        ));
    }
    Ok(())
}

/// `Cursor.__init__(connection, /)`.
fn init(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    if Gc::<tuple::Tuple>::downcast(names).is_some_and(|names| tuple::len(names) > 0) {
        return Err(rt.raise(Exc::TypeError, "Cursor() takes no keyword arguments"));
    }
    if args.len() != 1 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("Cursor expected 1 argument, got {}", args.len()),
        ));
    }
    let owner = args[0];
    if !instance_of(rt, owner, &CONNECTION_TYPE) {
        return Err(bad_argument(
            rt,
            "Cursor",
            "argument 1",
            "sqlite3.Connection",
            owner,
        ));
    }
    check_cursor_locked(rt, this)?;
    let cur = cursor(&this);
    store(rt, this, &cur.connection, owner);
    set_statement(rt, this, Value::NONE);
    cur.row_cast_map.set(Value::NONE);
    cur.description.set(Value::NONE);
    cur.lastrowid.set(Value::NONE);
    cur.arraysize.set(1);
    cur.closed.set(false);
    cur.rowcount.set(-1);
    cur.row_factory.set(Value::NONE);
    check_thread(rt, owner)?;
    cur.initialized.set(true);
    Ok(Value::NONE)
}

/// `cursor_sqlite3_internal_error("cannot reset statement")`, chaining a pending exception.
fn cannot_reset(rt: &mut Rt, chain_exceptions: bool) -> Raised {
    let earlier = if chain_exceptions {
        rt.take_exception()
    } else {
        Value::NONE
    };
    let _ = raise(rt, DbError::InternalError, "cannot reset statement");
    chain(rt, earlier);
    pending(rt)
}

/// `_pysqlite_get_converter`: `converters[name.upper()]`, if any.
fn get_converter(rt: &mut Rt, key: &[u8]) -> PyResult<Option<Value>> {
    let key = str_from_utf8(rt, key)?;
    let upper = name(rt, "upper")?;
    let upper = attribute::getattr(rt, key, upper)?;
    let key = call::call(rt, upper, &[], Value::NONE)?;
    let converters = converters(rt);
    dict::lookup(rt, converters, key)
}

/// A C string SQLite returned, as bytes (`None` for null).
///
/// # Safety
/// `text` is null or NUL-terminated and stays valid while the borrow is used.
unsafe fn c_bytes<'a>(text: *const c_char) -> Option<&'a [u8]> {
    // SAFETY: caller contract.
    (!text.is_null()).then(|| unsafe { CStr::from_ptr(text) }.to_bytes())
}

/// `pysqlite_build_row_cast_map`.
fn build_row_cast_map(rt: &mut Rt, this: Value, conn: &Connection, st: *mut Stmt) -> PyResult<()> {
    let detect_types = conn.detect_types();
    if detect_types == 0 {
        return Ok(());
    }
    let map = list::from_slice(rt, &[])?;
    store(rt, this, &cursor(&this).row_cast_map, map);
    let items = Gc::<list::List>::downcast(map).expect("list");
    let result = (|| {
        // SAFETY: a prepared statement.
        let count = unsafe { ffi::sqlite3_column_count(st) };
        for column in 0..count {
            let mut converter = None;
            if detect_types & PARSE_COLNAMES != 0 {
                // SAFETY: a valid column; the name stays valid until the statement changes.
                let Some(name) = (unsafe { c_bytes(ffi::sqlite3_column_name(st, column)) }) else {
                    return Err(rt.raise(Exc::MemoryError, objects::ErrArg::Empty));
                };
                let mut start = None;
                for (pos, &byte) in name.iter().enumerate() {
                    if byte == b'[' {
                        start = Some(pos + 1);
                    } else if byte == b']'
                        && let Some(start) = start
                    {
                        converter = get_converter(rt, &name[start..pos])?;
                        break;
                    }
                }
            }
            if converter.is_none() && detect_types & PARSE_DECLTYPES != 0 {
                // SAFETY: as above.
                if let Some(decltype) = unsafe { c_bytes(ffi::sqlite3_column_decltype(st, column)) }
                {
                    // Converter names end at '(' or a blank: 'INTEGER NOT NULL' is 'INTEGER',
                    // 'NUMBER(10)' is 'NUMBER'.
                    let end = decltype
                        .iter()
                        .position(|&byte| byte == b' ' || byte == b'(')
                        .unwrap_or(decltype.len());
                    converter = get_converter(rt, &decltype[..end])?;
                }
            }
            list::append(rt, items, converter.unwrap_or(Value::NONE))?;
        }
        Ok(())
    })();
    if result.is_err() {
        cursor(&this).row_cast_map.set(Value::NONE);
    }
    result
}

/// `_pysqlite_build_column_name`: with `PARSE_COLNAMES`, the name before ` [type]`.
fn build_column_name(rt: &mut Rt, conn: &Connection, name: &[u8]) -> PyResult<Value> {
    let bracket = name.iter().position(|&byte| byte == b'[');
    let length = match bracket {
        Some(pos) if conn.detect_types() & PARSE_COLNAMES != 0 => {
            if pos != 0 && name[pos - 1] == b' ' {
                pos - 1
            } else {
                pos
            }
        }
        _ => name.len(),
    };
    str_from_utf8(rt, &name[..length])
}

/// The `OperationalError` for TEXT that is not UTF-8, worded as CPython's 200-byte
/// `snprintf` buffer and ASCII `replace` decoding render it.
fn undecodable_text(rt: &mut Rt, st: *mut Stmt, column: c_int, text: *const u8) -> Raised {
    // SAFETY: a valid column.
    let Some(name) = (unsafe { c_bytes(ffi::sqlite3_column_name(st, column)) }) else {
        return rt.raise(Exc::MemoryError, objects::ErrArg::Empty);
    };
    let mut message = b"Could not decode to UTF-8 column '".to_vec();
    message.extend_from_slice(name);
    message.extend_from_slice(b"' with text '");
    // SAFETY: SQLite's TEXT is NUL-terminated.
    message.extend_from_slice(unsafe { c_bytes(text.cast()) }.unwrap_or_default());
    message.push(b'\'');
    message.truncate(198);
    let message: String = message
        .iter()
        .map(|&byte| {
            if byte.is_ascii() {
                char::from(byte)
            } else {
                '\u{fffd}'
            }
        })
        .collect();
    raise(rt, DbError::OperationalError, message)
}

/// `_pysqlite_fetch_one_row`: the current row, read from `columns`, as a tuple.
fn fetch_one_row(rt: &mut Rt, this: Value, columns: &Columns<'_>) -> PyResult<Value> {
    let owner = owner_of(this);
    let conn = connection::connection(&owner);
    let st = handle_of(&cursor(&this).statement.get());
    let count = columns.count();
    let db = conn.db();
    let text_factory = conn.text_factory();
    let str_type = rt.ty(BuiltinType::Str).value(rt);
    let bytes_type = rt.ty(BuiltinType::Bytes).value(rt);
    let bytearray_type = rt.ty(BuiltinType::ByteArray).value(rt);
    let map = Gc::<list::List>::downcast(cursor(&this).row_cast_map.get());
    let row = rooted(rt, count.max(0) as usize, |rt, slots| {
        for (index, slot) in slots.cells().iter().enumerate() {
            let column = index as c_int;
            let converter = match map {
                Some(map) if conn.detect_types() != 0 && index < list::len(map) => {
                    list::item_at(map, index).unwrap_or(Value::NONE)
                }
                _ => Value::NONE,
            };
            slot.set(if converter.is_none() {
                match columns.kind(column) {
                    ffi::SQLITE_NULL => Value::NONE,
                    ffi::SQLITE_INTEGER => int::from_i64(rt, columns.int64(column))?,
                    ffi::SQLITE_FLOAT => Value::from_f64(columns.double(column)),
                    ffi::SQLITE_TEXT => {
                        let text = columns.text(column);
                        if text.is_null()
                            // SAFETY: an open connection.
                            && unsafe { ffi::sqlite3_errcode(db) } == ffi::SQLITE_NOMEM
                        {
                            return Err(rt.raise(Exc::MemoryError, objects::ErrArg::Empty));
                        }
                        // SAFETY: `bytes` is the text's length.
                        let data = unsafe { raw_bytes(text, columns.bytes(column)) };
                        if text_factory == str_type {
                            match str_from_utf8(rt, data) {
                                Ok(value) => value,
                                Err(raised) => {
                                    if !rt.pending_matches(Exc::UnicodeDecodeError) {
                                        return Err(raised);
                                    }
                                    rt.clear_exception();
                                    return Err(undecodable_text(rt, st, column, text));
                                }
                            }
                        } else if text_factory == bytes_type {
                            bytes::from_bytes(rt, data)?
                        } else if text_factory == bytearray_type {
                            let data = bytes::from_bytes(rt, data)?;
                            call::call(rt, bytearray_type, &[data], Value::NONE)?
                        } else {
                            let data = bytes::from_bytes(rt, data)?;
                            call::call(rt, text_factory, &[data], Value::NONE)?
                        }
                    }
                    _ => {
                        let blob = columns.blob(column);
                        if blob.is_null()
                            // SAFETY: an open connection.
                            && unsafe { ffi::sqlite3_errcode(db) } == ffi::SQLITE_NOMEM
                        {
                            return Err(rt.raise(Exc::MemoryError, objects::ErrArg::Empty));
                        }
                        // SAFETY: `bytes` (after `blob`) is its length.
                        let data = unsafe { raw_bytes(blob.cast(), columns.bytes(column)) };
                        bytes::from_bytes(rt, data)?
                    }
                }
            } else {
                let blob = columns.blob(column);
                if blob.is_null() {
                    // SAFETY: an open connection.
                    if unsafe { ffi::sqlite3_errcode(db) } == ffi::SQLITE_NOMEM {
                        return Err(rt.raise(Exc::MemoryError, objects::ErrArg::Empty));
                    }
                    Value::NONE
                } else {
                    // SAFETY: `bytes` (after `blob`) is its length.
                    let data = unsafe { raw_bytes(blob.cast(), columns.bytes(column)) };
                    let item = bytes::from_bytes(rt, data)?;
                    call::call(rt, converter, &[item], Value::NONE)?
                }
            });
        }
        tuple::from_slice(rt, slots)
    })?;
    if rt.is_pending() {
        return Err(rt.raised());
    }
    Ok(row)
}

/// `check_cursor`.
fn check_cursor(rt: &mut Rt, this: Value) -> PyResult<()> {
    let cur = cursor(&this);
    if !cur.initialized.get() {
        return Err(raise(
            rt,
            DbError::ProgrammingError,
            "Base Cursor.__init__ not called.",
        ));
    }
    if cur.closed.get() {
        return Err(raise(
            rt,
            DbError::ProgrammingError,
            "Cannot operate on a closed cursor.",
        ));
    }
    let owner = cur.connection.get();
    check_thread_connection(rt, &owner)?;
    check_cursor_locked(rt, this)
}

/// `begin_transaction`: `BEGIN <isolation_level>`.
fn begin_transaction(rt: &mut Rt, conn: &Connection) -> PyResult<()> {
    let db = conn.db();
    let sql = format!("BEGIN {}\0", conn.isolation_level().unwrap_or(""));
    let code = with_rt(rt, || {
        let mut st: *mut Stmt = ptr::null_mut();
        // SAFETY: an open connection and a NUL-terminated statement.
        let mut code = unsafe {
            ffi::sqlite3_prepare_v2(db, sql.as_ptr().cast(), -1, &raw mut st, ptr::null_mut())
        };
        if code == ffi::SQLITE_OK {
            // SAFETY: the statement prepared above, finalized once.
            unsafe {
                ffi::sqlite3_step(st);
                code = ffi::sqlite3_finalize(st);
            }
        }
        code
    });
    if code != ffi::SQLITE_OK {
        util::set_error_from_db(rt, db);
        return Err(pending(rt));
    }
    Ok(())
}

/// `bind_param`: binds one adapted parameter; `SQLITE_ERROR` with an exception pending when
/// Python fails.
fn bind_param(rt: &mut Rt, st: *mut Stmt, pos: c_int, parameter: Value) -> c_int {
    if parameter.is_none() {
        // SAFETY: a prepared statement; SQLite checks the index.
        return unsafe { ffi::sqlite3_bind_null(st, pos) };
    }
    if rt.has_type_flags(parameter, TypeFlags::INT_SUBCLASS) {
        return match long_as_int64(rt, parameter) {
            // SAFETY: as above.
            Ok(value) => unsafe { ffi::sqlite3_bind_int64(st, pos, value) },
            Err(_) => ffi::SQLITE_ERROR,
        };
    }
    if rt.has_type_flags(parameter, TypeFlags::FLOAT_SUBCLASS) {
        let value = float::value_of(rt, parameter);
        // SAFETY: as above.
        return unsafe { ffi::sqlite3_bind_double(st, pos, value) };
    }
    if rt.has_type_flags(parameter, TypeFlags::STR_SUBCLASS) {
        let Ok(text) = utf8(rt, parameter) else {
            return ffi::SQLITE_ERROR;
        };
        let Ok(length) = c_int::try_from(text.len()) else {
            let _ = rt.raise(Exc::OverflowError, "string longer than INT_MAX bytes");
            return ffi::SQLITE_ERROR;
        };
        // SAFETY: as above; SQLite copies the text (`SQLITE_TRANSIENT`).
        return unsafe {
            ffi::sqlite3_bind_text(st, pos, text.as_ptr().cast(), length, ffi::TRANSIENT)
        };
    }
    match buffer::supports(rt, parameter) {
        Err(_) => ffi::SQLITE_ERROR,
        Ok(true) => {
            let bound = super::with_simple_buffer(rt, parameter, |data| {
                let length = c_int::try_from(data.len()).ok()?;
                // SAFETY: as above; SQLite copies the data (`SQLITE_TRANSIENT`).
                Some(unsafe {
                    ffi::sqlite3_bind_blob(st, pos, data.as_ptr().cast(), length, ffi::TRANSIENT)
                })
            });
            match bound {
                Err(_) => ffi::SQLITE_ERROR,
                Ok(Some(code)) => code,
                Ok(None) => {
                    let _ = rt.raise(Exc::OverflowError, "BLOB longer than INT_MAX bytes");
                    ffi::SQLITE_ERROR
                }
            }
        }
        Ok(false) => {
            let _ = raise(
                rt,
                DbError::ProgrammingError,
                format!(
                    "Error binding parameter {pos}: type '{}' is not supported",
                    rt.type_name(parameter)
                ),
            );
            ffi::SQLITE_ERROR
        }
    }
}

/// `need_adapt`: whether a parameter goes through the adapters.
fn need_adapt(rt: &mut Rt, parameter: Value) -> bool {
    if state(rt, &BASE_TYPE_ADAPTED) == Value::TRUE {
        return true;
    }
    ![
        BuiltinType::Int,
        BuiltinType::Float,
        BuiltinType::Str,
        BuiltinType::ByteArray,
    ]
    .into_iter()
    .any(|builtin| rt.is_exact(parameter, builtin))
}

/// Adapts and binds parameter `pos`; on a SQLite failure raises the connection's error
/// chained to the Python one.
fn bind_one(rt: &mut Rt, st: *mut Stmt, pos: c_int, parameter: Value) -> PyResult<()> {
    let adapted = if need_adapt(rt, parameter) {
        let protocol = registered(rt, &PREPARE_PROTOCOL_TYPE).value(rt);
        microprotocols::adapt(rt, parameter, protocol, Some(parameter))?
    } else {
        parameter
    };
    let code = bind_param(rt, st, pos, adapted);
    if code != ffi::SQLITE_OK {
        let earlier = rt.take_exception();
        // SAFETY: a prepared statement.
        let db = unsafe { ffi::sqlite3_db_handle(st) };
        util::set_error_from_db(rt, db);
        chain(rt, earlier);
        if rt.is_pending() {
            return Err(rt.raised());
        }
    }
    Ok(())
}

/// `bind_parameters`.
fn bind_parameters(rt: &mut Rt, st: *mut Stmt, parameters: Value, indexed: bool) -> PyResult<()> {
    // SAFETY: a prepared statement (null counts zero).
    let needed = unsafe { ffi::sqlite3_bind_parameter_count(st) };
    let exact_tuple = Gc::<tuple::Tuple>::exact(parameters);
    let exact_list = Gc::<list::List>::exact(parameters);
    let is_dict = rt.has_type_flags(parameters, TypeFlags::DICT_SUBCLASS);
    if exact_tuple.is_some()
        || exact_list.is_some()
        || (!is_dict && container::sequence_item(rt.type_of(parameters)))
    {
        let count = match (exact_tuple, exact_list) {
            (Some(items), _) => tuple::len(items),
            (_, Some(items)) => list::len(items),
            _ => container::len(rt, parameters)?,
        };
        if count != needed as usize {
            return Err(raise(
                rt,
                DbError::ProgrammingError,
                format!(
                    "Incorrect number of bindings supplied. The current statement uses {needed}, and there are {count} supplied."
                ),
            ));
        }
        for index in 0..count {
            let pos = index as c_int + 1;
            // SAFETY: as above; the name stays valid while the statement lives.
            if !indexed
                && let Some(name) = unsafe { c_bytes(ffi::sqlite3_bind_parameter_name(st, pos)) }
                && name.first() != Some(&b'?')
            {
                return Err(raise(
                    rt,
                    DbError::ProgrammingError,
                    format!(
                        "Binding {pos} ('{}') is a named parameter, but you supplied a sequence which requires nameless (qmark) placeholders.",
                        String::from_utf8_lossy(name)
                    ),
                ));
            }
            let parameter = match (exact_tuple, exact_list) {
                (Some(items), _) => tuple::item(items, index),
                (_, Some(items)) => list::item_at(items, index)
                    .ok_or_else(|| rt.raise(Exc::IndexError, "list index out of range"))?,
                _ => {
                    let key = int::from_i64(rt, index as i64)?;
                    container::getitem(rt, parameters, key)?
                }
            };
            bind_one(rt, st, pos, parameter)?;
        }
        Ok(())
    } else if is_dict {
        for pos in 1..=needed {
            // SAFETY: as above.
            let Some(name) = (unsafe { c_bytes(ffi::sqlite3_bind_parameter_name(st, pos)) }) else {
                return Err(raise(
                    rt,
                    DbError::ProgrammingError,
                    format!(
                        "Binding {pos} has no name, but you supplied a dictionary (which has only names)."
                    ),
                ));
            };
            // Skip the first character (the colon).
            let key = &name[1..];
            let key_text = str_from_utf8(rt, key)?;
            let parameter = match container::getitem(rt, parameters, key_text) {
                Ok(parameter) => parameter,
                Err(_) if rt.catch(Exc::KeyError) => {
                    return Err(raise(
                        rt,
                        DbError::ProgrammingError,
                        format!(
                            "You did not supply a value for binding parameter :{}.",
                            String::from_utf8_lossy(key)
                        ),
                    ));
                }
                Err(raised) => return Err(raised),
            };
            bind_one(rt, st, pos, parameter)?;
        }
        Ok(())
    } else {
        Err(raise(
            rt,
            DbError::ProgrammingError,
            "parameters are of unsupported type",
        ))
    }
}

/// How the body of `_pysqlite_query_execute` failed.
enum Failure {
    /// An exception is pending (CPython's `error:` label).
    Raised,
    /// `stmt_reset` failed with nothing pending (`reset_failure:`).
    Reset,
}

impl From<Raised> for Failure {
    fn from(_: Raised) -> Self {
        Self::Raised
    }
}

/// `PyIter_Check`: the type implements `__next__`.
fn is_iterator(rt: &mut Rt, value: Value) -> PyResult<bool> {
    let next = name(rt, "__next__")?;
    let next = Gc::<objects::string::Str>::downcast(next).expect("str");
    Ok(objects::mro::lookup(rt.type_of(value), next).is_some())
}

/// The body of `_pysqlite_query_execute` between locking and the exits. `roots` keeps the
/// parameter iterator and the current parameters reachable while Python runs.
fn execute_locked(
    rt: &mut Rt,
    roots: &mut abi::RootSlots<'_>,
    this: Value,
    multiple: bool,
    operation: Value,
    second: Option<Value>,
) -> Result<(), Failure> {
    let cur = cursor(&this);
    let owner = owner_of(this);
    let conn = connection::connection(&owner);
    let iterator = if multiple {
        let second = second.expect("executemany passes parameters");
        if is_iterator(rt, second)? {
            second
        } else {
            container::iter(rt, second)?
        }
    } else {
        Value::NONE
    };
    roots.set(0, iterator);
    let mut single = if multiple {
        None
    } else {
        Some(match second {
            Some(parameters) => parameters,
            None => tuple::from_slice(rt, &[])?,
        })
    };
    cur.description.set(Value::NONE);
    let previous = cur.statement.get();
    if !previous.is_none() && statement::reset(previous) != ffi::SQLITE_OK {
        return Err(Failure::Reset);
    }
    let indexed = statement::statement(&operation).is_some();
    let mut stmt = if indexed {
        let st = handle_of(&operation);
        // SAFETY: a non-null handle belongs to a live, registered statement. A
        // cursor may not borrow a statement held by another cursor or connection.
        if st.is_null() || unsafe { ffi::sqlite3_db_handle(st) != conn.db() || ffi::sqlite3_stmt_busy(st) != 0 } {
            return Err(raise(rt, DbError::ProgrammingError, "SQLite statement is unavailable").into());
        }
        operation
    } else {
        conn.release_abandoned_statements(rt);
        call::call(rt, conn.statement_cache(), &[operation], Value::NONE)?
    };
    set_statement(rt, this, stmt);
    if statement::statement(&stmt).is_none() {
        return Err(rt
            .raise(Exc::TypeError, "statement cache returned a non-statement")
            .into());
    }
    let mut st = handle_of(&stmt);
    // SAFETY: a prepared statement (null is read-only and idle).
    if multiple && unsafe { ffi::sqlite3_stmt_readonly(st) } != 0 {
        return Err(raise(
            rt,
            DbError::ProgrammingError,
            "executemany() can only execute DML statements.",
        )
        .into());
    }
    // SAFETY: as above.
    if unsafe { ffi::sqlite3_stmt_busy(st) } != 0 {
        stmt = statement::create(rt, owner, operation)?;
        set_statement(rt, this, stmt);
        st = handle_of(&stmt);
    }
    if statement::reset(stmt) != ffi::SQLITE_OK {
        return Err(Failure::Reset);
    }
    let is_dml = statement::statement(&stmt).is_some_and(|statement| statement.is_dml);
    cur.rowcount.set(if is_dml { 0 } else { -1 });
    // A transaction starts implicitly before a DML statement (SELECT is the exception,
    // bpo-9924).
    // SAFETY: an open connection.
    let autocommitting = unsafe { ffi::sqlite3_get_autocommit(conn.db()) } != 0;
    if conn.autocommit() == Autocommit::Legacy
        && conn.isolation_level().is_some()
        && is_dml
        && autocommitting
    {
        begin_transaction(rt, conn)?;
    }
    loop {
        let parameters = if multiple {
            match container::next(rt, iterator)? {
                Some(parameters) => parameters,
                None => break,
            }
        } else {
            match single.take() {
                Some(parameters) => parameters,
                None => break,
            }
        };
        roots.set(1, parameters);
        bind_parameters(rt, st, parameters, indexed)?;
        // SAFETY: a prepared statement with its parameters bound.
        let code = with_rt(rt, || unsafe { ffi::sqlite3_step(st) });
        if code != ffi::SQLITE_DONE && code != ffi::SQLITE_ROW {
            return step_failed(rt, conn);
        }
        if rt.is_pending() {
            // A collation callback failed during the step.
            return Err(Failure::Raised);
        }
        if indexed {
            statement::refresh_columns(rt, stmt)?;
        } else if build_row_cast_map(rt, this, conn, st).is_err() {
            format_from_cause(
                rt,
                DbError::OperationalError,
                "Error while building row_cast_map",
            );
            return Err(Failure::Raised);
        }
        // SAFETY: a prepared statement.
        let columns = unsafe { ffi::sqlite3_column_count(st) };
        if !indexed && cur.description.get().is_none() && columns > 0 {
            let description = rooted(rt, columns as usize, |rt, slots| {
                for (index, slot) in slots.cells().iter().enumerate() {
                    // SAFETY: a valid column; the name stays valid until the statement changes.
                    let Some(column_name) =
                        (unsafe { c_bytes(ffi::sqlite3_column_name(st, index as c_int)) })
                    else {
                        return Err(rt.raise(Exc::MemoryError, objects::ErrArg::Empty));
                    };
                    let column_name = build_column_name(rt, conn, column_name)?;
                    let none = Value::NONE;
                    slot.set(tuple::from_slice(
                        rt,
                        &[column_name, none, none, none, none, none, none],
                    )?);
                }
                tuple::from_slice(rt, slots)
            })?;
            store(rt, this, &cur.description, description);
        }
        if code == ffi::SQLITE_DONE {
            if is_dml {
                // SAFETY: an open connection.
                let changes = unsafe { ffi::sqlite3_changes(conn.db()) };
                cur.rowcount.set(cur.rowcount.get() + i64::from(changes));
            }
            if statement::reset(stmt) != ffi::SQLITE_OK {
                return Err(Failure::Reset);
            }
        } else if !multiple && writes(st) {
            save_rows(rt, cur, conn, stmt, st)?;
            break;
        }
    }
    if !multiple {
        // SAFETY: an open connection.
        let rowid = unsafe { ffi::sqlite3_last_insert_rowid(conn.db()) };
        let rowid = int::from_i64(rt, rowid)?;
        store(rt, this, &cur.lastrowid, rowid);
    }
    Ok(())
}

/// A step failed with `SQLITE_ERROR` or worse: reports an exception a callback left pending
/// (or clears it) and raises the connection's error. With nothing raised, CPython's
/// `goto error` returns the cursor.
fn step_failed(rt: &mut Rt, conn: &Connection) -> Result<(), Failure> {
    if rt.is_pending() {
        // An exception raised in a user-defined callback.
        if callback_tracebacks(rt) {
            // SAFETY: native entry points receive the executing thread's linked runtime.
            vm::program::print_pending_error(unsafe { vm::VmThread::from_rt(rt) });
        } else {
            rt.clear_exception();
        }
    }
    util::set_error_from_db(rt, conn.db());
    if rt.is_pending() {
        Err(Failure::Raised)
    } else {
        Ok(())
    }
}

/// Whether the prepared statement `st` may write (`sqlite3_stmt_readonly` is false): DML,
/// DDL, `PRAGMA`s.
fn writes(st: *mut Stmt) -> bool {
    // SAFETY: a prepared statement.
    unsafe { ffi::sqlite3_stmt_readonly(st) == 0 }
}

/// Steps a writing statement that returned its first row (`st`, of `stmt`) to the end,
/// keeping copies of its rows on the cursor, and resets it. CPython leaves such a statement
/// on its row until the rows are fetched or the cursor dies, which reference counting makes
/// immediate when nobody keeps the cursor (`dbm.sqlite3` drops the cursor of
/// `PRAGMA journal_mode = wal` unfetched); a statement left running holds a read
/// transaction, so the connection's later autocommit writes would not commit until the
/// collector reclaimed the cursor. SQLite makes every change of a writing statement during
/// its first step and buffers `RETURNING` rows itself, so copying the rows changes nothing
/// a program can see. Errors of the later steps raise here instead of at the fetch.
fn save_rows(
    rt: &mut Rt,
    cur: &Cursor,
    conn: &Connection,
    stmt: Value,
    st: *mut Stmt,
) -> Result<(), Failure> {
    let mut rows = VecDeque::new();
    let code = loop {
        // SAFETY: a statement on a row.
        let count = unsafe { ffi::sqlite3_data_count(st) };
        let mut row = SavedRow(Vec::with_capacity(count.max(0) as usize));
        for column in 0..count {
            // SAFETY: a valid column of the current row; `sqlite3_value_dup` accepts the
            // unprotected value `sqlite3_column_value` returns.
            let value = unsafe { ffi::sqlite3_value_dup(ffi::sqlite3_column_value(st, column)) };
            row.0.push(value);
        }
        if row.0.iter().any(|value| value.is_null()) {
            return Err(rt.raise(Exc::MemoryError, objects::ErrArg::Empty).into());
        }
        rows.push_back(row);
        // SAFETY: the statement that produced the row.
        let code = with_rt(rt, || unsafe { ffi::sqlite3_step(st) });
        if rt.is_pending() && (code == ffi::SQLITE_ROW || code == ffi::SQLITE_DONE) {
            // A collation callback failed during the step.
            return Err(Failure::Raised);
        }
        if code != ffi::SQLITE_ROW {
            break code;
        }
    };
    if code != ffi::SQLITE_DONE {
        return step_failed(rt, conn);
    }
    let changes = if statement::statement(&stmt).is_some_and(|statement| statement.is_dml) {
        // SAFETY: an open connection.
        i64::from(unsafe { ffi::sqlite3_changes(conn.db()) })
    } else {
        0
    };
    if statement::reset(stmt) != ffi::SQLITE_OK {
        return Err(Failure::Reset);
    }
    *cur.saved.borrow_mut() = Some(Saved { rows, changes });
    Ok(())
}

/// `_pysqlite_query_execute`: runs `operation` once with `parameters`, or (`multiple`) once
/// per item of the iterable `parameters`; returns the cursor.
pub(super) fn query_execute(
    rt: &mut Rt,
    this: Value,
    multiple: bool,
    operation: Value,
    parameters: Option<Value>,
) -> PyResult<Value> {
    check_cursor(rt, this)?;
    let cur = cursor(&this);
    cur.locked.set(true);
    let result = rooted(rt, 2, |rt, roots| {
        execute_locked(rt, roots, this, multiple, operation, parameters)
    });
    cur.locked.set(false);
    match result {
        Ok(()) if !rt.is_pending() => {
            let stmt = cur.statement.get();
            if !stmt.is_none()
                && cur.saved.borrow().is_none()
                // SAFETY: the cursor's prepared statement.
                && unsafe { ffi::sqlite3_stmt_busy(handle_of(&stmt)) } == 0
            {
                set_statement(rt, this, Value::NONE);
            }
            Ok(this)
        }
        Ok(()) | Err(Failure::Raised) => {
            let stmt = cur.statement.get();
            if !stmt.is_none() {
                let st = handle_of(&stmt);
                // SAFETY: the statement's connection (null for a null statement, whose
                // error code then reads as SQLITE_NOMEM, as in C).
                let state = unsafe { ffi::sqlite3_errcode(ffi::sqlite3_db_handle(st)) };
                // `stmt_reset` may return an error set before, by Python or SQLite.
                let code = statement::reset(stmt);
                set_statement(rt, this, Value::NONE);
                if state == ffi::SQLITE_OK && code != ffi::SQLITE_OK {
                    let _ = cannot_reset(rt, true);
                }
            }
            cur.rowcount.set(-1);
            Err(pending(rt))
        }
        Err(Failure::Reset) => {
            cur.rowcount.set(-1);
            set_statement(rt, this, Value::NONE);
            Err(cannot_reset(rt, false))
        }
    }
}

/// Execute a prepared Bun statement with one value per SQLite bind index. DB-API's
/// ordinary execute path takes SQL text and rejects positional binds for named slots.
pub(super) fn bun_execute(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    if !instance_of(rt, args[0], &super::CURSOR_TYPE)
        || statement::statement(&args[1]).is_none()
        || Gc::<list::List>::exact(args[2]).is_none()
    {
        return Err(rt.raise(Exc::TypeError, "expected a cursor, prepared statement and parameter list"));
    }
    query_execute(rt, args[0], false, args[1], Some(args[2]))
}

/// The JS result representation depends on the SQLite storage class, not on whether
/// a Python number happens to fit in the VM's immediate int range.
fn bun_int(rt: &mut Rt, n: i64, safe: bool) -> PyResult<Value> {
    if safe {
        let int = int::from_i64(rt, n)?;
        vm::js_runtime::napi_api::bigint(rt, int)
    } else {
        Ok(vm::js_runtime::napi_api::integer(n))
    }
}

#[derive(Clone, Copy)]
struct BunRow { safe: bool, values: bool, raw: bool }

impl BunRow {
    fn read(self, rt: &mut Rt, this: Value, columns: &Columns<'_>) -> PyResult<Value> {
        let stmt = cursor(&this).statement.get();
        let st = handle_of(&stmt);
        let owner = owner_of(this);
        let db = connection::connection(&owner).db();
        rooted(rt, columns.count() as usize, |rt, values| {
            for (i, slot) in values.cells().iter().enumerate() {
                let i = i as c_int;
                slot.set(match columns.kind(i) {
                    ffi::SQLITE_NULL => Value::NONE,
                    ffi::SQLITE_INTEGER if self.raw => {
                        vm::js_runtime::buffers::uint8_from_vec(rt, columns.int64(i).to_ne_bytes().to_vec())?
                    }
                    ffi::SQLITE_FLOAT if self.raw => {
                        vm::js_runtime::buffers::uint8_from_vec(rt, columns.double(i).to_ne_bytes().to_vec())?
                    }
                    ffi::SQLITE_INTEGER => bun_int(rt, columns.int64(i), self.safe)?,
                    ffi::SQLITE_FLOAT => Value::from_f64(columns.double(i)),
                    kind => {
                        let text = kind == ffi::SQLITE_TEXT;
                        let ptr = if text { columns.text(i) } else { columns.blob(i).cast() };
                        // SAFETY: the cursor owns the live row or a sqlite3_value_dup copy.
                        if ptr.is_null() && unsafe { ffi::sqlite3_errcode(db) } == ffi::SQLITE_NOMEM {
                            return Err(rt.raise(Exc::MemoryError, objects::ErrArg::Empty));
                        }
                        let data = unsafe { raw_bytes(ptr, columns.bytes(i)) };
                        if text && !self.raw {
                            match str_from_utf8(rt, data) {
                                Err(_) if rt.pending_matches(Exc::UnicodeDecodeError) => {
                                    rt.clear_exception();
                                    return Err(undecodable_text(rt, st, i, ptr));
                                }
                                result => result?,
                            }
                        } else {
                            vm::js_runtime::buffers::uint8_from_vec(rt, data.to_vec())?
                        }
                    }
                });
            }
            if self.values { list::from_slice(rt, values) }
            else { statement::row_object(rt, stmt, values) }
        })
    }
}

/// Eager executions borrow a reusable cursor. Release its statement and locks before
/// returning (including on conversion errors or after reading only the first row).
pub(super) fn bun_query(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    if !args[3].is_int() || !(0..=4).contains(&args[3].as_int()) {
        return Err(rt.raise(Exc::ValueError, "invalid SQLite result mode"));
    }
    let mode = args[3].as_int();
    let cursor_value = bun_execute(rt, this, &args[..3])?;
    let cur = cursor(&cursor_value);
    let safe = args[4] == Value::TRUE;
    let projection = Some(BunRow { safe, values: matches!(mode, 2 | 4), raw: mode == 4 });
    let result = (|| match mode {
        0 => Ok(iternext_as(rt, cursor_value, projection)?.unwrap_or(Value::NONE)),
        1 | 2 | 4 => rooted(rt, 1, |rt, root| {
            let rows = list::with_capacity(rt, 0)?;
            root.set(0, rows.value(rt));
            while let Some(row) = iternext_as(rt, cursor_value, projection)? {
                list::append(rt, rows, row)?;
            }
            Ok(root[0])
        }),
        _ => {
            let n = int::to_i64(cur.lastrowid.get()).expect("SQLite rowid is an i64");
            bun_int(rt, n, safe)
        }
    })();
    let stmt = cur.statement.get();
    if !stmt.is_none() {
        let code = statement::reset(stmt);
        set_statement(rt, cursor_value, Value::NONE);
        if code != ffi::SQLITE_OK && result.is_ok() { return Err(cannot_reset(rt, false)); }
    }
    result
}

pub(super) fn bun_next(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    if !instance_of(rt, args[0], &super::CURSOR_TYPE) {
        return Err(rt.raise(Exc::TypeError, "expected a SQLite cursor"));
    }
    let projection = Some(BunRow { safe: args[1] == Value::TRUE, values: false, raw: false });
    Ok(iternext_as(rt, args[0], projection)?.unwrap_or(Value::NONE))
}

/// Checks the `sql: unicode` argument of `execute`/`executemany`.
fn sql_argument(rt: &mut Rt, function: &str, sql: Value) -> PyResult<()> {
    if rt.has_type_flags(sql, TypeFlags::STR_SUBCLASS) {
        Ok(())
    } else {
        Err(bad_argument(rt, function, "argument 1", "str", sql))
    }
}

/// `Cursor.execute(sql, parameters=(), /)`.
fn execute(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    sql_argument(rt, "execute", args[0])?;
    query_execute(rt, this, false, args[0], args.get(1).copied())
}

/// `Cursor.executemany(sql, seq_of_parameters, /)`.
fn executemany(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    sql_argument(rt, "executemany", args[0])?;
    query_execute(rt, this, true, args[0], Some(args[1]))
}

/// `Cursor.executescript(sql_script, /)`.
fn executescript(rt: &mut Rt, this: Value, script: Value) -> PyResult<Value> {
    let script = super::c_string(rt, "executescript", "argument", script)?;
    check_cursor(rt, this)?;
    let owner = owner_of(this);
    let conn = connection::connection(&owner);
    let db = conn.db();
    let script = script.as_bytes_with_nul();
    let total = script.len() - 1;
    // SAFETY: an open connection; a negative limit only queries.
    let max_length = unsafe { ffi::sqlite3_limit(db, ffi::SQLITE_LIMIT_SQL_LENGTH, -1) };
    if total > max_length as usize {
        return Err(raise(rt, DbError::DataError, "query string is too large"));
    }
    // Commit if needed.
    // SAFETY: an open connection.
    if conn.autocommit() == Autocommit::Legacy && unsafe { ffi::sqlite3_get_autocommit(db) } == 0 {
        // SAFETY: an open connection and a NUL-terminated statement.
        let code = with_rt(rt, || unsafe {
            ffi::sqlite3_exec(
                db,
                c"COMMIT".as_ptr(),
                None,
                ptr::null_mut(),
                ptr::null_mut(),
            )
        });
        if code != ffi::SQLITE_OK {
            util::set_error_from_db(rt, db);
            return Err(pending(rt));
        }
    }
    let mut offset = 0;
    loop {
        let rest = &script[offset..];
        let mut tail: *const c_char = ptr::null();
        let code = with_rt(rt, || {
            let mut st: *mut Stmt = ptr::null_mut();
            // SAFETY: `rest` is NUL-terminated and `rest.len()` bytes long.
            let mut code = unsafe {
                ffi::sqlite3_prepare_v2(
                    db,
                    rest.as_ptr().cast(),
                    rest.len() as c_int,
                    &raw mut st,
                    &raw mut tail,
                )
            };
            if code == ffi::SQLITE_OK {
                loop {
                    // SAFETY: the statement prepared above (null steps to MISUSE).
                    code = unsafe { ffi::sqlite3_step(st) };
                    if code != ffi::SQLITE_ROW {
                        break;
                    }
                }
                // SAFETY: finalized once (null is a no-op).
                code = unsafe { ffi::sqlite3_finalize(st) };
            }
            code
        });
        if code != ffi::SQLITE_OK {
            util::set_error_from_db(rt, db);
            return Err(pending(rt));
        }
        // SAFETY: `tail` points into `rest`, at or before its NUL.
        let consumed = unsafe { tail.cast::<u8>().offset_from(rest.as_ptr()) } as usize;
        offset += consumed;
        if script[offset] == 0 {
            break;
        }
    }
    Ok(this)
}

/// `pysqlite_cursor_iternext`: the next row, or `None` when exhausted.
fn iternext(rt: &mut Rt, this: Value) -> PyResult<Option<Value>> {
    iternext_as(rt, this, None)
}

fn iternext_as(rt: &mut Rt, this: Value, projection: Option<BunRow>) -> PyResult<Option<Value>> {
    check_cursor(rt, this)?;
    let cur = cursor(&this);
    let stmt = cur.statement.get();
    if stmt.is_none() {
        return Ok(None);
    }
    let st = handle_of(&stmt);
    let saved = cur.saved.borrow_mut().as_mut().map(|saved| {
        let row = saved.rows.pop_front().expect("saved rows are never empty");
        (row, saved.rows.is_empty(), saved.changes)
    });
    // GH-80254: prevent recursive use of cursors.
    cur.locked.set(true);
    let columns = match &saved {
        Some((row, ..)) => Columns::Saved(row),
        None => Columns::Live(st),
    };
    let row = match projection {
        Some(projection) => projection.read(rt, this, &columns),
        None => fetch_one_row(rt, this, &columns),
    };
    // Preserve DB-API's callback behavior. Bun reuses this cursor, so also keep it
    // locked while stepping: a callback must not restart the suspended execution.
    if projection.is_none() {
        cur.locked.set(false);
    }
    let result = row.and_then(|row| rooted(rt, 1, |rt, roots| {
        // The step can release the GIL and collect before the caller sees this row.
        roots.set(0, row);
        finish_row(rt, this, stmt, st, saved, row)
    }));
    cur.locked.set(false);
    result
}

fn finish_row(
    rt: &mut Rt,
    this: Value,
    stmt: Value,
    st: *mut Stmt,
    saved: Option<(SavedRow, bool, i64)>,
    row: Value,
) -> PyResult<Option<Value>> {
    let cur = cursor(&this);
    let owner = owner_of(this);
    let conn = connection::connection(&owner);
    let (code, changes) = match saved {
        Some((_, last, changes)) => {
            let code = if last {
                ffi::SQLITE_DONE
            } else {
                ffi::SQLITE_ROW
            };
            (code, Some(changes))
        }
        // SAFETY: the statement that produced the row.
        None => (with_rt(rt, || unsafe { ffi::sqlite3_step(st) }), None),
    };
    if code == ffi::SQLITE_DONE {
        if statement::statement(&stmt).is_some_and(|statement| statement.is_dml) {
            // SAFETY: an open connection.
            let changes =
                changes.unwrap_or_else(|| unsafe { ffi::sqlite3_changes(conn.db()) }.into());
            cur.rowcount.set(changes);
        }
        let code = statement::reset(stmt);
        set_statement(rt, this, Value::NONE);
        if code != ffi::SQLITE_OK {
            return Err(cannot_reset(rt, false));
        }
    } else if code != ffi::SQLITE_ROW {
        let code = util::set_error_from_db(rt, conn.db());
        let reset_code = statement::reset(stmt);
        set_statement(rt, this, Value::NONE);
        if code == ffi::SQLITE_OK && reset_code != ffi::SQLITE_OK {
            return Err(cannot_reset(rt, false));
        }
        return if rt.is_pending() {
            Err(rt.raised())
        } else {
            Ok(None)
        };
    }
    if rt.is_pending() {
        return Err(rt.raised());
    }
    let factory = cur.row_factory.get();
    if factory.is_none() {
        Ok(Some(row))
    } else {
        call::call(rt, factory, &[this, row], Value::NONE).map(Some)
    }
}

/// `Cursor.__next__`.
fn next(rt: &mut Rt, this: Value) -> PyResult<Value> {
    iternext(rt, this)?.ok_or_else(|| rt.raise(Exc::StopIteration, objects::ErrArg::Empty))
}

/// `Cursor.__iter__`: the cursor itself.
const fn iterate(_: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(this)
}

/// `Cursor.fetchone()`.
fn fetchone(rt: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(iternext(rt, this)?.unwrap_or(Value::NONE))
}

/// `_PyLong_UInt32_Converter`.
fn uint32(rt: &mut Rt, value: Value) -> PyResult<u32> {
    let exact = number::index(rt, value)?;
    if int::is_negative(exact) {
        return Err(rt.raise(Exc::ValueError, "Cannot convert negative int"));
    }
    int::to_i64(exact)
        .and_then(|value| u32::try_from(value).ok())
        .ok_or_else(|| rt.raise(Exc::OverflowError, "Python int too large for C uint32_t"))
}

static FETCHMANY: Signature = Signature {
    name: "fetchmany",
    qualified: "Cursor.fetchmany",
    params: &["size"],
    positional_only: 0,
    positional: 1,
    required: 0,
};

/// `Cursor.fetchmany(size=cursor.arraysize)`.
fn fetchmany(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [size] = clinic::bind(rt, &FETCHMANY, args, names)?;
    let mut remaining = if size.is_missing() {
        cursor(&this).arraysize.get()
    } else {
        uint32(rt, size)?
    };
    let result = list::from_slice(rt, &[])?;
    let items = Gc::<list::List>::downcast(result).expect("list");
    while remaining > 0 {
        let Some(row) = iternext(rt, this)? else {
            break;
        };
        list::append(rt, items, row)?;
        remaining -= 1;
    }
    Ok(result)
}

/// `Cursor.fetchall()`.
fn fetchall(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let result = list::from_slice(rt, &[])?;
    let items = Gc::<list::List>::downcast(result).expect("list");
    while let Some(row) = iternext(rt, this)? {
        list::append(rt, items, row)?;
    }
    Ok(result)
}

/// `Cursor.setinputsizes(sizes, /)`: a no-op required by the DB-API.
const fn setinputsizes(_: &mut Rt, _: Value, _: Value) -> PyResult<Value> {
    Ok(Value::NONE)
}

/// `Cursor.setoutputsize(size, column=None, /)`: a no-op required by the DB-API.
const fn setoutputsize(_: &mut Rt, _: Value, _: &[Value]) -> PyResult<Value> {
    Ok(Value::NONE)
}

/// `Cursor.close()`.
fn close(rt: &mut Rt, this: Value) -> PyResult<Value> {
    check_cursor_locked(rt, this)?;
    let cur = cursor(&this);
    let owner = cur.connection.get();
    if owner.is_none() {
        return Err(raise(
            rt,
            DbError::ProgrammingError,
            "Base Cursor.__init__ not called.",
        ));
    }
    check_thread_connection(rt, &owner)?;
    let stmt = cur.statement.get();
    if !stmt.is_none() {
        let code = statement::reset(stmt);
        // Clear the statement even when the reset failed: a leak beats a double free.
        set_statement(rt, this, Value::NONE);
        if code != ffi::SQLITE_OK {
            return Err(cannot_reset(rt, false));
        }
    }
    cur.closed.set(true);
    Ok(Value::NONE)
}

fn get_arraysize(rt: &mut Rt, this: Value) -> PyResult<Value> {
    int::from_i64(rt, i64::from(cursor(&this).arraysize.get()))
}

fn set_arraysize(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let Some(value) = value else {
        return Err(rt.raise(
            Exc::AttributeError,
            "attribute 'arraysize' of 'sqlite3.Cursor' objects cannot be deleted",
        ));
    };
    let size = uint32(rt, value)?;
    cursor(&this).arraysize.set(size);
    Ok(())
}

fn get_row_factory(_: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(cursor(&this).row_factory.get())
}

fn set_row_factory_attribute(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let Some(value) = value else {
        return Err(rt.raise(Exc::AttributeError, "cannot delete row_factory attribute"));
    };
    set_row_factory(rt, this, value);
    Ok(())
}

fn get_connection(_: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(cursor(&this).connection.get())
}

fn get_description(_: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(cursor(&this).description.get())
}

fn get_lastrowid(_: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(cursor(&this).lastrowid.get())
}

fn get_rowcount(rt: &mut Rt, this: Value) -> PyResult<Value> {
    int::from_i64(rt, cursor(&this).rowcount.get())
}

/// The namespace of `Cursor`.
pub(super) static METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(new)),
    MethodDef::method("__init__", NativeFn::Keywords(init)),
    MethodDef::method("__iter__", NativeFn::NoArgs(iterate)),
    MethodDef::method("__next__", NativeFn::NoArgs(next)),
    MethodDef::method("close", NativeFn::NoArgs(close)).with_doc(docs::CURSOR_CLOSE),
    MethodDef::method(
        "executemany",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: executemany,
        },
    )
    .with_doc(docs::CURSOR_EXECUTEMANY),
    MethodDef::method("executescript", NativeFn::OneArg(executescript))
        .with_doc(docs::CURSOR_EXECUTESCRIPT),
    MethodDef::method(
        "execute",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: execute,
        },
    )
    .with_doc(docs::CURSOR_EXECUTE),
    MethodDef::method("fetchall", NativeFn::NoArgs(fetchall)).with_doc(docs::CURSOR_FETCHALL),
    MethodDef::method("fetchmany", NativeFn::Keywords(fetchmany)).with_doc(docs::CURSOR_FETCHMANY),
    MethodDef::method("fetchone", NativeFn::NoArgs(fetchone)).with_doc(docs::CURSOR_FETCHONE),
    MethodDef::method("setinputsizes", NativeFn::OneArg(setinputsizes))
        .with_doc(docs::CURSOR_SETINPUTSIZES),
    MethodDef::method(
        "setoutputsize",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: setoutputsize,
        },
    )
    .with_doc(docs::CURSOR_SETOUTPUTSIZE),
    MethodDef::getter("connection", get_connection).as_member(),
    MethodDef::getter("description", get_description).as_member(),
    MethodDef::getter("lastrowid", get_lastrowid).as_member(),
    MethodDef::getter("rowcount", get_rowcount).as_member(),
    MethodDef::getset("arraysize", get_arraysize, set_arraysize),
    MethodDef::getset("row_factory", get_row_factory, set_row_factory_attribute),
];
