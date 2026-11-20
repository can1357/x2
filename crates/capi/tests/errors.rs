//! The error bridge (W7): the `PyExc_*` pointers, the indicator functions (`PyErr_Set*`,
//! `Occurred`, `Fetch`/`Restore`, `NormalizeException`, `Get/SetRaisedException`, matching),
//! canned errors, `PyErr_SetFromErrno*`, `PyErr_SetImportError*`, `PyErr_NewException*`, the
//! `PyException_*` and `PyUnicode*Error_*` accessors and `PyUnstable_Exc_PrepReraiseStar`
//! (`docs/contracts/capi.md` §7). Messages are CPython 3.15.2's, as checked by
//! `capi/tests/errors_*.c` through the harness.

use core::ffi::c_int;
use core::ptr::null_mut;
use std::sync::Mutex;

use abi::Value;
use capi::errors::{
    _PyErr_BadInternalCall, PyErr_BadArgument, PyErr_BadInternalCall, PyErr_Clear,
    PyErr_ExceptionMatches, PyErr_Fetch, PyErr_GetRaisedException, PyErr_GivenExceptionMatches,
    PyErr_NoMemory, PyErr_NormalizeException, PyErr_Occurred, PyErr_Restore,
    PyErr_SetFromErrnoWithFilename, PyErr_SetImportError, PyErr_SetImportErrorSubclass,
    PyErr_SetNone, PyErr_SetObject, PyErr_SetRaisedException, PyErr_SetString,
};
use capi::exceptions::{
    PyErr_NewException, PyErr_NewExceptionWithDoc, PyExc_Exception, PyExc_FileNotFoundError,
    PyExc_IOError, PyExc_ImportCycleError, PyExc_KeyError, PyExc_LookupError, PyExc_OSError,
    PyExc_TypeError, PyExc_ValueError, PyException_GetArgs, PyException_GetCause,
    PyException_GetContext, PyException_GetTraceback, PyException_SetCause,
    PyException_SetTraceback, PyUnicodeDecodeError_Create, PyUnicodeDecodeError_GetEnd,
    PyUnicodeDecodeError_GetStart, PyUnicodeDecodeError_SetEnd, PyUnicodeDecodeError_SetStart,
    PyUnicodeEncodeError_GetStart, PyUnstable_Exc_PrepReraiseStar,
};
use capi::ffi::{Py_ssize_t, PyObject};
use capi::{mirror, refcnt};
use objects::string::{self, Str};
use objects::{BuiltinType, Gc, Name, attribute, list, repr, tuple};
use vm::{Interpreter, VmConfig, VmThread};

/// One C API interpreter per process: tests take turns.
static SERIAL: Mutex<()> = Mutex::new(());

/// A deterministic interpreter bound to the C API.
fn interpreter() -> Box<Interpreter> {
    let mut interp = Interpreter::new(VmConfig {
        hash_seed: Some(0),
        native_stack_bytes: 1 << 20,
        stack_bytes: 1 << 20,
        ..VmConfig::default()
    })
    .expect("interpreter starts");
    capi::init(interp.main_context_mut()).expect("the C API binds");
    interp
}

/// The text of a str value.
fn text(value: Value) -> String {
    Gc::<Str>::downcast(value)
        .map(|text| text.to_string())
        .expect("a str")
}

/// Takes the pending exception: (type name, repr of its args); `None` when nothing is pending.
fn take(vm: &mut VmThread) -> Option<(String, String)> {
    if !vm.rt.is_pending() {
        return None;
    }
    let exception = vm.rt.take_exception();
    let name = vm.rt.type_of(exception).display_name().to_string();
    let key = vm.rt.name(Name::Args);
    let args = attribute::getattr(&mut vm.rt, exception, key).expect("args");
    let shown = repr::repr(&mut vm.rt, args).expect("repr");
    Some((name, text(shown)))
}

/// The pending exception as (type, args repr) with borrowed strs for comparisons.
fn expect_pending(vm: &mut VmThread, name: &str, args: &str) {
    let found = take(vm).expect("an exception is pending");
    assert_eq!((found.0.as_str(), found.1.as_str()), (name, args));
}

