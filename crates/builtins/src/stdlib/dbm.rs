//! `_dbm`: the `ndbm` database interface over the C library's `ndbm` (ADR 0086; on Linux,
//! whose C library has none, Berkeley DB's, `cfg(x2_ndbm_bdb)` from `build.rs`), the
//! implementation module of `dbm.ndbm`.
//!
//! A port of CPython 3.15's `Modules/_dbmmodule.c`: the same `dbm_*` calls, open flags,
//! cached length, argument conversions and messages.

use core::cell::RefCell;
#[cfg(not(x2_ndbm_bdb))]
use core::ffi::c_char;
use core::ffi::{CStr, c_int, c_void};
use core::ptr;

use abi::Value;
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    BuiltinType, Exc, Gc, MethodDef, NativeFn, PyResult, Raised, Rt, TypeFlags, buffer, bytes,
    call, int, list, native, string, tuple,
};
use vm::{TypeKey, VmThread};

use super::clinic::{self, Signature};

/// Registry identity of `_dbm.error`.
pub static ERROR_TYPE: TypeKey = TypeKey::new("_dbm.error");
/// Registry identity of `_dbm.dbm`.
pub static DBM_TYPE: TypeKey = TypeKey::new("_dbm.dbm");

// ---- ndbm ----

/// The length field of `datum`: `size_t` in macOS's `ndbm.h`.
#[cfg(not(x2_ndbm_bdb))]
type DatumSize = usize;
/// The length field of `datum`: `int` in Berkeley DB's `db.h`.
#[cfg(x2_ndbm_bdb)]
type DatumSize = c_int;

/// A length as a datum's.
#[cfg(not(x2_ndbm_bdb))]
const fn datum_size(length: usize) -> DatumSize {
    length
}

/// A length as a datum's (`int`; C's conversion of a longer one would not fit either).
#[cfg(x2_ndbm_bdb)]
fn datum_size(length: usize) -> DatumSize {
    c_int::try_from(length).unwrap_or(c_int::MAX)
}

/// A datum's length in bytes.
#[cfg(not(x2_ndbm_bdb))]
const fn datum_length(size: DatumSize) -> usize {
    size
}

/// A datum's length in bytes (a negative `int` is no data).
#[cfg(x2_ndbm_bdb)]
fn datum_length(size: DatumSize) -> usize {
    usize::try_from(size).unwrap_or(0)
}

/// `datum` of `ndbm.h`.
#[repr(C)]
#[derive(Clone, Copy)]
struct Datum {
    dptr: *mut c_void,
    dsize: DatumSize,
}

impl Datum {
    /// A datum over `data` for the duration of one call.
    #[cfg_attr(
        not(x2_ndbm_bdb),
        expect(
            clippy::missing_const_for_fn,
            reason = "Berkeley DB's length conversion is not const"
        )
    )]
    fn of(data: &[u8]) -> Self {
        Self {
            dptr: data.as_ptr().cast_mut().cast(),
            dsize: datum_size(data.len()),
        }
    }

    /// The bytes a datum returned by `ndbm` points at, valid until the next call.
    #[cfg_attr(
        not(x2_ndbm_bdb),
        expect(
            clippy::missing_const_for_fn,
            reason = "Berkeley DB's length conversion is not const"
        )
    )]
    fn bytes(&self) -> &[u8] {
        if self.dptr.is_null() || self.dsize == 0 {
            &[]
        } else {
            // SAFETY: `ndbm` returned a datum of `dsize` bytes at `dptr`, valid until the
            // next call on the database; the caller copies it before that.
            unsafe { core::slice::from_raw_parts(self.dptr.cast(), datum_length(self.dsize)) }
        }
    }
}

/// `DBM`, opaque.
#[repr(C)]
struct Dbm {
    _opaque: [u8; 0],
}

const DBM_INSERT: c_int = 0;
const DBM_REPLACE: c_int = 1;

