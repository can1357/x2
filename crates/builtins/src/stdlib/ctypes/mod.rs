//! `_ctypes`: C data types, foreign function calls through libffi, and callbacks
//! (CPython 3.15.2 `Modules/_ctypes`).
//!
//! The submodules follow CPython's files: `stginfo` holds the per-type storage information
//! and the metaclasses (`_ctypes.c`, `stgdict.c`), `cdata` the instances and their classes,
//! `cfield` the field descriptors, `fields` the simple-type conversions (`cfield.c`), `call`
//! argument conversion, `CFuncPtr` and the call itself (`callproc.c`), `callback` the
//! C-callable thunks (`callbacks.c`), `memory` owned C memory blocks, and `ffi` the system
//! libffi. C memory is owned by its Python object and freed by its destructor; objects
//! referenced by C memory are kept alive through `_objects`, as in CPython. `py_object`
//! values cross as real `PyObject *` through the C API mirrors.

mod call;
mod callback;
mod cdata;
mod cfield;
mod ffi;
mod fields;
mod memory;
mod stginfo;

use core::cell::Cell;
use core::ffi::{CStr, c_char, c_int, c_void};
use core::ptr;

use abi::{RootRange, Value};
use objects::{
    BuiltinType, ErrArg, Exc, Gc, MethodDef, NativeFn, PyResult, Raised, Rt, Type, bytes,
    call as pycall, dict, int, intern, number, repr, string, tuple,
};
use vm::{StateKey, TypeKey, VmThread};

/// `FUNCFLAG_CDECL`.
pub const FUNCFLAG_CDECL: i32 = 0x1;
/// `FUNCFLAG_PYTHONAPI`: the foreign function uses the Python C API (no GIL release; a
/// pending exception afterwards is the call's error).
pub const FUNCFLAG_PYTHONAPI: i32 = 0x4;
/// `FUNCFLAG_USE_ERRNO`: swap `errno` with the ctypes private copy around the call.
pub const FUNCFLAG_USE_ERRNO: i32 = 0x8;
/// `FUNCFLAG_USE_LASTERROR` (Windows only; accepted and ignored elsewhere).
pub const FUNCFLAG_USE_LASTERROR: i32 = 0x10;
/// `TYPEFLAG_ISPOINTER`: the type is a pointer (cannot be pickled).
pub const TYPEFLAG_ISPOINTER: i32 = 0x100;
/// `TYPEFLAG_HASPOINTER`: the type contains a pointer (cannot be pickled).
pub const TYPEFLAG_HASPOINTER: i32 = 0x200;
/// `CTYPES_MAX_ARGCOUNT`.
pub const MAX_ARGCOUNT: usize = 1024;

/// `_ctypes.CType_Type`, the common metaclass.
pub static CTYPE_TYPE: TypeKey = TypeKey::new("_ctypes.CType_Type");
/// `_ctypes.PyCStructType`.
pub static STRUCT_TYPE: TypeKey = TypeKey::new("_ctypes.PyCStructType");
/// `_ctypes.UnionType`.
pub static UNION_TYPE: TypeKey = TypeKey::new("_ctypes.UnionType");
/// `_ctypes.PyCPointerType`.
pub static POINTER_TYPE: TypeKey = TypeKey::new("_ctypes.PyCPointerType");
/// `_ctypes.PyCArrayType`.
pub static ARRAY_TYPE: TypeKey = TypeKey::new("_ctypes.PyCArrayType");
/// `_ctypes.PyCSimpleType`.
pub static SIMPLE_TYPE: TypeKey = TypeKey::new("_ctypes.PyCSimpleType");
/// `_ctypes.PyCFuncPtrType`.
pub static FUNCPTR_TYPE: TypeKey = TypeKey::new("_ctypes.PyCFuncPtrType");
/// `_ctypes._CData`.
pub static CDATA: TypeKey = TypeKey::new("_ctypes._CData");
/// `_ctypes.Structure`.
pub static STRUCTURE: TypeKey = TypeKey::new("_ctypes.Structure");
/// `_ctypes.Union`.
pub static UNION: TypeKey = TypeKey::new("_ctypes.Union");
/// `_ctypes._Pointer`.
pub static POINTER: TypeKey = TypeKey::new("_ctypes._Pointer");
/// `_ctypes.Array`.
pub static ARRAY: TypeKey = TypeKey::new("_ctypes.Array");
/// `_ctypes._SimpleCData`.
pub static SIMPLE: TypeKey = TypeKey::new("_ctypes._SimpleCData");
/// `_ctypes.CFuncPtr`.
pub static FUNCPTR: TypeKey = TypeKey::new("_ctypes.CFuncPtr");
/// `ctypes.CField`.
pub static CFIELD: TypeKey = TypeKey::new("ctypes.CField");
/// `_ctypes.CArgObject`.
pub static CARG: TypeKey = TypeKey::new("_ctypes.CArgObject");
/// `_ctypes.CThunkObject`.
pub static THUNK: TypeKey = TypeKey::new("_ctypes.CThunkObject");
/// The hidden holder type of a ctypes class's storage information.
pub static STGINFO: TypeKey = TypeKey::new("_ctypes.StgInfo");
/// The hidden owner type of a C memory block a ctypes object keeps alive.
pub static BLOCK: TypeKey = TypeKey::new("_ctypes.MemoryBlock");
/// `ctypes.ArgumentError`.
pub static ARGUMENT_ERROR: TypeKey = TypeKey::new("ctypes.ArgumentError");

