//! `connection.c`: `sqlite3.Connection`, user-defined functions, aggregates, window
//! functions, collations and the authorizer, progress and trace callbacks.

use core::cell::{Cell, RefCell};
use core::ffi::{CStr, c_char, c_int, c_uint, c_void};
use core::ptr;
use std::ffi::CString;
use std::rc::{Rc, Weak};

use abi::{Value, rooted};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Rt, Type, TypeFlags, attribute, buffer,
    bytes, call, dict, float, int, list, native, number, repr, string, tuple,
};

use super::clinic::{self, Signature};
use super::ffi::{self, Db, FunctionContext, SqlValue};
use super::statement::Prepared;
use super::util::{self, long_as_int64, pending};
use super::{
    BLOB_TYPE, CONNECTION_TYPE, CURSOR_TYPE, DbError, LEGACY_TRANSACTION_CONTROL, LRU_CACHE,
    bad_argument, blob, c_string, callback_rt, callback_tracebacks, chain, cursor, docs,
    instance_of, name, raise, registered, registered_error, state, statement, store, str_from_utf8,
    str_or_none, utf8, with_rt, with_simple_buffer,
};

/// `__doc__` of the type.
pub(super) const DOC: &str = "SQLite database connection object.";

/// `enum autocommit_mode`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Autocommit {
    /// `LEGACY_TRANSACTION_CONTROL`: `isolation_level` decides.
    Legacy,
    /// `True`.
    Enabled,
    /// `False`.
    Disabled,
}

/// A Python callable SQLite calls back (`callback_context`).
///
/// SQLite owns one `Rc` of each function, aggregate, window function and collation context
/// (released by [`destructor_callback`]); the connection's registry holds another, so the
/// collector sees the callable through the connection. The trace, progress and authorizer
/// contexts are owned by their connection fields alone.
pub(super) struct Callback {
    /// The callable (function, aggregate class or callback).
    callable: Value,
    /// For aggregates: the live aggregate instances, keyed by the address of their SQLite
    /// aggregate context (which holds a nonzero marker once the instance exists).
    aggregates: Value,
    /// The registry of the owning connection, which this context leaves when destroyed.
    registry: Weak<Registry>,
}

/// The function contexts SQLite holds for one connection.
type Registry = RefCell<Vec<Rc<Callback>>>;

/// `pysqlite_Connection`.
pub(super) struct Connection {
    db: Cell<*mut Db>,
    detect_types: Cell<c_int>,
    /// `None` for autocommit mode, else the level (`""`, `"DEFERRED"`, …).
    isolation_level: Cell<Option<&'static str>>,
    autocommit: Cell<Autocommit>,
    initialized: Cell<bool>,
    statement_cache: Cell<Value>,
    /// Weak references to the blobs opened on this connection.
    blobs: Cell<Value>,
    row_factory: Cell<Value>,
    text_factory: Cell<Value>,
    trace_ctx: RefCell<Option<Rc<Callback>>>,
    progress_ctx: RefCell<Option<Rc<Callback>>>,
    authorizer_ctx: RefCell<Option<Rc<Callback>>>,
    functions: Rc<Registry>,
    /// `check_same_thread`: only the thread that opened the connection may use it.
    check_same_thread: Cell<bool>,
    /// The `threading.get_ident()` of the thread that opened the connection.
    thread_ident: Cell<i64>,
    /// The statements prepared on this connection, finalized when it closes.
    statements: RefCell<Vec<Weak<Prepared>>>,
    /// How many of those statements were still running after the last collection
    /// [`Connection::release_abandoned_statements`] ran.
    busy_survivors: Cell<usize>,
    /// Executions since that collection, and how many more of them (doubling while the same
    /// statements keep running) wait before the next one.
    busy_waited: Cell<u32>,
    busy_backoff: Cell<u32>,
}

impl Connection {
    /// The database handle; null once closed (or before `__init__`).
    pub(super) const fn db(&self) -> *mut Db {
        self.db.get()
    }

    /// `detect_types`.
    pub(super) const fn detect_types(&self) -> c_int {
        self.detect_types.get()
    }

    /// `autocommit`.
    pub(super) const fn autocommit(&self) -> Autocommit {
        self.autocommit.get()
    }

    /// `isolation_level`.
    pub(super) const fn isolation_level(&self) -> Option<&'static str> {
        self.isolation_level.get()
    }

    /// `text_factory`.
    pub(super) const fn text_factory(&self) -> Value {
        self.text_factory.get()
    }

    /// `statement_cache`.
    pub(super) const fn statement_cache(&self) -> Value {
        self.statement_cache.get()
    }

    /// Records a statement prepared on this connection, so closing it finalizes the statement
    /// even while an uncollected cursor still holds it; drops the records of statements
    /// already gone whenever the list would grow.
    pub(super) fn register_statement(&self, prepared: &Rc<Prepared>) {
        let mut statements = self.statements.borrow_mut();
        if statements.len() == statements.capacity() {
            statements.retain(|statement| statement.strong_count() > 0);
        }
        statements.push(Rc::downgrade(prepared));
    }

    /// Resets the statements that cursors nobody references left running, before this
    /// connection runs another one. CPython's reference counting resets such a statement
    /// when its cursor goes away (`PRAGMA journal_mode = wal` executed and dropped unfetched,
    /// as `dbm.sqlite3` does): while it runs it holds a read transaction, so the writes of
    /// an autocommit connection are never committed and `VACUUM` fails. When more
    /// statements run than survived the previous such collection, a young collection
    /// reclaims the unreachable cursors, whose sweep resets their statements, and a full one
    /// follows when that left the count above the survivors' (the abandoned cursor was
    /// promoted). While survivors keep running, the collection is retried after 1, 2, 4, …
    /// executions: a stale native-stack word can keep a dropped cursor alive through one.
    pub(super) fn release_abandoned_statements(&self, rt: &mut Rt) {
        let survivors = self.busy_survivors.get();
        let mut busy = self.busy_statements();
        if busy == 0 {
            self.busy_waited.set(0);
            self.busy_backoff.set(1);
        } else if busy > survivors {
            rt.heap_mut().collect_young();
            busy = self.busy_statements();
            if busy > survivors {
                rt.collect();
                busy = self.busy_statements();
            }
            self.busy_waited.set(0);
        } else {
            let waited = self.busy_waited.get() + 1;
            if waited < self.busy_backoff.get() {
                self.busy_waited.set(waited);
            } else {
                rt.collect();
                busy = self.busy_statements();
                self.busy_waited.set(0);
                self.busy_backoff
                    .set(self.busy_backoff.get().saturating_mul(2));
            }
        }
        self.busy_survivors.set(busy);
    }

    /// How many statements prepared on this connection are running (stepped, not reset).
    fn busy_statements(&self) -> usize {
        self.statements
            .borrow()
            .iter()
            .filter_map(Weak::upgrade)
            .filter(|statement| {
                let st = statement.handle();
                // SAFETY: a live prepared statement.
                !st.is_null() && unsafe { ffi::sqlite3_stmt_busy(st) } != 0
            })
            .count()
    }

    /// Finalizes every statement still alive, so `sqlite3_close_v2` closes the database at
    /// once (checkpointing a WAL, releasing its locks) instead of deferring the close until
    /// the collector reclaims their cursors, which CPython's reference counting does at once.
    fn finalize_statements(&self) {
        let statements = self.statements.take();
        for statement in statements.iter().filter_map(Weak::upgrade) {
            statement.finalize();
        }
    }
}

impl Drop for Connection {
    /// Closes a connection nobody closed (its `__del__` normally does, with the warning).
    fn drop(&mut self) {
        let db = self.db.replace(ptr::null_mut());
        if !db.is_null() {
            self.finalize_statements();
            // SAFETY: an open handle, closed once; `sqlite3_close_v2` defers the close
            // while statements, blobs or backups remain.
            unsafe { ffi::sqlite3_close_v2(db) };
        }
    }
}

fn trace_callback_context(context: &RefCell<Option<Rc<Callback>>>, tracer: &mut gc::Tracer) {
    if let Some(callback) = context.borrow().as_ref() {
        tracer.value(callback.callable);
        tracer.value(callback.aggregates);
    }
}

// SAFETY: every Python edge, including the callables in the callback contexts, is traced.
// Destruction closes the database handle, which releases only Rust-owned contexts.
unsafe impl native::NativeObject for Connection {
    fn trace(&self, tracer: &mut gc::Tracer) {
        for value in [
            self.statement_cache.get(),
            self.blobs.get(),
            self.row_factory.get(),
            self.text_factory.get(),
        ] {
            tracer.value(value);
        }
        trace_callback_context(&self.trace_ctx, tracer);
        trace_callback_context(&self.progress_ctx, tracer);
        trace_callback_context(&self.authorizer_ctx, tracer);
        for callback in self.functions.borrow().iter() {
            tracer.value(callback.callable);
            tracer.value(callback.aggregates);
        }
    }
}

/// The `Connection` payload of `value`.
pub(super) fn connection(value: &Value) -> &Connection {
    native::get::<Connection>(value).expect("a sqlite3.Connection")
}

/// `pysqlite_check_connection`.
/// `pysqlite_check_thread`: with `check_same_thread`, only the thread that opened the
/// connection may use it.
pub(super) fn check_thread(rt: &mut Rt, value: Value) -> PyResult<()> {
    let conn = connection(&value);
    let here = crate::stdlib::thread::ident();
    if conn.check_same_thread.get() && here != conn.thread_ident.get() {
        let message = format!(
            "SQLite objects created in a thread can only be used in that same thread. The \
             object was created in thread id {} and this is thread id {}.",
            conn.thread_ident.get() as u64,
            here as u64
        );
        return Err(raise(rt, DbError::ProgrammingError, message));
    }
    Ok(())
}

/// `pysqlite_check_thread` followed by [`check_connection`].
pub(super) fn check_thread_connection<'a>(
    rt: &mut Rt,
    value: &'a Value,
) -> PyResult<&'a Connection> {
    check_thread(rt, *value)?;
    check_connection(rt, value)
}

pub(super) fn check_connection<'a>(rt: &mut Rt, value: &'a Value) -> PyResult<&'a Connection> {
    let conn = connection(value);
    if !conn.initialized.get() {
        return Err(raise(
            rt,
            DbError::ProgrammingError,
            "Base Connection.__init__ not called.",
        ));
    }
    if conn.db().is_null() {
        return Err(raise(
            rt,
            DbError::ProgrammingError,
            "Cannot operate on a closed database.",
        ));
    }
    Ok(conn)
}

// ---- construction ----

