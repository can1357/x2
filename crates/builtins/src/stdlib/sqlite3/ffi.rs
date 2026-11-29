//! The SQLite C API `_sqlite3` calls, declared from `sqlite3.h` (SQLite 3.x, ABI-stable since
//! 3.0; every function here exists since 3.25, the oldest release whose window functions
//! CPython uses unconditionally).

use core::ffi::{c_char, c_double, c_int, c_uint, c_void};
use core::ptr;

/// `sqlite3`: a database connection.
#[repr(C)]
pub(super) struct Db {
    _opaque: [u8; 0],
}

/// `sqlite3_stmt`: a prepared statement.
#[repr(C)]
pub(super) struct Stmt {
    _opaque: [u8; 0],
}

/// `sqlite3_context`: the context of a user-defined function call.
#[repr(C)]
pub(super) struct FunctionContext {
    _opaque: [u8; 0],
}

/// `sqlite3_value`: a protected or unprotected SQL value.
#[repr(C)]
pub(super) struct SqlValue {
    _opaque: [u8; 0],
}

/// `sqlite3_blob`: an open BLOB handle.
#[repr(C)]
pub(super) struct BlobHandle {
    _opaque: [u8; 0],
}

/// `sqlite3_backup`: an online backup.
#[repr(C)]
pub(super) struct Backup {
    _opaque: [u8; 0],
}

/// `xFunc`/`xStep`/`xInverse` of a user-defined function.
pub(super) type FunctionFn = unsafe extern "C" fn(*mut FunctionContext, c_int, *mut *mut SqlValue);
/// `xFinal`/`xValue` of an aggregate.
pub(super) type FinalFn = unsafe extern "C" fn(*mut FunctionContext);
/// `xDestroy` of user data.
pub(super) type DestroyFn = unsafe extern "C" fn(*mut c_void);
/// The `sqlite3_exec` row callback.
pub(super) type ExecFn =
    unsafe extern "C" fn(*mut c_void, c_int, *mut *mut c_char, *mut *mut c_char) -> c_int;
/// The authorizer callback.
pub(super) type AuthorizerFn = unsafe extern "C" fn(
    *mut c_void,
    c_int,
    *const c_char,
    *const c_char,
    *const c_char,
    *const c_char,
) -> c_int;
/// The progress handler.
pub(super) type ProgressFn = unsafe extern "C" fn(*mut c_void) -> c_int;
/// The `sqlite3_trace_v2` callback.
pub(super) type TraceFn =
    unsafe extern "C" fn(c_uint, *mut c_void, *mut c_void, *mut c_void) -> c_int;
/// A collating function.
pub(super) type CollationFn =
    unsafe extern "C" fn(*mut c_void, c_int, *const c_void, c_int, *const c_void) -> c_int;

/// `SQLITE_TRANSIENT`: SQLite copies the bound or returned data before the call returns.
/// It is the destructor value `-1`, passed where `sqlite3.h` takes `void (*)(void*)`.
pub(super) const TRANSIENT: *mut c_void = ptr::without_provenance_mut(usize::MAX);

pub(super) const SQLITE_OK: c_int = 0;
pub(super) const SQLITE_ERROR: c_int = 1;
pub(super) const SQLITE_INTERNAL: c_int = 2;
pub(super) const SQLITE_PERM: c_int = 3;
pub(super) const SQLITE_ABORT: c_int = 4;
pub(super) const SQLITE_BUSY: c_int = 5;
pub(super) const SQLITE_LOCKED: c_int = 6;
pub(super) const SQLITE_NOMEM: c_int = 7;
pub(super) const SQLITE_READONLY: c_int = 8;
pub(super) const SQLITE_INTERRUPT: c_int = 9;
pub(super) const SQLITE_IOERR: c_int = 10;
pub(super) const SQLITE_CORRUPT: c_int = 11;
pub(super) const SQLITE_NOTFOUND: c_int = 12;
pub(super) const SQLITE_FULL: c_int = 13;
pub(super) const SQLITE_CANTOPEN: c_int = 14;
pub(super) const SQLITE_PROTOCOL: c_int = 15;
pub(super) const SQLITE_EMPTY: c_int = 16;
pub(super) const SQLITE_SCHEMA: c_int = 17;
pub(super) const SQLITE_TOOBIG: c_int = 18;
pub(super) const SQLITE_CONSTRAINT: c_int = 19;
pub(super) const SQLITE_MISMATCH: c_int = 20;
pub(super) const SQLITE_MISUSE: c_int = 21;
pub(super) const SQLITE_RANGE: c_int = 25;
pub(super) const SQLITE_ROW: c_int = 100;
pub(super) const SQLITE_DONE: c_int = 101;