/// The array-type cache: `{(item type, length): array type}`.
static ARRAY_CACHE: StateKey = StateKey::new("_ctypes.array_cache");
/// `_ctypes._unpickle`, which `__reduce__` names.
static UNPICKLE: StateKey = StateKey::new("_ctypes._unpickle");

/// The `VmThread` around a native function's runtime.
pub(crate) const fn vm(rt: &mut Rt) -> &mut VmThread {
    // SAFETY: native functions run on the runtime embedded in a `VmThread`.
    unsafe { VmThread::from_rt(rt) }
}

/// A registered `_ctypes` type.
pub(crate) fn registered(rt: &mut Rt, key: &'static TypeKey) -> Gc<Type> {
    vm(rt).registered_type(key).expect("_ctypes initialized")
}

/// True when `value` is an instance of the registered type `key` (or a subclass).
pub(crate) fn instance_of(rt: &mut Rt, value: Value, key: &'static TypeKey) -> bool {
    let ty = registered(rt, key);
    objects::mro::is_subtype(rt.type_of(value), ty)
}

/// True when the class `value` is an instance of the registered metaclass `key`.
pub(crate) fn type_instance_of(rt: &mut Rt, value: Value, key: &'static TypeKey) -> bool {
    Gc::<Type>::downcast(value).is_some() && instance_of(rt, value, key)
}

/// Runs `body` with `N` scratch slots registered as GC roots.
pub(crate) fn rooted<const N: usize, R>(
    rt: &mut Rt,
    body: impl FnOnce(&mut Rt, &mut [Value; N]) -> PyResult<R>,
) -> PyResult<R> {
    let mut slots = [Value::NONE; N];
    let mut range = RootRange::new(slots.as_ptr(), N);
    // SAFETY: `slots` stays in place until the range is unlinked below, on every path.
    unsafe { rt.th.link_roots(&raw mut range) };
    let result = body(rt, &mut slots);
    // SAFETY: linked above.
    unsafe { rt.th.unlink_roots(&raw mut range) };
    result
}

/// Runs `body` with `len` scratch slots (initially `None`) registered as GC roots.
pub(crate) fn rooted_slots<R>(
    rt: &mut Rt,
    len: usize,
    body: impl FnOnce(&mut Rt, &mut [Value]) -> PyResult<R>,
) -> PyResult<R> {
    let mut slots = vec![Value::NONE; len];
    let mut range = RootRange::new(slots.as_ptr(), len);
    // SAFETY: the buffer is never resized and outlives the registration, which is unlinked
    // below on every path.
    unsafe { rt.th.link_roots(&raw mut range) };
    let result = body(rt, &mut slots);
    // SAFETY: linked above.
    unsafe { rt.th.unlink_roots(&raw mut range) };
    result
}

/// `sys.audit(event, *args)`.
pub(crate) fn audit(rt: &mut Rt, event: &str, args: &[Value]) -> PyResult<()> {
    crate::sys::audit(vm(rt), event, args)
}

/// The text of a `str` value (lossy for lone surrogates).
pub(crate) fn text(value: Value) -> String {
    Gc::<string::Str>::downcast(value).map_or_else(String::new, |text| text.to_string())
}

/// `repr(value)` as Rust text.
pub(crate) fn repr_text(rt: &mut Rt, value: Value) -> PyResult<String> {
    let shown = repr::repr(rt, value)?;
    Ok(text(shown))
}

/// An interned `str` for a static name.
pub(crate) fn name(rt: &mut Rt, text: &'static str) -> PyResult<Value> {
    intern::intern_static(rt, text)
}

/// `getattr(obj, name)`.
pub(crate) fn getattr(rt: &mut Rt, obj: Value, attribute: &'static str) -> PyResult<Value> {
    let key = name(rt, attribute)?;
    objects::attribute::getattr(rt, obj, key)
}

/// `getattr(obj, name, <missing>)`: `None` when the attribute is absent.
pub(crate) fn getattr_opt(
    rt: &mut Rt,
    obj: Value,
    attribute: &'static str,
) -> PyResult<Option<Value>> {
    let key = name(rt, attribute)?;
    objects::attribute::getattr_opt(rt, obj, key)
}

/// `setattr(obj, name, value)`.
pub(crate) fn setattr(
    rt: &mut Rt,
    obj: Value,
    attribute: &'static str,
    value: Value,
) -> PyResult<()> {
    let key = name(rt, attribute)?;
    objects::attribute::setattr(rt, obj, key, value)
}

