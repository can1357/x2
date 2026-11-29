//! `_sqlite3`: the DB-API 2.0 interface to SQLite over the system libsqlite3 (ADR 0077).
//!
//! A file-by-file port of CPython 3.15.2's `Modules/_sqlite`: `module.c` here, then
//! `connection.c`, `cursor.c`, `statement.c`, `row.c`, `blob.c`, `microprotocols.c`,
//! `prepare_protocol.c` and `util.c` in the submodules of the same names. The same SQLite
//! calls in the same order, the same exception classes and messages.
//!
//! SQLite calls back into Python (user functions, aggregates, collations, the authorizer,
//! progress and trace callbacks) from `sqlite3_prepare_v2`, `sqlite3_step`,
//! `sqlite3_exec` and `sqlite3_blob_open`; those calls run through [`with_rt`], which
//! releases the GIL (as CPython's `Py_BEGIN_ALLOW_THREADS`) and publishes the runtime the
//! callbacks take back with the GIL ([`callback_rt`]).

mod blob;
mod connection;
mod constants;
mod cursor;
mod docs;
mod ffi;
mod microprotocols;
mod prepare_protocol;
mod row;
mod statement;
mod util;

use core::cell::Cell;
use core::ffi::{CStr, c_char, c_int};
use core::hint::black_box;
use std::ffi::CString;

use abi::Value;
use gc::NativeFloor;
use objects::string::Str;
use objects::typeops::{self, StaticTypeSpec};
use objects::{
    BuiltinType, Exc, Gc, InstanceLayout, MethodDef, NativeFn, PyResult, Raised, Rt, Type,
    TypeFlags, bytes, call, dict, intern, mro, native, string, tuple,
};
use vm::state::Detached;
use vm::{StateKey, TypeKey, VmThread};

use super::clinic::{self, Signature};

/// Registry identity of `sqlite3.Connection`.
pub static CONNECTION_TYPE: TypeKey = TypeKey::new("sqlite3.Connection");
/// Registry identity of `sqlite3.Cursor`.
pub static CURSOR_TYPE: TypeKey = TypeKey::new("sqlite3.Cursor");
/// Registry identity of `sqlite3.Row`.
pub static ROW_TYPE: TypeKey = TypeKey::new("sqlite3.Row");
/// Registry identity of `sqlite3.Blob`.
pub static BLOB_TYPE: TypeKey = TypeKey::new("sqlite3.Blob");
/// Registry identity of `sqlite3.PrepareProtocol`.
pub static PREPARE_PROTOCOL_TYPE: TypeKey = TypeKey::new("sqlite3.PrepareProtocol");
/// Registry identity of `sqlite3.Statement`.
pub static STATEMENT_TYPE: TypeKey = TypeKey::new("sqlite3.Statement");

/// `converters`: upper-cased declared type names to converter callables.
static CONVERTERS: StateKey = StateKey::new("_sqlite3.converters");
/// `adapters`: `(type, protocol)` to adapter callables (`psyco_adapters`).
static ADAPTERS: StateKey = StateKey::new("_sqlite3.adapters");
/// `functools.lru_cache`, which builds each connection's statement cache.
static LRU_CACHE: StateKey = StateKey::new("_sqlite3.lru_cache");
/// `BaseTypeAdapted`: an adapter was registered for `int`, `float`, `str` or `bytearray`.
static BASE_TYPE_ADAPTED: StateKey = StateKey::new("_sqlite3.base_type_adapted");
/// `enable_callback_tracebacks`.
static CALLBACK_TRACEBACKS: StateKey = StateKey::new("_sqlite3.enable_callback_tracebacks");

/// `PARSE_DECLTYPES`.
const PARSE_DECLTYPES: c_int = 1;
/// `PARSE_COLNAMES`.
const PARSE_COLNAMES: c_int = 2;
/// `LEGACY_TRANSACTION_CONTROL`.
const LEGACY_TRANSACTION_CONTROL: i64 = -1;