#[cfg(not(x2_ndbm_bdb))]
unsafe extern "C" {
    fn dbm_open(file: *const c_char, flags: c_int, mode: libc::mode_t) -> *mut Dbm;
    fn dbm_close(db: *mut Dbm);
    fn dbm_fetch(db: *mut Dbm, key: Datum) -> Datum;
    fn dbm_store(db: *mut Dbm, key: Datum, content: Datum, mode: c_int) -> c_int;
    fn dbm_delete(db: *mut Dbm, key: Datum) -> c_int;
    fn dbm_firstkey(db: *mut Dbm) -> Datum;
    fn dbm_nextkey(db: *mut Dbm) -> Datum;
    fn dbm_error(db: *mut Dbm) -> c_int;
    fn dbm_clearerr(db: *mut Dbm) -> c_int;
}

#[cfg(x2_ndbm_bdb)]
use berkeley::{
    dbm_clearerr, dbm_close, dbm_delete, dbm_error, dbm_fetch, dbm_firstkey, dbm_nextkey, dbm_open,
    dbm_store,
};

/// Berkeley DB's `ndbm` functions (`db.h` maps the `dbm_*` names to `__db_ndbm_*`), from the
/// library `build.rs` found, opened when `_dbm` is first imported.
#[cfg(x2_ndbm_bdb)]
mod berkeley {
    use core::ffi::{c_char, c_int};
    use std::sync::LazyLock;

    use super::{Datum, Dbm};
    use crate::stdlib::system_library::Library;

    /// The resolved functions.
    struct Functions {
        open: unsafe extern "C" fn(*const c_char, c_int, libc::mode_t) -> *mut Dbm,
        close: unsafe extern "C" fn(*mut Dbm),
        fetch: unsafe extern "C" fn(*mut Dbm, Datum) -> Datum,
        store: unsafe extern "C" fn(*mut Dbm, Datum, Datum, c_int) -> c_int,
        delete: unsafe extern "C" fn(*mut Dbm, Datum) -> c_int,
        firstkey: unsafe extern "C" fn(*mut Dbm) -> Datum,
        nextkey: unsafe extern "C" fn(*mut Dbm) -> Datum,
        error: unsafe extern "C" fn(*mut Dbm) -> c_int,
        clearerr: unsafe extern "C" fn(*mut Dbm) -> c_int,
    }

    static FUNCTIONS: LazyLock<Result<Functions, String>> = LazyLock::new(resolve);

    fn resolve() -> Result<Functions, String> {
        // `option_env!`: rustdoc compiles the crate without the build script's variables.
        let name =
            option_env!("X2_NDBM_LIBRARY").ok_or("Berkeley DB was not found at build time")?;
        let library = Library::open(name)?;
        // SAFETY: each type is the C declaration of that function in Berkeley DB's `db.h`.
        unsafe {
            Ok(Functions {
                open: library.function(c"__db_ndbm_open")?,
                close: library.function(c"__db_ndbm_close")?,
                fetch: library.function(c"__db_ndbm_fetch")?,
                store: library.function(c"__db_ndbm_store")?,
                delete: library.function(c"__db_ndbm_delete")?,
                firstkey: library.function(c"__db_ndbm_firstkey")?,
                nextkey: library.function(c"__db_ndbm_nextkey")?,
                error: library.function(c"__db_ndbm_error")?,
                clearerr: library.function(c"__db_ndbm_clearerr")?,
            })
        }
    }