fn new(rt: &mut Rt, class: Value, _: &[Value], _: Value) -> PyResult<Value> {
    let class = Gc::<Type>::downcast(class).expect("constructor receives its class");
    native::alloc(
        rt,
        class,
        Connection {
            db: Cell::new(ptr::null_mut()),
            detect_types: Cell::new(0),
            isolation_level: Cell::new(None),
            autocommit: Cell::new(Autocommit::Legacy),
            initialized: Cell::new(false),
            statement_cache: Cell::new(Value::NONE),
            blobs: Cell::new(Value::NONE),
            row_factory: Cell::new(Value::NONE),
            text_factory: Cell::new(Value::NONE),
            trace_ctx: RefCell::new(None),
            progress_ctx: RefCell::new(None),
            authorizer_ctx: RefCell::new(None),
            functions: Rc::new(RefCell::new(Vec::new())),
            check_same_thread: Cell::new(false),
            thread_ident: Cell::new(0),
            statements: RefCell::new(Vec::new()),
            busy_survivors: Cell::new(0),
            busy_waited: Cell::new(0),
            busy_backoff: Cell::new(1),
        },
    )
}

/// `get_isolation_level`.
fn isolation_level_named(rt: &mut Rt, level: &[u8]) -> PyResult<&'static str> {
    ["", "DEFERRED", "IMMEDIATE", "EXCLUSIVE"]
        .into_iter()
        .find(|candidate| level.eq_ignore_ascii_case(candidate.as_bytes()))
        .ok_or_else(|| {
            rt.raise(
                Exc::ValueError,
                "isolation_level string must be '', 'DEFERRED', 'IMMEDIATE', or 'EXCLUSIVE'",
            )
        })
}

/// `isolation_level_converter`.
fn isolation_level_converter(rt: &mut Rt, value: Value) -> PyResult<Option<&'static str>> {
    if value.is_none() {
        return Ok(None);
    }
    if !rt.has_type_flags(value, TypeFlags::STR_SUBCLASS) {
        return Err(rt.raise(Exc::TypeError, "isolation_level must be str or None"));
    }
    let text = utf8(rt, value)?;
    if text.contains(&0) {
        return Err(rt.raise(Exc::ValueError, "embedded null character"));
    }
    isolation_level_named(rt, &text).map(Some)
}

/// `autocommit_converter`.
fn autocommit_converter(rt: &mut Rt, value: Value) -> PyResult<Autocommit> {
    if value == Value::TRUE {
        return Ok(Autocommit::Enabled);
    }
    if value == Value::FALSE {
        return Ok(Autocommit::Disabled);
    }
    if rt.has_type_flags(value, TypeFlags::INT_SUBCLASS) {
        let exact = int::to_exact(rt, value)?;
        if int::to_i64(exact) == Some(LEGACY_TRANSACTION_CONTROL) {
            return Ok(Autocommit::Legacy);
        }
    }
    Err(rt.raise(
        Exc::ValueError,
        "autocommit must be True, False, or sqlite3.LEGACY_TRANSACTION_CONTROL",
    ))
}

/// `PyFloat_AsDouble` for a clinic `double` parameter.
fn double(rt: &mut Rt, value: Value, default: f64) -> PyResult<f64> {
    if value.is_missing() {
        return Ok(default);
    }
    number::as_f64(rt, value)
}

/// `new_statement_cache`: `functools.lru_cache(maxsize)(connection)`.
fn new_statement_cache(rt: &mut Rt, this: Value, size: c_int) -> PyResult<Value> {
    let lru_cache = state(rt, &LRU_CACHE);
    let size = int::from_i64(rt, i64::from(size))?;
    let inner = call::call(rt, lru_cache, &[size], Value::NONE)?;
    call::call(rt, inner, &[this], Value::NONE)
}

