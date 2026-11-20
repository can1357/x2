//! Calling x2 from C: the `PyObject_Call*` and vectorcall family.
//!
//! Also `PyCallable_Check`, CPython's result checks (`_Py_CheckFunctionResult`) and the
//! argument conversions every C ↔ x2 call shares (`docs/contracts/capi.md` §6, §7).
//!
//! A call converts the borrowed C arguments to values (the C caller keeps them, and so their
//! values, alive), runs `objects::call::call` and returns a new reference. An extension object
//! whose type has `Py_TPFLAGS_HAVE_VECTORCALL` is called through its own vectorcall function,
//! C to C, as CPython does. The variadic `PyObject_CallFunction*`/`CallMethod*` (area W8) use
//! [`call_ops`] and [`call_method_ops`].

use core::ffi::{c_char, c_int, c_void};
use core::ptr::{self, null_mut};

use abi::Value;
use objects::dict::{self, Dict};
use objects::string::Str;
use objects::tuple::{self, Tuple};
use objects::{
    BuiltinType, Exc, Gc, Name, PyResult, Raised, Rt, Slot, TypeFlags, attribute, bytes,
    exceptions, string,
};

use crate::ffi::{Py_TPFLAGS_HAVE_VECTORCALL, PyObject, PyTypeObject, PyVarObject, vectorcallfunc};
use crate::mirror::{self, MirrorFlags};
use crate::{CallScope, cfunction, refcnt};

/// `PY_VECTORCALL_ARGUMENTS_OFFSET`: the `nargsf` bit allowing the callee to use `args[-1]`.
pub const PY_VECTORCALL_ARGUMENTS_OFFSET: usize = 1 << (usize::BITS - 1);

/// Arguments converted to C objects, released when dropped (eight inline, then the heap).
pub(crate) struct CArgs {
    inline: [*mut PyObject; 8],
    spilled: Vec<*mut PyObject>,
    len: usize,
}

impl CArgs {
    /// No arguments.
    pub(crate) const fn new() -> Self {
        Self {
            inline: [null_mut(); 8],
            spilled: Vec::new(),
            len: 0,
        }
    }

    /// Builds the C vector in place, reserving exactly once when it won't fit inline.
    pub(crate) fn from_values(rt: &mut Rt, values: &[Value]) -> PyResult<Self> {
        let mut args = Self::new();
        if values.len() <= args.inline.len() {
            for (out, &value) in args.inline.iter_mut().zip(values) {
                // SAFETY: after init on the interpreter thread.
                *out = unsafe { mirror::try_new_ref(rt, value) }?;
                args.len += 1;
            }
        } else {
            args.spilled = Vec::with_capacity(values.len());
            for &value in values {
                // SAFETY: as above. Drop releases the successfully converted prefix.
                args.spilled
                    .push(unsafe { mirror::try_new_ref(rt, value) }?);
                args.len += 1;
            }
        }
        Ok(args)
    }

    /// Appends a new reference to the C object of `value`.
    pub(crate) fn push(&mut self, rt: &mut Rt, value: Value) -> PyResult<()> {
        // SAFETY: called after init, on the interpreter thread.
        let op = unsafe { mirror::try_new_ref(rt, value) }?;
        self.push_raw(op);
        Ok(())
    }

    /// Appends a reference the caller already took.
    fn push_raw(&mut self, op: *mut PyObject) {
        if self.len < self.inline.len() && self.spilled.is_empty() {
            self.inline[self.len] = op;
        } else {
            if self.spilled.is_empty() {
                self.spilled.extend_from_slice(&self.inline[..self.len]);
            }
            self.spilled.push(op);
        }
        self.len += 1;
    }

    /// The argument vector.
    pub(crate) const fn as_ptr(&self) -> *const *mut PyObject {
        if self.spilled.is_empty() {
            self.inline.as_ptr()
        } else {
            self.spilled.as_ptr()
        }
    }

    /// Argument `index`.
    pub(crate) fn get(&self, index: usize) -> *mut PyObject {
        if self.spilled.is_empty() {
            self.inline[index]
        } else {
            self.spilled[index]
        }
    }

    /// Releases every reference (idempotent).
    pub(crate) fn release(&mut self) {
        let len = core::mem::take(&mut self.len);
        if self.spilled.is_empty() {
            for &op in &self.inline[..len] {
                // SAFETY: the references `push` took.
                unsafe { refcnt::decref(op) };
            }
            return;
        }
        for op in core::mem::take(&mut self.spilled) {
            // SAFETY: as above.
            unsafe { refcnt::decref(op) };
        }
    }
}

impl CArgs {
    /// [`Self::release`] for arguments that are all temporaries of the call (an argument
    /// tuple, a keyword dict): mirrors C kept no reference to are freed now
    /// (`mirror::release_temporary`).
    pub(crate) fn release_temporaries(&mut self, rt: &mut Rt) {
        let len = core::mem::take(&mut self.len);
        if self.spilled.is_empty() {
            for &op in &self.inline[..len] {
                // SAFETY: the references `push` took, to mirrors of the call's temporaries.
                unsafe { mirror::release_temporary(rt, op) };
            }
            return;
        }
        for op in core::mem::take(&mut self.spilled) {
            // SAFETY: as above.
            unsafe { mirror::release_temporary(rt, op) };
        }
    }
}

impl Drop for CArgs {
    fn drop(&mut self) {
        self.release();
    }
}

/// Leaves the exception of `raised` pending: the C caller learns of it through the NULL or -1
/// the exported function returns next (CPython's error-indicator protocol).
pub(crate) const fn leave_pending(raised: Raised) {
    let _ = raised;
}

/// The number of keyword arguments a vectorcall `kwnames` (a tuple or `None`) names.
pub(crate) fn keyword_count(kwnames: Value) -> usize {
    Gc::<Tuple>::downcast(kwnames).map_or(0, tuple::len)
}

/// The text of a `str` value.
pub(crate) fn text_of(value: Value) -> Option<String> {
    Gc::<Str>::downcast(value).map(|text| text.to_string())
}

/// `PyUnicode_FromStringAndSize`: a `str` from UTF-8 bytes; `UnicodeDecodeError` otherwise.
pub(crate) fn text_from_bytes(rt: &mut Rt, data: &[u8]) -> PyResult<Value> {
    match core::str::from_utf8(data) {
        Ok(text) => string::from_str(rt, text),
        Err(_) => bytes::decode_builtin(rt, data, Value::MISSING, Value::MISSING),
    }
}