/// The DB-API exception classes, created by `module_exec`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum DbError {
    Warning,
    Error,
    InterfaceError,
    DatabaseError,
    DataError,
    OperationalError,
    IntegrityError,
    InternalError,
    ProgrammingError,
    NotSupportedError,
}

impl DbError {
    /// Every class, in `module_exec`'s creation order (each base before its subclasses),
    /// with its name and base (`None` for `Exception`).
    const ALL: [(Self, &'static str, Option<Self>); 10] = [
        (Self::Error, "Error", None),
        (Self::Warning, "Warning", None),
        (Self::InterfaceError, "InterfaceError", Some(Self::Error)),
        (Self::DatabaseError, "DatabaseError", Some(Self::Error)),
        (
            Self::InternalError,
            "InternalError",
            Some(Self::DatabaseError),
        ),
        (
            Self::OperationalError,
            "OperationalError",
            Some(Self::DatabaseError),
        ),
        (
            Self::ProgrammingError,
            "ProgrammingError",
            Some(Self::DatabaseError),
        ),
        (
            Self::IntegrityError,
            "IntegrityError",
            Some(Self::DatabaseError),
        ),
        (Self::DataError, "DataError", Some(Self::DatabaseError)),
        (
            Self::NotSupportedError,
            "NotSupportedError",
            Some(Self::DatabaseError),
        ),
    ];

    fn key(self) -> &'static TypeKey {
        static KEYS: [TypeKey; 10] = [
            TypeKey::new("sqlite3.Warning"),
            TypeKey::new("sqlite3.Error"),
            TypeKey::new("sqlite3.InterfaceError"),
            TypeKey::new("sqlite3.DatabaseError"),
            TypeKey::new("sqlite3.DataError"),
            TypeKey::new("sqlite3.OperationalError"),
            TypeKey::new("sqlite3.IntegrityError"),
            TypeKey::new("sqlite3.InternalError"),
            TypeKey::new("sqlite3.ProgrammingError"),
            TypeKey::new("sqlite3.NotSupportedError"),
        ];
        &KEYS[self as usize]
    }
}

/// A registered `_sqlite3` type.
pub(super) fn registered(rt: &mut Rt, key: &'static TypeKey) -> Gc<Type> {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    unsafe { VmThread::from_rt(rt) }
        .registered_type(key)
        .expect("_sqlite3 initialized")
}

/// A DB-API exception class.
pub(super) fn registered_error(rt: &mut Rt, error: DbError) -> Gc<Type> {
    registered(rt, error.key())
}

/// `PyObject_TypeCheck(value, <registered type>)`.
pub(super) fn instance_of(rt: &mut Rt, value: Value, key: &'static TypeKey) -> bool {
    let ty = registered(rt, key);
    mro::is_subtype(rt.type_of(value), ty)
}

/// Raises the DB-API exception `error` with `message`.
pub(super) fn raise(rt: &mut Rt, error: DbError, message: impl Into<objects::ErrArg>) -> Raised {
    let class = registered_error(rt, error);
    rt.raise_class(class, message)
}

/// An interned `str` for a static name.
pub(super) fn name(rt: &mut Rt, text: &'static str) -> PyResult<Value> {
    intern::intern_static(rt, text)
}

/// Module state `key`.
fn state(rt: &mut Rt, key: &'static StateKey) -> Value {
    // SAFETY: native entry points receive the executing thread's linked runtime.
    unsafe { VmThread::from_rt(rt) }.state(key)
}

/// The write barrier for a new edge out of the native object `owner`.
pub(super) fn barrier(rt: &Rt, owner: Value) {
    if let Some(object) = objects::object_of(owner) {
        rt.barrier_object(object);
    }
}

/// Stores `value` in a traced cell of the native object `owner`, behind the barrier.
pub(super) fn store(rt: &Rt, owner: Value, cell: &core::cell::Cell<Value>, value: Value) {
    barrier(rt, owner);
    cell.set(value);
}