/// `connection_exec_stmt`: prepares, steps and finalizes `sql`.
fn exec_stmt(rt: &mut Rt, conn: &Connection, sql: &CStr) -> PyResult<()> {
    let db = conn.db();
    let length = sql.to_bytes_with_nul().len() as c_int;
    let code = with_rt(rt, || {
        let mut st: *mut ffi::Stmt = ptr::null_mut();
        // SAFETY: an open connection and a NUL-terminated statement of `length` bytes.
        let mut code = unsafe {
            ffi::sqlite3_prepare_v2(db, sql.as_ptr(), length, &raw mut st, ptr::null_mut())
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

static INIT: Signature = Signature {
    name: "Connection",
    qualified: "Connection",
    params: &[
        "database",
        "timeout",
        "detect_types",
        "isolation_level",
        "check_same_thread",
        "factory",
        "cached_statements",
        "uri",
        "autocommit",
    ],
    positional_only: 0,
    positional: 1,
    required: 1,
};

/// `Connection.__init__(database, *, timeout=5.0, detect_types=0, isolation_level='',
/// check_same_thread=True, factory=ConnectionType, cached_statements=128, uri=False,
/// autocommit=LEGACY_TRANSACTION_CONTROL)`.
fn init(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [
        database,
        timeout,
        detect_types,
        isolation_level,
        check_same_thread,
        _factory,
        cache_size,
        uri,
        autocommit,
    ] = clinic::bind(rt, &INIT, args, names)?;
    let timeout = double(rt, timeout, 5.0)?;
    let detect_types = clinic::c_int(rt, detect_types, 0)?;
    let isolation_level = if isolation_level.is_missing() {
        Some("")
    } else {
        isolation_level_converter(rt, isolation_level)?
    };
    let check_same_thread = clinic::flag(rt, check_same_thread, true)?;
    let cache_size = clinic::c_int(rt, cache_size, 128)?;
    let uri = clinic::flag(rt, uri, false)?;
    let autocommit = if autocommit.is_missing() {
        Autocommit::Legacy
    } else {
        autocommit_converter(rt, autocommit)?
    };
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let vm = unsafe { vm::VmThread::from_rt(rt) };
    crate::sys::audit(vm, "sqlite3.connect", &[database])?;
    let path = crate::stdlib::posixsubprocess::fs_path(rt, database)?;
    let conn = connection(&this);
    if conn.initialized.get() {
        conn.initialized.set(false);
        clear(this);
        connection_close(rt, &this)?;
    }
    let mut db: *mut Db = ptr::null_mut();
    let flags = ffi::SQLITE_OPEN_READWRITE
        | ffi::SQLITE_OPEN_CREATE
        | ffi::SQLITE_OPEN_FULLMUTEX
        | if uri { ffi::SQLITE_OPEN_URI } else { 0 };
    // SAFETY: a NUL-terminated path and a valid output.
    let code = with_rt(rt, || unsafe {
        ffi::sqlite3_open_v2(path.as_ptr(), &raw mut db, flags, ptr::null())
    });
    if code == ffi::SQLITE_OK {
        // SAFETY: the handle opened above.
        unsafe { ffi::sqlite3_busy_timeout(db, (timeout * 1000.0) as c_int) };
    }
    if db.is_null() && code == ffi::SQLITE_NOMEM {
        return Err(rt.raise(Exc::MemoryError, objects::ErrArg::Empty));
    }
    let opened = (|| {
        if code != ffi::SQLITE_OK {
            util::set_error_from_db(rt, db);
            return Err(pending(rt));
        }
        let cache = new_statement_cache(rt, this, cache_size)?;
        let blobs = list::from_slice(rt, &[])?;
        Ok((cache, blobs))
    })();
    let (cache, blobs) = match opened {
        Ok(parts) => parts,
        Err(raised) => {
            // No statement or other object is attached yet, so this closes at once.
            // SAFETY: the handle opened above (null is a no-op).
            unsafe { ffi::sqlite3_close(db) };
            return Err(raised);
        }
    };
    let text_factory = rt.ty(BuiltinType::Str).value(rt);
    conn.db.set(db);
    conn.check_same_thread.set(check_same_thread);
    conn.thread_ident.set(crate::stdlib::thread::ident());
    conn.detect_types.set(detect_types);
    conn.isolation_level.set(isolation_level);
    conn.autocommit.set(autocommit);
    store(rt, this, &conn.statement_cache, cache);
    store(rt, this, &conn.blobs, blobs);
    store(rt, this, &conn.row_factory, Value::NONE);
    store(rt, this, &conn.text_factory, text_factory);
    drop(conn.trace_ctx.take());
    drop(conn.progress_ctx.take());
    drop(conn.authorizer_ctx.take());
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let vm = unsafe { vm::VmThread::from_rt(rt) };
    crate::sys::audit(vm, "sqlite3.connect/handle", &[this])?;
    conn.initialized.set(true);
    if autocommit == Autocommit::Disabled {
        exec_stmt(rt, conn, c"BEGIN")?;
    }
    Ok(Value::NONE)
}

/// `connection_clear`: drops the Python references a re-initialization replaces.
fn clear(this: Value) {
    let conn = connection(&this);
    conn.statement_cache.set(Value::NONE);
    conn.blobs.set(Value::NONE);
    conn.row_factory.set(Value::NONE);
    conn.text_factory.set(Value::NONE);
}

/// `remove_callbacks`: unhooks the trace, progress and authorizer callbacks.
fn remove_callbacks(db: *mut Db) {
    // SAFETY: an open handle; clearing callbacks cannot fail.
    unsafe {
        ffi::sqlite3_trace_v2(db, ffi::SQLITE_TRACE_STMT, None, ptr::null_mut());
        ffi::sqlite3_progress_handler(db, 0, None, ptr::null_mut());
        ffi::sqlite3_set_authorizer(db, None, ptr::null_mut());
    }
}

/// `connection_close`: rolls back a transaction `autocommit=False` opened, closes the
/// handle and drops the callback contexts.
/// Re-initialization closes through here alone, leaving live cursors their statements on
/// the old database (`sqlite3_close_v2` keeps it open for them); `close()` and `__del__`
/// first finalize the statements ([`Connection::finalize_statements`]).
fn connection_close(rt: &mut Rt, this: &Value) -> PyResult<()> {
    let conn = connection(this);
    let db = conn.db();
    if db.is_null() {
        return Ok(());
    }
    // SAFETY: an open handle.
    let in_transaction = unsafe { ffi::sqlite3_get_autocommit(db) } == 0;
    let result = if conn.autocommit() == Autocommit::Disabled && in_transaction {
        exec_stmt(rt, conn, c"ROLLBACK")
    } else {
        Ok(())
    };
    conn.db.set(ptr::null_mut());
    // SAFETY: an open handle, closed once (deferred while blobs or backups remain); SQLite
    // calls back only into `destructor_callback`, which touches no Python object.
    with_rt(rt, || unsafe { ffi::sqlite3_close_v2(db) });
    drop(conn.trace_ctx.take());
    drop(conn.progress_ctx.take());
    drop(conn.authorizer_ctx.take());
    result
}

/// `repr(value)` as text, for messages of unraisable reports.
fn repr_text(rt: &mut Rt, value: Value) -> String {
    if let Ok(shown) = repr::repr(rt, value) {
        Gc::<objects::string::Str>::downcast(shown)
            .map_or_else(String::new, |text| text.to_string())
    } else {
        rt.clear_exception();
        String::from("<object repr() failed>")
    }
}

/// `Connection.__del__` (`connection_finalize`): warns about and closes an unclosed
/// connection.
fn finalize(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let earlier = rt.take_exception();
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let teardown = unsafe { vm::VmThread::from_rt(rt) }.is_finalizing();
    let db = connection(&this).db();
    if teardown && !db.is_null() {
        remove_callbacks(db);
    }
    if !db.is_null() {
        let shown = repr_text(rt, this);
        let message = format!("unclosed database in {shown}");
        let category = rt.ty(BuiltinType::ResourceWarning).value(rt);
        // SAFETY: native entry points receive the executing thread's linked runtime.
        let vm = unsafe { vm::VmThread::from_rt(rt) };
        if crate::stdlib::warnings::warn_with_source(vm, category, &message, 1, this).is_err()
            && rt.pending_matches(Exc::Warning)
        {
            rt.report_pending_unraisable(
                Value::NONE,
                &format!("Exception ignored while finalizing database connection {shown}"),
            );
        }
        rt.clear_exception();
    }
    connection(&this).finalize_statements();
    if connection_close(rt, &this).is_err() {
        if teardown {
            rt.clear_exception();
        } else {
            let shown = {
                let exception = rt.take_exception();
                let shown = repr_text(rt, this);
                let _ = rt.raise_value(exception);
                shown
            };
            rt.report_pending_unraisable(
                Value::NONE,
                &format!("Exception ignored while closing database {shown}"),
            );
        }
    }
    if !earlier.is_none() {
        let _ = rt.raise_value(earlier);
    }
    Ok(Value::NONE)
}

// ---- methods ----

static CURSOR: Signature = Signature {
    name: "cursor",
    qualified: "Connection.cursor",
    params: &["factory"],
    positional_only: 0,
    positional: 1,
    required: 0,
};

/// `pysqlite_connection_cursor_impl`.
fn cursor_impl(rt: &mut Rt, this: Value, factory: Option<Value>) -> PyResult<Value> {
    let conn = check_thread_connection(rt, &this)?;
    let factory = match factory {
        Some(factory) => factory,
        None => registered(rt, &CURSOR_TYPE).value(rt),
    };
    let cursor = call::call(rt, factory, &[this], Value::NONE)?;
    if !instance_of(rt, cursor, &CURSOR_TYPE) {
        return Err(rt.raise(
            Exc::TypeError,
            format!("factory must return a cursor, not {}", rt.type_name(cursor)),
        ));
    }
    let row_factory = conn.row_factory.get();
    if !row_factory.is_none() {
        cursor::set_row_factory(rt, cursor, row_factory);
    }
    Ok(cursor)
}

/// `Connection.cursor(factory=<unrepresentable>)`.
fn cursor_method(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [factory] = clinic::bind(rt, &CURSOR, args, names)?;
    cursor_impl(rt, this, (!factory.is_missing()).then_some(factory))
}

static BLOBOPEN: Signature = Signature {
    name: "blobopen",
    qualified: "Connection.blobopen",
    params: &["table", "column", "rowid", "readonly", "name"],
    positional_only: 3,
    positional: 3,
    required: 3,
};

/// `sqlite3_int64_converter`.
fn int64_converter(rt: &mut Rt, value: Value) -> PyResult<i64> {
    if !rt.has_type_flags(value, TypeFlags::INT_SUBCLASS) {
        return Err(rt.raise(Exc::TypeError, "expected 'int'"));
    }
    long_as_int64(rt, value)
}

/// `Connection.blobopen(table, column, rowid, /, *, readonly=False, name='main')`.
fn blobopen(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [table, column, row, readonly, database] = clinic::bind(rt, &BLOBOPEN, args, names)?;
    let table = c_string(rt, "blobopen", "argument 1", table)?;
    let column = c_string(rt, "blobopen", "argument 2", column)?;
    let row = int64_converter(rt, row)?;
    let readonly = clinic::flag(rt, readonly, false)?;
    let database = if database.is_missing() {
        CString::from(c"main")
    } else {
        c_string(rt, "blobopen", "argument 'name'", database)?
    };
    let db = check_thread_connection(rt, &this)?.db();
    let mut handle: *mut ffi::BlobHandle = ptr::null_mut();
    // SAFETY: an open connection, NUL-terminated names and a valid output.
    let code = with_rt(rt, || unsafe {
        ffi::sqlite3_blob_open(
            db,
            database.as_ptr(),
            table.as_ptr(),
            column.as_ptr(),
            row,
            c_int::from(!readonly),
            &raw mut handle,
        )
    });
    if code == ffi::SQLITE_MISUSE {
        util::set_error_from_code(rt, code);
        return Err(pending(rt));
    } else if code != ffi::SQLITE_OK {
        util::set_error_from_db(rt, db);
        return Err(pending(rt));
    }
    let ty = registered(rt, &BLOB_TYPE);
    let blob = blob::new(rt, ty, this, handle)?;
    let reference = crate::stdlib::weakref::new_ref(rt, blob, Value::NONE)?;
    let blobs = connection(&this).blobs.get();
    let blobs = Gc::<list::List>::downcast(blobs).expect("blob list");
    list::append(rt, blobs, reference)?;
    Ok(blob)
}

/// `pysqlite_close_all_blobs`.
fn close_all_blobs(rt: &Rt, this: Value) {
    let Some(blobs) = Gc::<list::List>::downcast(connection(&this).blobs.get()) else {
        return;
    };
    for index in 0..list::len(blobs) {
        let Some(reference) = list::item_at(blobs, index) else {
            continue;
        };
        if let Some(blob) = crate::stdlib::weakref::deref(rt, reference) {
            blob::close(blob);
        }
    }
}

/// `Connection.close()`.
fn close(rt: &mut Rt, this: Value) -> PyResult<Value> {
    check_thread(rt, this)?;
    if !connection(&this).initialized.get() {
        return Err(raise(
            rt,
            DbError::ProgrammingError,
            "Base Connection.__init__ not called.",
        ));
    }
    close_all_blobs(rt, this);
    connection(&this).statement_cache.set(Value::NONE);
    connection(&this).finalize_statements();
    connection_close(rt, &this)?;
    Ok(Value::NONE)
}

/// `Connection.commit()`.
fn commit(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let conn = check_thread_connection(rt, &this)?;
    match conn.autocommit() {
        Autocommit::Legacy => {
            // SAFETY: an open connection.
            if unsafe { ffi::sqlite3_get_autocommit(conn.db()) } == 0 {
                exec_stmt(rt, conn, c"COMMIT")?;
            }
        }
        Autocommit::Disabled => {
            exec_stmt(rt, conn, c"COMMIT")?;
            exec_stmt(rt, conn, c"BEGIN")?;
        }
        Autocommit::Enabled => {}
    }
    Ok(Value::NONE)
}

/// `Connection.rollback()`.
fn rollback(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let conn = check_thread_connection(rt, &this)?;
    match conn.autocommit() {
        Autocommit::Legacy => {
            // SAFETY: an open connection.
            if unsafe { ffi::sqlite3_get_autocommit(conn.db()) } == 0 {
                exec_stmt(rt, conn, c"ROLLBACK")?;
            }
        }
        Autocommit::Disabled => {
            exec_stmt(rt, conn, c"ROLLBACK")?;
            exec_stmt(rt, conn, c"BEGIN")?;
        }
        Autocommit::Enabled => {}
    }
    Ok(Value::NONE)
}

// ---- user-defined functions ----

/// `_pysqlite_set_result`: hands a Python result to SQLite.
fn set_result(rt: &mut Rt, context: *mut FunctionContext, value: Value) -> PyResult<()> {
    if value.is_none() {
        // SAFETY: the context of the running function.
        unsafe { ffi::sqlite3_result_null(context) };
    } else if rt.has_type_flags(value, TypeFlags::INT_SUBCLASS) {
        let value = long_as_int64(rt, value)?;
        // SAFETY: as above.
        unsafe { ffi::sqlite3_result_int64(context, value) };
    } else if rt.has_type_flags(value, TypeFlags::FLOAT_SUBCLASS) {
        let value = float::value_of(rt, value);
        // SAFETY: as above.
        unsafe { ffi::sqlite3_result_double(context, value) };
    } else if rt.has_type_flags(value, TypeFlags::STR_SUBCLASS) {
        let text = utf8(rt, value)?;
        let Ok(length) = c_int::try_from(text.len()) else {
            return Err(rt.raise(Exc::OverflowError, "string is longer than INT_MAX bytes"));
        };
        // SAFETY: SQLite copies the `length` bytes (`SQLITE_TRANSIENT`).
        unsafe { ffi::sqlite3_result_text(context, text.as_ptr().cast(), length, ffi::TRANSIENT) };
    } else if buffer::supports(rt, value)? {
        let fits = with_simple_buffer(rt, value, |data| {
            let Ok(length) = c_int::try_from(data.len()) else {
                return false;
            };
            // SAFETY: SQLite copies the `length` bytes (`SQLITE_TRANSIENT`).
            unsafe {
                ffi::sqlite3_result_blob(context, data.as_ptr().cast(), length, ffi::TRANSIENT);
            }
            true
        })?;
        if !fits {
            return Err(rt.raise(Exc::OverflowError, "BLOB longer than INT_MAX bytes"));
        }
    } else {
        return Err(raise(
            rt,
            DbError::ProgrammingError,
            format!(
                "User-defined functions cannot return '{}' values to SQLite",
                rt.type_name(value)
            ),
        ));
    }
    Ok(())
}

/// `_pysqlite_build_py_params`: the SQL arguments as Python values, then `body` with them.
///
/// # Safety
/// `argv` holds `argc` values of the running function.
unsafe fn with_params<R>(
    rt: &mut Rt,
    context: *mut FunctionContext,
    argc: c_int,
    argv: *mut *mut SqlValue,
    body: impl FnOnce(&mut Rt, &[Value]) -> PyResult<R>,
) -> PyResult<R> {
    let count = usize::try_from(argc).unwrap_or(0);
    rooted(rt, count, |rt, slots| {
        for (index, slot) in slots.cells().iter().enumerate() {
            // SAFETY: caller contract.
            let value = unsafe { *argv.add(index) };
            // SAFETY: a protected value of the running function.
            slot.set(match unsafe { ffi::sqlite3_value_type(value) } {
                ffi::SQLITE_INTEGER => {
                    // SAFETY: as above.
                    int::from_i64(rt, unsafe { ffi::sqlite3_value_int64(value) })?
                }
                // SAFETY: as above.
                ffi::SQLITE_FLOAT => Value::from_f64(unsafe { ffi::sqlite3_value_double(value) }),
                ffi::SQLITE_TEXT => {
                    // SAFETY: as above; the text stays valid until the value changes.
                    let text = unsafe { ffi::sqlite3_value_text(value) };
                    if text.is_null()
                        // SAFETY: the function's context.
                        && unsafe { ffi::sqlite3_errcode(ffi::sqlite3_context_db_handle(context)) }
                            == ffi::SQLITE_NOMEM
                    {
                        return Err(rt.raise(Exc::MemoryError, objects::ErrArg::Empty));
                    }
                    // SAFETY: `sqlite3_value_bytes` is the text's length.
                    let data = unsafe { raw_bytes(text, ffi::sqlite3_value_bytes(value)) };
                    str_from_utf8(rt, data)?
                }
                ffi::SQLITE_BLOB => {
                    // SAFETY: as above.
                    let blob = unsafe { ffi::sqlite3_value_blob(value) };
                    if blob.is_null()
                        // SAFETY: the function's context.
                        && unsafe { ffi::sqlite3_errcode(ffi::sqlite3_context_db_handle(context)) }
                            == ffi::SQLITE_NOMEM
                    {
                        return Err(rt.raise(Exc::MemoryError, objects::ErrArg::Empty));
                    }
                    // SAFETY: `sqlite3_value_bytes` is the BLOB's length.
                    let data = unsafe { raw_bytes(blob.cast(), ffi::sqlite3_value_bytes(value)) };
                    bytes::from_bytes(rt, data)?
                }
                _ => Value::NONE,
            });
        }
        body(rt, slots)
    })
}

/// The `length` bytes at `data` (empty for a null pointer).
///
/// # Safety
/// A non-null `data` points to `length` readable bytes that outlive the borrow.
pub(super) const unsafe fn raw_bytes<'a>(data: *const u8, length: c_int) -> &'a [u8] {
    if data.is_null() || length <= 0 {
        &[]
    } else {
        // SAFETY: caller contract.
        unsafe { core::slice::from_raw_parts(data, length as usize) }
    }
}

/// Takes a counted reference to the callback context `data` for the duration of a call,
/// so replacing the callback from inside it cannot free it.
///
/// # Safety
/// `data` came from `Rc::into_raw` or `Rc::as_ptr` of a live context.
unsafe fn callback_of(data: *mut c_void) -> Rc<Callback> {
    let data = data.cast::<Callback>().cast_const();
    // SAFETY: caller contract.
    unsafe {
        Rc::increment_strong_count(data);
        Rc::from_raw(data)
    }
}

/// The context of the running user-defined function.
///
/// # Safety
/// `context` is the function context SQLite passed to a callback.
unsafe fn function_callback(context: *mut FunctionContext) -> Rc<Callback> {
    // SAFETY: the user data is the context registered with the function.
    unsafe { callback_of(ffi::sqlite3_user_data(context)) }
}

/// `print_or_clear_traceback`: reports the pending exception as unraisable when
/// `enable_callback_tracebacks(True)`, else drops it.
fn print_or_clear_traceback(rt: &mut Rt, callable: Value) {
    if callback_tracebacks(rt) {
        let exception = rt.take_exception();
        let shown = repr_text(rt, callable);
        rt.report_unraisable(
            exception,
            Value::NONE,
            &format!("Exception ignored on sqlite3 callback {shown}"),
        );
    } else {
        rt.clear_exception();
    }
}

/// `set_sqlite_error`: maps the pending exception to the SQLite result error.
fn set_sqlite_error(rt: &mut Rt, context: *mut FunctionContext, callable: Value, message: &CStr) {
    if rt.pending_matches(Exc::MemoryError) {
        // SAFETY: the running function's context.
        unsafe { ffi::sqlite3_result_error_nomem(context) };
    } else if rt.pending_matches(Exc::OverflowError) {
        // SAFETY: as above.
        unsafe { ffi::sqlite3_result_error_toobig(context) };
    } else {
        // SAFETY: as above; the message is NUL-terminated.
        unsafe { ffi::sqlite3_result_error(context, message.as_ptr(), -1) };
    }
    print_or_clear_traceback(rt, callable);
}

/// `func_callback`.
unsafe extern "C" fn func_callback(
    context: *mut FunctionContext,
    argc: c_int,
    argv: *mut *mut SqlValue,
) {
    // SAFETY: SQLite runs the function inside a call made through `with_rt`.
    let (_gil, rt) = unsafe { callback_rt() };
    // SAFETY: SQLite passes the function's context.
    let callback = unsafe { function_callback(context) };
    let callable = callback.callable;
    // SAFETY: SQLite passes `argc` argument values.
    let result = unsafe {
        with_params(rt, context, argc, argv, |rt, args| {
            call::call(rt, callable, args, Value::NONE)
        })
    };
    let ok = match result {
        Ok(value) => set_result(rt, context, value).is_ok(),
        Err(_) => false,
    };
    if !ok {
        set_sqlite_error(
            rt,
            context,
            callable,
            c"user-defined function raised exception",
        );
    }
}

/// The aggregate context's marker word and its key in the context's instance table.
///
/// # Safety
/// `context` is the running aggregate's context.
unsafe fn aggregate_slot(
    rt: &mut Rt,
    context: *mut FunctionContext,
    allocate: bool,
) -> PyResult<Option<(*mut u64, Value)>> {
    let size = if allocate {
        size_of::<u64>() as c_int
    } else {
        0
    };
    // SAFETY: caller contract.
    let slot = unsafe { ffi::sqlite3_aggregate_context(context, size) }.cast::<u64>();
    if slot.is_null() {
        return Ok(None);
    }
    let key = int::from_i64(rt, slot.addr() as i64)?;
    Ok(Some((slot, key)))
}

/// The aggregate instance of `key`.
fn aggregate_instance(rt: &mut Rt, callback: &Callback, key: Value) -> PyResult<Option<Value>> {
    let instances = Gc::<dict::Dict>::downcast(callback.aggregates).expect("aggregate table");
    dict::lookup(rt, instances, key)
}

/// Calls `instance.<method>()` with `args`.
fn call_method(
    rt: &mut Rt,
    instance: Value,
    method: &'static str,
    args: &[Value],
) -> PyResult<Value> {
    let method = name(rt, method)?;
    let method = attribute::getattr(rt, instance, method)?;
    call::call(rt, method, args, Value::NONE)
}

/// `step_callback`.
unsafe extern "C" fn step_callback(
    context: *mut FunctionContext,
    argc: c_int,
    params: *mut *mut SqlValue,
) {
    // SAFETY: SQLite runs the aggregate inside a call made through `with_rt`.
    let (_gil, rt) = unsafe { callback_rt() };
    // SAFETY: SQLite passes the aggregate's context.
    let callback = unsafe { function_callback(context) };
    let callable = callback.callable;
    // SAFETY: as above.
    let slot = match unsafe { aggregate_slot(rt, context, true) } {
        Ok(Some(slot)) => slot,
        Ok(None) => {
            let _ = rt.raise(Exc::MemoryError, objects::ErrArg::Empty);
            set_sqlite_error(
                rt,
                context,
                callable,
                c"unable to allocate SQLite aggregate context",
            );
            return;
        }
        Err(_) => {
            set_sqlite_error(
                rt,
                context,
                callable,
                c"unable to allocate SQLite aggregate context",
            );
            return;
        }
    };
    let (marker, key) = slot;
    // SAFETY: SQLite zeroes the aggregate context on allocation; only this code writes it.
    let instance = if unsafe { *marker } == 0 {
        let created = call::call(rt, callable, &[], Value::NONE).and_then(|instance| {
            let instances =
                Gc::<dict::Dict>::downcast(callback.aggregates).expect("aggregate table");
            dict::setitem(rt, instances, key, instance)?;
            Ok(instance)
        });
        let Ok(instance) = created else {
            set_sqlite_error(
                rt,
                context,
                callable,
                c"user-defined aggregate's '__init__' method raised error",
            );
            return;
        };
        // SAFETY: as above.
        unsafe { *marker = 1 };
        instance
    } else {
        match aggregate_instance(rt, &callback, key) {
            Ok(Some(instance)) => instance,
            Ok(None) => return,
            Err(_) => {
                set_sqlite_error(
                    rt,
                    context,
                    callable,
                    c"user-defined aggregate's 'step' method not defined",
                );
                return;
            }
        }
    };
    let step = name(rt, "step").and_then(|step| attribute::getattr(rt, instance, step));
    let Ok(step) = step else {
        set_sqlite_error(
            rt,
            context,
            callable,
            c"user-defined aggregate's 'step' method not defined",
        );
        return;
    };
    let mut built = false;
    // SAFETY: SQLite passes `argc` argument values.
    let result = unsafe {
        with_params(rt, context, argc, params, |rt, args| {
            built = true;
            call::call(rt, step, args, Value::NONE)
        })
    };
    if result.is_err() && built {
        set_sqlite_error(
            rt,
            context,
            callable,
            c"user-defined aggregate's 'step' method raised error",
        );
    }
}

/// `final_callback`.
unsafe extern "C" fn final_callback(context: *mut FunctionContext) {
    // SAFETY: SQLite runs the aggregate inside a call made through `with_rt`.
    let (_gil, rt) = unsafe { callback_rt() };
    // SAFETY: SQLite passes the aggregate's context; size 0 does not allocate.
    let Ok(Some((marker, key))) = (unsafe { aggregate_slot(rt, context, false) }) else {
        return;
    };
    // SAFETY: the context word written by `step_callback`.
    if unsafe { *marker } == 0 {
        return;
    }
    // Keep the exception (if any) of the last call to step, value, or inverse.
    let earlier = rt.take_exception();
    // SAFETY: SQLite passes the aggregate's context.
    let callback = unsafe { function_callback(context) };
    let callable = callback.callable;
    let Ok(Some(instance)) = aggregate_instance(rt, &callback, key) else {
        rt.clear_exception();
        if !earlier.is_none() {
            let _ = rt.raise_value(earlier);
        }
        return;
    };
    let instances = Gc::<dict::Dict>::downcast(callback.aggregates).expect("aggregate table");
    if dict::delitem(rt, instances, key).is_err() {
        rt.clear_exception();
    }
    let result = call_method(rt, instance, "finalize", &[]);
    let ok = match result {
        Ok(value) => set_result(rt, context, value).is_ok(),
        Err(_) => false,
    };
    if ok {
        if !earlier.is_none() {
            let _ = rt.raise_value(earlier);
        }
    } else {
        let attribute_error = rt.pending_matches(Exc::AttributeError);
        chain(rt, earlier);
        // Unlike step, value and inverse, SQLite (as of 3.38.0) does not propagate an
        // error from the finalize callback to `sqlite3_step()`.
        let message = if attribute_error {
            c"user-defined aggregate's 'finalize' method not defined"
        } else {
            c"user-defined aggregate's 'finalize' method raised error"
        };
        set_sqlite_error(rt, context, callable, message);
    }
}

/// `inverse_callback`.
unsafe extern "C" fn inverse_callback(
    context: *mut FunctionContext,
    argc: c_int,
    params: *mut *mut SqlValue,
) {
    // SAFETY: SQLite runs the window function inside a call made through `with_rt`.
    let (_gil, rt) = unsafe { callback_rt() };
    // SAFETY: SQLite passes the window function's context.
    let callback = unsafe { function_callback(context) };
    let callable = callback.callable;
    // SAFETY: as above.
    let Ok(Some((_, key))) = (unsafe { aggregate_slot(rt, context, true) }) else {
        return;
    };
    let Ok(Some(instance)) = aggregate_instance(rt, &callback, key) else {
        return;
    };
    let method = name(rt, "inverse").and_then(|inverse| attribute::getattr(rt, instance, inverse));
    let Ok(method) = method else {
        set_sqlite_error(
            rt,
            context,
            callable,
            c"user-defined aggregate's 'inverse' method not defined",
        );
        return;
    };
    let mut built = false;
    // SAFETY: SQLite passes `argc` argument values.
    let result = unsafe {
        with_params(rt, context, argc, params, |rt, args| {
            built = true;
            call::call(rt, method, args, Value::NONE)
        })
    };
    if result.is_err() {
        let message = if built {
            c"user-defined aggregate's 'inverse' method raised error"
        } else {
            c"unable to build arguments for user-defined aggregate's 'inverse' method"
        };
        set_sqlite_error(rt, context, callable, message);
    }
}

/// `value_callback`.
unsafe extern "C" fn value_callback(context: *mut FunctionContext) {
    // SAFETY: SQLite runs the window function inside a call made through `with_rt`.
    let (_gil, rt) = unsafe { callback_rt() };
    // SAFETY: SQLite passes the window function's context.
    let callback = unsafe { function_callback(context) };
    let callable = callback.callable;
    // SAFETY: as above.
    let Ok(Some((_, key))) = (unsafe { aggregate_slot(rt, context, true) }) else {
        return;
    };
    let Ok(Some(instance)) = aggregate_instance(rt, &callback, key) else {
        return;
    };
    match call_method(rt, instance, "value", &[]) {
        Err(_) => {
            let message = if rt.pending_matches(Exc::AttributeError) {
                c"user-defined aggregate's 'value' method not defined"
            } else {
                c"user-defined aggregate's 'value' method raised error"
            };
            set_sqlite_error(rt, context, callable, message);
        }
        Ok(value) => {
            if set_result(rt, context, value).is_err() {
                set_sqlite_error(
                    rt,
                    context,
                    callable,
                    c"unable to set result from user-defined aggregate's 'value' method",
                );
            }
        }
    }
}

/// `destructor_callback`: SQLite releases its reference to a function context.
unsafe extern "C" fn destructor_callback(data: *mut c_void) {
    if data.is_null() {
        return;
    }
    // SAFETY: SQLite owns one reference, made by `Rc::into_raw` in `register`.
    let callback = unsafe { Rc::from_raw(data.cast::<Callback>().cast_const()) };
    if let Some(registry) = callback.registry.upgrade()
        && let Ok(mut registry) = registry.try_borrow_mut()
        && let Some(index) = registry
            .iter()
            .position(|entry| Rc::ptr_eq(entry, &callback))
    {
        registry.swap_remove(index);
    }
}

/// `create_callback_context` for a context SQLite owns: registers it with the connection
/// (whose trace then reaches the callable) and returns SQLite's reference.
fn register(rt: &mut Rt, this: Value, callable: Value, aggregate: bool) -> PyResult<*mut c_void> {
    let aggregates = if aggregate {
        dict::new(rt)?
    } else {
        Value::NONE
    };
    let conn = connection(&this);
    let callback = Rc::new(Callback {
        callable,
        aggregates,
        registry: Rc::downgrade(&conn.functions),
    });
    conn.functions.borrow_mut().push(Rc::clone(&callback));
    super::barrier(rt, this);
    Ok(Rc::into_raw(callback).cast_mut().cast())
}

/// `create_callback_context` for a context the connection field `field` owns; returns the
/// pointer SQLite gets.
fn set_callback_context(
    rt: &Rt,
    this: Value,
    field: &RefCell<Option<Rc<Callback>>>,
    callable: Option<Value>,
) -> *mut c_void {
    let callback = callable.map(|callable| {
        Rc::new(Callback {
            callable,
            aggregates: Value::NONE,
            registry: Weak::new(),
        })
    });
    let data = callback.as_ref().map_or(ptr::null_mut(), |callback| {
        Rc::as_ptr(callback).cast_mut().cast()
    });
    let previous = field.replace(callback);
    super::barrier(rt, this);
    drop(previous);
    data
}

/// The arguments of a method whose parameters are all positional-only and that receives its
/// defining class (CPython parses those with `_PyArg_UnpackKeywords`, hence its messages).
fn positional_only<const N: usize>(
    rt: &mut Rt,
    function: &str,
    args: &[Value],
    names: Value,
) -> PyResult<[Value; N]> {
    let keywords = Gc::<tuple::Tuple>::downcast(names).map_or(0, tuple::len);
    let positional = args.len() - keywords;
    let plural = if N == 1 { "" } else { "s" };
    if positional != N {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{function}() takes exactly {N} positional argument{plural} ({positional} given)"
            ),
        ));
    }
    if keywords > 0 {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "{function}() takes at most {N} argument{plural} ({} given)",
                args.len()
            ),
        ));
    }
    Ok(core::array::from_fn(|index| args[index]))
}