/// `SystemError: <location>: bad argument to internal function` (CPython's
/// `PyErr_BadInternalCall` at `location`, a `file:line` of CPython's sources; plain when
/// empty).
pub(crate) fn bad_internal_call(rt: &mut Rt, location: &str) -> Raised {
    if location.is_empty() {
        return rt.raise(Exc::SystemError, "bad argument to internal function");
    }
    rt.raise(
        Exc::SystemError,
        format!("{location}: bad argument to internal function"),
    )
}

/// `SystemError: null argument to internal routine` unless an exception is pending.
fn null_error(rt: &mut Rt) -> *mut PyObject {
    if !rt.is_pending() {
        leave_pending(rt.raise(Exc::SystemError, "null argument to internal routine"));
    }
    null_mut()
}

/// Raises `SystemError(message)` with the pending exception as its `__cause__` and
/// `__context__` (CPython's `_PyErr_FormatFromCause`).
pub(crate) fn raise_from_cause(rt: &mut Rt, message: &str) -> Raised {
    let cause = rt.take_exception();
    let built = (|| -> PyResult<Value> {
        let text = string::from_str(rt, message)?;
        let class = rt.ty(Exc::SystemError.builtin());
        let exception = exceptions::materialize(rt, class, objects::ErrArg::Value(text))?;
        for field in [Name::Cause, Name::Context] {
            if let Some(result) = exceptions::set_chain_field(rt, exception, field, cause) {
                result?;
            }
        }
        Ok(exception)
    })();
    match built {
        Ok(exception) => rt.raise_value(exception),
        Err(raised) => raised,
    }
}

/// CPython's `_Py_CheckFunctionResult` on the result of a C function, then the value
/// (consuming the reference): NULL without an exception and a result with one pending are
/// `SystemError`s naming `describe()`.
///
/// # Safety
/// After init; `raw` is null or a new reference.
pub(crate) unsafe fn check_result(
    rt: &mut Rt,
    raw: *mut PyObject,
    describe: impl FnOnce(&Rt) -> String,
) -> PyResult<Value> {
    if raw.is_null() {
        if rt.is_pending() {
            return Err(rt.raised());
        }
        let message = format!(
            "{} returned NULL without setting an exception",
            describe(&*rt)
        );
        return Err(rt.raise(Exc::SystemError, message));
    }
    if rt.is_pending() {
        // SAFETY: the caller's reference.
        unsafe { refcnt::decref(raw) };
        let message = format!("{} returned a result with an exception set", describe(&*rt));
        return Err(raise_from_cause(rt, &message));
    }
    // SAFETY: a new reference (caller contract), converted inside the call's scope.
    unsafe { mirror::steal_result(rt, raw) }
}

/// The `repr()` of a C object for result messages (`%R`); `?` when it fails.
///
/// # Safety
/// After init; `op` is a valid object.
unsafe fn repr_of(rt: &mut Rt, op: *mut PyObject) -> String {
    let saved = rt.is_pending().then(|| rt.take_exception());
    // SAFETY: a valid object (caller contract).
    let shown = unsafe { mirror::value(rt, op) }
        .and_then(|value| objects::repr::repr(rt, value))
        .ok()
        .and_then(text_of)
        .unwrap_or_else(|| "?".to_owned());
    if let Some(exception) = saved {
        rt.clear_exception();
        leave_pending(rt.raise_value(exception));
    }
    shown
}

/// [`check_result`] naming the C object `callable` by its `repr`.
///
/// # Safety
/// After init; `callable` is a valid object; `raw` is null or a new reference.
pub(crate) unsafe fn check_callable_result(
    rt: &mut Rt,
    callable: *mut PyObject,
    raw: *mut PyObject,
) -> *mut PyObject {
    if raw.is_null() {
        if !rt.is_pending() {
            // SAFETY: a valid object.
            let shown = unsafe { repr_of(rt, callable) };
            leave_pending(rt.raise(
                Exc::SystemError,
                format!("{shown} returned NULL without setting an exception"),
            ));
        }
        return null_mut();
    }
    if rt.is_pending() {
        // SAFETY: the caller's reference.
        unsafe { refcnt::decref(raw) };
        // SAFETY: a valid object.
        let shown = unsafe { repr_of(rt, callable) };
        leave_pending(raise_from_cause(
            rt,
            &format!("{shown} returned a result with an exception set"),
        ));
        return null_mut();
    }
    raw
}

/// The value of each C argument (borrowed: the C caller keeps the objects alive).
///
/// # Safety
/// After init; every pointer is a valid object.
unsafe fn values_of(rt: &mut Rt, ops: &[*mut PyObject]) -> PyResult<Vec<Value>> {
    let mut values = Vec::with_capacity(ops.len());
    for &op in ops {
        if op.is_null() {
            return Err(rt.raise(Exc::SystemError, "null argument to internal routine"));
        }
        // SAFETY: a valid object (caller contract).
        values.push(unsafe { mirror::value(rt, op) }?);
    }
    Ok(values)
}

/// A dict of the keyword arguments of a vectorcall (`_PyStack_AsDict`: later duplicates
/// win).
pub(crate) fn kwargs_dict(rt: &mut Rt, values: &[Value], kwnames: Value) -> PyResult<Value> {
    let result = dict::new(rt)?;
    let Some(target) = Gc::<Dict>::downcast(result) else {
        return Err(rt.raise(Exc::SystemError, "dict::new returned no dict"));
    };
    if let Some(names) = Gc::<Tuple>::downcast(kwnames) {
        for (index, &value) in values.iter().enumerate().take(tuple::len(names)) {
            dict::setitem(rt, target, tuple::item(names, index), value)?;
        }
    }
    Ok(result)
}