/// `state->enable_callback_tracebacks`.
pub(super) fn callback_tracebacks(rt: &mut Rt) -> bool {
    state(rt, &CALLBACK_TRACEBACKS) == Value::TRUE
}

/// `state->converters`.
pub(super) fn converters(rt: &mut Rt) -> Gc<dict::Dict> {
    Gc::<dict::Dict>::downcast(state(rt, &CONVERTERS)).expect("_sqlite3 converters")
}

/// `_PyArg_BadArgument`: `{function}() {argument} must be {expected}, not {type}`.
pub(super) fn bad_argument(
    rt: &mut Rt,
    function: &str,
    argument: &str,
    expected: &str,
    value: Value,
) -> Raised {
    rt.raise(
        Exc::TypeError,
        format!(
            "{function}() {argument} must be {expected}, not {}",
            rt.arg_type_name(value)
        ),
    )
}

/// `PyUnicode_AsUTF8AndSize`: the UTF-8 encoding of the `str` `text` (a lone surrogate
/// raises `UnicodeEncodeError`).
pub(super) fn utf8(rt: &mut Rt, text: Value) -> PyResult<Vec<u8>> {
    let text = Gc::<Str>::downcast(text).expect("str argument");
    string::encode(rt, text, Value::MISSING, Value::MISSING)
}

/// Argument Clinic's `str` converter: a `str` without NUL characters, as a C string.
pub(super) fn c_string(
    rt: &mut Rt,
    function: &str,
    argument: &str,
    value: Value,
) -> PyResult<CString> {
    if !rt.has_type_flags(value, TypeFlags::STR_SUBCLASS) {
        return Err(bad_argument(rt, function, argument, "str", value));
    }
    let data = utf8(rt, value)?;
    CString::new(data).map_err(|_| rt.raise(Exc::ValueError, "embedded null character"))
}

/// `PyObject_GetBuffer(value, PyBUF_SIMPLE)`: lends the bytes of a C-contiguous export to
/// `body`; a strided one raises `BufferError`.
pub(super) fn with_simple_buffer<R>(
    rt: &mut Rt,
    value: Value,
    body: impl FnOnce(&[u8]) -> R,
) -> PyResult<R> {
    let view = objects::buffer::get(rt, value, objects::buffer::BufferFlags::SIMPLE)?;
    let data = view
        .as_slice()
        .expect("a PyBUF_SIMPLE export is C-contiguous");
    Ok(body(data))
}

/// `PyUnicode_FromStringAndSize`: strict UTF-8 decoding.
pub(super) fn str_from_utf8(rt: &mut Rt, data: &[u8]) -> PyResult<Value> {
    match core::str::from_utf8(data) {
        Ok(text) => string::from_str(rt, text),
        Err(_) => bytes::decode(rt, data, Value::MISSING, Value::MISSING),
    }
}

/// `PyUnicode_FromString` of a C string; `None` for a null pointer (`Py_BuildValue`'s `s`).
///
/// # Safety
/// `text` is null or a NUL-terminated string.
pub(super) unsafe fn str_or_none(rt: &mut Rt, text: *const c_char) -> PyResult<Value> {
    if text.is_null() {
        return Ok(Value::NONE);
    }
    // SAFETY: caller contract.
    let text = unsafe { CStr::from_ptr(text) };
    str_from_utf8(rt, text.to_bytes())
}

/// `_PyErr_ChainExceptions1(earlier)`: with a new exception pending, makes `earlier` its
/// `__context__`; otherwise re-raises `earlier`. Nothing happens for `earlier == None`.
pub(super) fn chain(rt: &mut Rt, earlier: Value) {
    if earlier.is_none() {
        return;
    }
    if rt.is_pending() {
        let current = rt.take_exception();
        if let Some(Err(_)) =
            objects::exceptions::set_chain_field(rt, current, objects::Name::Context, earlier)
        {
            rt.clear_exception();
        }
        let _ = rt.raise_value(current);
    } else {
        let _ = rt.raise_value(earlier);
    }
}