    /// Opens Berkeley DB once; why it cannot be.
    pub(super) fn load() -> Result<(), &'static str> {
        FUNCTIONS.as_ref().map(|_| ()).map_err(String::as_str)
    }

    fn functions() -> &'static Functions {
        FUNCTIONS
            .as_ref()
            .expect("`_dbm` loads Berkeley DB when it is imported")
    }

    pub(super) unsafe fn dbm_open(
        file: *const c_char,
        flags: c_int,
        mode: libc::mode_t,
    ) -> *mut Dbm {
        // SAFETY: the caller's contract is the C function's.
        unsafe { (functions().open)(file, flags, mode) }
    }

    pub(super) unsafe fn dbm_close(db: *mut Dbm) {
        // SAFETY: as above.
        unsafe { (functions().close)(db) }
    }

    pub(super) unsafe fn dbm_fetch(db: *mut Dbm, key: Datum) -> Datum {
        // SAFETY: as above.
        unsafe { (functions().fetch)(db, key) }
    }

    pub(super) unsafe fn dbm_store(db: *mut Dbm, key: Datum, content: Datum, mode: c_int) -> c_int {
        // SAFETY: as above.
        unsafe { (functions().store)(db, key, content, mode) }
    }

    pub(super) unsafe fn dbm_delete(db: *mut Dbm, key: Datum) -> c_int {
        // SAFETY: as above.
        unsafe { (functions().delete)(db, key) }
    }

    pub(super) unsafe fn dbm_firstkey(db: *mut Dbm) -> Datum {
        // SAFETY: as above.
        unsafe { (functions().firstkey)(db) }
    }

    pub(super) unsafe fn dbm_nextkey(db: *mut Dbm) -> Datum {
        // SAFETY: as above.
        unsafe { (functions().nextkey)(db) }
    }

    pub(super) unsafe fn dbm_error(db: *mut Dbm) -> c_int {
        // SAFETY: as above.
        unsafe { (functions().error)(db) }
    }

    pub(super) unsafe fn dbm_clearerr(db: *mut Dbm) -> c_int {
        // SAFETY: as above.
        unsafe { (functions().clearerr)(db) }
    }
}

/// The value of `_dbm.library`: CPython names the `ndbm.h` build `GNU gdbm` too.
#[cfg(not(x2_ndbm_bdb))]
const LIBRARY: &str = "GNU gdbm";
/// The value of `_dbm.library` of a Berkeley DB build.
#[cfg(x2_ndbm_bdb)]
const LIBRARY: &str = "Berkeley DB";

const CLOSED: &str = "DBM object has already been closed";

// ---- the database object ----

struct DbmState {
    /// The open database; null once closed.
    db: *mut Dbm,
    /// The `open(2)` flags it was opened with.
    flags: c_int,
    /// The number of keys, when known (CPython's `di_size`).
    size: Option<usize>,
}

impl Drop for DbmState {
    fn drop(&mut self) {
        if !self.db.is_null() {
            // SAFETY: the database is open and closed once.
            unsafe { dbm_close(self.db) };
        }
    }
}

impl DbmState {
    fn fetch(&self, key: &[u8]) -> Option<Vec<u8>> {
        // SAFETY: the database is open (checked by the callers) and the key is live.
        let found = unsafe { dbm_fetch(self.db, Datum::of(key)) };
        (!found.dptr.is_null()).then(|| found.bytes().to_vec())
    }

    /// Clears and reports the database's error flag (`dbm_error`).
    fn take_error(&self) -> bool {
        // SAFETY: the database is open.
        unsafe {
            if dbm_error(self.db) == 0 {
                false
            } else {
                dbm_clearerr(self.db);
                true
            }
        }
    }

    fn clear_error(&self) {
        // SAFETY: the database is open.
        unsafe { dbm_clearerr(self.db) };
    }

    /// Every key, in the database's order.
    fn keys(&self) -> Vec<Vec<u8>> {
        let mut keys = Vec::new();
        // SAFETY: the database is open; each key is copied before the next call.
        let mut key = unsafe { dbm_firstkey(self.db) };
        while !key.dptr.is_null() {
            keys.push(key.bytes().to_vec());
            // SAFETY: as above.
            key = unsafe { dbm_nextkey(self.db) };
        }
        keys
    }

