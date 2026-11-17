//! Docstrings of the `_sqlite3` types' methods, verbatim from CPython 3.15.2's `Modules/_sqlite/clinic/*.h`.

/// `__doc__` of `blob_close`.
pub(super) const BLOB_CLOSE: &str = "close($self, /)\n--\n\nClose the blob.";
/// `__doc__` of `blob_read`.
pub(super) const BLOB_READ: &str = "read($self, length=-1, /)\n--\n\nRead data at the current offset position.\n\n  length\n    Read length in bytes.\n\nIf the end of the blob is reached, the data up to end of file will\nbe returned.  When length is not specified, or is negative,\nBlob.read() will read until the end of the blob.";
/// `__doc__` of `blob_write`.
pub(super) const BLOB_WRITE: &str = "write($self, data, /)\n--\n\nWrite data at the current offset.\n\nThis function cannot change the blob length.  Writing beyond the end\nof the blob will result in an exception being raised.";
/// `__doc__` of `blob_seek`.
pub(super) const BLOB_SEEK: &str = "seek($self, offset, origin=0, /)\n--\n\nSet the current access position to offset.\n\nThe origin argument defaults to os.SEEK_SET (absolute blob\npositioning).  Other values for origin are os.SEEK_CUR (seek\nrelative to the current position) and os.SEEK_END (seek relative to\nthe blob's end).";
/// `__doc__` of `blob_tell`.
pub(super) const BLOB_TELL: &str =
    "tell($self, /)\n--\n\nReturn the current access position for the blob.";
/// `__doc__` of `blob_enter`.
pub(super) const BLOB_ENTER: &str = "__enter__($self, /)\n--\n\nBlob context manager enter.";
/// `__doc__` of `blob_exit`.
pub(super) const BLOB_EXIT: &str =
    "__exit__($self, type, val, tb, /)\n--\n\nBlob context manager exit.";
/// `__doc__` of `pysqlite_connection_cursor`.
pub(super) const CONNECTION_CURSOR: &str =
    "cursor($self, /, factory=<unrepresentable>)\n--\n\nReturn a cursor for the connection.";
/// `__doc__` of `blobopen`.
pub(super) const BLOBOPEN: &str = "blobopen($self, table, column, rowid, /, *, readonly=False, name='main')\n--\n\nOpen and return a BLOB object.\n\n  table\n    Table name.\n  column\n    Column name.\n  rowid\n    Row id.\n  readonly\n    Open the BLOB without write permissions.\n  name\n    Database name.";
/// `__doc__` of `pysqlite_connection_close`.
pub(super) const CONNECTION_CLOSE: &str = "close($self, /)\n--\n\nClose the database connection.\n\nAny pending transaction is not committed implicitly.";
/// `__doc__` of `pysqlite_connection_commit`.
pub(super) const CONNECTION_COMMIT: &str = "commit($self, /)\n--\n\nCommit any pending transaction to the database.\n\nIf there is no open transaction, this method is a no-op.";
/// `__doc__` of `pysqlite_connection_rollback`.
pub(super) const CONNECTION_ROLLBACK: &str = "rollback($self, /)\n--\n\nRoll back to the start of any pending transaction.\n\nIf there is no open transaction, this method is a no-op.";
/// `__doc__` of `pysqlite_connection_create_function`.
pub(super) const CONNECTION_CREATE_FUNCTION: &str = "create_function($self, name, narg, func, /, *, deterministic=False)\n--\n\nCreates a new function.";
/// `__doc__` of `create_window_function`.
pub(super) const CREATE_WINDOW_FUNCTION: &str = "create_window_function($self, name, num_params, aggregate_class, /)\n--\n\nCreates or redefines an aggregate window function. Non-standard.\n\n  name\n    The name of the SQL aggregate window function to be created or\n    redefined.\n  num_params\n    The number of arguments the step and inverse methods takes.\n  aggregate_class\n    A class with step(), finalize(), value(), and inverse() methods.\n    Set to None to clear the window function.";
/// `__doc__` of `pysqlite_connection_create_aggregate`.
pub(super) const CONNECTION_CREATE_AGGREGATE: &str =
    "create_aggregate($self, name, n_arg, aggregate_class, /)\n--\n\nCreates a new aggregate.";