pub(super) const SQLITE_DENY: c_int = 1;

pub(super) const SQLITE_INTEGER: c_int = 1;
pub(super) const SQLITE_FLOAT: c_int = 2;
pub(super) const SQLITE_TEXT: c_int = 3;
pub(super) const SQLITE_BLOB: c_int = 4;
pub(super) const SQLITE_NULL: c_int = 5;

pub(super) const SQLITE_OPEN_READWRITE: c_int = 0x02;
pub(super) const SQLITE_OPEN_CREATE: c_int = 0x04;
pub(super) const SQLITE_OPEN_URI: c_int = 0x40;
pub(super) const SQLITE_OPEN_FULLMUTEX: c_int = 0x0001_0000;

pub(super) const SQLITE_UTF8: c_int = 1;
pub(super) const SQLITE_DETERMINISTIC: c_int = 0x800;

pub(super) const SQLITE_LIMIT_SQL_LENGTH: c_int = 1;
pub(super) const SQLITE_LIMIT_FUNCTION_ARG: c_int = 6;

pub(super) const SQLITE_TRACE_STMT: c_uint = 0x01;

pub(super) const SQLITE_SERIALIZE_NOCOPY: c_uint = 0x001;
pub(super) const SQLITE_DESERIALIZE_FREEONCLOSE: c_uint = 1;
pub(super) const SQLITE_DESERIALIZE_RESIZEABLE: c_uint = 2;