    fn has_keys(&self) -> bool {
        // SAFETY: the database is open.
        !unsafe { dbm_firstkey(self.db) }.dptr.is_null()
    }
}

struct DbmObject {
    state: RefCell<DbmState>,
}

// SAFETY: the payload owns only the `ndbm` handle; no GC references.
unsafe impl native::NativeObject for DbmObject {}

fn object(value: &Value) -> &DbmObject {
    native::get::<DbmObject>(value).expect("method descriptor validates the receiver")
}

fn error(rt: &mut Rt, message: &'static str) -> Raised {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let class = unsafe { VmThread::from_rt(rt) }
        .registered_type(&ERROR_TYPE)
        .expect("_dbm initialized");
    rt.raise_class(class, message)
}

/// `PyArg_Parse(value, "s#")`: a str as UTF-8, or a read-only bytes-like object (one
/// without a buffer release, which leaves `bytes`).
fn key_bytes(rt: &mut Rt, value: Value) -> PyResult<Vec<u8>> {
    if let Some(text) = Gc::<string::Str>::downcast(value) {
        return string::encode(rt, text, Value::MISSING, Value::MISSING);
    }
    if rt.has_type_flags(value, TypeFlags::BYTES_SUBCLASS)
        && let Some(data) = bytes::as_vec(value)
    {
        return Ok(data);
    }
    if buffer::supports(rt, value)? {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "argument must be read-only bytes-like object, not {}",
                rt.arg_type_name(value)
            ),
        ));
    }
    Err(rt.raise(
        Exc::TypeError,
        format!(
            "a bytes-like object is required, not '{}'",
            rt.arg_type_name(value)
        ),
    ))
}

/// `key_bytes`, with any failure replaced by a `TypeError` saying `message`.
fn stored_bytes(rt: &mut Rt, value: Value, message: &'static str) -> PyResult<Vec<u8>> {
    key_bytes(rt, value).map_err(|_| {
        rt.clear_exception();
        rt.raise(Exc::TypeError, message)
    })
}

fn length(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let size = {
        let mut state = object(&this).state.borrow_mut();
        if state.db.is_null() {
            None
        } else {
            let size = state.size.unwrap_or_else(|| state.keys().len());
            state.size = Some(size);
            Some(size)
        }
    };
    match size {
        Some(size) => int::from_i64(rt, size as i64),
        None => Err(error(rt, CLOSED)),
    }
}

fn truth(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let truth = {
        let mut state = object(&this).state.borrow_mut();
        if state.db.is_null() {
            None
        } else {
            Some(if let Some(size) = state.size {
                size > 0
            } else {
                let any = state.has_keys();
                if !any {
                    state.size = Some(0);
                }
                any
            })
        }
    };
    match truth {
        Some(truth) => Ok(Value::from_bool(truth)),
        None => Err(error(rt, CLOSED)),
    }
}

/// The outcome of a lookup.
enum Lookup {
    Closed,
    Missing,
    Failed,
    Found(Vec<u8>),
}

fn getitem(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    let data = key_bytes(rt, key)?;
    let lookup = {
        let state = object(&this).state.borrow();
        if state.db.is_null() {
            Lookup::Closed
        } else {
            match state.fetch(&data) {
                None => Lookup::Missing,
                Some(_) if state.take_error() => Lookup::Failed,
                Some(found) => Lookup::Found(found),
            }
        }
    };
    match lookup {
        Lookup::Closed => Err(error(rt, CLOSED)),
        Lookup::Missing => Err(rt.raise(Exc::KeyError, key)),
        Lookup::Failed => Err(error(rt, "")),
        Lookup::Found(found) => bytes::from_bytes(rt, &found),
    }
}