/// `_PyErr_FormatFromCause`: raises `error(message)` with the pending exception as its
/// `__cause__` and `__context__`.
pub(super) fn format_from_cause(rt: &mut Rt, error: DbError, message: &'static str) {
    let cause = rt.take_exception();
    let _ = raise(rt, error, message);
    let exception = rt.take_exception();
    for field in [objects::Name::Cause, objects::Name::Context] {
        if let Some(Err(_)) = objects::exceptions::set_chain_field(rt, exception, field, cause) {
            rt.clear_exception();
        }
    }
    let _ = rt.raise_value(exception);
}

/// The live block, release token and suspended native floor of a SQLite call.
type SqlitePark = (*mut VmThread, Detached, usize);

thread_local! {
    /// The GIL the innermost [`with_rt`] on this thread released for its SQLite call, with
    /// the native floor of its parked range; a callback takes it back ([`callback_rt`]) and
    /// releases it again when it returns.
    static RELEASED: Cell<Option<SqlitePark>> = const { Cell::new(None) };
}

/// Runs `body`, a SQLite call that may block or call back into Python, with the GIL released
/// (CPython's `Py_BEGIN_ALLOW_THREADS`) and this runtime published for the callbacks, which
/// take the GIL back through [`callback_rt`]. `body` touches only SQLite handles and
/// Rust-owned buffers, never a `Value` (rule R1 of `docs/design/threads.md`); for the caller
/// the call may run any Python and collect, as the callbacks always could.
#[inline(never)]
pub(super) fn with_rt<R>(rt: &mut Rt, body: impl FnOnce() -> R) -> R {
    super::ctypes::with_current(rt, |raw| {
        let floor = NativeFloor::capture();
        let address = floor.address().addr();
        // SAFETY: `with_current` lends back the runtime it was given; only its address is
        // used, nothing else uses the runtime until this closure returns.
        let thread: *mut VmThread = unsafe { VmThread::from_rt(&mut *raw) };
        // SAFETY: this thread runs `thread` and holds its GIL; `floor` stays in this frame,
        // suspended, until the attach below; nothing here touches the interpreter meanwhile.
        let detached = unsafe { VmThread::detach(thread, address) };
        let outer = RELEASED.replace(Some((thread, detached, address)));
        let result = body();
        let (thread, detached, _) = RELEASED
            .replace(outer)
            .expect("callbacks hand the released GIL back");
        // SAFETY: released above on this thread, for the same interpreter.
        unsafe { VmThread::attach(thread, detached) };
        black_box(&floor);
        result
    })
}

/// The GIL a SQLite callback took back from the released call below it, with that call's
/// native floor; dropping it releases the GIL again, after which only SQLite runs.
pub(super) struct CallbackGil(Option<(*mut VmThread, usize)>);

impl Drop for CallbackGil {
    fn drop(&mut self) {
        if let Some((thread, address)) = self.0 {
            // SAFETY: this thread holds the GIL `callback_rt` took back; the floor belongs to
            // the `with_rt` frame, still suspended below us. The callback's borrow has ended.
            let detached = unsafe { VmThread::detach(thread, address) };
            RELEASED.set(Some((thread, detached, address)));
        }
    }
}

/// The runtime of a SQLite callback, with the GIL taken back for as long as the returned
/// guard lives (CPython's callbacks run under `PyGILState_Ensure`).
///
/// # Safety
/// Called from a callback of a SQLite call made through [`with_rt`] (or one made holding the
/// GIL); the reference does not outlive the guard.
pub(super) unsafe fn callback_rt<'a>() -> (CallbackGil, &'a mut Rt) {
    let gil = if let Some((thread, detached, address)) = RELEASED.take() {
        // SAFETY: `with_rt` published the raw context with its token; the block is still
        // registered. Do not borrow the runtime until this GIL has been reacquired.
        unsafe { VmThread::attach(thread, detached) };
        CallbackGil(Some((thread, address)))
    } else {
        CallbackGil(None)
    };
    // SAFETY: this callback now holds the GIL; the original runtime borrow is suspended.
    (gil, unsafe { super::ctypes::current_rt() })
}