/// Splits a keyword dict into values and a `kwnames` tuple (`_PyStack_UnpackDict`); every
/// key must be a `str` (`TypeError: keywords must be strings`).
fn unpack_kwargs(rt: &mut Rt, kwargs: Value, values: &mut Vec<Value>) -> PyResult<Value> {
    let Some(source) = Gc::<Dict>::downcast(kwargs) else {
        return Err(rt.raise(Exc::TypeError, "keyword list must be a dictionary"));
    };
    let mut names = Vec::with_capacity(dict::len(source));
    let mut cursor = 0;
    let mut all_text = true;
    while let Some((key, value)) = dict::next_item(source, &mut cursor) {
        all_text &= rt.has_type_flags(key, TypeFlags::STR_SUBCLASS);
        names.push(key);
        values.push(value);
    }
    if !all_text {
        return Err(rt.raise(Exc::TypeError, "keywords must be strings"));
    }
    if names.is_empty() {
        return Ok(Value::NONE);
    }
    // The names are held by the dict the C caller keeps alive.
    tuple::from_slice(rt, &names)
}

/// The vectorcall function of an extension object (`_PyVectorcall_FunctionInline`, the
/// `Py_TPFLAGS_HAVE_VECTORCALL` test made when `check_flag`): `Some(None)` when it has none,
/// `None` for mirrors of x2 values and type objects, which are called through x2.
///
/// # Safety
/// `op` is a valid object.
unsafe fn native_vectorcall(op: *mut PyObject, check_flag: bool) -> Option<vectorcallfunc> {
    // SAFETY: a valid object and its type (caller contract).
    unsafe {
        if mirror::is_type_object(op) {
            return None;
        }
        let native = !mirror::has_head(op) || mirror::flags_of(op) & MirrorFlags::NATIVE != 0;
        if !native {
            return None;
        }
        let tp = (*op).ob_type;
        if tp.is_null() {
            return None;
        }
        if check_flag && (*tp).tp_flags & Py_TPFLAGS_HAVE_VECTORCALL == 0 {
            return Some(None);
        }
        let offset = (*tp).tp_vectorcall_offset;
        if offset <= 0 {
            return Some(None);
        }
        Some(
            op.byte_offset(offset)
                .cast::<vectorcallfunc>()
                .read_unaligned(),
        )
    }
}

/// The type object `callable` when calling it runs CPython's `type_call` C-side: a ready
/// extension-defined type (static or from a spec) whose metatype keeps `type`'s `tp_call`.
/// Its instances are then made by `tp_new`/`tp_init` without crossing into Python, so they
/// stay C-primary (no companion) and their last `Py_DECREF` runs `tp_dealloc` at once.
///
/// # Safety
/// `callable` is a valid object.
unsafe fn c_type_callee(callable: *mut PyObject) -> Option<*mut PyTypeObject> {
    // SAFETY: a valid object and its metatype (caller contract).
    unsafe {
        if !mirror::is_type_object(callable) {
            return None;
        }
        let tp = callable.cast::<PyTypeObject>();
        if mirror::type_of_c(tp).is_none() || !crate::types::is_c_defined(tp) {
            return None;
        }
        let metatype = (*callable).ob_type;
        let type_call = (*crate::types::builtin::type_type())
            .tp_call
            .map(|f| f as usize);
        if (*metatype).tp_call.map(|f| f as usize) != type_call {
            return None;
        }
        Some(tp)
    }
}

/// `PyObject_TypeCheck(obj, tp)` on C types.
///
/// # Safety
/// `obj` is a valid object, `tp` a valid type object.
unsafe fn type_check(obj: *mut PyObject, tp: *mut PyTypeObject) -> bool {
    // SAFETY: valid objects (caller contract).
    unsafe {
        let actual = (*obj).ob_type;
        if actual == tp {
            return true;
        }
        if let (Some(sub), Some(base)) = (mirror::type_of_c(actual), mirror::type_of_c(tp)) {
            return objects::mro::is_subtype(sub, base);
        }
        let mut current = actual;
        while !current.is_null() {
            if current == tp {
                return true;
            }
            current = (*current).tp_base;
        }
        false
    }
}

/// CPython's `type_call` for a C type: `tp_new(tp, args, kwargs)` (result checked), then the
/// instance's `tp_init` when it is an instance of `tp` and its `tp_init` is not `object`'s
/// (whose checks `object_new` already made); new reference or NULL.
///
/// # Safety
/// After init; `tp` is a ready type object; `args` a tuple, `kwargs` a dict or NULL.
unsafe fn type_call(
    rt: &mut Rt,
    tp: *mut PyTypeObject,
    args: *mut PyObject,
    kwargs: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: valid objects (caller contract).
    unsafe {
        let Some(tp_new) = (*tp).tp_new else {
            let name = cfunction::lossy((*tp).tp_name);
            leave_pending(rt.raise(Exc::TypeError, format!("cannot create '{name}' instances")));
            return null_mut();
        };
        if rt
            .check_native_stack(" while calling a Python object")
            .is_err()
        {
            return null_mut();
        }
        let scope = CallScope::enter(rt);
        let raw = tp_new(tp, args, kwargs);
        let obj = check_callable_result(rt, tp.cast(), raw);
        if obj.is_null() || !type_check(obj, tp) {
            drop(scope);
            return obj;
        }
        let object_init = (*crate::types::builtin::object_type())
            .tp_init
            .map(|f| f as usize);
        if let Some(init) = (*(*obj).ob_type).tp_init
            && Some(init as usize) != object_init
            && init(obj, args, kwargs) < 0
        {
            refcnt::decref(obj);
            if !rt.is_pending() {
                leave_pending(rt.raise(Exc::SystemError, "error return without exception set"));
            }
            drop(scope);
            return null_mut();
        }
        drop(scope);
        obj
    }
}

/// Calls the C type `tp` (the object `callable`) with vectorcall arguments: its own
/// `tp_vectorcall` when it has one, else [`type_call`] with a tuple and a dict.
///
/// # Safety
/// After init; valid objects; `args` holds `nargs` positionals and one value per keyword.
unsafe fn c_type_vectorcall(
    rt: &mut Rt,
    tp: *mut PyTypeObject,
    args: &[*mut PyObject],
    nargs: usize,
    kwnames: *mut PyObject,
) -> *mut PyObject {
    let callable = tp.cast::<PyObject>();
    // SAFETY: valid objects (caller contract).
    unsafe {
        if let Some(func) = (*tp).tp_vectorcall {
            let scope = CallScope::enter(rt);
            let raw = func(callable, args.as_ptr(), nargs, kwnames);
            let result = check_callable_result(rt, callable, raw);
            drop(scope);
            return result;
        }
        let positional = crate::tuple::from_borrowed(rt, &args[..nargs]);
        if positional.is_null() {
            return null_mut();
        }
        let kwargs = if args.len() > nargs {
            let built = (|| {
                let names = mirror::value(rt, kwnames)?;
                let values = values_of(rt, &args[nargs..])?;
                let kwargs = kwargs_dict(rt, &values, names)?;
                mirror::try_new_ref(rt, kwargs)
            })();
            if let Ok(kwargs) = built {
                kwargs
            } else {
                refcnt::decref(positional);
                return null_mut();
            }
        } else {
            null_mut()
        };
        let result = type_call(rt, tp, positional, kwargs);
        refcnt::decref(positional);
        refcnt::xdecref(kwargs);
        result
    }
}