/// The outcome of a store or delete.
enum Change {
    Closed,
    Missing,
    Refused(&'static str),
    Done,
}

/// CPython's `dbm_ass_sub`: stores `value` under `key`, or deletes `key` (`None`).
fn assign(rt: &mut Rt, this: Value, key: Value, value: Option<Value>) -> PyResult<Value> {
    let data = stored_bytes(rt, key, "dbm mappings have bytes or string keys only")?;
    if object(&this).state.borrow().db.is_null() {
        return Err(error(rt, CLOSED));
    }
    object(&this).state.borrow_mut().size = None;
    let content = match value {
        Some(value) => Some(stored_bytes(
            rt,
            value,
            "dbm mappings have bytes or string elements only",
        )?),
        None => None,
    };
    let change = {
        let state = object(&this).state.borrow();
        if state.db.is_null() {
            Change::Closed
        } else {
            let failed = match &content {
                None => {
                    // SAFETY: the database is open and the datums are live for the call.
                    let result = unsafe { dbm_delete(state.db, Datum::of(&data)) };
                    result < 0
                }
                Some(content) => {
                    // SAFETY: as above.
                    let result = unsafe {
                        dbm_store(state.db, Datum::of(&data), Datum::of(content), DBM_REPLACE)
                    };
                    result < 0
                }
            };
            if failed {
                state.clear_error();
                match content {
                    None if state.flags & libc::O_RDWR != 0 => Change::Missing,
                    None => Change::Refused("cannot delete item from database"),
                    Some(_) => Change::Refused("cannot add item to database"),
                }
            } else if state.take_error() {
                Change::Refused("")
            } else {
                Change::Done
            }
        }
    };
    match change {
        Change::Closed => Err(error(rt, CLOSED)),
        Change::Missing => Err(rt.raise(Exc::KeyError, key)),
        Change::Refused(message) => Err(error(rt, message)),
        Change::Done => Ok(Value::NONE),
    }
}

fn setitem(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    assign(rt, this, args[0], Some(args[1]))
}

fn delitem(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    assign(rt, this, key, None)
}

fn contains(rt: &mut Rt, this: Value, key: Value) -> PyResult<Value> {
    if object(&this).state.borrow().db.is_null() {
        return Err(error(rt, CLOSED));
    }
    let data = if let Some(text) = Gc::<string::Str>::downcast(key) {
        string::encode(rt, text, Value::MISSING, Value::MISSING)?
    } else if let Some(data) = bytes::as_vec(key)
        && rt.has_type_flags(key, TypeFlags::BYTES_SUBCLASS)
    {
        data
    } else {
        let name = rt.type_name(key).to_string();
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "dbm key must be bytes or string, not {}",
                name.chars().take(100).collect::<String>()
            ),
        ));
    };
    let state = object(&this).state.borrow();
    if state.db.is_null() {
        drop(state);
        return Err(error(rt, CLOSED));
    }
    Ok(Value::from_bool(state.fetch(&data).is_some()))
}

/// Refuses any argument to a method without parameters, as clinic's `defining_class`
/// methods word it.
fn no_arguments(rt: &mut Rt, name: &str, args: &[Value]) -> PyResult<()> {
    if args.is_empty() {
        Ok(())
    } else {
        Err(rt.raise(Exc::TypeError, format!("{name}() takes no arguments")))
    }
}

fn close(_: &mut Rt, this: Value) -> PyResult<Value> {
    let mut state = object(&this).state.borrow_mut();
    if !state.db.is_null() {
        // SAFETY: the database is open and closed once.
        unsafe { dbm_close(state.db) };
    }
    state.db = ptr::null_mut();
    Ok(Value::NONE)
}

fn keys(rt: &mut Rt, this: Value, args: &[Value], _: Value) -> PyResult<Value> {
    no_arguments(rt, "keys", args)?;
    let keys = {
        let state = object(&this).state.borrow();
        if state.db.is_null() {
            None
        } else {
            Some(state.keys())
        }
    };
    let Some(keys) = keys else {
        return Err(error(rt, CLOSED));
    };
    let result = list::from_slice(rt, &[])?;
    let target = Gc::<list::List>::exact(result).expect("list::from_slice returns a list");
    for key in keys {
        let item = bytes::from_bytes(rt, &key)?;
        list::append(rt, target, item)?;
    }
    Ok(result)
}