/// `callable(value)`.
pub(crate) fn is_callable(rt: &Rt, value: Value) -> bool {
    value.is_func() || rt.type_of(value).slot(objects::Slot::Call).is_some()
}

/// `PyLong_FromVoidPtr`.
pub(crate) fn from_pointer<T>(rt: &mut Rt, pointer: *const T) -> PyResult<Value> {
    fields::from_u64(rt, pointer.addr() as u64)
}

/// `PyLong_AsVoidPtr` of an int argument (negative values wrap); other values raise
/// `TypeError` as `__index__` does.
pub(crate) fn as_pointer(rt: &mut Rt, value: Value) -> PyResult<*mut u8> {
    let exact = number::index(rt, value)?;
    let fits = exact.is_int_or_bool()
        || int::to_i64(exact).is_some()
        || (!int::is_negative(exact) && int::with_big(exact, |big| big.bits() <= 64));
    if !fits {
        return Err(rt.raise(
            Exc::OverflowError,
            "Python int too large to convert to C unsigned long",
        ));
    }
    Ok(fields::address(fields::int_mask(exact)))
}

/// Raises `class` with the text `prefix` + `<pending exception class>: <message>`, replacing
/// the pending exception (`_ctypes_extend_error`).
pub(crate) fn extend_error(rt: &mut Rt, class: Gc<Type>, prefix: &str) -> Raised {
    let exception = rt.take_exception();
    let class_name = rt.type_of(exception).display_name().to_string();
    let short = class_name
        .rsplit('.')
        .next()
        .unwrap_or(&class_name)
        .to_owned();
    let message = if let Ok(shown) = repr::to_str(rt, exception) {
        text(shown)
    } else {
        rt.clear_exception();
        "???".to_owned()
    };
    rt.raise_class(class, format!("{prefix}{short}: {message}"))
}

thread_local! {
    /// The ctypes private copy of `errno` (per thread).
    static ERRNO: Cell<c_int> = const { Cell::new(0) };
    /// The runtime of the innermost foreign call in progress on this thread (null when none),
    /// which C-callable thunks and the `py_object` helpers run on.
    static CURRENT: Cell<*mut Rt> = const { Cell::new(ptr::null_mut()) };
}

/// The calling thread's `errno`.
#[cfg(target_vendor = "apple")]
fn errno_location() -> *mut c_int {
    // SAFETY: `__error` has no preconditions.
    unsafe { libc::__error() }
}

/// The calling thread's `errno`.
#[cfg(not(target_vendor = "apple"))]
fn errno_location() -> *mut c_int {
    // SAFETY: `__errno_location` has no preconditions.
    unsafe { libc::__errno_location() }
}

/// Swaps the thread's `errno` with the ctypes private copy.
pub(crate) fn swap_errno() {
    let location = errno_location();
    ERRNO.with(|space| {
        // SAFETY: the thread's errno location is always valid.
        let current = unsafe { *location };
        // SAFETY: as above.
        unsafe { *location = space.get() };
        space.set(current);
    });
}

/// Publishes `rt` as the runtime C-callable code on this thread uses while `body` runs.
pub(crate) fn with_current<R>(rt: &mut Rt, body: impl FnOnce(*mut Rt) -> R) -> R {
    let raw: *mut Rt = rt;
    let previous = CURRENT.with(|current| current.replace(raw));
    let result = body(raw);
    CURRENT.with(|current| current.set(previous));
    result
}

/// The runtime a C-callable entry point (a thunk, `cast`, `string_at`, …) runs on: the
/// innermost foreign call's, else the C API interpreter's.
///
/// # Safety
/// Called on the interpreter thread from C code that the interpreter (directly or through a
/// C extension) is running; the reference is not kept past the entry point's return.
pub(crate) unsafe fn current_rt<'a>() -> &'a mut Rt {
    let raw = CURRENT.with(Cell::get);
    if !raw.is_null() {
        // SAFETY: the foreign call that published the pointer is suspended below us and does
        // not use its reference until the call returns (caller contract).
        return unsafe { &mut *raw };
    }
    if capi::is_initialized() {
        // SAFETY: forwarded caller contract.
        return unsafe { capi::rt() };
    }
    capi::fatal("ctypes: C code called into Python with no interpreter running on this thread")
}

/// Binds the C API to this interpreter (`py_object` values cross as C objects).
pub(crate) fn ensure_capi(rt: &mut Rt) -> PyResult<()> {
    if capi::is_initialized() {
        return Ok(());
    }
    capi::init(vm(rt))
}

/// The `PyObject *` stored for `value` in `py_object` memory: a borrowed reference kept valid
/// by the owner's `_objects`. Immediate values (floats, big ints) have no x2 object for their
/// C mirror to stay attached to, so their reference is kept (never released).
pub(crate) fn object_to_pointer(rt: &mut Rt, value: Value) -> PyResult<*mut c_void> {
    ensure_capi(rt)?;
    // SAFETY: the C API is initialized and this is the interpreter thread.
    let op = unsafe { capi::mirror::try_new_ref(rt, value) }?;
    // SAFETY: `op` is a valid object we hold one reference to.
    unsafe {
        if capi::mirror::flags_of(op) & capi::mirror::MirrorFlags::IMMEDIATE == 0 {
            capi::refcnt::decref(op);
        }
    }
    Ok(op.cast())
}