/// The C object of a builtin class.
fn class_ptr(vm: &mut VmThread, builtin: BuiltinType) -> *mut PyObject {
    let class = vm.rt.ty(builtin).value(&vm.rt);
    // SAFETY: after init.
    let op = unsafe { mirror::new_ref(&mut vm.rt, class) };
    assert!(!op.is_null());
    op
}

/// A new C reference to a str.
fn str_ptr(vm: &mut VmThread, value: &str) -> *mut PyObject {
    let value = string::from_str(&mut vm.rt, value).expect("str");
    // SAFETY: after init.
    unsafe { mirror::new_ref(&mut vm.rt, value) }
}

#[test]
fn exception_pointers_name_the_builtin_classes() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    // SAFETY: init filled the pointers; they are read by value.
    let (type_error, os_error, io_error, cycle) = unsafe {
        (
            PyExc_TypeError,
            PyExc_OSError,
            PyExc_IOError,
            PyExc_ImportCycleError,
        )
    };
    for op in [type_error, os_error, io_error, cycle] {
        assert!(!op.is_null());
    }
    assert_eq!(os_error, io_error, "IOError is an alias of OSError");
    // SAFETY: valid objects.
    let values = unsafe {
        (
            mirror::value(&mut vm.rt, type_error),
            mirror::value(&mut vm.rt, cycle),
        )
    };
    assert_eq!(
        values.0.ok(),
        Some(vm.rt.ty(BuiltinType::TypeError).value(&vm.rt))
    );
    assert_eq!(
        values.1.ok(),
        Some(vm.rt.ty(BuiltinType::ImportCycleError).value(&vm.rt))
    );
}

#[test]
fn set_string_occurred_fetch_restore_round_trip() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    // SAFETY: exported functions on the interpreter thread; pointers from init.
    unsafe {
        assert!(PyErr_Occurred().is_null());
        PyErr_SetString(PyExc_ValueError, c"caf\xc3\xa9".as_ptr());
        assert_eq!(PyErr_Occurred(), exc(PyExc_ValueError));
        assert_eq!(PyErr_ExceptionMatches(PyExc_Exception), 1);
        assert_eq!(PyErr_ExceptionMatches(PyExc_KeyError), 0);
        let (mut t, mut v, mut tb) = (null_mut(), null_mut(), null_mut());
        PyErr_Fetch(&raw mut t, &raw mut v, &raw mut tb);
        assert!(PyErr_Occurred().is_null());
        assert_eq!(t, exc(PyExc_ValueError));
        assert!(!v.is_null() && tb.is_null());
        PyErr_Restore(t, v, tb);
        assert_eq!(PyErr_Occurred(), exc(PyExc_ValueError));
    }
    expect_pending(vm, "ValueError", "('café',)");
    // SAFETY: as above.
    unsafe {
        PyErr_SetNone(PyExc_KeyError);
        PyErr_Clear();
        assert!(PyErr_Occurred().is_null());
        PyErr_Restore(refcnt_new(PyExc_OSError), null_mut(), null_mut());
    }
    expect_pending(vm, "OSError", "()");
}

/// Copies an exception pointer out of its static (assertions take references to operands).
const fn exc(value: *mut PyObject) -> *mut PyObject {
    value
}

/// `Py_NewRef`.
const fn refcnt_new(op: *mut PyObject) -> *mut PyObject {
    // SAFETY: a valid object.
    unsafe { refcnt::incref(op) };
    op
}

#[test]
fn set_object_follows_cpython_normalization() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    let two = Value::int(2).expect("int");
    let message = string::from_str(&mut vm.rt, "nf").expect("str");
    let args = tuple::from_slice(&mut vm.rt, &[two, message]).expect("tuple");
    // SAFETY: after init.
    let args_ptr = unsafe { mirror::new_ref(&mut vm.rt, args) };
    // SAFETY: exported functions; valid objects.
    unsafe {
        PyErr_SetObject(PyExc_OSError, args_ptr);
        assert_eq!(
            PyErr_Occurred(),
            exc(PyExc_FileNotFoundError),
            "OSError(2, ...) is built now"
        );
    }
    expect_pending(vm, "FileNotFoundError", "(2, 'nf')");
    let five = Value::int(5).expect("int");
    // SAFETY: after init.
    let five_ptr = unsafe { mirror::new_ref(&mut vm.rt, five) };
    // SAFETY: exported functions; valid objects.
    unsafe { PyErr_SetObject(five_ptr, args_ptr) };
    expect_pending(
        vm,
        "SystemError",
        "('_PyErr_SetObject: exception 5 is not a BaseException subclass',)",
    );
    // An instance of the class (or a subclass) is raised itself.
    // SAFETY: exported functions; valid objects.
    unsafe {
        PyErr_SetString(PyExc_KeyError, c"k".as_ptr());
        let instance = PyErr_GetRaisedException();
        PyErr_SetObject(PyExc_LookupError, instance);
        let again = PyErr_GetRaisedException();
        assert_eq!(again, instance);
        refcnt::decref(again);
        refcnt::decref(instance);
        refcnt::decref(args_ptr);
    }
}