/// Creates a native type of `_sqlite3`.
fn new_type(
    vm: &mut VmThread,
    key: &'static TypeKey,
    name: &'static str,
    doc: Option<&'static str>,
    layout: InstanceLayout,
    flags: TypeFlags,
    methods: &'static [MethodDef],
) -> PyResult<()> {
    let ty = typeops::new_static_type(
        &mut vm.rt,
        &StaticTypeSpec {
            name,
            module: "sqlite3",
            doc,
            layout,
            flags,
            methods,
        },
        &[],
    )?;
    vm.register_type(key, ty);
    Ok(())
}

/// Creates the types and exception classes once per interpreter.
fn install_types(vm: &mut VmThread) -> PyResult<()> {
    if vm.registered_type(&CONNECTION_TYPE).is_some() {
        return Ok(());
    }
    new_type(
        vm,
        &ROW_TYPE,
        "Row",
        None,
        native::layout(0),
        TypeFlags::BASE_TYPE,
        row::METHODS,
    )?;
    new_type(
        vm,
        &CURSOR_TYPE,
        "Cursor",
        Some(cursor::DOC),
        native::layout(0),
        TypeFlags::BASE_TYPE.union(TypeFlags::SUPPORTS_WEAKREF),
        cursor::METHODS,
    )?;
    new_type(
        vm,
        &CONNECTION_TYPE,
        "Connection",
        Some(connection::DOC),
        native::layout(0),
        TypeFlags::BASE_TYPE,
        connection::METHODS,
    )?;
    new_type(
        vm,
        &STATEMENT_TYPE,
        "Statement",
        None,
        native::layout(0),
        TypeFlags::DISALLOW_INSTANTIATION,
        statement::METHODS,
    )?;
    new_type(
        vm,
        &PREPARE_PROTOCOL_TYPE,
        "PrepareProtocol",
        Some(prepare_protocol::DOC),
        native::layout(0),
        TypeFlags::NONE,
        prepare_protocol::METHODS,
    )?;
    new_type(
        vm,
        &BLOB_TYPE,
        "Blob",
        None,
        native::layout(0),
        // `mp_subscript` without `sq_item`: no iteration or `in` through `__getitem__`.
        TypeFlags::SUPPORTS_WEAKREF
            .union(TypeFlags::DISALLOW_INSTANTIATION)
            .union(TypeFlags::NO_SEQUENCE_ITEM),
        blob::METHODS,
    )?;
    for (error, name, base) in DbError::ALL {
        let base = match base {
            Some(base) => registered_error(&mut vm.rt, base).value(&vm.rt),
            None => vm.rt.ty(BuiltinType::Exception).value(&vm.rt),
        };
        let class = super::binascii::new_exception(vm, "sqlite3", name, base)?;
        vm.register_type(error.key(), class);
    }
    Ok(())
}

// ---- module functions ----

/// `sqlite3.connect(database, ...)`: calls `factory` (`Connection` by default) with every
/// argument.
fn connect(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let keywords = Gc::<tuple::Tuple>::downcast(names);
    let positional = args.len() - keywords.map_or(0, tuple::len);
    if positional > 1 {
        return Err(rt.raise(
            Exc::TypeError,
            format!("connect() takes at most 1 positional arguments ({positional} given)"),
        ));
    }
    let mut factory = registered(rt, &CONNECTION_TYPE).value(rt);
    if let Some(keywords) = keywords {
        for index in 0..tuple::len(keywords) {
            let keyword = tuple::item(keywords, index);
            if crate::module::name_is(keyword, "factory") {
                factory = args[positional + index];
                break;
            }
        }
    }
    call::call(rt, factory, args, names)
}