/// A new `PyObject *` reference to `value` (a `py_object` callback result handed to C).
pub(crate) fn object_new_ref(rt: &mut Rt, value: Value) -> PyResult<*mut c_void> {
    ensure_capi(rt)?;
    // SAFETY: the C API is initialized and this is the interpreter thread.
    let op = unsafe { capi::mirror::try_new_ref(rt, value) }?;
    Ok(op.cast())
}

/// The object a `PyObject *` stored in C memory refers to (`O_get`): `ValueError` for NULL.
pub(crate) fn object_from_pointer(rt: &mut Rt, pointer: *mut c_void) -> PyResult<Value> {
    if pointer.is_null() {
        if rt.is_pending() {
            return Err(rt.raised());
        }
        return Err(rt.raise(Exc::ValueError, "PyObject is NULL"));
    }
    ensure_capi(rt)?;
    // SAFETY: a non-null `py_object` holds a valid object (as C code trusts it).
    unsafe { capi::mirror::value(rt, pointer.cast()) }
}

/// The object for a new `PyObject *` reference a foreign function returned (consumed).
pub(crate) fn object_steal(rt: &mut Rt, pointer: *mut c_void) -> PyResult<Value> {
    if pointer.is_null() {
        if rt.is_pending() {
            return Err(rt.raised());
        }
        return Err(rt.raise(Exc::ValueError, "PyObject is NULL"));
    }
    ensure_capi(rt)?;
    // SAFETY: the function returned an owned reference to a valid object.
    unsafe { capi::mirror::steal(rt, pointer.cast()) }
}

/// A `PyObject *` result for C: a new reference, or null with the exception pending.
fn object_result(rt: &mut Rt, result: PyResult<Value>) -> *mut c_void {
    match result.and_then(|value| object_new_ref(rt, value)) {
        Ok(pointer) => pointer,
        Err(_) => ptr::null_mut(),
    }
}

/// `string_at(ptr, size)`, called through `_string_at_addr`.
unsafe extern "C" fn string_at(pointer: *const c_char, size: c_int) -> *mut c_void {
    // SAFETY: reached from a foreign call ctypes makes on this thread.
    let rt = unsafe { current_rt() };
    let result = (|| {
        let address = from_pointer(rt, pointer)?;
        audit(
            rt,
            "ctypes.string_at",
            &[address, Value::int(i64::from(size)).expect("small")],
        )?;
        if size < -1 {
            return Err(rt.raise(
                Exc::SystemError,
                "Negative size passed to PyBytes_FromStringAndSize",
            ));
        }
        let data = if size == -1 {
            // SAFETY: the caller passes a NUL-terminated string (as C trusts).
            unsafe { CStr::from_ptr(pointer) }.to_bytes()
        } else {
            // SAFETY: the caller passes `size` readable bytes.
            unsafe { core::slice::from_raw_parts(pointer.cast::<u8>(), size.max(0) as usize) }
        };
        bytes::from_bytes(rt, data)
    })();
    object_result(rt, result)
}

/// `wstring_at(ptr, size)`, called through `_wstring_at_addr`.
unsafe extern "C" fn wstring_at(pointer: *const i32, size: c_int) -> *mut c_void {
    // SAFETY: reached from a foreign call ctypes makes on this thread.
    let rt = unsafe { current_rt() };
    let result = (|| {
        let address = from_pointer(rt, pointer)?;
        audit(
            rt,
            "ctypes.wstring_at",
            &[address, Value::int(i64::from(size)).expect("small")],
        )?;
        if size < -1 {
            return Err(rt.raise(Exc::SystemError, "Negative size passed to PyUnicode_New"));
        }
        let length = if size == -1 {
            // SAFETY: the caller passes a NUL-terminated wide string.
            unsafe { fields::wide_len(pointer.cast()) }
        } else {
            size.max(0) as usize
        };
        // SAFETY: `length` units are readable (caller contract).
        let units = unsafe { fields::read_wide(pointer.cast(), length) };
        fields::wide_to_str(rt, &units)
    })();
    object_result(rt, result)
}

/// `memoryview_at(ptr, size, readonly)`, called through `_memoryview_at_addr`.
unsafe extern "C" fn memoryview_at(
    pointer: *mut c_char,
    size: isize,
    readonly: c_int,
) -> *mut c_void {
    // SAFETY: reached from a foreign call ctypes makes on this thread.
    let rt = unsafe { current_rt() };
    let checked = (|| {
        let address = from_pointer(rt, pointer)?;
        let length = int::from_i64(rt, size as i64)?;
        audit(
            rt,
            "ctypes.memoryview_at",
            &[
                address,
                length,
                Value::int(i64::from(readonly)).expect("small"),
            ],
        )?;
        if size < 0 {
            return Err(rt.raise(
                Exc::ValueError,
                format!("memoryview_at: size is negative (or overflowed): {size}"),
            ));
        }
        Ok(())
    })();
    if checked.is_err() {
        return ptr::null_mut();
    }
    let flags = if readonly != 0 { 0x100 } else { 0x200 };
    // SAFETY: the C API is initialized (this was called with `py_object` arguments around it)
    // and the memory is as the caller describes.
    unsafe { capi::memoryview::PyMemoryView_FromMemory(pointer, size, flags) }.cast()
}