#[test]
fn given_exception_matches_classes_instances_and_tuples() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    let lookup = vm.rt.ty(BuiltinType::LookupError).value(&vm.rt);
    let type_error = vm.rt.ty(BuiltinType::TypeError).value(&vm.rt);
    let inner = tuple::from_slice(&mut vm.rt, &[type_error, lookup]).expect("tuple");
    let value_error = vm.rt.ty(BuiltinType::ValueError).value(&vm.rt);
    let outer = tuple::from_slice(&mut vm.rt, &[value_error, inner]).expect("tuple");
    // SAFETY: after init.
    let outer_ptr = unsafe { mirror::new_ref(&mut vm.rt, outer) };
    let int_ptr = class_ptr(vm, BuiltinType::Int);
    // SAFETY: exported functions; valid objects or null.
    unsafe {
        assert_eq!(PyErr_GivenExceptionMatches(PyExc_KeyError, outer_ptr), 1);
        assert_eq!(PyErr_GivenExceptionMatches(PyExc_OSError, outer_ptr), 0);
        assert_eq!(
            PyErr_GivenExceptionMatches(null_mut(), exc(PyExc_KeyError)),
            0
        );
        assert_eq!(PyErr_GivenExceptionMatches(PyExc_KeyError, null_mut()), 0);
        assert_eq!(PyErr_GivenExceptionMatches(int_ptr, int_ptr), 1, "identity");
        PyErr_SetNone(PyExc_KeyError);
        let instance = PyErr_GetRaisedException();
        assert_eq!(
            PyErr_GivenExceptionMatches(instance, exc(PyExc_LookupError)),
            1
        );
        assert_eq!(PyErr_GivenExceptionMatches(PyExc_KeyError, instance), 0);
        refcnt::decref(instance);
        refcnt::decref(outer_ptr);
    }
}

#[test]
fn normalize_exception_builds_and_believes_the_instance() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    let value = str_ptr(vm, "s");
    // SAFETY: exported functions; owned references in the slots.
    unsafe {
        let (mut t, mut v, mut tb) = (refcnt_new(PyExc_ValueError), value, null_mut());
        PyErr_NormalizeException(&raw mut t, &raw mut v, &raw mut tb);
        assert_eq!(t, exc(PyExc_ValueError));
        let instance = mirror::value(&mut vm.rt, v).expect("instance");
        assert_eq!(
            vm.rt.type_of(instance).value(&vm.rt),
            vm.rt.ty(BuiltinType::ValueError).value(&vm.rt)
        );
        refcnt::decref(t);
        refcnt::decref(v);
        PyErr_SetNone(PyExc_KeyError);
        let key_error = PyErr_GetRaisedException();
        let (mut t, mut v, mut tb) = (refcnt_new(PyExc_LookupError), key_error, null_mut());
        PyErr_NormalizeException(&raw mut t, &raw mut v, &raw mut tb);
        assert_eq!(t, exc(PyExc_KeyError), "the instance's class wins");
        assert_eq!(v, key_error);
        assert!(tb.is_null());
        refcnt::decref(t);
        refcnt::decref(v);
    }
    assert!(take(vm).is_none());
}

#[test]
fn canned_errors_use_cpython_messages() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    // SAFETY: exported functions.
    assert_eq!(unsafe { PyErr_BadArgument() }, 0);
    expect_pending(
        vm,
        "TypeError",
        "('bad argument type for built-in operation',)",
    );
    // SAFETY: exported functions.
    unsafe { PyErr_BadInternalCall() };
    expect_pending(vm, "SystemError", "('bad argument to internal function',)");
    // SAFETY: exported functions; a NUL-terminated string.
    unsafe { _PyErr_BadInternalCall(c"Objects/x.c".as_ptr(), 42) };
    expect_pending(
        vm,
        "SystemError",
        "('Objects/x.c:42: bad argument to internal function',)",
    );
    // SAFETY: exported functions.
    unsafe {
        PyErr_SetString(PyExc_TypeError, c"replaced".as_ptr());
        assert!(PyErr_NoMemory().is_null());
    }
    expect_pending(vm, "MemoryError", "()");
}