crate::stdlib::system_library::system_functions! {
    #[link(name = "sqlite3")]
    library = "libsqlite3", dlopen = x2_dlopen_sqlite3, variable = "X2_LIBSQLITE3_LIBRARY";
    @variadic fn sqlite3_db_config(db: *mut Db, op: c_int, ...) -> c_int => db_config_function;
    pub(super) fn sqlite3_initialize() -> c_int;
    pub(super) fn sqlite3_libversion() -> *const c_char;
    pub(super) fn sqlite3_libversion_number() -> c_int;
    pub(super) fn sqlite3_threadsafe() -> c_int;
    pub(super) fn sqlite3_complete(sql: *const c_char) -> c_int;
    pub(super) fn sqlite3_keyword_count() -> c_int;
    pub(super) fn sqlite3_keyword_name(
        index: c_int,
        name: *mut *const c_char,
        size: *mut c_int,
    ) -> c_int;
    pub(super) fn sqlite3_errstr(code: c_int) -> *const c_char;
    pub(super) fn sqlite3_sleep(milliseconds: c_int) -> c_int;
    pub(super) fn sqlite3_malloc64(size: u64) -> *mut c_void;
    pub(super) fn sqlite3_free(data: *mut c_void);

    pub(super) fn sqlite3_open_v2(
        filename: *const c_char,
        db: *mut *mut Db,
        flags: c_int,
        vfs: *const c_char,
    ) -> c_int;
    pub(super) fn sqlite3_close(db: *mut Db) -> c_int;
    pub(super) fn sqlite3_close_v2(db: *mut Db) -> c_int;
    pub(super) fn sqlite3_busy_timeout(db: *mut Db, milliseconds: c_int) -> c_int;
    pub(super) fn sqlite3_errcode(db: *mut Db) -> c_int;
    pub(super) fn sqlite3_extended_errcode(db: *mut Db) -> c_int;
    pub(super) fn sqlite3_errmsg(db: *mut Db) -> *const c_char;
    pub(super) fn sqlite3_get_autocommit(db: *mut Db) -> c_int;
    pub(super) fn sqlite3_changes(db: *mut Db) -> c_int;
    pub(super) fn sqlite3_total_changes(db: *mut Db) -> c_int;
    pub(super) fn sqlite3_last_insert_rowid(db: *mut Db) -> i64;
    pub(super) fn sqlite3_limit(db: *mut Db, category: c_int, limit: c_int) -> c_int;
    pub(super) fn sqlite3_interrupt(db: *mut Db);
    pub(super) fn sqlite3_exec(
        db: *mut Db,
        sql: *const c_char,
        callback: Option<ExecFn>,
        argument: *mut c_void,
        message: *mut *mut c_char,
    ) -> c_int;

    pub(super) fn sqlite3_create_function_v2(
        db: *mut Db,
        name: *const c_char,
        arguments: c_int,
        flags: c_int,
        data: *mut c_void,
        function: Option<FunctionFn>,
        step: Option<FunctionFn>,
        finalize: Option<FinalFn>,
        destroy: Option<DestroyFn>,
    ) -> c_int;
    pub(super) fn sqlite3_create_window_function(
        db: *mut Db,
        name: *const c_char,
        arguments: c_int,
        flags: c_int,
        data: *mut c_void,
        step: Option<FunctionFn>,
        finalize: Option<FinalFn>,
        value: Option<FinalFn>,
        inverse: Option<FunctionFn>,
        destroy: Option<DestroyFn>,
    ) -> c_int;
    pub(super) fn sqlite3_create_collation_v2(
        db: *mut Db,
        name: *const c_char,
        encoding: c_int,
        data: *mut c_void,
        compare: Option<CollationFn>,
        destroy: Option<DestroyFn>,
    ) -> c_int;
    pub(super) fn sqlite3_set_authorizer(
        db: *mut Db,
        callback: Option<AuthorizerFn>,
        data: *mut c_void,
    ) -> c_int;
    pub(super) fn sqlite3_progress_handler(
        db: *mut Db,
        instructions: c_int,
        callback: Option<ProgressFn>,
        data: *mut c_void,
    );
    pub(super) fn sqlite3_trace_v2(
        db: *mut Db,
        mask: c_uint,
        callback: Option<TraceFn>,
        data: *mut c_void,
    ) -> c_int;

    pub(super) fn sqlite3_user_data(context: *mut FunctionContext) -> *mut c_void;
    pub(super) fn sqlite3_context_db_handle(context: *mut FunctionContext) -> *mut Db;
    pub(super) fn sqlite3_aggregate_context(
        context: *mut FunctionContext,
        bytes: c_int,
    ) -> *mut c_void;
    pub(super) fn sqlite3_result_null(context: *mut FunctionContext);
    pub(super) fn sqlite3_result_int64(context: *mut FunctionContext, value: i64);
    pub(super) fn sqlite3_result_double(context: *mut FunctionContext, value: c_double);
    pub(super) fn sqlite3_result_text(
        context: *mut FunctionContext,
        text: *const c_char,
        length: c_int,
        destructor: *mut c_void,
    );
    pub(super) fn sqlite3_result_blob(
        context: *mut FunctionContext,
        data: *const c_void,
        length: c_int,
        destructor: *mut c_void,
    );
    pub(super) fn sqlite3_result_error(
        context: *mut FunctionContext,
        message: *const c_char,
        length: c_int,
    );
    pub(super) fn sqlite3_result_error_nomem(context: *mut FunctionContext);
    pub(super) fn sqlite3_result_error_toobig(context: *mut FunctionContext);
    pub(super) fn sqlite3_value_type(value: *mut SqlValue) -> c_int;
    pub(super) fn sqlite3_value_int64(value: *mut SqlValue) -> i64;
    pub(super) fn sqlite3_value_double(value: *mut SqlValue) -> c_double;
    pub(super) fn sqlite3_value_text(value: *mut SqlValue) -> *const u8;
    pub(super) fn sqlite3_value_blob(value: *mut SqlValue) -> *const c_void;
    pub(super) fn sqlite3_value_bytes(value: *mut SqlValue) -> c_int;
    pub(super) fn sqlite3_value_dup(value: *mut SqlValue) -> *mut SqlValue;
    pub(super) fn sqlite3_value_free(value: *mut SqlValue);

    pub(super) fn sqlite3_prepare_v2(
        db: *mut Db,
        sql: *const c_char,
        bytes: c_int,
        statement: *mut *mut Stmt,
        tail: *mut *const c_char,
    ) -> c_int;
    pub(super) fn sqlite3_step(statement: *mut Stmt) -> c_int;
    pub(super) fn sqlite3_reset(statement: *mut Stmt) -> c_int;
    pub(super) fn sqlite3_finalize(statement: *mut Stmt) -> c_int;
    pub(super) fn sqlite3_db_handle(statement: *mut Stmt) -> *mut Db;
    pub(super) fn sqlite3_stmt_readonly(statement: *mut Stmt) -> c_int;
    pub(super) fn sqlite3_stmt_status(statement: *mut Stmt, op: c_int, reset: c_int) -> c_int;
    pub(super) fn sqlite3_stmt_busy(statement: *mut Stmt) -> c_int;
    pub(super) fn sqlite3_expanded_sql(statement: *mut Stmt) -> *mut c_char;
    pub(super) fn sqlite3_bind_parameter_count(statement: *mut Stmt) -> c_int;
    pub(super) fn sqlite3_bind_parameter_name(statement: *mut Stmt, index: c_int) -> *const c_char;
    pub(super) fn sqlite3_bind_null(statement: *mut Stmt, index: c_int) -> c_int;
    pub(super) fn sqlite3_bind_int64(statement: *mut Stmt, index: c_int, value: i64) -> c_int;
    pub(super) fn sqlite3_bind_double(statement: *mut Stmt, index: c_int, value: c_double)
    -> c_int;
    pub(super) fn sqlite3_bind_text(
        statement: *mut Stmt,
        index: c_int,
        text: *const c_char,
        length: c_int,
        destructor: *mut c_void,
    ) -> c_int;
    pub(super) fn sqlite3_bind_blob(
        statement: *mut Stmt,
        index: c_int,
        data: *const c_void,
        length: c_int,
        destructor: *mut c_void,
    ) -> c_int;
    pub(super) fn sqlite3_column_count(statement: *mut Stmt) -> c_int;
    pub(super) fn sqlite3_data_count(statement: *mut Stmt) -> c_int;
    pub(super) fn sqlite3_column_name(statement: *mut Stmt, column: c_int) -> *const c_char;
    pub(super) fn sqlite3_column_decltype(statement: *mut Stmt, column: c_int) -> *const c_char;
    pub(super) fn sqlite3_column_type(statement: *mut Stmt, column: c_int) -> c_int;
    pub(super) fn sqlite3_column_value(statement: *mut Stmt, column: c_int) -> *mut SqlValue;
    pub(super) fn sqlite3_column_int64(statement: *mut Stmt, column: c_int) -> i64;
    pub(super) fn sqlite3_column_double(statement: *mut Stmt, column: c_int) -> c_double;
    pub(super) fn sqlite3_column_text(statement: *mut Stmt, column: c_int) -> *const u8;
    pub(super) fn sqlite3_column_blob(statement: *mut Stmt, column: c_int) -> *const c_void;
    pub(super) fn sqlite3_column_bytes(statement: *mut Stmt, column: c_int) -> c_int;

    pub(super) fn sqlite3_backup_init(
        destination: *mut Db,
        destination_name: *const c_char,
        source: *mut Db,
        source_name: *const c_char,
    ) -> *mut Backup;
    pub(super) fn sqlite3_backup_step(backup: *mut Backup, pages: c_int) -> c_int;
    pub(super) fn sqlite3_backup_remaining(backup: *mut Backup) -> c_int;
    pub(super) fn sqlite3_backup_pagecount(backup: *mut Backup) -> c_int;
    pub(super) fn sqlite3_backup_finish(backup: *mut Backup) -> c_int;

    pub(super) fn sqlite3_serialize(
        db: *mut Db,
        schema: *const c_char,
        size: *mut i64,
        flags: c_uint,
    ) -> *mut u8;
    pub(super) fn sqlite3_deserialize(
        db: *mut Db,
        schema: *const c_char,
        data: *mut u8,
        size: i64,
        buffer_size: i64,
        flags: c_uint,
    ) -> c_int;

    pub(super) fn sqlite3_blob_open(
        db: *mut Db,
        database: *const c_char,
        table: *const c_char,
        column: *const c_char,
        row: i64,
        writable: c_int,
        blob: *mut *mut BlobHandle,
    ) -> c_int;
    pub(super) fn sqlite3_blob_close(blob: *mut BlobHandle) -> c_int;
    pub(super) fn sqlite3_blob_bytes(blob: *mut BlobHandle) -> c_int;
    pub(super) fn sqlite3_blob_read(
        blob: *mut BlobHandle,
        data: *mut c_void,
        length: c_int,
        offset: c_int,
    ) -> c_int;
    pub(super) fn sqlite3_blob_write(
        blob: *mut BlobHandle,
        data: *const c_void,
        length: c_int,
        offset: c_int,
    ) -> c_int;
}