/// `__doc__` of `pysqlite_connection_set_authorizer`.
pub(super) const CONNECTION_SET_AUTHORIZER: &str =
    "set_authorizer($self, authorizer_callback, /)\n--\n\nSet authorizer callback.";
/// `__doc__` of `pysqlite_connection_set_progress_handler`.
pub(super) const CONNECTION_SET_PROGRESS_HANDLER: &str = "set_progress_handler($self, progress_handler, /, n)\n--\n\nSet progress handler callback.\n\n  progress_handler\n    A callable that takes no arguments.\n    If the callable returns non-zero, the current query is\n    terminated, and an exception is raised.\n  n\n    The number of SQLite virtual machine instructions that are\n    executed between invocations of 'progress_handler'.\n\nIf 'progress_handler' is None or 'n' is 0, the progress handler is\ndisabled.";
/// `__doc__` of `pysqlite_connection_set_trace_callback`.
pub(super) const CONNECTION_SET_TRACE_CALLBACK: &str = "set_trace_callback($self, trace_callback, /)\n--\n\nSet a trace callback called for each SQL statement (passed as unicode).";
/// `__doc__` of `pysqlite_connection_execute`.
pub(super) const CONNECTION_EXECUTE: &str =
    "execute($self, sql, parameters=(), /)\n--\n\nExecutes an SQL statement.";
/// `__doc__` of `pysqlite_connection_executemany`.
pub(super) const CONNECTION_EXECUTEMANY: &str =
    "executemany($self, sql, parameters, /)\n--\n\nRepeatedly executes an SQL statement.";
/// `__doc__` of `pysqlite_connection_executescript`.
pub(super) const CONNECTION_EXECUTESCRIPT: &str =
    "executescript($self, sql_script, /)\n--\n\nExecutes multiple SQL statements at once.";
/// `__doc__` of `pysqlite_connection_interrupt`.
pub(super) const CONNECTION_INTERRUPT: &str =
    "interrupt($self, /)\n--\n\nAbort any pending database operation.";
/// `__doc__` of `pysqlite_connection_iterdump`.
pub(super) const CONNECTION_ITERDUMP: &str = "iterdump($self, /, *, filter=None)\n--\n\nReturns iterator to the dump of the database in an SQL text format.\n\n  filter\n    An optional LIKE pattern for database objects to dump";
/// `__doc__` of `pysqlite_connection_backup`.
pub(super) const CONNECTION_BACKUP: &str = "backup($self, /, target, *, pages=-1, progress=None, name='main',\n       sleep=0.25)\n--\n\nMakes a backup of the database.";
/// `__doc__` of `pysqlite_connection_create_collation`.
pub(super) const CONNECTION_CREATE_COLLATION: &str =
    "create_collation($self, name, callback, /)\n--\n\nCreates a collation function.";