/// Calls the C type `tp` with a tuple and a dict (or NULL): its `tp_vectorcall` when it has
/// one, else [`type_call`].
///
/// # Safety
/// After init; valid objects.
unsafe fn c_type_tuple_dict(
    rt: &mut Rt,
    tp: *mut PyTypeObject,
    args: *mut PyObject,
    kwargs: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: valid objects (caller contract).
    unsafe {
        if let Some(func) = (*tp).tp_vectorcall {
            return native_tuple_dict(rt, func, tp.cast(), args, kwargs);
        }
        if !crate::tuple::is_tuple(args) {
            leave_pending(rt.raise(Exc::TypeError, "argument list must be a tuple"));
            return null_mut();
        }
        type_call(rt, tp, args, kwargs)
    }
}

/// Calls `callable` with the vectorcall arguments `args[..nargs + len(kwnames)]` through x2;
/// new reference or NULL.
///
/// # Safety
/// After init; valid objects; `args` holds `nargs` positional arguments followed by one per
/// keyword name.
unsafe fn call_through_x2(
    rt: &mut Rt,
    callable: *mut PyObject,
    args: &[*mut PyObject],
    kwnames: *mut PyObject,
) -> PyResult<Value> {
    // SAFETY: valid objects (caller contract).
    let function = unsafe { mirror::value(rt, callable) }?;
    // Up to eight arguments convert into a native-stack buffer (no allocation; the native
    // stack is a collector root, and the C caller keeps every argument alive anyway).
    let mut inline = [Value::NONE; 8];
    let spilled;
    let values: &[Value] = if let Some(buffer) = inline.get_mut(..args.len()) {
        for (slot, &op) in buffer.iter_mut().zip(args) {
            if op.is_null() {
                return Err(rt.raise(Exc::SystemError, "null argument to internal routine"));
            }
            // SAFETY: as above.
            *slot = unsafe { mirror::value(rt, op) }?;
        }
        buffer
    } else {
        // SAFETY: as above.
        spilled = unsafe { values_of(rt, args) }?;
        &spilled
    };
    let names = if kwnames.is_null() {
        Value::NONE
    } else {
        // SAFETY: as above.
        let names = unsafe { mirror::value(rt, kwnames) }?;
        if keyword_count(names) == 0 {
            Value::NONE
        } else {
            names
        }
    };
    if keyword_count(names) > values.len() {
        return Err(bad_internal_call(rt, ""));
    }
    objects::call::call(rt, function, values, names)
}

/// The non-variadic call core (area W8's `PyObject_CallFunction*` use it): `callable(*args)`
/// with keyword names `kwnames` (a tuple naming the trailing `args`, or NULL); new reference
/// or NULL.
///
/// # Safety
/// After init; valid objects.
pub(crate) unsafe fn call_ops(
    rt: &mut Rt,
    callable: *mut PyObject,
    args: &[*mut PyObject],
    kwnames: *mut PyObject,
) -> *mut PyObject {
    if callable.is_null() {
        return null_error(rt);
    }
    // SAFETY: valid objects (caller contract).
    unsafe {
        if let Some(Some(func)) = native_vectorcall(callable, true) {
            let keywords = if kwnames.is_null() {
                0
            } else {
                (*kwnames.cast::<PyVarObject>()).ob_size as usize
            };
            let nargs = args.len().saturating_sub(keywords);
            let scope = CallScope::enter(rt);
            let raw = func(callable, args.as_ptr(), nargs, kwnames);
            let result = check_callable_result(rt, callable, raw);
            drop(scope);
            return result;
        }
        if let Some(tp) = c_type_callee(callable) {
            let keywords = if kwnames.is_null() {
                0
            } else {
                (*kwnames.cast::<PyVarObject>()).ob_size.max(0) as usize
            };
            let nargs = args.len().saturating_sub(keywords);
            return c_type_vectorcall(rt, tp, args, nargs, kwnames);
        }
        let result = call_through_x2(rt, callable, args, kwnames);
        mirror::ret(rt, result)
    }
}

/// `obj.name(*args)` (area W8's `PyObject_CallMethodObjArgs` uses it); new reference or NULL.
///
/// # Safety
/// After init; valid objects.
pub(crate) unsafe fn call_method_ops(
    rt: &mut Rt,
    obj: *mut PyObject,
    name: *mut PyObject,
    args: &[*mut PyObject],
) -> *mut PyObject {
    if obj.is_null() || name.is_null() {
        return null_error(rt);
    }
    let method = (|| {
        // SAFETY: valid objects (caller contract).
        let receiver = unsafe { mirror::value(rt, obj) }?;
        // SAFETY: as above.
        let key = unsafe { mirror::value(rt, name) }?;
        let method = attribute::getattr(rt, receiver, key)?;
        // SAFETY: after init.
        unsafe { mirror::try_new_ref(rt, method) }
    })();
    let Ok(method) = method else {
        return null_mut();
    };
    // SAFETY: `method` is the reference taken above; the arguments are valid objects.
    unsafe {
        let result = call_ops(rt, method, args, null_mut());
        refcnt::decref(method);
        result
    }
}

/// The C argument vector of a vectorcall: `nargs` positionals and one value per keyword.
///
/// # Safety
/// `args` holds that many valid pointers (or `nargs` is 0 and there are no keywords).
unsafe fn vector<'a>(
    args: *const *mut PyObject,
    nargs: usize,
    kwnames: *mut PyObject,
) -> &'a [*mut PyObject] {
    let keywords = if kwnames.is_null() {
        0
    } else {
        // SAFETY: a tuple's ob_size (caller contract).
        unsafe { (*kwnames.cast::<PyVarObject>()).ob_size.max(0) as usize }
    };
    let total = nargs + keywords;
    if total == 0 || args.is_null() {
        return &[];
    }
    // SAFETY: caller contract.
    unsafe { core::slice::from_raw_parts(args, total) }
}