static COMPLETE_STATEMENT: Signature = Signature {
    name: "complete_statement",
    qualified: "complete_statement",
    params: &["statement"],
    positional_only: 0,
    positional: 1,
    required: 1,
};

/// `complete_statement(statement)`.
fn complete_statement(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> PyResult<Value> {
    let [statement] = clinic::bind(rt, &COMPLETE_STATEMENT, args, names)?;
    let statement = c_string(rt, "complete_statement", "argument 'statement'", statement)?;
    // SAFETY: a NUL-terminated string.
    let complete = unsafe { ffi::sqlite3_complete(statement.as_ptr()) } != 0;
    Ok(Value::from_bool(complete))
}

/// `register_adapter(type, adapter, /)`.
fn register_adapter(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (ty, caster) = (args[0], args[1]);
    let adapted = [
        BuiltinType::Int,
        BuiltinType::Float,
        BuiltinType::Str,
        BuiltinType::ByteArray,
    ]
    .into_iter()
    .any(|builtin| rt.ty(builtin).value(rt) == ty);
    if adapted {
        // SAFETY: native entry points receive the executing thread's linked runtime.
        unsafe { VmThread::from_rt(rt) }.set_state(&BASE_TYPE_ADAPTED, Value::TRUE);
    }
    let protocol = registered(rt, &PREPARE_PROTOCOL_TYPE).value(rt);
    microprotocols::add(rt, ty, protocol, caster)?;
    Ok(Value::NONE)
}

/// `register_converter(typename, converter, /)`.
fn register_converter(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (type_name, callable) = (args[0], args[1]);
    if !rt.has_type_flags(type_name, TypeFlags::STR_SUBCLASS) {
        return Err(bad_argument(
            rt,
            "register_converter",
            "argument 1",
            "str",
            type_name,
        ));
    }
    let upper = name(rt, "upper")?;
    let method = objects::attribute::getattr(rt, type_name, upper)?;
    let key = call::call(rt, method, &[], Value::NONE)?;
    let converters = converters(rt);
    dict::setitem(rt, converters, key, callable)?;
    Ok(Value::NONE)
}

/// `enable_callback_tracebacks(enable, /)`.
fn enable_callback_tracebacks(rt: &mut Rt, _: Value, enable: Value) -> PyResult<Value> {
    let enable = clinic::c_int(rt, enable, 0)?;
    // SAFETY: native entry points receive the executing thread's linked runtime.
    unsafe { VmThread::from_rt(rt) }.set_state(&CALLBACK_TRACEBACKS, Value::from_bool(enable != 0));
    Ok(Value::NONE)
}

/// `adapt(obj, proto=PrepareProtocolType, alt=<unrepresentable>, /)`.
fn adapt(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let protocol = match args.get(1) {
        Some(&protocol) => protocol,
        None => registered(rt, &PREPARE_PROTOCOL_TYPE).value(rt),
    };
    let alternative = args.get(2).copied();
    microprotocols::adapt(rt, args[0], protocol, alternative)
}

fn bun_changes(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let connection = connection::check_connection(rt, &value)?;
    // SAFETY: the native connection is open.
    let changes = unsafe { ffi::sqlite3_changes(connection.db()) };
    objects::int::from_i64(rt, i64::from(changes))
}

fn bun_error_offset(rt: &mut Rt, _: Value, value: Value) -> PyResult<Value> {
    let connection = connection::check_connection(rt, &value)?;
    // SAFETY: the native connection is open.
    let offset = unsafe { ffi::error_offset(connection.db()) };
    objects::int::from_i64(rt, i64::from(offset))
}

/// Statement operations used by `bun:sqlite` but not exported by CPython's `_sqlite3`.
pub(super) fn init_bun(vm: &mut VmThread) -> PyResult<Value> {
    vm.rt.import_module("_sqlite3")?;
    // Import hooks can substitute a module without initializing our native types.
    if vm.state(&LRU_CACHE).is_unbound() {
        return Err(vm.rt.raise(Exc::ImportError, "bun:sqlite requires the native _sqlite3 module"));
    }
    let module = crate::module::new(vm, "_x2_sqlite3")?;
    static METHODS: &[MethodDef] = &[
        MethodDef::method("prepare", NativeFn::Positional { min: 2, max: 2, f: statement::bun_prepare }),
        MethodDef::method("execute", NativeFn::Positional { min: 3, max: 3, f: cursor::bun_execute }),
        MethodDef::method("changes", NativeFn::OneArg(bun_changes)),
        MethodDef::method("columns", NativeFn::OneArg(statement::bun_columns)),
        MethodDef::method("error_offset", NativeFn::OneArg(bun_error_offset)),
        MethodDef::method("query", NativeFn::Positional { min: 5, max: 5, f: cursor::bun_query }),
        MethodDef::method("next_row", NativeFn::Positional { min: 2, max: 2, f: cursor::bun_next }),
        MethodDef::method("finalize", NativeFn::OneArg(statement::bun_finalize)),
    ];
    for method in METHODS {
        crate::module::native(&mut vm.rt, module, method)?;
    }
    Ok(module)
}

static FUNCTIONS: [MethodDef; 6] = [
    MethodDef::method(
        "adapt",
        NativeFn::Positional {
            min: 1,
            max: 3,
            f: adapt,
        },
    ),
    MethodDef::method("complete_statement", NativeFn::Keywords(complete_statement)),
    MethodDef::method("connect", NativeFn::Keywords(connect)),
    MethodDef::method(
        "enable_callback_tracebacks",
        NativeFn::OneArg(enable_callback_tracebacks),
    ),
    MethodDef::method(
        "register_adapter",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: register_adapter,
        },
    ),
    MethodDef::method(
        "register_converter",
        NativeFn::Positional {
            min: 2,
            max: 2,
            f: register_converter,
        },
    ),
];