/// `__doc__` of `serialize`.
pub(super) const SERIALIZE: &str = "serialize($self, /, *, name='main')\n--\n\nSerialize a database into a byte string.\n\n  name\n    Which database to serialize.\n\nFor an ordinary on-disk database file, the serialization is just\na copy of the disk file.  For an in-memory database or a \"temp\"\ndatabase, the serialization is the same sequence of bytes which\nwould be written to disk if that database were backed up to disk.";
/// `__doc__` of `deserialize`.
pub(super) const DESERIALIZE: &str = "deserialize($self, data, /, *, name='main')\n--\n\nLoad a serialized database.\n\n  data\n    The serialized database content.\n  name\n    Which database to reopen with the deserialization.\n\nThe deserialize interface causes the database connection to\ndisconnect from the target database, and then reopen it as\nan in-memory database based on the given serialized data.\n\nThe deserialize interface will fail with SQLITE_BUSY if the database\nis currently in a read transaction or is involved in a backup\noperation.";
/// `__doc__` of `pysqlite_connection_enter`.
pub(super) const CONNECTION_ENTER: &str = "__enter__($self, /)\n--\n\nCalled when the connection is used as a context manager.\n\nReturns itself as a convenience to the caller.";
/// `__doc__` of `pysqlite_connection_exit`.
pub(super) const CONNECTION_EXIT: &str = "__exit__($self, type, value, traceback, /)\n--\n\nCalled when the connection is used as a context manager.\n\nIf there was any exception, a rollback takes place; otherwise we\ncommit.";
/// `__doc__` of `setlimit`.
pub(super) const SETLIMIT: &str = "setlimit($self, category, limit, /)\n--\n\nSet connection run-time limits.\n\n  category\n    The limit category to be set.\n  limit\n    The new limit. If the new limit is a negative number, the limit\n    is unchanged.\n\nAttempts to increase a limit above its hard upper bound are silently\ntruncated to the hard upper bound. Regardless of whether or not the\nlimit was changed, the prior value of the limit is returned.";
/// `__doc__` of `getlimit`.
pub(super) const GETLIMIT: &str = "getlimit($self, category, /)\n--\n\nGet connection run-time limits.\n\n  category\n    The limit category to be queried.";
/// `__doc__` of `setconfig`.
pub(super) const SETCONFIG: &str = "setconfig($self, op, enable=True, /)\n--\n\nSet a boolean connection configuration option.\n\n  op\n    The configuration verb; one of the sqlite3.SQLITE_DBCONFIG codes.";
/// `__doc__` of `getconfig`.
pub(super) const GETCONFIG: &str = "getconfig($self, op, /)\n--\n\nQuery a boolean connection configuration option.\n\n  op\n    The configuration verb; one of the sqlite3.SQLITE_DBCONFIG codes.";
/// `__doc__` of `pysqlite_cursor_execute`.
pub(super) const CURSOR_EXECUTE: &str =
    "execute($self, sql, parameters=(), /)\n--\n\nExecutes an SQL statement.";
/// `__doc__` of `pysqlite_cursor_executemany`.
pub(super) const CURSOR_EXECUTEMANY: &str =
    "executemany($self, sql, seq_of_parameters, /)\n--\n\nRepeatedly executes an SQL statement.";
/// `__doc__` of `pysqlite_cursor_executescript`.
pub(super) const CURSOR_EXECUTESCRIPT: &str =
    "executescript($self, sql_script, /)\n--\n\nExecutes multiple SQL statements at once.";
/// `__doc__` of `pysqlite_cursor_fetchone`.
pub(super) const CURSOR_FETCHONE: &str =
    "fetchone($self, /)\n--\n\nFetches one row from the resultset.";
/// `__doc__` of `pysqlite_cursor_fetchmany`.
pub(super) const CURSOR_FETCHMANY: &str = "fetchmany($self, /, size=1)\n--\n\nFetches several rows from the resultset.\n\n  size\n    The default value is set by the Cursor.arraysize attribute.";
/// `__doc__` of `pysqlite_cursor_fetchall`.
pub(super) const CURSOR_FETCHALL: &str =
    "fetchall($self, /)\n--\n\nFetches all rows from the resultset.";
/// `__doc__` of `pysqlite_cursor_setinputsizes`.
pub(super) const CURSOR_SETINPUTSIZES: &str =
    "setinputsizes($self, sizes, /)\n--\n\nRequired by DB-API. Does nothing in sqlite3.";
/// `__doc__` of `pysqlite_cursor_setoutputsize`.
pub(super) const CURSOR_SETOUTPUTSIZE: &str = "setoutputsize($self, size, column=None, /)\n--\n\nRequired by DB-API. Does nothing in sqlite3.";
/// `__doc__` of `pysqlite_cursor_close`.
pub(super) const CURSOR_CLOSE: &str = "close($self, /)\n--\n\nCloses the cursor.";
/// `__doc__` of `pysqlite_row_keys`.
pub(super) const ROW_KEYS: &str = "keys($self, /)\n--\n\nReturns the keys of the row.";