/// The vectorcall entry of mirrors of x2 callables (`PyVectorcall_Function` and the
/// `vectorcall` field of builtin-function mirrors): calls through x2.
pub(crate) unsafe extern "C" fn x2_vectorcall(
    callable: *mut PyObject,
    args: *const *mut PyObject,
    nargsf: usize,
    kwnames: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract (interpreter thread, after init).
    let rt = unsafe { crate::rt() };
    let nargs = nargsf & !PY_VECTORCALL_ARGUMENTS_OFFSET;
    // SAFETY: vectorcall arguments as documented.
    unsafe {
        let args = vector(args, nargs, kwnames);
        let result = call_through_x2(rt, callable, args, kwnames);
        mirror::ret(rt, result)
    }
}

/// The C items of a tuple (borrowed), binding a C-primary tuple's value first.
///
/// # Safety
/// After init; `op` is a valid object.
unsafe fn tuple_items<'a>(rt: &mut Rt, op: *mut PyObject) -> PyResult<&'a [*mut PyObject]> {
    // SAFETY: valid object (caller contract).
    unsafe {
        if !crate::tuple::is_tuple(op) {
            return Err(rt.raise(Exc::TypeError, "argument list must be a tuple"));
        }
        let len = (*op.cast::<PyVarObject>()).ob_size.max(0) as usize;
        if len == 0 {
            return Ok(&[]);
        }
        Ok(core::slice::from_raw_parts(crate::tuple::items(op), len))
    }
}

/// `PyObject_Call` and `PyVectorcall_Call` on x2: `callable(*args, **kwargs)`.
///
/// # Safety
/// After init; valid objects or null.
unsafe fn call_tuple_dict(
    rt: &mut Rt,
    callable: *mut PyObject,
    args: *mut PyObject,
    kwargs: *mut PyObject,
) -> PyResult<Value> {
    // SAFETY: valid objects (caller contract).
    let function = unsafe { mirror::value(rt, callable) }?;
    let mut values = if args.is_null() {
        Vec::new()
    } else {
        // SAFETY: as above.
        let positional = unsafe { mirror::value(rt, args) }?;
        let Some(items) = Gc::<Tuple>::downcast(positional) else {
            return Err(rt.raise(Exc::TypeError, "argument list must be a tuple"));
        };
        tuple::as_slice(&items).to_vec()
    };
    let names = if kwargs.is_null() {
        Value::NONE
    } else {
        // SAFETY: as above.
        let kwargs = unsafe { mirror::value(rt, kwargs) }?;
        unpack_kwargs(rt, kwargs, &mut values)?
    };
    // The positional values are items of the argument tuple and the keyword values are held
    // by the dict, both kept alive by the C caller.
    objects::call::call(rt, function, &values, names)
}

/// `_PyVectorcall_Call`: an extension object's own vectorcall with a tuple and a dict (the
/// keyword-free case is not result-checked, as in CPython).
///
/// # Safety
/// After init; valid objects; `func` is the object's vectorcall function.
pub(crate) unsafe fn native_tuple_dict(
    rt: &mut Rt,
    func: unsafe extern "C" fn(
        *mut PyObject,
        *const *mut PyObject,
        usize,
        *mut PyObject,
    ) -> *mut PyObject,
    callable: *mut PyObject,
    args: *mut PyObject,
    kwargs: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: valid objects (caller contract).
    unsafe {
        let Ok(items) = tuple_items(rt, args) else {
            return null_mut();
        };
        let empty = kwargs.is_null()
            || mirror::value(rt, kwargs)
                .ok()
                .and_then(Gc::<Dict>::downcast)
                .is_some_and(|kwargs| dict::len(kwargs) == 0);
        if empty {
            let scope = CallScope::enter(rt);
            let raw = func(callable, items.as_ptr(), items.len(), null_mut());
            drop(scope);
            return raw;
        }
        let mut values = Vec::new();
        let unpacked =
            mirror::value(rt, kwargs).and_then(|kwargs| unpack_kwargs(rt, kwargs, &mut values));
        let Ok(names) = unpacked else {
            return null_mut();
        };
        let mut stack = CArgs::new();
        for &item in items {
            refcnt::incref(item);
            stack.push_raw(item);
        }
        for &value in &values {
            if stack.push(rt, value).is_err() {
                return null_mut();
            }
        }
        let Ok(names_op) = mirror::try_new_ref(rt, names) else {
            return null_mut();
        };
        let scope = CallScope::enter(rt);
        // No free slot precedes the vector, so PY_VECTORCALL_ARGUMENTS_OFFSET is not set.
        let raw = func(callable, stack.as_ptr(), items.len(), names_op);
        let result = check_callable_result(rt, callable, raw);
        drop(scope);
        refcnt::decref(names_op);
        result
    }
}

/// `PyObject_Call`: `callable(*args, **kwargs)` (`args` a tuple, `kwargs` a dict or NULL, both
/// borrowed); new reference or NULL.
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_Call(
    callable: *mut PyObject,
    args: *mut PyObject,
    kwargs: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract (interpreter thread, after init).
    let rt = unsafe { crate::rt() };
    if callable.is_null() || args.is_null() {
        return null_error(rt);
    }
    // SAFETY: valid objects (C API contract).
    unsafe {
        if let Some(Some(func)) = native_vectorcall(callable, true) {
            return native_tuple_dict(rt, func, callable, args, kwargs);
        }
        if let Some(result) = crate::cfunction::call_varargs_tuple(rt, callable, args, kwargs) {
            return result;
        }
        if let Some(tp) = c_type_callee(callable) {
            return c_type_tuple_dict(rt, tp, args, kwargs);
        }
        let result = call_tuple_dict(rt, callable, args, kwargs);
        mirror::ret(rt, result)
    }
}

/// `PyObject_CallNoArgs`: `callable()`; new reference or NULL.
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_CallNoArgs(callable: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: a valid object or null.
    unsafe { call_ops(rt, callable, &[], null_mut()) }
}