/// `SQLITE_KEYWORDS`: the SQL keywords SQLite knows.
fn keywords(rt: &mut Rt) -> PyResult<Value> {
    // SAFETY: no preconditions.
    let count = unsafe { ffi::sqlite3_keyword_count() };
    let list = objects::list::from_slice(rt, &[])?;
    let items = Gc::<objects::list::List>::downcast(list).expect("list");
    for index in 0..count {
        let mut keyword: *const c_char = core::ptr::null();
        let mut size: c_int = 0;
        // SAFETY: `index` is below the keyword count; both outputs are valid.
        let code = unsafe { ffi::sqlite3_keyword_name(index, &raw mut keyword, &raw mut size) };
        if code != ffi::SQLITE_OK {
            util::set_error_from_code(rt, code);
            return Err(util::pending(rt));
        }
        // SAFETY: SQLite returns a static keyword of `size` bytes (not NUL-terminated).
        let text = unsafe { core::slice::from_raw_parts(keyword.cast::<u8>(), size as usize) };
        let keyword = str_from_utf8(rt, text)?;
        objects::list::append(rt, items, keyword)?;
    }
    let tuple_type = rt.ty(BuiltinType::Tuple).value(rt);
    call::call(rt, tuple_type, &[list], Value::NONE)
}

/// `get_threadsafety`: SQLite's threading mode as a DB-API threadsafety level.
fn threadsafety(rt: &mut Rt) -> PyResult<i64> {
    // SAFETY: no preconditions.
    match unsafe { ffi::sqlite3_threadsafe() } {
        0 => Ok(0),
        1 => Ok(3),
        2 => Ok(1),
        mode => Err(raise(
            rt,
            DbError::InterfaceError,
            format!(
                "Unable to interpret SQLite threadsafety mode. Got {mode}, expected 0, 1, or 2"
            ),
        )),
    }
}