/// `cast(ptr, src, ctype)`, called through `_cast_addr`.
unsafe extern "C" fn cast(
    pointer: *mut c_void,
    source: *mut c_void,
    ctype: *mut c_void,
) -> *mut c_void {
    // SAFETY: reached from a foreign call ctypes makes on this thread.
    let rt = unsafe { current_rt() };
    let result = (|| {
        let source = object_from_pointer(rt, source)?;
        let ctype = object_from_pointer(rt, ctype)?;
        cdata::cast(rt, pointer.cast(), source, ctype)
    })();
    object_result(rt, result)
}

const fn small(value: i64) -> Value {
    Value::int(value).expect("small constant")
}

fn module_getattr(rt: &mut Rt, _: Value, attribute: Value) -> PyResult<Value> {
    if text(attribute) == "__version__" && Gc::<string::Str>::downcast(attribute).is_some() {
        rt.warn(
            Exc::DeprecationWarning,
            "'__version__' is deprecated and slated for removal in Python 3.20",
            1,
        )?;
        return string::from_str(rt, "1.1.0");
    }
    let shown = repr_text(rt, attribute)?;
    Err(rt.raise(
        Exc::AttributeError,
        format!("module '_ctypes' has no attribute {shown}"),
    ))
}

fn get_errno(rt: &mut Rt, _: Value) -> PyResult<Value> {
    audit(rt, "ctypes.get_errno", &[])?;
    Ok(small(i64::from(ERRNO.with(Cell::get))))
}

fn set_errno(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let arguments = tuple::from_slice(rt, args)?;
    audit(rt, "ctypes.set_errno", &[arguments])?;
    let value = super::clinic::c_int(rt, args[0], 0)?;
    let previous = ERRNO.with(|space| space.replace(value));
    Ok(small(i64::from(previous)))
}

fn unpickle(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let (class, state) = (args[0], args[1]);
    if Gc::<tuple::Tuple>::downcast(state).is_none() {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "_unpickle() argument 2 must be tuple, not {}",
                rt.type_name(state)
            ),
        ));
    }
    let new = getattr(rt, class, "__new__")?;
    let object = pycall::call(rt, new, &[class], Value::NONE)?;
    let setstate = getattr(rt, object, "__setstate__")?;
    let state = Gc::<tuple::Tuple>::downcast(state).expect("tuple");
    let items: Vec<Value> = tuple::as_slice(&state).to_vec();
    pycall::call(rt, setstate, &items, Value::NONE)?;
    Ok(object)
}

fn buffer_info(rt: &mut Rt, _: Value, arg: Value) -> PyResult<Value> {
    let Some(info) = stginfo::from_any(rt, arg) else {
        return Err(rt.raise(Exc::TypeError, "not a ctypes type or object"));
    };
    let format = info.format.borrow().clone();
    let shape = info.shape.borrow().clone().unwrap_or_default();
    let ndim = small(shape.len() as i64);
    rooted_slots(rt, shape.len() + 1, |rt, values| {
        let (dims, rest) = values.split_at_mut(shape.len());
        for (slot, &dim) in dims.iter_mut().zip(&shape) {
            *slot = int::from_i64(rt, dim as i64)?;
        }
        let dims = tuple::from_slice(rt, dims)?;
        rest[0] = dims;
        let format = match format {
            Some(format) => string::from_str(rt, &format)?,
            None => Value::NONE,
        };
        tuple::from_slice(rt, &[format, ndim, dims])
    })
}

fn bad_cdata(rt: &mut Rt, function: &str, argument: &str, value: Value) -> Raised {
    rt.raise(
        Exc::TypeError,
        format!(
            "{function}() {argument} must be _ctypes._CData, not {}",
            rt.arg_type_name(value)
        ),
    )
}

fn resize(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let object = args[0];
    if cdata::get(&object).is_none() {
        return Err(bad_cdata(rt, "resize", "argument 1", object));
    }
    let size = super::clinic::ssize(rt, args[1], 0)?;
    cdata::resize(rt, object, size)?;
    Ok(Value::NONE)
}