/// `PyObject_CallOneArg`: `callable(arg)` (`arg` borrowed); new reference or NULL.
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_CallOneArg(
    callable: *mut PyObject,
    arg: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if arg.is_null() {
        return null_error(rt);
    }
    // SAFETY: valid objects.
    unsafe { call_ops(rt, callable, &[arg], null_mut()) }
}

/// `PyObject_CallObject`: `callable(*args)` with `args` a tuple or NULL; `TypeError: argument
/// list must be a tuple` otherwise.
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_CallObject(
    callable: *mut PyObject,
    args: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if args.is_null() {
        // SAFETY: a valid object or null.
        return unsafe { call_ops(rt, callable, &[], null_mut()) };
    }
    // SAFETY: a valid object.
    if !unsafe { crate::tuple::is_tuple(args) } {
        leave_pending(rt.raise(Exc::TypeError, "argument list must be a tuple"));
        return null_mut();
    }
    // SAFETY: exported-function contract.
    unsafe { PyObject_Call(callable, args, null_mut()) }
}

/// `PyEval_CallObjectWithKeywords`: `callable(*args, **kwargs)` with either NULL (kept in the
/// stable ABI).
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyEval_CallObjectWithKeywords(
    callable: *mut PyObject,
    args: *mut PyObject,
    kwargs: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid objects or null.
    unsafe {
        if !args.is_null() && !crate::tuple::is_tuple(args) {
            leave_pending(rt.raise(Exc::TypeError, "argument list must be a tuple"));
            return null_mut();
        }
        if !kwargs.is_null() && !is_dict(rt, kwargs) {
            leave_pending(rt.raise(Exc::TypeError, "keyword list must be a dictionary"));
            return null_mut();
        }
        if args.is_null() {
            return PyObject_VectorcallDict(callable, ptr::null(), 0, kwargs);
        }
        PyObject_Call(callable, args, kwargs)
    }
}

/// True when `op` is a dict (or subclass).
///
/// # Safety
/// After init; `op` is a valid object.
unsafe fn is_dict(rt: &mut Rt, op: *mut PyObject) -> bool {
    // SAFETY: a valid object.
    unsafe { mirror::value(rt, op) }
        .is_ok_and(|value| rt.has_type_flags(value, TypeFlags::DICT_SUBCLASS))
}

/// `PyObject_Vectorcall`: `callable(*args[:nargs], **dict(zip(kwnames, args[nargs:])))`; the
/// arguments are borrowed; new reference or NULL.
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_Vectorcall(
    callable: *mut PyObject,
    args: *const *mut PyObject,
    nargsf: usize,
    kwnames: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if callable.is_null() {
        return null_error(rt);
    }
    let nargs = nargsf & !PY_VECTORCALL_ARGUMENTS_OFFSET;
    // SAFETY: vectorcall arguments as documented.
    unsafe {
        if let Some(Some(func)) = native_vectorcall(callable, true) {
            let scope = CallScope::enter(rt);
            let raw = func(callable, args, nargsf, kwnames);
            let result = check_callable_result(rt, callable, raw);
            drop(scope);
            return result;
        }
        let args = vector(args, nargs, kwnames);
        if let Some(tp) = c_type_callee(callable) {
            return c_type_vectorcall(rt, tp, args, nargs, kwnames);
        }
        let result = call_through_x2(rt, callable, args, kwnames);
        mirror::ret(rt, result)
    }
}

/// `PyObject_VectorcallDict`: positional arguments in a C array, keywords in a dict or NULL;
/// new reference or NULL.
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_VectorcallDict(
    callable: *mut PyObject,
    args: *const *mut PyObject,
    nargsf: usize,
    kwargs: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if callable.is_null() {
        return null_error(rt);
    }
    let nargs = nargsf & !PY_VECTORCALL_ARGUMENTS_OFFSET;
    // SAFETY: arguments as documented.
    unsafe {
        let positional = vector(args, nargs, null_mut());
        let c_type = c_type_callee(callable);
        if let Some(tp) = c_type
            && (*tp).tp_vectorcall.is_none()
        {
            let tuple = crate::tuple::from_borrowed(rt, positional);
            if tuple.is_null() {
                return null_mut();
            }
            let result = type_call(rt, tp, tuple, kwargs);
            refcnt::decref(tuple);
            return result;
        }
        let direct = match c_type {
            Some(tp) => (*tp).tp_vectorcall,
            None => native_vectorcall(callable, true).flatten(),
        };
        if let Some(func) = direct {
            let mut values = Vec::new();
            let names = if kwargs.is_null() {
                Value::NONE
            } else {
                match mirror::value(rt, kwargs)
                    .and_then(|kwargs| unpack_kwargs(rt, kwargs, &mut values))
                {
                    Ok(names) => names,
                    Err(_) => return null_mut(),
                }
            };
            let mut stack = CArgs::new();
            for &op in positional {
                refcnt::incref(op);
                stack.push_raw(op);
            }
            for &value in &values {
                if stack.push(rt, value).is_err() {
                    return null_mut();
                }
            }
            let names_op = if names.is_none() {
                null_mut()
            } else {
                match mirror::try_new_ref(rt, names) {
                    Ok(op) => op,
                    Err(_) => return null_mut(),
                }
            };
            // The copied vector has no free slot before it: PY_VECTORCALL_ARGUMENTS_OFFSET
            // stays clear.
            let scope = CallScope::enter(rt);
            let raw = func(callable, stack.as_ptr(), nargs, names_op);
            let result = check_callable_result(rt, callable, raw);
            drop(scope);
            refcnt::xdecref(names_op);
            return result;
        }
        let result = (|| {
            let function = mirror::value(rt, callable)?;
            let mut values = values_of(rt, positional)?;
            let names = if kwargs.is_null() {
                Value::NONE
            } else {
                let kwargs = mirror::value(rt, kwargs)?;
                unpack_kwargs(rt, kwargs, &mut values)?
            };
            objects::call::call(rt, function, &values, names)
        })();
        mirror::ret(rt, result)
    }
}