/// Sets the calling thread's `errno`.
fn set_errno(code: c_int) {
    // SAFETY: the thread-local errno location is always valid.
    #[cfg(target_os = "macos")]
    unsafe {
        *libc::__error() = code;
    }
    // SAFETY: as above.
    #[cfg(not(target_os = "macos"))]
    unsafe {
        *libc::__errno_location() = code;
    }
}

#[test]
fn set_from_errno_picks_the_oserror_subclass() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    set_errno(2);
    // SAFETY: exported functions; a NUL-terminated string.
    let result = unsafe { PyErr_SetFromErrnoWithFilename(PyExc_OSError, c"some/path".as_ptr()) };
    assert!(result.is_null());
    let exception = vm.rt.take_exception();
    assert_eq!(
        vm.rt.type_of(exception).display_name().to_string(),
        "FileNotFoundError"
    );
    let key = objects::intern::intern_static(&mut vm.rt, "filename").expect("name");
    let filename = attribute::getattr(&mut vm.rt, exception, key).expect("filename");
    assert_eq!(text(filename), "some/path");
    let key = objects::intern::intern_static(&mut vm.rt, "strerror").expect("name");
    let strerror = attribute::getattr(&mut vm.rt, exception, key).expect("strerror");
    assert_eq!(text(strerror), "No such file or directory");
}

#[test]
fn import_errors_check_their_arguments() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    let message = str_ptr(vm, "no module");
    let name = str_ptr(vm, "mod");
    // SAFETY: exported functions; valid objects or null.
    unsafe {
        assert!(PyErr_SetImportError(message, name, null_mut()).is_null());
    }
    let exception = vm.rt.take_exception();
    assert_eq!(
        vm.rt.type_of(exception).display_name().to_string(),
        "ImportError"
    );
    let key = objects::intern::intern_static(&mut vm.rt, "name").expect("name");
    let found = attribute::getattr(&mut vm.rt, exception, key).expect("name attribute");
    assert_eq!(text(found), "mod");
    // SAFETY: as above.
    unsafe { PyErr_SetImportError(null_mut(), name, null_mut()) };
    expect_pending(vm, "TypeError", "('expected a message argument',)");
    // SAFETY: as above.
    unsafe { PyErr_SetImportErrorSubclass(PyExc_ValueError, message, null_mut(), null_mut()) };
    expect_pending(vm, "TypeError", "('expected a subclass of ImportError',)");
}

#[test]
fn new_exception_builds_module_qualified_classes() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    // SAFETY: exported functions; NUL-terminated strings, null defaults.
    let class = unsafe {
        PyErr_NewExceptionWithDoc(
            c"pkg.mod.Error".as_ptr(),
            c"The doc.".as_ptr(),
            PyExc_LookupError,
            null_mut(),
        )
    };
    assert!(!class.is_null());
    // SAFETY: a valid object.
    let value = unsafe { mirror::value(&mut vm.rt, class) }.expect("class");
    for (attr, expected) in [
        ("__name__", "Error"),
        ("__module__", "pkg.mod"),
        ("__doc__", "The doc."),
    ] {
        let key = objects::intern::intern_static(&mut vm.rt, attr).expect("name");
        let found = attribute::getattr(&mut vm.rt, value, key).expect("attribute");
        assert_eq!(text(found), expected, "{attr}");
    }
    let lookup = vm.rt.ty(BuiltinType::LookupError);
    let ty = Gc::<objects::Type>::downcast(value).expect("a class");
    assert!(objects::mro::is_subtype(ty, lookup));
    // SAFETY: exported functions.
    let failed = unsafe { PyErr_NewException(c"NoDot".as_ptr(), null_mut(), null_mut()) };
    assert!(failed.is_null());
    expect_pending(
        vm,
        "SystemError",
        "('PyErr_NewException: name must be module.class',)",
    );
}