/// `check_num_params`.
fn check_num_params(rt: &mut Rt, conn: &Connection, count: c_int, parameter: &str) -> PyResult<()> {
    // SAFETY: an open connection; a negative limit only queries.
    let limit = unsafe { ffi::sqlite3_limit(conn.db(), ffi::SQLITE_LIMIT_FUNCTION_ARG, -1) };
    if count < -1 || count > limit {
        return Err(raise(
            rt,
            DbError::ProgrammingError,
            format!("'{parameter}' must be between -1 and {limit}, not {count}"),
        ));
    }
    Ok(())
}

static CREATE_FUNCTION: Signature = Signature {
    name: "create_function",
    qualified: "Connection.create_function",
    params: &["name", "narg", "func", "deterministic"],
    positional_only: 3,
    positional: 3,
    required: 3,
};

/// `Connection.create_function(name, narg, func, /, *, deterministic=False)`.
fn create_function(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [function_name, narg, func, deterministic] =
        clinic::bind(rt, &CREATE_FUNCTION, args, names)?;
    let function_name = c_string(rt, "create_function", "argument 1", function_name)?;
    let narg = clinic::c_int(rt, narg, 0)?;
    let deterministic = clinic::flag(rt, deterministic, false)?;
    let conn = check_thread_connection(rt, &this)?;
    check_num_params(rt, conn, narg, "narg")?;
    let mut flags = ffi::SQLITE_UTF8;
    if deterministic {
        flags |= ffi::SQLITE_DETERMINISTIC;
    }
    let data = register(rt, this, func, false)?;
    // SAFETY: an open connection; SQLite releases `data` through the destructor, also on
    // failure.
    let code = unsafe {
        ffi::sqlite3_create_function_v2(
            conn.db(),
            function_name.as_ptr(),
            narg,
            flags,
            data,
            Some(func_callback),
            None,
            None,
            Some(destructor_callback),
        )
    };
    if code != ffi::SQLITE_OK {
        // Workaround for SQLite bug: no error code or string is available here.
        return Err(raise(
            rt,
            DbError::OperationalError,
            "Error creating function",
        ));
    }
    Ok(Value::NONE)
}