/// The `(key, default)` arguments of `get` and `setdefault`: positional only, at least one.
fn key_and_default(
    rt: &mut Rt,
    name: &str,
    args: &[Value],
    names: Value,
) -> PyResult<(Value, Option<Value>)> {
    let keywords = Gc::<tuple::Tuple>::downcast(names).map_or(0, tuple::len);
    let positional = args.len() - keywords;
    if args.len() > 2 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("{name}() takes at most 2 arguments ({} given)", args.len()),
        ));
    }
    if positional < 1 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("{name}() takes at least 1 positional argument ({positional} given)"),
        ));
    }
    if let Some(keyword) = Gc::<tuple::Tuple>::downcast(names)
        .filter(|_| keywords > 0)
        .map(|names| tuple::item(names, 0))
    {
        let keyword =
            Gc::<string::Str>::downcast(keyword).map_or_else(String::new, |text| text.to_string());
        return Err(rt.raise(
            Exc::TypeError,
            format!("{name}() got an unexpected keyword argument '{keyword}'"),
        ));
    }
    Ok((args[0], args.get(1).copied()))
}

fn get(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let (key, default) = key_and_default(rt, "get", args, names)?;
    let data = key_bytes(rt, key)?;
    let found = {
        let state = object(&this).state.borrow();
        if state.db.is_null() {
            None
        } else {
            Some(state.fetch(&data))
        }
    };
    match found {
        None => Err(error(rt, CLOSED)),
        Some(Some(found)) => bytes::from_bytes(rt, &found),
        Some(None) => Ok(default.unwrap_or(Value::NONE)),
    }
}

fn setdefault(rt: &mut Rt, this: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let (key, default) = key_and_default(rt, "setdefault", args, names)?;
    let data = key_bytes(rt, key)?;
    let found = {
        let state = object(&this).state.borrow();
        if state.db.is_null() {
            None
        } else {
            Some(state.fetch(&data))
        }
    };
    match found {
        None => return Err(error(rt, CLOSED)),
        Some(Some(found)) => return bytes::from_bytes(rt, &found),
        Some(None) => {}
    }
    let (content, result) = match default {
        None => (Vec::new(), None),
        Some(default) => (
            stored_bytes(
                rt,
                default,
                "dbm mappings have bytes or string elements only",
            )?,
            Some(default),
        ),
    };
    let stored = {
        let state = object(&this).state.borrow();
        let value = if default.is_none() {
            Datum {
                dptr: ptr::null_mut(),
                dsize: 0,
            }
        } else {
            Datum::of(&content)
        };
        // SAFETY: the database is open (checked above, and nothing ran since) and the
        // datums are live for the call.
        let failed = unsafe { dbm_store(state.db, Datum::of(&data), value, DBM_INSERT) } < 0;
        if failed {
            state.clear_error();
        }
        !failed
    };
    if !stored {
        return Err(error(rt, "cannot add item to database"));
    }
    match result {
        Some(default) => Ok(default),
        None => bytes::from_bytes(rt, &[]),
    }
}

fn clear(rt: &mut Rt, this: Value, args: &[Value], _: Value) -> PyResult<Value> {
    no_arguments(rt, "clear", args)?;
    let outcome = {
        let mut state = object(&this).state.borrow_mut();
        if state.db.is_null() {
            Err(CLOSED)
        } else {
            state.size = None;
            let mut outcome = Ok(());
            loop {
                // SAFETY: the database is open.
                let key = unsafe { dbm_firstkey(state.db) };
                if key.dptr.is_null() {
                    break;
                }
                // SAFETY: the key datum is the one `ndbm` just returned.
                let result = unsafe { dbm_delete(state.db, key) };
                if result < 0 {
                    state.clear_error();
                    outcome = Err("cannot delete item from database");
                    break;
                }
            }
            outcome
        }
    };
    match outcome {
        Ok(()) => Ok(Value::NONE),
        Err(message) => Err(error(rt, message)),
    }
}