/// Adds the integer constant `name`.
fn add_int(vm: &mut VmThread, module: Value, name: &'static str, value: i64) -> PyResult<()> {
    let value = objects::int::from_i64(&mut vm.rt, value)?;
    crate::module::add(vm, module, name, value)
}

/// Creates `_sqlite3` (`module_exec`).
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    #[cfg(x2_dlopen_sqlite3)]
    ffi::load_system_library().map_err(|message| vm.rt.raise(Exc::ImportError, message))?;
    // SAFETY: no preconditions.
    if unsafe { ffi::sqlite3_libversion_number() } < 3_015_002 {
        return Err(vm.rt.raise(
            Exc::ImportError,
            "sqlite3: SQLite 3.15.2 or higher required",
        ));
    }
    // SAFETY: no preconditions; idempotent.
    let code = unsafe { ffi::sqlite3_initialize() };
    if code != ffi::SQLITE_OK {
        // SAFETY: `sqlite3_errstr` returns a static message.
        let message = unsafe { CStr::from_ptr(ffi::sqlite3_errstr(code)) };
        return Err(vm
            .rt
            .raise(Exc::ImportError, message.to_string_lossy().into_owned()));
    }
    install_types(vm)?;
    let module = crate::module::new(vm, "_sqlite3")?;
    for (key, name) in [
        (&BLOB_TYPE, "Blob"),
        (&CONNECTION_TYPE, "Connection"),
        (&CURSOR_TYPE, "Cursor"),
        (&PREPARE_PROTOCOL_TYPE, "PrepareProtocol"),
        (&ROW_TYPE, "Row"),
    ] {
        let ty = vm
            .registered_type(key)
            .expect("_sqlite3 type")
            .value(&vm.rt);
        crate::module::add(vm, module, name, ty)?;
    }
    for (error, name, _) in DbError::ALL {
        let class = registered_error(&mut vm.rt, error).value(&vm.rt);
        crate::module::add(vm, module, name, class)?;
    }
    for &(name, value) in constants::ERROR_CODES {
        add_int(vm, module, name, i64::from(value))?;
    }
    for &(name, value) in constants::INTEGER_CONSTANTS {
        add_int(vm, module, name, i64::from(value))?;
    }
    let keywords = keywords(&mut vm.rt)?;
    crate::module::add(vm, module, "SQLITE_KEYWORDS", keywords)?;
    // SAFETY: `sqlite3_libversion` returns a static version string.
    let version = unsafe { CStr::from_ptr(ffi::sqlite3_libversion()) };
    let version = string::from_str(&mut vm.rt, &version.to_string_lossy())?;
    crate::module::add(vm, module, "sqlite_version", version)?;
    add_int(
        vm,
        module,
        "LEGACY_TRANSACTION_CONTROL",
        LEGACY_TRANSACTION_CONTROL,
    )?;
    let threadsafety = threadsafety(&mut vm.rt)?;
    add_int(vm, module, "threadsafety", threadsafety)?;
    let adapters = dict::new(&mut vm.rt)?;
    vm.set_state(&ADAPTERS, adapters);
    crate::module::add(vm, module, "adapters", adapters)?;
    let converters = dict::new(&mut vm.rt)?;
    vm.set_state(&CONVERTERS, converters);
    crate::module::add(vm, module, "converters", converters)?;
    let functools = vm.rt.import_module("functools")?;
    let lru_cache = name(&mut vm.rt, "lru_cache")?;
    let lru_cache = objects::attribute::getattr(&mut vm.rt, functools, lru_cache)?;
    vm.set_state(&LRU_CACHE, lru_cache);
    vm.set_state(&BASE_TYPE_ADAPTED, Value::FALSE);
    vm.set_state(&CALLBACK_TRACEBACKS, Value::FALSE);
    for definition in &FUNCTIONS {
        crate::module::native(&mut vm.rt, module, definition)?;
    }
    Ok(module)
}