/// `Connection.create_window_function(name, num_params, aggregate_class, /)`.
fn create_window_function(
    rt: &mut Rt,
    this: Value,
    args: &[Value],
    names: Value,
) -> PyResult<Value> {
    let [function_name, num_params, aggregate_class] =
        positional_only(rt, "create_window_function", args, names)?;
    let function_name = c_string(rt, "create_window_function", "argument 1", function_name)?;
    let num_params = clinic::c_int(rt, num_params, 0)?;
    let conn = check_thread_connection(rt, &this)?;
    check_num_params(rt, conn, num_params, "num_params")?;
    let code = if aggregate_class.is_none() {
        // SAFETY: an open connection; no callbacks clears the function.
        unsafe {
            ffi::sqlite3_create_window_function(
                conn.db(),
                function_name.as_ptr(),
                num_params,
                ffi::SQLITE_UTF8,
                ptr::null_mut(),
                None,
                None,
                None,
                None,
                None,
            )
        }
    } else {
        let data = register(rt, this, aggregate_class, true)?;
        // SAFETY: an open connection; SQLite releases `data` through the destructor.
        unsafe {
            ffi::sqlite3_create_window_function(
                conn.db(),
                function_name.as_ptr(),
                num_params,
                ffi::SQLITE_UTF8,
                data,
                Some(step_callback),
                Some(final_callback),
                Some(value_callback),
                Some(inverse_callback),
                Some(destructor_callback),
            )
        }
    };
    if code != ffi::SQLITE_OK {
        // Errors are not set on the database connection; use the result code instead.
        util::set_error_from_code(rt, code);
        return Err(pending(rt));
    }
    Ok(Value::NONE)
}

/// `Connection.create_aggregate(name, n_arg, aggregate_class, /)`.
fn create_aggregate(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [function_name, n_arg, aggregate_class] =
        positional_only(rt, "create_aggregate", args, names)?;
    let function_name = c_string(rt, "create_aggregate", "argument 1", function_name)?;
    let n_arg = clinic::c_int(rt, n_arg, 0)?;
    let conn = check_thread_connection(rt, &this)?;
    check_num_params(rt, conn, n_arg, "n_arg")?;
    let data = register(rt, this, aggregate_class, true)?;
    // SAFETY: an open connection; SQLite releases `data` through the destructor.
    let code = unsafe {
        ffi::sqlite3_create_function_v2(
            conn.db(),
            function_name.as_ptr(),
            n_arg,
            ffi::SQLITE_UTF8,
            data,
            None,
            Some(step_callback),
            Some(final_callback),
            Some(destructor_callback),
        )
    };
    if code != ffi::SQLITE_OK {
        // Workaround for SQLite bug: no error code or string is available here.
        return Err(raise(
            rt,
            DbError::OperationalError,
            "Error creating aggregate",
        ));
    }
    Ok(Value::NONE)
}

/// `authorizer_callback`.
unsafe extern "C" fn authorizer_callback(
    data: *mut c_void,
    action: c_int,
    arg1: *const c_char,
    arg2: *const c_char,
    database: *const c_char,
    source: *const c_char,
) -> c_int {
    // SAFETY: SQLite authorizes inside a call made through `with_rt`.
    let (_gil, rt) = unsafe { callback_rt() };
    // SAFETY: the authorizer context of the connection.
    let callback = unsafe { callback_of(data) };
    let callable = callback.callable;
    let result = rooted(rt, 4, |rt, slots| {
        // SAFETY: SQLite passes NUL-terminated strings or null.
        unsafe {
            slots.set(0, str_or_none(rt, arg1)?);
            slots.set(1, str_or_none(rt, arg2)?);
            slots.set(2, str_or_none(rt, database)?);
            slots.set(3, str_or_none(rt, source)?);
        }
        let action = int::from_i64(rt, i64::from(action))?;
        call::call(
            rt,
            callable,
            &[action, slots[0], slots[1], slots[2], slots[3]],
            Value::NONE,
        )
    });
    match result {
        Err(_) => {
            print_or_clear_traceback(rt, callable);
            ffi::SQLITE_DENY
        }
        Ok(value) if rt.has_type_flags(value, TypeFlags::INT_SUBCLASS) => {
            let converted = int::to_exact(rt, value)
                .ok()
                .and_then(int::to_i64)
                .and_then(|value| c_int::try_from(value).ok());
            if let Some(code) = converted {
                code
            } else {
                if !rt.is_pending() {
                    let _ = rt.raise(
                        Exc::OverflowError,
                        "Python int too large to convert to C int",
                    );
                }
                print_or_clear_traceback(rt, callable);
                ffi::SQLITE_DENY
            }
        }
        Ok(_) => ffi::SQLITE_DENY,
    }
}