fn dlopen(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let mut mode = if args.len() > 1 {
        super::clinic::c_int(rt, args[1], 0)?
    } else {
        libc::RTLD_NOW | libc::RTLD_LOCAL
    };
    mode |= libc::RTLD_NOW;
    let name = args[0];
    let path = if name.is_none() {
        None
    } else {
        Some(super::posixsubprocess::fs_path(rt, name)?)
    };
    audit(rt, "ctypes.dlopen", &[name])?;
    let pointer = path.as_ref().map_or(ptr::null(), |path| path.as_ptr());
    // SAFETY: `pointer` is null or a NUL-terminated path.
    let handle = unsafe { libc::dlopen(pointer, mode) };
    if handle.is_null() {
        return Err(dl_error(rt, "dlopen() error"));
    }
    from_pointer(rt, handle)
}

/// The `OSError` for a failed `dl*` call: `dlerror()`'s text, else `fallback`.
fn dl_error(rt: &mut Rt, fallback: &'static str) -> Raised {
    // SAFETY: `dlerror` has no preconditions; its result is null or a C string.
    let message = unsafe { libc::dlerror() };
    if message.is_null() {
        return rt.raise(Exc::OSError, fallback);
    }
    // SAFETY: non-null `dlerror` results are NUL-terminated strings.
    let data = unsafe { CStr::from_ptr(message) }.to_bytes().to_vec();
    match locale_text(rt, &data) {
        Ok(text) => rt.raise(Exc::OSError, ErrArg::Value(text)),
        Err(error) => error,
    }
}

/// Decodes C library text with the locale encoding (`_PyErr_SetLocaleString`).
fn locale_text(rt: &mut Rt, data: &[u8]) -> PyResult<Value> {
    let errors = name(rt, "surrogateescape")?;
    bytes::decode(rt, data, Value::MISSING, errors)
}

fn dlclose(rt: &mut Rt, _: Value, handle: Value) -> PyResult<Value> {
    let handle = as_pointer(rt, handle)?;
    // SAFETY: the caller passes a handle `dlopen` returned (as C trusts).
    if unsafe { libc::dlclose(handle.cast()) } != 0 {
        return Err(dl_error(rt, "dlclose() error"));
    }
    Ok(Value::NONE)
}

fn dlsym(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let handle = as_pointer(rt, args[0])?;
    let Some(symbol) = Gc::<string::Str>::downcast(args[1]) else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "dlsym() argument 2 must be str, not {}",
                rt.arg_type_name(args[1])
            ),
        ));
    };
    let symbol = symbol.to_string();
    let arguments = tuple::from_slice(rt, args)?;
    audit(rt, "ctypes.dlsym/handle", &[arguments])?;
    let Ok(symbol_c) = std::ffi::CString::new(symbol.clone()) else {
        return Err(rt.raise(Exc::ValueError, "embedded null character"));
    };
    // SAFETY: clears the previous error; no preconditions.
    unsafe { libc::dlerror() };
    // SAFETY: a handle from `dlopen` (caller contract) and a NUL-terminated name.
    let address = unsafe { libc::dlsym(handle.cast(), symbol_c.as_ptr()) };
    if !address.is_null() {
        return from_pointer(rt, address);
    }
    // SAFETY: no preconditions; the result is null or a C string.
    let message = unsafe { libc::dlerror() };
    if !message.is_null() {
        // SAFETY: non-null `dlerror` results are NUL-terminated strings.
        let data = unsafe { CStr::from_ptr(message) }.to_bytes().to_vec();
        let text = locale_text(rt, &data)?;
        return Err(rt.raise(Exc::OSError, ErrArg::Value(text)));
    }
    Err(rt.raise(Exc::OSError, format!("symbol '{symbol}' not found")))
}

#[cfg(target_vendor = "apple")]
unsafe extern "C" {
    fn _dyld_shared_cache_contains_path(path: *const c_char) -> bool;
}

#[cfg(target_vendor = "apple")]
fn dyld_shared_cache_contains_path(rt: &mut Rt, _: Value, name: Value) -> PyResult<Value> {
    if name.is_none() {
        return Ok(Value::from_bool(false));
    }
    let path = super::posixsubprocess::fs_path(rt, name)?;
    // SAFETY: a NUL-terminated path; the function only reads it.
    Ok(Value::from_bool(unsafe {
        _dyld_shared_cache_contains_path(path.as_ptr())
    }))
}

fn alignment(rt: &mut Rt, _: Value, obj: Value) -> PyResult<Value> {
    match stginfo::from_any(rt, obj) {
        Some(info) => int::from_i64(rt, info.align.get() as i64),
        None => Err(rt.raise(Exc::TypeError, "no alignment info")),
    }
}

fn sizeof(rt: &mut Rt, _: Value, obj: Value) -> PyResult<Value> {
    if let Some(info) = stginfo::from_type(obj) {
        return int::from_i64(rt, info.size.get() as i64);
    }
    if let Some(data) = cdata::get(&obj) {
        return int::from_i64(rt, data.size.get() as i64);
    }
    Err(rt.raise(Exc::TypeError, "this type has no size"))
}

fn byref(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let object = args[0];
    let Some(data) = cdata::get(&object) else {
        return Err(bad_cdata(rt, "byref", "argument 1", object));
    };
    let offset = super::clinic::ssize(rt, args.get(1).copied().unwrap_or(Value::MISSING), 0)?;
    let pointer = data.ptr.get().wrapping_offset(offset);
    call::new_carg(rt, call::ParamValue::pointer(pointer, object))
}