/// `PyObject_VectorcallMethod`: `args[0].name(*args[1:nargs], **keywords)`; new reference or
/// NULL.
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyObject_VectorcallMethod(
    name: *mut PyObject,
    args: *const *mut PyObject,
    nargsf: usize,
    kwnames: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let nargs = nargsf & !PY_VECTORCALL_ARGUMENTS_OFFSET;
    if name.is_null() || args.is_null() || nargs == 0 {
        return null_error(rt);
    }
    // SAFETY: vectorcall arguments as documented.
    unsafe {
        let all = vector(args, nargs, kwnames);
        let result = (|| {
            let receiver = mirror::value(rt, all[0])?;
            let key = mirror::value(rt, name)?;
            let method = attribute::getattr(rt, receiver, key)?;
            let values = values_of(rt, &all[1..])?;
            let names = if kwnames.is_null() {
                Value::NONE
            } else {
                let names = mirror::value(rt, kwnames)?;
                if keyword_count(names) == 0 {
                    Value::NONE
                } else {
                    names
                }
            };
            objects::call::call(rt, method, &values, names)
        })();
        mirror::ret(rt, result)
    }
}

/// `PyVectorcall_Call`: calls an object that supports vectorcall with a tuple and a dict (or
/// NULL); `TypeError: '<type>' object does not support vectorcall` otherwise.
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyVectorcall_Call(
    callable: *mut PyObject,
    tuple: *mut PyObject,
    dict: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if callable.is_null() || tuple.is_null() {
        return null_error(rt);
    }
    // SAFETY: valid objects (C API contract).
    unsafe {
        match native_vectorcall(callable, false) {
            Some(Some(func)) => native_tuple_dict(rt, func, callable, tuple, dict),
            Some(None) => {
                let tp = (*callable).ob_type;
                let name = cfunction::lossy((*tp).tp_name);
                leave_pending(rt.raise(
                    Exc::TypeError,
                    format!("'{name}' object does not support vectorcall"),
                ));
                null_mut()
            }
            None => {
                let Ok(value) = mirror::value(rt, callable) else {
                    return null_mut();
                };
                if x2_has_vectorcall(rt, value) {
                    let result = call_tuple_dict(rt, callable, tuple, dict);
                    return mirror::ret(rt, result);
                }
                leave_pending(rt.raise(
                    Exc::TypeError,
                    format!(
                        "'{}' object does not support vectorcall",
                        rt.type_name(value)
                    ),
                ));
                null_mut()
            }
        }
    }
}

/// True when CPython's counterpart of the x2 callable `value` has a vectorcall entry:
/// functions, bound methods, method descriptors, types and builtin functions (C
/// `METH_VARARGS` functions excepted).
fn x2_has_vectorcall(rt: &Rt, value: Value) -> bool {
    if value.is_func() || Gc::<objects::Type>::downcast(value).is_some() {
        return true;
    }
    if let Some(c_function) = cfunction::has_c_vectorcall(rt, value) {
        return c_function;
    }
    let ty = rt.type_of(value);
    [
        BuiltinType::BuiltinFunction,
        BuiltinType::Method,
        BuiltinType::MethodDescriptor,
    ]
    .into_iter()
    .any(|builtin| ty == rt.ty(builtin))
}

/// `PyVectorcall_Function`: the vectorcall entry of `callable`, or NULL when its type has
/// none.
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyVectorcall_Function(callable: *mut PyObject) -> vectorcallfunc {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if callable.is_null() {
        return None;
    }
    // SAFETY: a valid object.
    unsafe {
        if let Some(found) = native_vectorcall(callable, true) {
            return found;
        }
        if let Ok(value) = mirror::value(rt, callable) {
            crate::descr::function_vectorcall(value).unwrap_or_else(|| {
                if x2_has_vectorcall(rt, value) {
                    Some(x2_vectorcall)
                } else {
                    None
                }
            })
        } else {
            rt.clear_exception();
            None
        }
    }
}

/// `PyVectorcall_NARGS`: `nargsf` without `PY_VECTORCALL_ARGUMENTS_OFFSET`.
#[unsafe(no_mangle)]
pub const extern "C" fn PyVectorcall_NARGS(nargsf: usize) -> isize {
    (nargsf & !PY_VECTORCALL_ARGUMENTS_OFFSET) as isize
}

/// `PyCallable_Check`: 1 when `obj` can be called (its type has `__call__`), else 0; never
/// fails.
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyCallable_Check(obj: *mut PyObject) -> c_int {
    if obj.is_null() {
        return 0;
    }
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: a valid object.
    unsafe {
        if native_vectorcall(obj, false).is_some() {
            let tp = (*obj).ob_type;
            return c_int::from(!tp.is_null() && (*tp).tp_call.is_some());
        }
        if let Ok(value) = mirror::value(rt, obj) {
            c_int::from(value.is_func() || rt.type_of(value).slot(Slot::Call).is_some())
        } else {
            rt.clear_exception();
            0
        }
    }
}

/// `_Py_CheckFunctionResult`: CPython's result check of a call of `callable` (or of the C
/// function named `where_`); returns `result` or NULL with `SystemError`.
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _Py_CheckFunctionResult(
    _tstate: *mut c_void,
    callable: *mut PyObject,
    result: *mut PyObject,
    where_: *const c_char,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if !callable.is_null() {
        // SAFETY: valid objects.
        return unsafe { check_callable_result(rt, callable, result) };
    }
    // SAFETY: a NUL-terminated name.
    let shown = unsafe { cfunction::lossy(where_) };
    if result.is_null() {
        if !rt.is_pending() {
            leave_pending(rt.raise(
                Exc::SystemError,
                format!("{shown} returned NULL without setting an exception"),
            ));
        }
        return null_mut();
    }
    if rt.is_pending() {
        // SAFETY: the caller's reference.
        unsafe { refcnt::decref(result) };
        leave_pending(raise_from_cause(
            rt,
            &format!("{shown} returned a result with an exception set"),
        ));
        return null_mut();
    }
    result
}