#[test]
fn exception_accessors_read_and_write_the_chain() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    // SAFETY: exported functions; valid objects.
    unsafe {
        PyErr_SetString(PyExc_ValueError, c"outer".as_ptr());
        let outer = PyErr_GetRaisedException();
        PyErr_SetString(PyExc_KeyError, c"cause".as_ptr());
        let cause = PyErr_GetRaisedException();
        assert!(PyException_GetCause(outer).is_null());
        assert!(PyException_GetContext(outer).is_null());
        assert!(PyException_GetTraceback(outer).is_null());
        PyException_SetCause(outer, refcnt_new(cause));
        let got = PyException_GetCause(outer);
        assert_eq!(got, cause);
        refcnt::decref(got);
        let args = PyException_GetArgs(outer);
        let args_value = mirror::value(&mut vm.rt, args).expect("args");
        let shown = repr::repr(&mut vm.rt, args_value).expect("repr");
        assert_eq!(text(shown), "('outer',)");
        refcnt::decref(args);
        assert_eq!(PyException_SetTraceback(outer, cause), -1);
        refcnt::decref(cause);
        refcnt::decref(outer);
    }
    expect_pending(
        vm,
        "TypeError",
        "('__traceback__ must be a traceback or None',)",
    );
}

#[test]
fn unicode_error_accessors_clamp_and_check_types() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    // SAFETY: exported functions; NUL-terminated strings and a readable buffer.
    unsafe {
        let error = PyUnicodeDecodeError_Create(
            c"ascii".as_ptr(),
            c"ab\xff\xfe".as_ptr(),
            4,
            2,
            3,
            c"bad".as_ptr(),
        );
        assert!(!error.is_null());
        let (mut start, mut end): (Py_ssize_t, Py_ssize_t) = (-9, -9);
        assert_eq!(PyUnicodeDecodeError_GetStart(error, &raw mut start), 0);
        assert_eq!(PyUnicodeDecodeError_GetEnd(error, &raw mut end), 0);
        assert_eq!((start, end), (2, 3));
        assert_eq!(PyUnicodeDecodeError_SetStart(error, 10), 0);
        assert_eq!(PyUnicodeDecodeError_SetEnd(error, 20), 0);
        PyUnicodeDecodeError_GetStart(error, &raw mut start);
        PyUnicodeDecodeError_GetEnd(error, &raw mut end);
        assert_eq!((start, end), (3, 4), "clamped to the object");
        PyUnicodeDecodeError_SetStart(error, -5);
        PyUnicodeDecodeError_SetEnd(error, 0);
        PyUnicodeDecodeError_GetStart(error, &raw mut start);
        PyUnicodeDecodeError_GetEnd(error, &raw mut end);
        assert_eq!((start, end), (0, 1));
        refcnt::decref(error);
        PyErr_SetString(PyExc_ValueError, c"v".as_ptr());
        let plain = PyErr_GetRaisedException();
        assert_eq!(PyUnicodeEncodeError_GetStart(plain, &raw mut start), -1);
        refcnt::decref(plain);
    }
    expect_pending(
        vm,
        "TypeError",
        "('expecting a UnicodeEncodeError object, got ValueError',)",
    );
}

#[test]
fn prep_reraise_star_checks_its_arguments() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    let empty = list::from_slice(&mut vm.rt, &[]).expect("list");
    // SAFETY: after init.
    let empty_ptr = unsafe { mirror::new_ref(&mut vm.rt, empty) };
    // SAFETY: exported functions; valid objects.
    unsafe {
        PyErr_SetString(PyExc_ValueError, c"never raised".as_ptr());
        let orig = PyErr_GetRaisedException();
        assert!(PyUnstable_Exc_PrepReraiseStar(orig, empty_ptr).is_null());
        PyErr_SetRaisedException(null_mut());
        assert!(PyUnstable_Exc_PrepReraiseStar(orig, orig).is_null());
        let rest = take(vm);
        assert_eq!(
            rest,
            Some((
                String::from("TypeError"),
                String::from("('excs must be a list of exception instances',)")
            ))
        );
        assert!(PyUnstable_Exc_PrepReraiseStar(orig, empty_ptr).is_null());
        refcnt::decref(orig);
        refcnt::decref(empty_ptr);
    }
    expect_pending(vm, "ValueError", "('orig must be a raised exception',)");
}