const fn enter(_: &mut Rt, this: Value) -> PyResult<Value> {
    Ok(this)
}

fn exit(rt: &mut Rt, this: Value, _: &[Value]) -> PyResult<Value> {
    close(rt, this)
}

static METHODS: &[MethodDef] = &[
    MethodDef::method("close", NativeFn::NoArgs(close))
        .with_doc("close($self, /)\n--\n\nClose the database."),
    MethodDef::method("keys", NativeFn::Keywords(keys))
        .with_doc("keys($self, /)\n--\n\nReturn a list of all keys in the database."),
    MethodDef::method("get", NativeFn::Keywords(get)).with_doc(
        "get($self, key, default=None, /)\n--\n\nReturn the value for key if present, otherwise default.",
    ),
    MethodDef::method("setdefault", NativeFn::Keywords(setdefault)).with_doc(
        "setdefault($self, key, default=b'', /)\n--\n\nReturn the value for key if present, otherwise default.\n\nIf key is not in the database, it is inserted with default as the\nvalue.",
    ),
    MethodDef::method("clear", NativeFn::Keywords(clear))
        .with_doc("clear($self, /)\n--\n\nRemove all items from the database."),
    MethodDef::method("__enter__", NativeFn::NoArgs(enter)),
    MethodDef::method(
        "__exit__",
        NativeFn::Positional {
            min: 0,
            max: NativeFn::VARARGS,
            f: exit,
        },
    ),
    MethodDef::method("__contains__", NativeFn::OneArg(contains)),
    MethodDef::method("__len__", NativeFn::NoArgs(length)),
    MethodDef::method("__getitem__", NativeFn::OneArg(getitem)),
    MethodDef::method(
        "__setitem__",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: setitem,
        },
    ),
    MethodDef::method("__delitem__", NativeFn::OneArg(delitem)),
    MethodDef::method("__bool__", NativeFn::NoArgs(truth)),
];

// ---- module ----

static OPEN: Signature = Signature {
    name: "open",
    qualified: "_dbm.open",
    params: &["filename", "flags", "mode"],
    positional_only: 3,
    positional: 3,
    required: 1,
};

/// The `flags` argument (clinic `str`): no embedded NUL.
fn flags_argument(rt: &mut Rt, value: Value) -> PyResult<String> {
    if value.is_missing() {
        return Ok("r".to_owned());
    }
    let Some(text) = Gc::<string::Str>::downcast(value) else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "open() argument 2 must be str, not {}",
                rt.arg_type_name(value)
            ),
        ));
    };
    let encoded = string::encode(rt, text, Value::MISSING, Value::MISSING)?;
    if encoded.contains(&0) {
        return Err(rt.raise(Exc::ValueError, "embedded null character"));
    }
    Ok(String::from_utf8_lossy(&encoded).into_owned())
}

/// `_dbm.open(filename, flags='r', mode=0o666, /)`.
fn open(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [filename, flags, mode] = clinic::bind(rt, &OPEN, args, names)?;
    let flags = flags_argument(rt, flags)?;
    let mode = clinic::c_int(rt, mode, 0o666)?;
    let flags = match flags.as_str() {
        "r" => libc::O_RDONLY,
        "w" => libc::O_RDWR,
        "rw" | "c" => libc::O_RDWR | libc::O_CREAT,
        "n" => libc::O_RDWR | libc::O_CREAT | libc::O_TRUNC,
        _ => return Err(error(rt, "arg 2 to open should be 'r', 'w', 'c', or 'n'")),
    };
    let path = super::posixsubprocess::fs_path(rt, filename)?;
    // SAFETY: the path is NUL-terminated.
    let db = unsafe { dbm_open(path.as_ptr(), flags, mode as libc::mode_t) };
    if db.is_null() {
        let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
        return Err(open_error(rt, errno, &path));
    }
    let state = DbmState {
        db,
        flags,
        size: None,
    };
    // SAFETY: native entry points receive the executing thread's linked runtime.
    let ty = unsafe { VmThread::from_rt(rt) }
        .registered_type(&DBM_TYPE)
        .expect("_dbm initialized");
    native::alloc(
        rt,
        ty,
        DbmObject {
            state: RefCell::new(state),
        },
    )
}