/// `progress_callback`.
unsafe extern "C" fn progress_callback(data: *mut c_void) -> c_int {
    // SAFETY: SQLite reports progress inside a call made through `with_rt`.
    let (_gil, rt) = unsafe { callback_rt() };
    // SAFETY: the progress context of the connection.
    let callback = unsafe { callback_of(data) };
    let callable = callback.callable;
    let result =
        call::call(rt, callable, &[], Value::NONE).and_then(|value| number::truthy(rt, value));
    if let Ok(abort) = result {
        c_int::from(abort)
    } else {
        print_or_clear_traceback(rt, callable);
        -1
    }
}

/// `trace_callback`.
unsafe extern "C" fn trace_callback(
    kind: c_uint,
    data: *mut c_void,
    statement: *mut c_void,
    sql: *mut c_void,
) -> c_int {
    if kind != ffi::SQLITE_TRACE_STMT {
        return 0;
    }
    // SAFETY: SQLite traces inside a call made through `with_rt`.
    let (_gil, rt) = unsafe { callback_rt() };
    // SAFETY: the trace context of the connection.
    let callback = unsafe { callback_of(data) };
    let callable = callback.callable;
    let statement = statement.cast::<ffi::Stmt>();
    // SAFETY: the statement being traced.
    let expanded = unsafe { ffi::sqlite3_expanded_sql(statement) };
    let text = if expanded.is_null() {
        // SAFETY: as above.
        if unsafe { ffi::sqlite3_errcode(ffi::sqlite3_db_handle(statement)) } == ffi::SQLITE_NOMEM {
            let _ = rt.raise(Exc::MemoryError, objects::ErrArg::Empty);
            return 0;
        }
        let _ = raise(
            rt,
            DbError::DataError,
            "Expanded SQL string exceeds the maximum string length",
        );
        print_or_clear_traceback(rt, callable);
        // Fall back to the unexpanded SQL.
        // SAFETY: SQLite passes the statement's NUL-terminated SQL.
        unsafe { str_or_none(rt, sql.cast_const().cast()) }
    } else {
        // SAFETY: a NUL-terminated string SQLite allocated for us.
        let text = unsafe { str_or_none(rt, expanded.cast_const()) };
        // SAFETY: freed once, after its last use.
        unsafe { ffi::sqlite3_free(expanded.cast()) };
        text
    };
    if let Ok(text) = text {
        let _ = call::call(rt, callable, &[text], Value::NONE);
    }
    if rt.is_pending() {
        print_or_clear_traceback(rt, callable);
    }
    0
}

/// `Connection.set_authorizer(authorizer_callback, /)`.
fn set_authorizer(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [callable] = positional_only(rt, "set_authorizer", args, names)?;
    let db = check_thread_connection(rt, &this)?.db();
    let conn = connection(&this);
    let code = if callable.is_none() {
        // SAFETY: an open connection.
        let code = unsafe { ffi::sqlite3_set_authorizer(db, None, ptr::null_mut()) };
        set_callback_context(rt, this, &conn.authorizer_ctx, None);
        code
    } else {
        let previous = conn.authorizer_ctx.borrow_mut().take();
        let data = set_callback_context(rt, this, &conn.authorizer_ctx, Some(callable));
        // SAFETY: an open connection; the connection field keeps `data` alive.
        let code = unsafe { ffi::sqlite3_set_authorizer(db, Some(authorizer_callback), data) };
        drop(previous);
        code
    };
    if code != ffi::SQLITE_OK {
        let _ = raise(
            rt,
            DbError::OperationalError,
            "Error setting authorizer callback",
        );
        set_callback_context(rt, this, &conn.authorizer_ctx, None);
        return Err(pending(rt));
    }
    Ok(Value::NONE)
}

static SET_PROGRESS_HANDLER: Signature = Signature {
    name: "set_progress_handler",
    qualified: "Connection.set_progress_handler",
    params: &["progress_handler", "n"],
    positional_only: 1,
    positional: 2,
    required: 2,
};

/// `Connection.set_progress_handler(progress_handler, /, n)`.
fn set_progress_handler(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let keywords = Gc::<tuple::Tuple>::downcast(names).map_or(0, tuple::len);
    let positional = args.len() - keywords;
    if positional < 1 {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "set_progress_handler() takes at least 1 positional argument ({positional} given)"
            ),
        ));
    }
    let [callable, n] = clinic::bind(rt, &SET_PROGRESS_HANDLER, args, names)?;
    let n = clinic::c_int(rt, n, 0)?;
    let db = check_thread_connection(rt, &this)?.db();
    let conn = connection(&this);
    if callable.is_none() {
        // SAFETY: an open connection; clearing cannot fail.
        unsafe { ffi::sqlite3_progress_handler(db, 0, None, ptr::null_mut()) };
        set_callback_context(rt, this, &conn.progress_ctx, None);
    } else {
        let previous = conn.progress_ctx.borrow_mut().take();
        let data = set_callback_context(rt, this, &conn.progress_ctx, Some(callable));
        // SAFETY: an open connection; the connection field keeps `data` alive.
        unsafe { ffi::sqlite3_progress_handler(db, n, Some(progress_callback), data) };
        drop(previous);
    }
    Ok(Value::NONE)
}

/// `Connection.set_trace_callback(trace_callback, /)`.
fn set_trace_callback(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [callable] = positional_only(rt, "set_trace_callback", args, names)?;
    let db = check_thread_connection(rt, &this)?.db();
    let conn = connection(&this);
    if callable.is_none() {
        // SAFETY: an open connection; clearing cannot fail.
        unsafe { ffi::sqlite3_trace_v2(db, ffi::SQLITE_TRACE_STMT, None, ptr::null_mut()) };
        set_callback_context(rt, this, &conn.trace_ctx, None);
    } else {
        let previous = conn.trace_ctx.borrow_mut().take();
        let data = set_callback_context(rt, this, &conn.trace_ctx, Some(callable));
        // SAFETY: an open connection; the connection field keeps `data` alive.
        unsafe { ffi::sqlite3_trace_v2(db, ffi::SQLITE_TRACE_STMT, Some(trace_callback), data) };
        drop(previous);
    }
    Ok(Value::NONE)
}

// ---- attributes ----

/// `isolation_level`.
fn get_isolation_level(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let conn = check_connection(rt, &this)?;
    match conn.isolation_level() {
        Some(level) => string::from_str(rt, level),
        None => Ok(Value::NONE),
    }
}

/// `isolation_level = value`.
fn set_isolation_level(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let Some(value) = value else {
        return Err(rt.raise(Exc::AttributeError, "cannot delete attribute"));
    };
    if value.is_none() {
        connection(&this).isolation_level.set(None);
        // Execute a COMMIT to re-enable autocommit mode.
        commit(rt, this)?;
        return Ok(());
    }
    let level = isolation_level_converter(rt, value)?;
    connection(&this).isolation_level.set(level);
    Ok(())
}

/// `total_changes`.
fn get_total_changes(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let conn = check_connection(rt, &this)?;
    // SAFETY: an open connection.
    let changes = unsafe { ffi::sqlite3_total_changes(conn.db()) };
    int::from_i64(rt, i64::from(changes))
}

/// `in_transaction`.
fn get_in_transaction(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let conn = check_connection(rt, &this)?;
    // SAFETY: an open connection.
    Ok(Value::from_bool(
        unsafe { ffi::sqlite3_get_autocommit(conn.db()) } == 0,
    ))
}

/// `autocommit`.
fn get_autocommit(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let conn = check_thread_connection(rt, &this)?;
    Ok(match conn.autocommit() {
        Autocommit::Enabled => Value::TRUE,
        Autocommit::Disabled => Value::FALSE,
        Autocommit::Legacy => int::from_i64(rt, LEGACY_TRANSACTION_CONTROL)?,
    })
}

/// `autocommit = value`.
fn set_autocommit(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let Some(value) = value else {
        return Err(rt.raise(Exc::AttributeError, "cannot delete autocommit attribute"));
    };
    let conn = check_thread_connection(rt, &this)?;
    let mode = autocommit_converter(rt, value)?;
    conn.autocommit.set(mode);
    // SAFETY: an open connection.
    let autocommitting = unsafe { ffi::sqlite3_get_autocommit(conn.db()) } != 0;
    match mode {
        Autocommit::Enabled if !autocommitting => exec_stmt(rt, conn, c"COMMIT"),
        Autocommit::Disabled if autocommitting => exec_stmt(rt, conn, c"BEGIN"),
        _ => Ok(()),
    }
}

/// `__text_signature__` of instances, which are callable.
fn get_sig(rt: &mut Rt, _: Value) -> PyResult<Value> {
    string::from_str(rt, "(sql, /)")
}

fn get_row_factory(_: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(connection(&this).row_factory.get())
}

fn set_row_factory(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let Some(value) = value else {
        return Err(rt.raise(Exc::AttributeError, "cannot delete row_factory attribute"));
    };
    store(rt, this, &connection(&this).row_factory, value);
    Ok(())
}

fn get_text_factory(_: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(connection(&this).text_factory.get())
}

fn set_text_factory(rt: &mut Rt, this: Value, value: Option<Value>) -> PyResult<()> {
    let Some(value) = value else {
        return Err(rt.raise(Exc::AttributeError, "cannot delete text_factory attribute"));
    };
    store(rt, this, &connection(&this).text_factory, value);
    Ok(())
}

macro_rules! error_member {
    ($getter:ident, $error:ident) => {
        fn $getter(rt: &mut Rt, this: Value) -> PyResult<Value> {
            if !connection(&this).initialized.get() {
                return Ok(Value::NONE);
            }
            Ok(registered_error(rt, DbError::$error).value(rt))
        }
    };
}

error_member!(warning_member, Warning);
error_member!(error_error_member, Error);
error_member!(interface_error_member, InterfaceError);
error_member!(database_error_member, DatabaseError);
error_member!(data_error_member, DataError);
error_member!(operational_error_member, OperationalError);
error_member!(integrity_error_member, IntegrityError);
error_member!(internal_error_member, InternalError);
error_member!(programming_error_member, ProgrammingError);
error_member!(not_supported_error_member, NotSupportedError);

// ---- execution ----

/// `Connection.__call__(sql)`: a new prepared statement (the statement cache's factory).
fn call_statement(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    check_thread_connection(rt, &this)?;
    if Gc::<tuple::Tuple>::downcast(names).is_some_and(|names| tuple::len(names) > 0) {
        return Err(rt.raise(
            Exc::TypeError,
            "sqlite3.Connection() takes no keyword arguments",
        ));
    }
    if args.len() != 1 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("function takes exactly 1 argument ({} given)", args.len()),
        ));
    }
    let sql = args[0];
    if !rt.has_type_flags(sql, TypeFlags::STR_SUBCLASS) {
        return Err(rt.raise(
            Exc::TypeError,
            format!("argument 1 must be str, not {}", rt.arg_type_name(sql)),
        ));
    }
    statement::create(rt, this, sql)
}