fn addressof(rt: &mut Rt, _: Value, obj: Value) -> PyResult<Value> {
    let Some(data) = cdata::get(&obj) else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "addressof() argument must be _ctypes._CData, not {}",
                rt.arg_type_name(obj)
            ),
        ));
    };
    let pointer = data.ptr.get();
    audit(rt, "ctypes.addressof", &[obj])?;
    from_pointer(rt, pointer)
}

fn py_obj_from_ptr(rt: &mut Rt, _: Value, address: Value) -> PyResult<Value> {
    let pointer = as_pointer(rt, address)?;
    let object = object_from_pointer(rt, pointer.cast())?;
    audit(rt, "ctypes.PyObj_FromPtr", &[object])?;
    Ok(object)
}

fn py_incref(rt: &mut Rt, _: Value, obj: Value) -> PyResult<Value> {
    ensure_capi(rt)?;
    // SAFETY: the C API is initialized; the new reference is the one this function adds.
    unsafe { capi::mirror::try_new_ref(rt, obj) }?;
    Ok(obj)
}

fn py_decref(rt: &mut Rt, _: Value, obj: Value) -> PyResult<Value> {
    ensure_capi(rt)?;
    // SAFETY: the C API is initialized; this drops a reference C code (`Py_INCREF`) added.
    unsafe {
        let op = capi::mirror::try_new_ref(rt, obj)?;
        capi::refcnt::decref(op);
        capi::refcnt::decref(op);
    }
    Ok(obj)
}

fn call_function(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    call_address(rt, args, 0)
}

fn call_cdeclfunction(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    call_address(rt, args, FUNCFLAG_CDECL)
}

fn call_address(rt: &mut Rt, args: &[Value], flags: i32) -> PyResult<Value> {
    let function = as_pointer(rt, args[0])?;
    let Some(arguments) = Gc::<tuple::Tuple>::downcast(args[1]) else {
        return Err(rt.raise(
            Exc::TypeError,
            format!(
                "argument 2 must be tuple, not {}",
                rt.arg_type_name(args[1])
            ),
        ));
    };
    let arguments = arguments.value(rt);
    call::callproc(
        rt,
        function.cast(),
        arguments,
        flags,
        Value::UNBOUND,
        Value::UNBOUND,
        Value::UNBOUND,
    )
}

static MODULE_METHODS: &[MethodDef] = &[
    MethodDef::method("__getattr__", NativeFn::OneArg(module_getattr)),
    MethodDef::method("get_errno", NativeFn::NoArgs(get_errno)),
    MethodDef::method("set_errno", NativeFn::Positional { min: 1, max: 1, f: set_errno }),
    MethodDef::method("_unpickle", NativeFn::Positional { min: 2, max: 2, f: unpickle }),
    MethodDef::method("buffer_info", NativeFn::OneArg(buffer_info))
        .with_doc("Return buffer interface information"),
    MethodDef::method("resize", NativeFn::Positional { min: 2, max: 2, f: resize })
        .with_doc("resize($module, obj, size, /)\n--\n\n"),
    MethodDef::method("dlopen", NativeFn::Positional { min: 1, max: 2, f: dlopen })
        .with_doc("dlopen(name, flag={RTLD_GLOBAL|RTLD_LOCAL}) open a shared library"),
    MethodDef::method("dlclose", NativeFn::OneArg(dlclose)).with_doc("dlclose a library"),
    MethodDef::method("dlsym", NativeFn::Positional { min: 2, max: 2, f: dlsym })
        .with_doc("find symbol in shared library"),
    MethodDef::method("alignment", NativeFn::OneArg(alignment)).with_doc(
        "alignment(C type) -> integer\nalignment(C instance) -> integer\nReturn the alignment requirements of a C instance",
    ),
    MethodDef::method("sizeof", NativeFn::OneArg(sizeof))
        .with_doc("sizeof($module, obj, /)\n--\n\nReturn the size in bytes of a C instance."),
    MethodDef::method("byref", NativeFn::Positional { min: 1, max: 2, f: byref }).with_doc(
        "byref($module, obj, offset=0, /)\n--\n\nReturn a pointer lookalike to a C instance, only usable as function argument.",
    ),
    MethodDef::method("addressof", NativeFn::OneArg(addressof))
        .with_doc("addressof($module, obj, /)\n--\n\nReturn the address of the C instance internal buffer"),
    MethodDef::method("call_function", NativeFn::Positional { min: 2, max: 2, f: call_function }),
    MethodDef::method("call_cdeclfunction", NativeFn::Positional { min: 2, max: 2, f: call_cdeclfunction }),
    MethodDef::method("PyObj_FromPtr", NativeFn::OneArg(py_obj_from_ptr)),
    MethodDef::method("Py_INCREF", NativeFn::OneArg(py_incref)),
    MethodDef::method("Py_DECREF", NativeFn::OneArg(py_decref)),
];