/// Returns the byte offset of a SQL error, when the system SQLite exports the
/// optional 3.38 API. Older libraries can still run all SQLite operations.
pub(super) unsafe fn error_offset(db: *mut Db) -> c_int {
    type Offset = unsafe extern "C" fn(*mut Db) -> c_int;
    static FUNCTION: std::sync::LazyLock<Option<Offset>> = std::sync::LazyLock::new(|| {
        #[cfg(x2_dlopen_sqlite3)]
        {
            use crate::stdlib::system_library::Library;
            let library = Library::open(option_env!("X2_LIBSQLITE3_LIBRARY")?).ok()?;
            // SAFETY: `Offset` is the C API's declared function signature.
            unsafe { library.function::<Offset>(c"sqlite3_error_offset") }.ok()
        }
        #[cfg(all(unix, not(x2_dlopen_sqlite3)))]
        {
            // SAFETY: the linked SQLite library has been loaded by the process.
            let address = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"sqlite3_error_offset".as_ptr()) };
            if address.is_null() { return None; }
            // SAFETY: the symbol has the signature of `Offset`.
            Some(unsafe { core::mem::transmute::<*mut c_void, Offset>(address) })
        }
        #[cfg(all(not(unix), not(x2_dlopen_sqlite3)))]
        None
    });
    // SAFETY: the caller passes its open connection.
    FUNCTION.map_or(-1, |offset| unsafe { offset(db) })
}

/// Queries or sets a boolean `SQLITE_DBCONFIG_*` option.
///
/// # Safety
/// `db` is open, `op` takes `int, int*` arguments, and `result` is writable.
#[inline]
pub(super) unsafe fn db_config_flag(
    db: *mut Db,
    op: c_int,
    flag: c_int,
    result: *mut c_int,
) -> c_int {
    #[cfg(x2_dlopen_sqlite3)]
    let configure = db_config_function();
    #[cfg(not(x2_dlopen_sqlite3))]
    let configure = sqlite3_db_config;
    // SAFETY: the caller supplies an open connection, a boolean opcode and a writable `int*`.
    unsafe { configure(db, op, flag, result) }
}