/// `PyErr_SetFromErrnoWithFilename(_dbm.error, file)`.
fn open_error(rt: &mut Rt, errno: c_int, path: &CStr) -> Raised {
    // SAFETY: strerror returns a valid NUL-terminated message.
    let message = unsafe { CStr::from_ptr(libc::strerror(errno)) }.to_string_lossy();
    let build = |rt: &mut Rt| -> PyResult<Value> {
        let number = int::from_i64(rt, i64::from(errno))?;
        let text = string::from_str(rt, &message)?;
        let errors = objects::intern::intern_static(rt, "surrogateescape")?;
        let filename = bytes::decode(rt, path.to_bytes(), Value::MISSING, errors)?;
        // SAFETY: native entry points receive the executing thread's linked runtime.
        let class = unsafe { VmThread::from_rt(rt) }
            .registered_type(&ERROR_TYPE)
            .expect("_dbm initialized")
            .value(rt);
        call::call(rt, class, &[number, text, filename], Value::NONE)
    };
    match build(rt) {
        Ok(exception) => rt.raise_value(exception),
        Err(raised) => raised,
    }
}

static MODULE_METHODS: &[MethodDef] = &[MethodDef::method("open", NativeFn::Keywords(open))
    .with_doc("open($module, filename, flags='r', mode=0o666, /)\n--\n\nReturn a database object.\n\n  filename\n    The filename to open.\n  flags\n    How to open the file.  \"r\" for reading, \"w\" for writing, etc.\n  mode\n    If creating a new file, the mode bits for the new file\n    (e.g. os.O_RDWR).")];

/// Creates `_dbm`.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    // A missing library fails the import, as a missing dependency of CPython's extension does.
    #[cfg(x2_ndbm_bdb)]
    berkeley::load().map_err(|message| vm.rt.raise(Exc::ImportError, message.to_owned()))?;
    if vm.registered_type(&DBM_TYPE).is_none() {
        let ty = typeops::new_static_type(
            &mut vm.rt,
            &StaticTypeSpec {
                name: "dbm",
                module: "_dbm",
                doc: None,
                layout: native::layout(0),
                // `mp_subscript` without `sq_item`: no iteration through `__getitem__`.
                flags: TypeFlags::DISALLOW_INSTANTIATION.union(TypeFlags::NO_SEQUENCE_ITEM),
                methods: METHODS,
            },
            &[],
        )?;
        vm.register_type(&DBM_TYPE, ty);
    }
    if vm.registered_type(&ERROR_TYPE).is_none() {
        let base = vm.rt.ty(BuiltinType::OSError).value(&vm.rt);
        let class = super::binascii::new_exception(vm, "_dbm", "error", base)?;
        vm.register_type(&ERROR_TYPE, class);
    }
    let module = crate::module::new(vm, "_dbm")?;
    for definition in MODULE_METHODS {
        crate::module::native(&mut vm.rt, module, definition)?;
    }
    let library = string::from_str(&mut vm.rt, LIBRARY)?;
    crate::module::add(vm, module, "library", library)?;
    let error = vm
        .registered_type(&ERROR_TYPE)
        .expect("registered above")
        .value(&vm.rt);
    crate::module::add(vm, module, "error", error)?;
    Ok(module)
}