/// `_PyObject_MakeTpCall`: calls `Py_TYPE(callable)->tp_call` with a tuple and a dict made
/// from a vectorcall (`keywords` a kwnames tuple or a dict); new reference or NULL.
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyObject_MakeTpCall(
    _tstate: *mut c_void,
    callable: *mut PyObject,
    args: *const *mut PyObject,
    nargs: isize,
    keywords: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if callable.is_null() || nargs < 0 {
        return null_error(rt);
    }
    // SAFETY: valid objects and a vector of `nargs` (+ keywords) arguments.
    unsafe {
        let tp = (*callable).ob_type;
        let Some(tp_call) = (if tp.is_null() { None } else { (*tp).tp_call }) else {
            let value = mirror::value(rt, callable).unwrap_or(Value::NONE);
            leave_pending(rt.raise(
                Exc::TypeError,
                format!("'{}' object is not callable", rt.type_name(value)),
            ));
            return null_mut();
        };
        let keyword_dict = !keywords.is_null() && is_dict(rt, keywords);
        let names = if keyword_dict { null_mut() } else { keywords };
        let all = vector(args, nargs as usize, names);
        let built = (|| {
            let values = values_of(rt, all)?;
            let positional = tuple::from_slice(rt, &values[..nargs as usize])?;
            let kwargs = if keyword_dict {
                None
            } else if values.len() > nargs as usize {
                let names = mirror::value(rt, keywords)?;
                Some(kwargs_dict(rt, &values[nargs as usize..], names)?)
            } else {
                None
            };
            let positional = mirror::try_new_ref(rt, positional)?;
            let kwargs = match kwargs {
                Some(kwargs) => match mirror::try_new_ref(rt, kwargs) {
                    Ok(op) => op,
                    Err(raised) => {
                        refcnt::decref(positional);
                        return Err(raised);
                    }
                },
                None => null_mut(),
            };
            Ok((positional, kwargs))
        })();
        let Ok((positional, kwargs_op)) = built else {
            return null_mut();
        };
        let kwargs = if keyword_dict { keywords } else { kwargs_op };
        if rt
            .check_native_stack(" while calling a Python object")
            .is_err()
        {
            refcnt::decref(positional);
            refcnt::xdecref(kwargs_op);
            return null_mut();
        }
        let scope = CallScope::enter(rt);
        let raw = tp_call(callable, positional, kwargs);
        let result = check_callable_result(rt, callable, raw);
        refcnt::decref(positional);
        refcnt::xdecref(kwargs_op);
        drop(scope);
        result
    }
}

/// `_PyStack_AsDict`: a dict of `kwnames[i] → values[i]`; new reference or NULL.
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyStack_AsDict(
    values: *const *mut PyObject,
    kwnames: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if kwnames.is_null() {
        return null_error(rt);
    }
    // SAFETY: `values` holds one object per name.
    unsafe {
        let ops = vector(values, 0, kwnames);
        let result = (|| {
            let names = mirror::value(rt, kwnames)?;
            let values = values_of(rt, ops)?;
            kwargs_dict(rt, &values, names)
        })();
        mirror::ret(rt, result)
    }
}

/// `_PyStack_UnpackDict`: a new argument vector of `args` and the values of `kwargs`.
///
/// The vector has a free slot before it (for `PY_VECTORCALL_ARGUMENTS_OFFSET`); the names go
/// to `*p_kwnames`; NULL with an exception on failure. Release with
/// `_PyStack_UnpackDict_Free`.
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyStack_UnpackDict(
    _tstate: *mut c_void,
    args: *const *mut PyObject,
    nargs: isize,
    kwargs: *mut PyObject,
    p_kwnames: *mut *mut PyObject,
) -> *const *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if kwargs.is_null() || p_kwnames.is_null() || nargs < 0 {
        null_error(rt);
        return ptr::null();
    }
    // SAFETY: arguments as documented.
    unsafe {
        let positional = vector(args, nargs as usize, null_mut());
        let mut values = Vec::new();
        let Ok(names) =
            mirror::value(rt, kwargs).and_then(|kwargs| unpack_kwargs(rt, kwargs, &mut values))
        else {
            return ptr::null();
        };
        let names = if names.is_none() {
            rt.shared().consts.empty_tuple
        } else {
            names
        };
        let total = positional.len() + values.len();
        let block = libc::malloc((total + 1) * size_of::<*mut PyObject>()).cast::<*mut PyObject>();
        if block.is_null() {
            leave_pending(rt.raise(Exc::MemoryError, objects::ErrArg::Empty));
            return ptr::null();
        }
        let stack = block.add(1);
        for (index, &op) in positional.iter().enumerate() {
            refcnt::incref(op);
            stack.add(index).write(op);
        }
        for (index, &value) in values.iter().enumerate() {
            if let Ok(op) = mirror::try_new_ref(rt, value) {
                stack.add(positional.len() + index).write(op);
            } else {
                for done in 0..positional.len() + index {
                    refcnt::decref(stack.add(done).read());
                }
                libc::free(block.cast());
                return ptr::null();
            }
        }
        let Ok(names_op) = mirror::try_new_ref(rt, names) else {
            for done in 0..total {
                refcnt::decref(stack.add(done).read());
            }
            libc::free(block.cast());
            return ptr::null();
        };
        p_kwnames.write(names_op);
        stack.cast_const()
    }
}

/// `_PyStack_UnpackDict_Free`: releases the arguments and the vector of `_PyStack_UnpackDict`.
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyStack_UnpackDict_Free(
    stack: *const *mut PyObject,
    nargs: isize,
    kwnames: *mut PyObject,
) {
    // SAFETY: the vector and names `_PyStack_UnpackDict` returned.
    unsafe {
        let keywords = (*kwnames.cast::<PyVarObject>()).ob_size.max(0) as usize;
        for index in 0..nargs.max(0) as usize + keywords {
            refcnt::decref(stack.add(index).read());
        }
        release_vector(stack, kwnames);
    }
}

/// `_PyStack_UnpackDict_FreeNoDecRef`: frees the vector of `_PyStack_UnpackDict` and releases
/// the names, leaving the arguments.
///
/// # Safety
/// Exported-function contract: interpreter thread, after init; pointer arguments are valid objects (or NULL where documented).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn _PyStack_UnpackDict_FreeNoDecRef(
    stack: *const *mut PyObject,
    kwnames: *mut PyObject,
) {
    // SAFETY: forwarded caller contract.
    unsafe { release_vector(stack, kwnames) };
}

/// Frees a vector of `_PyStack_UnpackDict` and releases its names.
///
/// # Safety
/// `stack` and `kwnames` are what `_PyStack_UnpackDict` returned; the arguments were released
/// or handed on.
unsafe fn release_vector(stack: *const *mut PyObject, kwnames: *mut PyObject) {
    // SAFETY: the vector starts one slot after the malloc'd block (caller contract).
    unsafe {
        libc::free(stack.sub(1).cast_mut().cast());
        refcnt::decref(kwnames);
    }
}