/// The macOS-only functions.
#[cfg(target_vendor = "apple")]
static APPLE_METHODS: &[MethodDef] = &[MethodDef::method(
    "_dyld_shared_cache_contains_path",
    NativeFn::OneArg(dyld_shared_cache_contains_path),
)
.with_doc("check if path is in the shared cache")];

/// The platform-specific functions (none outside macOS).
#[cfg(not(target_vendor = "apple"))]
static APPLE_METHODS: &[MethodDef] = &[];

/// Creates `_ctypes`.
pub fn init(vm: &mut VmThread) -> PyResult<Value> {
    if vm.registered_type(&CTYPE_TYPE).is_none() {
        // Brings libffi's closure allocator up once, as CPython does (gh-128485).
        let mut code = ptr::null_mut();
        // SAFETY: a valid out-pointer; the closure is freed at once.
        let closure = unsafe { ffi::ffi_closure_alloc(ffi::CLOSURE_SIZE, &raw mut code) };
        if closure.is_null() {
            return Err(vm.rt.raise(Exc::MemoryError, ErrArg::Empty));
        }
        // SAFETY: allocated just above.
        unsafe { ffi::ffi_closure_free(closure) };
        let base = vm.rt.ty(BuiltinType::Exception).value(&vm.rt);
        let error = super::binascii::new_exception(vm, "ctypes", "ArgumentError", base)?;
        vm.register_type(&ARGUMENT_ERROR, error);
        stginfo::init_types(vm)?;
        cdata::init_types(vm)?;
        cfield::init_type(vm)?;
        call::init_types(vm)?;
        callback::init_type(vm)?;
        memory::init_type(vm)?;
    }
    // `pythonapi` reads the C API's flag variables (`c_int.in_dll(pythonapi,
    // "Py_OptimizeFlag")`) without binding the C API, so they are written now.
    capi::sync_flags(&mut vm.rt);
    let module = crate::module::new(vm, "_ctypes")?;
    rooted::<2, _>(&mut vm.rt, |rt, values| {
        values[0] = module;
        let vm = self::vm(rt);
        let doc = string::from_str(
            &mut vm.rt,
            "Create and manipulate C compatible data types in Python.",
        )?;
        crate::module::add(vm, module, "__doc__", doc)?;
        for definition in MODULE_METHODS.iter().chain(APPLE_METHODS) {
            let function = crate::module::native(&mut vm.rt, module, definition)?;
            if definition.name == "_unpickle" {
                vm.set_state(&UNPICKLE, function);
            }
        }
        values[1] = dict::new(&mut vm.rt)?;
        vm.set_state(&ARRAY_CACHE, values[1]);
        for (key, exported) in [
            (&STRUCTURE, "Structure"),
            (&UNION, "Union"),
            (&POINTER, "_Pointer"),
            (&ARRAY, "Array"),
            (&SIMPLE, "_SimpleCData"),
            (&FUNCPTR, "CFuncPtr"),
            (&CFIELD, "CField"),
            (&ARGUMENT_ERROR, "ArgumentError"),
        ] {
            let ty = vm.registered_type(key).expect("registered").value(&vm.rt);
            crate::module::add(vm, module, exported, ty)?;
        }
        for (exported, value) in [
            ("FUNCFLAG_CDECL", FUNCFLAG_CDECL),
            ("FUNCFLAG_USE_ERRNO", FUNCFLAG_USE_ERRNO),
            ("FUNCFLAG_USE_LASTERROR", FUNCFLAG_USE_LASTERROR),
            ("FUNCFLAG_PYTHONAPI", FUNCFLAG_PYTHONAPI),
            ("RTLD_LOCAL", libc::RTLD_LOCAL),
            ("RTLD_GLOBAL", libc::RTLD_GLOBAL),
            ("CTYPES_MAX_ARGCOUNT", MAX_ARGCOUNT as i32),
            ("SIZEOF_TIME_T", size_of::<libc::time_t>() as i32),
        ] {
            crate::module::add(vm, module, exported, small(i64::from(value)))?;
        }
        let addresses: [(&'static str, usize); 6] = [
            ("_memmove_addr", libc::memmove as *const () as usize),
            ("_memset_addr", libc::memset as *const () as usize),
            ("_string_at_addr", string_at as *const () as usize),
            ("_cast_addr", cast as *const () as usize),
            ("_wstring_at_addr", wstring_at as *const () as usize),
            ("_memoryview_at_addr", memoryview_at as *const () as usize),
        ];
        for (exported, address) in addresses {
            let value = fields::from_u64(&mut vm.rt, address as u64)?;
            crate::module::add(vm, module, exported, value)?;
        }
        Ok(module)
    })
}

/// The array-type cache dict.
pub(crate) fn array_cache(rt: &mut Rt) -> Value {
    vm(rt).state(&ARRAY_CACHE)
}

/// `_ctypes._unpickle`.
pub(crate) fn unpickle_function(rt: &mut Rt) -> Value {
    vm(rt).state(&UNPICKLE)
}