/// Checks the `sql: unicode` argument of `execute`/`executemany`.
fn sql_argument(rt: &mut Rt, function: &str, sql: Value) -> PyResult<()> {
    if rt.has_type_flags(sql, TypeFlags::STR_SUBCLASS) {
        Ok(())
    } else {
        Err(bad_argument(rt, function, "argument 1", "str", sql))
    }
}

/// `Connection.execute(sql, parameters=(), /)`.
fn execute(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    sql_argument(rt, "execute", args[0])?;
    let cursor = cursor_impl(rt, this, None)?;
    cursor::query_execute(rt, cursor, false, args[0], args.get(1).copied())?;
    Ok(cursor)
}

/// `Connection.executemany(sql, parameters, /)`.
fn executemany(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    sql_argument(rt, "executemany", args[0])?;
    let cursor = cursor_impl(rt, this, None)?;
    cursor::query_execute(rt, cursor, true, args[0], Some(args[1]))?;
    Ok(cursor)
}

/// `Connection.executescript(sql_script, /)`.
fn executescript(rt: &mut Rt, this: Value, script: Value) -> PyResult<Value> {
    let cursor = cursor_impl(rt, this, None)?;
    let method = name(rt, "executescript")?;
    let method = attribute::getattr(rt, cursor, method)?;
    call::call(rt, method, &[script], Value::NONE)?;
    Ok(cursor)
}

// ---- collations ----

/// `collation_callback`.
unsafe extern "C" fn collation_callback(
    data: *mut c_void,
    length1: c_int,
    text1: *const c_void,
    length2: c_int,
    text2: *const c_void,
) -> c_int {
    // SAFETY: SQLite collates inside a call made through `with_rt`.
    let (_gil, rt) = unsafe { callback_rt() };
    // This callback may run several times per `sqlite3_step()`; bail if a previous call
    // failed.
    if rt.is_pending() {
        return 0;
    }
    // SAFETY: the collation's context.
    let callback = unsafe { callback_of(data) };
    let callable = callback.callable;
    let result = rooted(rt, 2, |rt, slots| {
        // SAFETY: SQLite passes both texts with their byte lengths.
        slots.set(
            0,
            str_from_utf8(rt, unsafe { raw_bytes(text1.cast(), length1) })?,
        );
        // SAFETY: as above.
        slots.set(
            1,
            str_from_utf8(rt, unsafe { raw_bytes(text2.cast(), length2) })?,
        );
        call::call(rt, callable, &[slots[0], slots[1]], Value::NONE)
    });
    // A failure stays pending: execution reports it once the statement returns.
    let Ok(result) = result else {
        return 0;
    };
    let Ok(exact) = number::index(rt, result) else {
        rt.clear_exception();
        return 0;
    };
    match int::to_i64(exact) {
        Some(value) => value.signum() as c_int,
        None if int::is_negative(exact) => -1,
        None => 1,
    }
}

/// `Connection.create_collation(name, callback, /)`.
fn create_collation(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [collation_name, callable] = positional_only(rt, "create_collation", args, names)?;
    let collation_name = c_string(rt, "create_collation", "argument 1", collation_name)?;
    let db = check_thread_connection(rt, &this)?.db();
    let (data, code) = if callable.is_none() {
        // SAFETY: an open connection; no callback removes the collation.
        let code = unsafe {
            ffi::sqlite3_create_collation_v2(
                db,
                collation_name.as_ptr(),
                ffi::SQLITE_UTF8,
                ptr::null_mut(),
                None,
                None,
            )
        };
        (ptr::null_mut(), code)
    } else {
        if !crate::functions::callable(rt, callable) {
            return Err(rt.raise(Exc::TypeError, "parameter must be callable"));
        }
        let data = register(rt, this, callable, false)?;
        // SAFETY: an open connection; SQLite releases `data` through the destructor on
        // success only.
        let code = unsafe {
            ffi::sqlite3_create_collation_v2(
                db,
                collation_name.as_ptr(),
                ffi::SQLITE_UTF8,
                data,
                Some(collation_callback),
                Some(destructor_callback),
            )
        };
        (data, code)
    };
    if code != ffi::SQLITE_OK {
        // Unlike other functions, the destructor is not called on failure.
        if !data.is_null() {
            // SAFETY: SQLite did not take the reference `register` made.
            unsafe { destructor_callback(data) };
        }
        util::set_error_from_db(rt, db);
        return Err(pending(rt));
    }
    Ok(Value::NONE)
}

// ---- other methods ----

/// `Connection.interrupt()`.
fn interrupt(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let conn = check_connection(rt, &this)?;
    // SAFETY: an open connection.
    unsafe { ffi::sqlite3_interrupt(conn.db()) };
    Ok(Value::NONE)
}

/// Rejects positional arguments of a method with keyword-only parameters.
fn no_positional(rt: &mut Rt, function: &str, args: &[Value], names: Value) -> PyResult<()> {
    let keywords = Gc::<tuple::Tuple>::downcast(names).map_or(0, tuple::len);
    if args.len() > keywords {
        return Err(rt.raise(
            Exc::TypeError,
            format!("{function}() takes no positional arguments"),
        ));
    }
    Ok(())
}

static ITERDUMP: Signature = Signature {
    name: "iterdump",
    qualified: "Connection.iterdump",
    params: &["filter"],
    positional_only: 0,
    positional: 0,
    required: 0,
};

/// `Connection.iterdump(*, filter=None)`: `sqlite3.dump._iterdump(self, filter=filter)`.
fn iterdump(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    no_positional(rt, "iterdump", args, names)?;
    let [filter] = clinic::bind(rt, &ITERDUMP, args, names)?;
    let filter = if filter.is_missing() {
        Value::NONE
    } else {
        filter
    };
    check_connection(rt, &this)?;
    let dump = rt.import_module("sqlite3.dump")?;
    let attribute_name = name(rt, "_iterdump")?;
    let iterdump = attribute::getattr(rt, dump, attribute_name)?;
    let keyword = name(rt, "filter")?;
    let keywords = tuple::from_slice(rt, &[keyword])?;
    call::call(rt, iterdump, &[this, filter], keywords)
}

static BACKUP: Signature = Signature {
    name: "backup",
    qualified: "Connection.backup",
    params: &["target", "pages", "progress", "name", "sleep"],
    positional_only: 0,
    positional: 1,
    required: 1,
};

/// `Connection.backup(target, *, pages=-1, progress=None, name='main', sleep=0.25)`.
fn backup(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [target, pages, progress, database, sleep] = clinic::bind(rt, &BACKUP, args, names)?;
    if !instance_of(rt, target, &CONNECTION_TYPE) {
        return Err(bad_argument(
            rt,
            "backup",
            "argument 'target'",
            "sqlite3.Connection",
            target,
        ));
    }
    let mut pages = clinic::c_int(rt, pages, -1)?;
    let progress = if progress.is_missing() {
        Value::NONE
    } else {
        progress
    };
    let database = if database.is_missing() {
        CString::from(c"main")
    } else {
        c_string(rt, "backup", "argument 'name'", database)?
    };
    let sleep = double(rt, sleep, 0.250)?;
    let sleep_ms = (sleep * 1000.0) as c_int;
    let source = check_thread_connection(rt, &this)?.db();
    let destination = check_connection(rt, &target)?.db();
    if target == this {
        return Err(rt.raise(
            Exc::ValueError,
            "target cannot be the same connection instance",
        ));
    }
    if !progress.is_none() && !crate::functions::callable(rt, progress) {
        return Err(rt.raise(Exc::TypeError, "progress argument must be a callable"));
    }
    if pages == 0 {
        pages = -1;
    }
    // SAFETY: both connections are open; the names are NUL-terminated.
    let handle = with_rt(rt, || unsafe {
        ffi::sqlite3_backup_init(destination, c"main".as_ptr(), source, database.as_ptr())
    });
    if handle.is_null() {
        util::set_error_from_db(rt, destination);
        return Err(pending(rt));
    }
    loop {
        // SAFETY: the backup started above, not yet finished.
        let code = with_rt(rt, || unsafe { ffi::sqlite3_backup_step(handle, pages) });
        if !progress.is_none() {
            // SAFETY: as above.
            let (remaining, count) = unsafe {
                (
                    ffi::sqlite3_backup_remaining(handle),
                    ffi::sqlite3_backup_pagecount(handle),
                )
            };
            let reported = (|| {
                let status = int::from_i64(rt, i64::from(code))?;
                let remaining = int::from_i64(rt, i64::from(remaining))?;
                let count = int::from_i64(rt, i64::from(count))?;
                call::call(rt, progress, &[status, remaining, count], Value::NONE)
            })();
            if let Err(raised) = reported {
                // Callback failed: abort the backup and bail.
                // SAFETY: as above; finished once.
                unsafe { ffi::sqlite3_backup_finish(handle) };
                return Err(raised);
            }
        }
        // Sleep while further pages remain and the engine could make no progress.
        if code == ffi::SQLITE_BUSY || code == ffi::SQLITE_LOCKED {
            // SAFETY: no preconditions.
            with_rt(rt, || unsafe { ffi::sqlite3_sleep(sleep_ms) });
        }
        if !matches!(code, ffi::SQLITE_OK | ffi::SQLITE_BUSY | ffi::SQLITE_LOCKED) {
            break;
        }
    }
    // SAFETY: as above; finished once.
    let code = unsafe { ffi::sqlite3_backup_finish(handle) };
    if code != ffi::SQLITE_OK {
        util::set_error_from_db(rt, destination);
        return Err(pending(rt));
    }
    Ok(Value::NONE)
}

static SERIALIZE: Signature = Signature {
    name: "serialize",
    qualified: "Connection.serialize",
    params: &["name"],
    positional_only: 0,
    positional: 0,
    required: 0,
};

/// `Connection.serialize(*, name='main')`.
fn serialize(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    no_positional(rt, "serialize", args, names)?;
    let [database] = clinic::bind(rt, &SERIALIZE, args, names)?;
    let database = if database.is_missing() {
        CString::from(c"main")
    } else {
        c_string(rt, "serialize", "argument 'name'", database)?
    };
    let db = check_thread_connection(rt, &this)?.db();
    // Try without copying first: SQLite may hold the database contiguously.
    let mut size: i64 = 0;
    let mut flags = ffi::SQLITE_SERIALIZE_NOCOPY;
    // SAFETY: an open connection, a NUL-terminated name and a valid output.
    let mut data = unsafe { ffi::sqlite3_serialize(db, database.as_ptr(), &raw mut size, flags) };
    if data.is_null() {
        flags &= !ffi::SQLITE_SERIALIZE_NOCOPY;
        // SAFETY: as above.
        data = unsafe { ffi::sqlite3_serialize(db, database.as_ptr(), &raw mut size, flags) };
    }
    if data.is_null() {
        return Err(raise(
            rt,
            DbError::OperationalError,
            format!("unable to serialize '{}'", database.to_string_lossy()),
        ));
    }
    // SAFETY: SQLite returned `size` readable bytes.
    let result = bytes::from_bytes(rt, unsafe {
        core::slice::from_raw_parts(data, size as usize)
    });
    if flags & ffi::SQLITE_SERIALIZE_NOCOPY == 0 {
        // SAFETY: a copy SQLite allocated for us, freed once.
        unsafe { ffi::sqlite3_free(data.cast()) };
    }
    result
}

static DESERIALIZE: Signature = Signature {
    name: "deserialize",
    qualified: "Connection.deserialize",
    params: &["data", "name"],
    positional_only: 1,
    positional: 1,
    required: 1,
};

/// `Connection.deserialize(data, /, *, name='main')`.
fn deserialize(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [data, database] = clinic::bind(rt, &DESERIALIZE, args, names)?;
    let data = if rt.has_type_flags(data, TypeFlags::STR_SUBCLASS) {
        utf8(rt, data)?
    } else {
        with_simple_buffer(rt, data, <[u8]>::to_vec)?
    };
    let database = if database.is_missing() {
        CString::from(c"main")
    } else {
        c_string(rt, "deserialize", "argument 'name'", database)?
    };
    let db = check_thread_connection(rt, &this)?.db();
    let size = data.len() as i64;
    // SAFETY: no preconditions; SQLite owns the buffer (FREEONCLOSE).
    let copy = unsafe { ffi::sqlite3_malloc64(data.len() as u64) }.cast::<u8>();
    if copy.is_null() && !data.is_empty() {
        return Err(rt.raise(Exc::MemoryError, objects::ErrArg::Empty));
    }
    // SAFETY: `copy` has room for the data; the regions do not overlap.
    unsafe { ptr::copy_nonoverlapping(data.as_ptr(), copy, data.len()) };
    let flags = ffi::SQLITE_DESERIALIZE_FREEONCLOSE | ffi::SQLITE_DESERIALIZE_RESIZEABLE;
    // SAFETY: an open connection; ownership of `copy` passes to SQLite.
    let code = unsafe { ffi::sqlite3_deserialize(db, database.as_ptr(), copy, size, size, flags) };
    if code != ffi::SQLITE_OK {
        util::set_error_from_db(rt, db);
        return Err(pending(rt));
    }
    Ok(Value::NONE)
}

/// `Connection.__enter__()`.
fn enter(rt: &mut Rt, this: Value) -> PyResult<Value> {
    check_connection(rt, &this)?;
    Ok(this)
}

/// `Connection.__exit__(type, value, traceback, /)`: commits, or rolls back after an
/// exception (or a failed commit).
fn exit(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let committing = args.iter().all(|value| value.is_none());
    let result = if committing {
        commit(rt, this)
    } else {
        rollback(rt, this)
    };
    if result.is_err() {
        if committing {
            // Commit failed; roll back to unlock the database, chaining a second failure.
            let earlier = rt.take_exception();
            if rollback(rt, this).is_err() {
                chain(rt, earlier);
            } else {
                let _ = rt.raise_value(earlier);
            }
        }
        return Err(pending(rt));
    }
    Ok(Value::FALSE)
}

/// `Connection.setlimit(category, limit, /)`.
fn setlimit(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let category = clinic::c_int(rt, args[0], 0)?;
    let limit = clinic::c_int(rt, args[1], 0)?;
    limit_impl(rt, this, category, limit)
}

/// `Connection.getlimit(category, /)`.
fn getlimit(rt: &mut Rt, this: Value, category: Value) -> PyResult<Value> {
    let category = clinic::c_int(rt, category, 0)?;
    limit_impl(rt, this, category, -1)
}

fn limit_impl(rt: &mut Rt, this: Value, category: c_int, limit: c_int) -> PyResult<Value> {
    let conn = check_thread_connection(rt, &this)?;
    // SAFETY: an open connection; SQLite validates the category.
    let old = unsafe { ffi::sqlite3_limit(conn.db(), category, limit) };
    if old < 0 {
        return Err(raise(
            rt,
            DbError::ProgrammingError,
            "'category' is out of bounds",
        ));
    }
    int::from_i64(rt, i64::from(old))
}

/// `is_int_config`: the boolean `SQLITE_DBCONFIG_*` verbs `_sqlite3` exports.
fn is_int_config(op: c_int) -> bool {
    super::constants::INTEGER_CONSTANTS
        .iter()
        .any(|&(name, value)| name.starts_with("SQLITE_DBCONFIG_") && value == op)
}

/// `Connection.setconfig(op, enable=True, /)`.
fn setconfig(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let op = clinic::c_int(rt, args[0], 0)?;
    let enable = clinic::flag(rt, args.get(1).copied().unwrap_or(Value::MISSING), true)?;
    let conn = check_thread_connection(rt, &this)?;
    if !is_int_config(op) {
        return Err(rt.raise(Exc::ValueError, format!("unknown config 'op': {op}")));
    }
    let mut actual: c_int = 0;
    // SAFETY: an open connection; a boolean verb takes `int, int*`.
    let code = unsafe { ffi::db_config_flag(conn.db(), op, c_int::from(enable), &raw mut actual) };
    if code != ffi::SQLITE_OK {
        util::set_error_from_db(rt, conn.db());
        return Err(pending(rt));
    }
    if c_int::from(enable) != actual {
        return Err(raise(rt, DbError::OperationalError, "Unable to set config"));
    }
    Ok(Value::NONE)
}

/// `Connection.getconfig(op, /)`.
fn getconfig(rt: &mut Rt, this: Value, op: Value) -> PyResult<Value> {
    let op = clinic::c_int(rt, op, 0)?;
    let conn = check_thread_connection(rt, &this)?;
    if !is_int_config(op) {
        return Err(rt.raise(Exc::ValueError, format!("unknown config 'op': {op}")));
    }
    let mut current: c_int = 0;
    // SAFETY: an open connection; a boolean verb takes `int, int*` (-1 only queries).
    let code = unsafe { ffi::db_config_flag(conn.db(), op, -1, &raw mut current) };
    if code != ffi::SQLITE_OK {
        util::set_error_from_db(rt, conn.db());
        return Err(pending(rt));
    }
    Ok(Value::from_bool(current != 0))
}

// ---- table ----

/// The namespace of `Connection`.
pub(super) static METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(new)),
    MethodDef::method("__init__", NativeFn::Keywords(init)),
    MethodDef::method("__del__", NativeFn::NoArgs(finalize)),
    MethodDef::method("__call__", NativeFn::Keywords(call_statement)),
    MethodDef::method("backup", NativeFn::Keywords(backup)).with_doc(docs::CONNECTION_BACKUP),
    MethodDef::method("close", NativeFn::NoArgs(close)).with_doc(docs::CONNECTION_CLOSE),
    MethodDef::method("commit", NativeFn::NoArgs(commit)).with_doc(docs::CONNECTION_COMMIT),
    MethodDef::method("create_aggregate", NativeFn::Keywords(create_aggregate))
        .with_doc(docs::CONNECTION_CREATE_AGGREGATE),
    MethodDef::method("create_collation", NativeFn::Keywords(create_collation))
        .with_doc(docs::CONNECTION_CREATE_COLLATION),
    MethodDef::method("create_function", NativeFn::Keywords(create_function))
        .with_doc(docs::CONNECTION_CREATE_FUNCTION),
    MethodDef::method("cursor", NativeFn::Keywords(cursor_method))
        .with_doc(docs::CONNECTION_CURSOR),
    MethodDef::method("__enter__", NativeFn::NoArgs(enter)).with_doc(docs::CONNECTION_ENTER),
    MethodDef::method(
        "executemany",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: executemany,
        },
    )
    .with_doc(docs::CONNECTION_EXECUTEMANY),
    MethodDef::method("executescript", NativeFn::OneArg(executescript))
        .with_doc(docs::CONNECTION_EXECUTESCRIPT),
    MethodDef::method(
        "execute",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: execute,
        },
    )
    .with_doc(docs::CONNECTION_EXECUTE),
    MethodDef::method(
        "__exit__",
        NativeFn::Positional {
            min: 3,
            max: 3,
            f: exit,
        },
    )
    .with_doc(docs::CONNECTION_EXIT),
    MethodDef::method("interrupt", NativeFn::NoArgs(interrupt))
        .with_doc(docs::CONNECTION_INTERRUPT),
    MethodDef::method("iterdump", NativeFn::Keywords(iterdump)).with_doc(docs::CONNECTION_ITERDUMP),
    MethodDef::method("rollback", NativeFn::NoArgs(rollback)).with_doc(docs::CONNECTION_ROLLBACK),
    MethodDef::method("set_authorizer", NativeFn::Keywords(set_authorizer))
        .with_doc(docs::CONNECTION_SET_AUTHORIZER),
    MethodDef::method(
        "set_progress_handler",
        NativeFn::Keywords(set_progress_handler),
    )
    .with_doc(docs::CONNECTION_SET_PROGRESS_HANDLER),
    MethodDef::method("set_trace_callback", NativeFn::Keywords(set_trace_callback))
        .with_doc(docs::CONNECTION_SET_TRACE_CALLBACK),
    MethodDef::method(
        "setlimit",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: setlimit,
        },
    )
    .with_doc(docs::SETLIMIT),
    MethodDef::method("getlimit", NativeFn::OneArg(getlimit)).with_doc(docs::GETLIMIT),
    MethodDef::method("serialize", NativeFn::Keywords(serialize)).with_doc(docs::SERIALIZE),
    MethodDef::method("deserialize", NativeFn::Keywords(deserialize)).with_doc(docs::DESERIALIZE),
    MethodDef::method(
        "create_window_function",
        NativeFn::Keywords(create_window_function),
    )
    .with_doc(docs::CREATE_WINDOW_FUNCTION),
    MethodDef::method("blobopen", NativeFn::Keywords(blobopen)).with_doc(docs::BLOBOPEN),
    MethodDef::method(
        "setconfig",
        NativeFn::Positional {
            min: 1,
            max: 2,
            f: setconfig,
        },
    )
    .with_doc(docs::SETCONFIG),
    MethodDef::method("getconfig", NativeFn::OneArg(getconfig)).with_doc(docs::GETCONFIG),
    MethodDef::getter("Warning", warning_member).as_member(),
    MethodDef::getter("Error", error_error_member).as_member(),
    MethodDef::getter("InterfaceError", interface_error_member).as_member(),
    MethodDef::getter("DatabaseError", database_error_member).as_member(),
    MethodDef::getter("DataError", data_error_member).as_member(),
    MethodDef::getter("OperationalError", operational_error_member).as_member(),
    MethodDef::getter("IntegrityError", integrity_error_member).as_member(),
    MethodDef::getter("InternalError", internal_error_member).as_member(),
    MethodDef::getter("ProgrammingError", programming_error_member).as_member(),
    MethodDef::getter("NotSupportedError", not_supported_error_member).as_member(),
    MethodDef::getset("isolation_level", get_isolation_level, set_isolation_level),
    MethodDef::getter("total_changes", get_total_changes),
    MethodDef::getter("in_transaction", get_in_transaction),
    MethodDef::getset("autocommit", get_autocommit, set_autocommit),
    MethodDef::getter("__text_signature__", get_sig),
    MethodDef::getset("row_factory", get_row_factory, set_row_factory),
    MethodDef::getset("text_factory", get_text_factory, set_text_factory),
];
