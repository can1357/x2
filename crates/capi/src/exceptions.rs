//! Exception classes and objects in the C API (CPython 3.15.2 `Objects/exceptions.c`).
//!
//! The `PyExc_*` pointers, the exception mirror kind, the `PyException_*` accessors,
//! `PyErr_NewException(WithDoc)`, the `PyUnicode*Error_*` accessors and
//! `PyUnstable_Exc_PrepReraiseStar`.
//!
//! Each `PyExc_*` pointer holds a reference to the C type object the type bridge gives the
//! builtin class (`docs/contracts/capi.md` §8): the static type the types area binds, or a type
//! mirror. Exception instances cross as mirrors of kind `Exception` sized like CPython's
//! struct for their family, so C subclasses with extra fields get room; the struct fields
//! themselves are not filled (every accessor calls into the instance).

use core::ffi::{CStr, c_char, c_int};
use core::ptr::null_mut;

use abi::Value;
use objects::bytes::{self, Bytes};
use objects::list::{self, List};
use objects::string::Str;
use objects::tuple::{self, Tuple};
use objects::{
    BuiltinType, Exc, Gc, Name, PyResult, Rt, Type, TypeFlags, attribute, call, dict, mro,
};

use crate::errors::{
    as_dict, dict_has, dict_set, get_attr, is_exception_instance, new_ref_or_null, set_attr,
    set_field, ssize_of, text_of, traceback_of, utf8_str, value_or_none,
};
use crate::ffi::{Py_ssize_t, PyObject, PyTypeObject};
use crate::mirror::{self, KindOps, MirrorKind};
use crate::refcnt;

/// The message CPython 3.15.2's `PyDict_Contains` gives a non-dict (`PyErr_NewException` with
/// a bad `dict`).
const NOT_A_DICT: &str = "Objects/dictobject.c:5251: bad argument to internal function";

/// The size of CPython's struct for the instances of a builtin exception family
/// (`PyBaseExceptionObject` and its extensions in `cpython/pyerrors.h`, 64-bit).
const FAMILY_SIZES: [(BuiltinType, usize); 9] = [
    (BuiltinType::SyntaxError, 144),
    (BuiltinType::ImportError, 104),
    (BuiltinType::UnicodeError, 112),
    (BuiltinType::OSError, 112),
    (BuiltinType::SystemExit, 80),
    (BuiltinType::StopIteration, 80),
    (BuiltinType::NameError, 80),
    (BuiltinType::AttributeError, 88),
    (BuiltinType::BaseExceptionGroup, 96),
];

/// `sizeof(PyBaseExceptionObject)`.
const BASE_SIZE: usize = 72;

/// Mirror size of an exception instance: its family's CPython struct.
fn exception_size(rt: &Rt, value: Value) -> usize {
    let ty = rt.type_of(value);
    FAMILY_SIZES
        .iter()
        .find(|&&(family, _)| mro::is_subtype(ty, rt.ty(family)))
        .map_or(BASE_SIZE, |&(_, size)| size)
}

/// Fills nothing: exception struct fields are read through calls, not from the mirror.
#[expect(
    clippy::unnecessary_wraps,
    reason = "the `KindOps::init` signature returns a result"
)]
const unsafe fn exception_init(_rt: &mut Rt, _op: *mut PyObject, _value: Value) -> PyResult<()> {
    Ok(())
}

/// The operations of the `Exception` mirror kind.
static EXCEPTION_KIND: KindOps = KindOps {
    size: exception_size,
    init: exception_init,
    bind: None,
    refresh: None,
    clear: None,
    live_size: None,
    set_live_size: None,
};

/// Registers the exception mirror kind and fills every `PyExc_*` pointer; runs once from
/// [`crate::init`], after the types area's `init`.
pub(crate) fn init(rt: &mut Rt) -> PyResult<()> {
    // SAFETY: called from `init` on the interpreter thread, before C code runs.
    unsafe { mirror::register_kind(MirrorKind::Exception, &EXCEPTION_KIND) };
    for (slot, exc) in pointer_table() {
        let class = rt.ty(exc.builtin()).value(rt);
        // SAFETY: after the state exists; `slot` is one of this file's statics, written only
        // here, before any C code reads it; its contents are per interpreter (ADR 0113).
        unsafe {
            crate::binding::region(slot.cast(), size_of::<*mut PyObject>(), false);
            *slot = mirror::try_new_ref(rt, class)?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// The `PyExc_*` pointers.

/// `PyExc_BaseException`: the builtin `BaseException` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_BaseException: *mut PyObject = null_mut();

/// `PyExc_BaseExceptionGroup`: the builtin `BaseExceptionGroup` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_BaseExceptionGroup: *mut PyObject = null_mut();

/// `PyExc_Exception`: the builtin `Exception` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_Exception: *mut PyObject = null_mut();

/// `PyExc_GeneratorExit`: the builtin `GeneratorExit` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_GeneratorExit: *mut PyObject = null_mut();

/// `PyExc_KeyboardInterrupt`: the builtin `KeyboardInterrupt` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_KeyboardInterrupt: *mut PyObject = null_mut();

/// `PyExc_SystemExit`: the builtin `SystemExit` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_SystemExit: *mut PyObject = null_mut();

/// `PyExc_ArithmeticError`: the builtin `ArithmeticError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_ArithmeticError: *mut PyObject = null_mut();

/// `PyExc_AssertionError`: the builtin `AssertionError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_AssertionError: *mut PyObject = null_mut();

/// `PyExc_AttributeError`: the builtin `AttributeError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_AttributeError: *mut PyObject = null_mut();

/// `PyExc_BufferError`: the builtin `BufferError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_BufferError: *mut PyObject = null_mut();

/// `PyExc_EOFError`: the builtin `EOFError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_EOFError: *mut PyObject = null_mut();

/// `PyExc_ImportError`: the builtin `ImportError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_ImportError: *mut PyObject = null_mut();

/// `PyExc_LookupError`: the builtin `LookupError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_LookupError: *mut PyObject = null_mut();

/// `PyExc_MemoryError`: the builtin `MemoryError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_MemoryError: *mut PyObject = null_mut();

/// `PyExc_NameError`: the builtin `NameError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_NameError: *mut PyObject = null_mut();

/// `PyExc_OSError`: the builtin `OSError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_OSError: *mut PyObject = null_mut();

/// `PyExc_ReferenceError`: the builtin `ReferenceError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_ReferenceError: *mut PyObject = null_mut();

/// `PyExc_RuntimeError`: the builtin `RuntimeError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_RuntimeError: *mut PyObject = null_mut();

/// `PyExc_StopAsyncIteration`: the builtin `StopAsyncIteration` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_StopAsyncIteration: *mut PyObject = null_mut();

/// `PyExc_StopIteration`: the builtin `StopIteration` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_StopIteration: *mut PyObject = null_mut();

/// `PyExc_SyntaxError`: the builtin `SyntaxError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_SyntaxError: *mut PyObject = null_mut();

/// `PyExc_SystemError`: the builtin `SystemError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_SystemError: *mut PyObject = null_mut();

/// `PyExc_TypeError`: the builtin `TypeError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_TypeError: *mut PyObject = null_mut();

/// `PyExc_ValueError`: the builtin `ValueError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_ValueError: *mut PyObject = null_mut();

/// `PyExc_Warning`: the builtin `Warning` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_Warning: *mut PyObject = null_mut();

/// `PyExc_FloatingPointError`: the builtin `FloatingPointError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_FloatingPointError: *mut PyObject = null_mut();

/// `PyExc_OverflowError`: the builtin `OverflowError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_OverflowError: *mut PyObject = null_mut();

/// `PyExc_ZeroDivisionError`: the builtin `ZeroDivisionError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_ZeroDivisionError: *mut PyObject = null_mut();

/// `PyExc_BytesWarning`: the builtin `BytesWarning` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_BytesWarning: *mut PyObject = null_mut();

/// `PyExc_DeprecationWarning`: the builtin `DeprecationWarning` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_DeprecationWarning: *mut PyObject = null_mut();

/// `PyExc_EncodingWarning`: the builtin `EncodingWarning` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_EncodingWarning: *mut PyObject = null_mut();

/// `PyExc_FutureWarning`: the builtin `FutureWarning` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_FutureWarning: *mut PyObject = null_mut();

/// `PyExc_ImportWarning`: the builtin `ImportWarning` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_ImportWarning: *mut PyObject = null_mut();

/// `PyExc_PendingDeprecationWarning`: the builtin `PendingDeprecationWarning` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_PendingDeprecationWarning: *mut PyObject = null_mut();

/// `PyExc_ResourceWarning`: the builtin `ResourceWarning` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_ResourceWarning: *mut PyObject = null_mut();

/// `PyExc_RuntimeWarning`: the builtin `RuntimeWarning` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_RuntimeWarning: *mut PyObject = null_mut();

/// `PyExc_SyntaxWarning`: the builtin `SyntaxWarning` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_SyntaxWarning: *mut PyObject = null_mut();

/// `PyExc_UnicodeWarning`: the builtin `UnicodeWarning` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_UnicodeWarning: *mut PyObject = null_mut();

/// `PyExc_UserWarning`: the builtin `UserWarning` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_UserWarning: *mut PyObject = null_mut();

/// `PyExc_BlockingIOError`: the builtin `BlockingIOError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_BlockingIOError: *mut PyObject = null_mut();

/// `PyExc_ChildProcessError`: the builtin `ChildProcessError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_ChildProcessError: *mut PyObject = null_mut();

/// `PyExc_ConnectionError`: the builtin `ConnectionError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_ConnectionError: *mut PyObject = null_mut();

/// `PyExc_FileExistsError`: the builtin `FileExistsError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_FileExistsError: *mut PyObject = null_mut();

/// `PyExc_FileNotFoundError`: the builtin `FileNotFoundError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_FileNotFoundError: *mut PyObject = null_mut();

/// `PyExc_InterruptedError`: the builtin `InterruptedError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_InterruptedError: *mut PyObject = null_mut();

/// `PyExc_IsADirectoryError`: the builtin `IsADirectoryError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_IsADirectoryError: *mut PyObject = null_mut();

/// `PyExc_NotADirectoryError`: the builtin `NotADirectoryError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_NotADirectoryError: *mut PyObject = null_mut();

/// `PyExc_PermissionError`: the builtin `PermissionError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_PermissionError: *mut PyObject = null_mut();

/// `PyExc_ProcessLookupError`: the builtin `ProcessLookupError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_ProcessLookupError: *mut PyObject = null_mut();

/// `PyExc_TimeoutError`: the builtin `TimeoutError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_TimeoutError: *mut PyObject = null_mut();

/// `PyExc_IndentationError`: the builtin `IndentationError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_IndentationError: *mut PyObject = null_mut();

/// `PyExc_IndexError`: the builtin `IndexError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_IndexError: *mut PyObject = null_mut();

/// `PyExc_KeyError`: the builtin `KeyError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_KeyError: *mut PyObject = null_mut();

/// `PyExc_ImportCycleError`: the builtin `ImportCycleError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_ImportCycleError: *mut PyObject = null_mut();

/// `PyExc_ModuleNotFoundError`: the builtin `ModuleNotFoundError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_ModuleNotFoundError: *mut PyObject = null_mut();

/// `PyExc_NotImplementedError`: the builtin `NotImplementedError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_NotImplementedError: *mut PyObject = null_mut();

/// `PyExc_PythonFinalizationError`: the builtin `PythonFinalizationError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_PythonFinalizationError: *mut PyObject = null_mut();

/// `PyExc_RecursionError`: the builtin `RecursionError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_RecursionError: *mut PyObject = null_mut();

/// `PyExc_UnboundLocalError`: the builtin `UnboundLocalError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_UnboundLocalError: *mut PyObject = null_mut();

/// `PyExc_UnicodeError`: the builtin `UnicodeError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_UnicodeError: *mut PyObject = null_mut();

/// `PyExc_BrokenPipeError`: the builtin `BrokenPipeError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_BrokenPipeError: *mut PyObject = null_mut();

/// `PyExc_ConnectionAbortedError`: the builtin `ConnectionAbortedError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_ConnectionAbortedError: *mut PyObject = null_mut();

/// `PyExc_ConnectionRefusedError`: the builtin `ConnectionRefusedError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_ConnectionRefusedError: *mut PyObject = null_mut();

/// `PyExc_ConnectionResetError`: the builtin `ConnectionResetError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_ConnectionResetError: *mut PyObject = null_mut();

/// `PyExc_TabError`: the builtin `TabError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_TabError: *mut PyObject = null_mut();

/// `PyExc_UnicodeDecodeError`: the builtin `UnicodeDecodeError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_UnicodeDecodeError: *mut PyObject = null_mut();

/// `PyExc_UnicodeEncodeError`: the builtin `UnicodeEncodeError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_UnicodeEncodeError: *mut PyObject = null_mut();

/// `PyExc_UnicodeTranslateError`: the builtin `UnicodeTranslateError` class, set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_UnicodeTranslateError: *mut PyObject = null_mut();

/// `PyExc_EnvironmentError`: the builtin `OSError` class (an alias, as in CPython), set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_EnvironmentError: *mut PyObject = null_mut();

/// `PyExc_IOError`: the builtin `OSError` class (an alias, as in CPython), set by [`init`].
#[unsafe(no_mangle)]
pub static mut PyExc_IOError: *mut PyObject = null_mut();

/// Every `PyExc_*` pointer with the class it receives.
fn pointer_table() -> [(*mut *mut PyObject, Exc); 70] {
    [
        (&raw mut PyExc_BaseException, Exc::BaseException),
        (&raw mut PyExc_BaseExceptionGroup, Exc::BaseExceptionGroup),
        (&raw mut PyExc_Exception, Exc::Exception),
        (&raw mut PyExc_GeneratorExit, Exc::GeneratorExit),
        (&raw mut PyExc_KeyboardInterrupt, Exc::KeyboardInterrupt),
        (&raw mut PyExc_SystemExit, Exc::SystemExit),
        (&raw mut PyExc_ArithmeticError, Exc::ArithmeticError),
        (&raw mut PyExc_AssertionError, Exc::AssertionError),
        (&raw mut PyExc_AttributeError, Exc::AttributeError),
        (&raw mut PyExc_BufferError, Exc::BufferError),
        (&raw mut PyExc_EOFError, Exc::EOFError),
        (&raw mut PyExc_ImportError, Exc::ImportError),
        (&raw mut PyExc_LookupError, Exc::LookupError),
        (&raw mut PyExc_MemoryError, Exc::MemoryError),
        (&raw mut PyExc_NameError, Exc::NameError),
        (&raw mut PyExc_OSError, Exc::OSError),
        (&raw mut PyExc_ReferenceError, Exc::ReferenceError),
        (&raw mut PyExc_RuntimeError, Exc::RuntimeError),
        (&raw mut PyExc_StopAsyncIteration, Exc::StopAsyncIteration),
        (&raw mut PyExc_StopIteration, Exc::StopIteration),
        (&raw mut PyExc_SyntaxError, Exc::SyntaxError),
        (&raw mut PyExc_SystemError, Exc::SystemError),
        (&raw mut PyExc_TypeError, Exc::TypeError),
        (&raw mut PyExc_ValueError, Exc::ValueError),
        (&raw mut PyExc_Warning, Exc::Warning),
        (&raw mut PyExc_FloatingPointError, Exc::FloatingPointError),
        (&raw mut PyExc_OverflowError, Exc::OverflowError),
        (&raw mut PyExc_ZeroDivisionError, Exc::ZeroDivisionError),
        (&raw mut PyExc_BytesWarning, Exc::BytesWarning),
        (&raw mut PyExc_DeprecationWarning, Exc::DeprecationWarning),
        (&raw mut PyExc_EncodingWarning, Exc::EncodingWarning),
        (&raw mut PyExc_FutureWarning, Exc::FutureWarning),
        (&raw mut PyExc_ImportWarning, Exc::ImportWarning),
        (
            &raw mut PyExc_PendingDeprecationWarning,
            Exc::PendingDeprecationWarning,
        ),
        (&raw mut PyExc_ResourceWarning, Exc::ResourceWarning),
        (&raw mut PyExc_RuntimeWarning, Exc::RuntimeWarning),
        (&raw mut PyExc_SyntaxWarning, Exc::SyntaxWarning),
        (&raw mut PyExc_UnicodeWarning, Exc::UnicodeWarning),
        (&raw mut PyExc_UserWarning, Exc::UserWarning),
        (&raw mut PyExc_BlockingIOError, Exc::BlockingIOError),
        (&raw mut PyExc_ChildProcessError, Exc::ChildProcessError),
        (&raw mut PyExc_ConnectionError, Exc::ConnectionError),
        (&raw mut PyExc_FileExistsError, Exc::FileExistsError),
        (&raw mut PyExc_FileNotFoundError, Exc::FileNotFoundError),
        (&raw mut PyExc_InterruptedError, Exc::InterruptedError),
        (&raw mut PyExc_IsADirectoryError, Exc::IsADirectoryError),
        (&raw mut PyExc_NotADirectoryError, Exc::NotADirectoryError),
        (&raw mut PyExc_PermissionError, Exc::PermissionError),
        (&raw mut PyExc_ProcessLookupError, Exc::ProcessLookupError),
        (&raw mut PyExc_TimeoutError, Exc::TimeoutError),
        (&raw mut PyExc_IndentationError, Exc::IndentationError),
        (&raw mut PyExc_IndexError, Exc::IndexError),
        (&raw mut PyExc_KeyError, Exc::KeyError),
        (&raw mut PyExc_ImportCycleError, Exc::ImportCycleError),
        (&raw mut PyExc_ModuleNotFoundError, Exc::ModuleNotFoundError),
        (&raw mut PyExc_NotImplementedError, Exc::NotImplementedError),
        (
            &raw mut PyExc_PythonFinalizationError,
            Exc::PythonFinalizationError,
        ),
        (&raw mut PyExc_RecursionError, Exc::RecursionError),
        (&raw mut PyExc_UnboundLocalError, Exc::UnboundLocalError),
        (&raw mut PyExc_UnicodeError, Exc::UnicodeError),
        (&raw mut PyExc_BrokenPipeError, Exc::BrokenPipeError),
        (
            &raw mut PyExc_ConnectionAbortedError,
            Exc::ConnectionAbortedError,
        ),
        (
            &raw mut PyExc_ConnectionRefusedError,
            Exc::ConnectionRefusedError,
        ),
        (
            &raw mut PyExc_ConnectionResetError,
            Exc::ConnectionResetError,
        ),
        (&raw mut PyExc_TabError, Exc::TabError),
        (&raw mut PyExc_UnicodeDecodeError, Exc::UnicodeDecodeError),
        (&raw mut PyExc_UnicodeEncodeError, Exc::UnicodeEncodeError),
        (
            &raw mut PyExc_UnicodeTranslateError,
            Exc::UnicodeTranslateError,
        ),
        (&raw mut PyExc_EnvironmentError, Exc::OSError),
        (&raw mut PyExc_IOError, Exc::OSError),
    ]
}

// ---------------------------------------------------------------------------------------------
// PyException_* accessors.

/// The value of an exception argument; `None` when it cannot be converted (the conversion's
/// exception is cleared, as these accessors report no errors in CPython).
///
/// # Safety
/// After init; `op` is null or a valid object.
unsafe fn quiet_value(rt: &mut Rt, op: *mut PyObject) -> Value {
    // SAFETY: forwarded caller contract.
    unsafe { value_or_none(rt, op) }.unwrap_or_else(|_| {
        rt.clear_exception();
        Value::NONE
    })
}

/// Reads a chaining field (`__traceback__`, `__cause__`, `__context__`) as a new reference,
/// null for `None`.
///
/// # Safety
/// After init; `exception` is a valid exception instance.
unsafe fn get_chain(exception: *mut PyObject, name: Name) -> *mut PyObject {
    // SAFETY: exported-function contract of the callers.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded caller contract.
    let value = unsafe { quiet_value(rt, exception) };
    let field = objects::exceptions::chain_field(value, name).unwrap_or(Value::NONE);
    // SAFETY: after init.
    unsafe { new_ref_or_null(rt, field) }
}

/// Writes a chaining field from a stolen reference (null → `None`), clearing a validation
/// error (the C setters report none).
///
/// # Safety
/// After init; `exception` is a valid exception instance, `value` null or a valid object the
/// caller owns.
unsafe fn set_chain_stolen(exception: *mut PyObject, name: Name, value: *mut PyObject) {
    // SAFETY: exported-function contract of the callers.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded caller contract.
    let target = unsafe { quiet_value(rt, exception) };
    // SAFETY: forwarded caller contract.
    let field = unsafe { quiet_value(rt, value) };
    let pending = rt.take_exception();
    if set_field(rt, target, name, field).is_err() {
        rt.clear_exception();
    }
    if !pending.is_none() {
        let _ = rt.raise_value(pending);
    }
    // SAFETY: the stolen reference.
    unsafe { refcnt::xdecref(value) };
}

/// `PyException_GetTraceback`: new reference to `exception.__traceback__`, null when unset.
///
/// # Safety
/// Exported-function contract (interpreter thread, after init); `exception` is an exception
/// instance.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyException_GetTraceback(exception: *mut PyObject) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { get_chain(exception, Name::Traceback) }
}

/// `PyException_SetTraceback`: sets `__traceback__` (borrowed; a traceback or `None`); -1 with
/// `TypeError` otherwise.
///
/// # Safety
/// Exported-function contract; `exception` is an exception instance, `traceback` null or a
/// valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyException_SetTraceback(
    exception: *mut PyObject,
    traceback: *mut PyObject,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if traceback.is_null() {
        let _ = rt.raise(Exc::TypeError, "__traceback__ may not be deleted");
        return -1;
    }
    // SAFETY: valid objects (caller contract).
    let converted = unsafe { (mirror::value(rt, exception), mirror::value(rt, traceback)) };
    let (Ok(target), Ok(traceback)) = converted else {
        return -1;
    };
    mirror::ret_int(set_field(rt, target, Name::Traceback, traceback))
}

/// `PyException_GetCause`: new reference to `__cause__`, null when unset.
///
/// # Safety
/// Exported-function contract; `exception` is an exception instance.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyException_GetCause(exception: *mut PyObject) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { get_chain(exception, Name::Cause) }
}

/// `PyException_SetCause`: sets `__cause__` (stolen; null → `None`) and
/// `__suppress_context__`.
///
/// # Safety
/// Exported-function contract; `exception` is an exception instance, `cause` null or an
/// exception instance the caller owns.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyException_SetCause(exception: *mut PyObject, cause: *mut PyObject) {
    // SAFETY: forwarded caller contract.
    unsafe { set_chain_stolen(exception, Name::Cause, cause) };
}

/// `PyException_GetContext`: new reference to `__context__`, null when unset.
///
/// # Safety
/// Exported-function contract; `exception` is an exception instance.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyException_GetContext(exception: *mut PyObject) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { get_chain(exception, Name::Context) }
}

/// `PyException_SetContext`: sets `__context__` (stolen; null → `None`).
///
/// # Safety
/// Exported-function contract; `exception` is an exception instance, `context` null or an
/// exception instance the caller owns.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyException_SetContext(exception: *mut PyObject, context: *mut PyObject) {
    // SAFETY: forwarded caller contract.
    unsafe { set_chain_stolen(exception, Name::Context, context) };
}

/// `PyException_GetArgs`: new reference to `exception.args`.
///
/// # Safety
/// Exported-function contract; `exception` is an exception instance.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyException_GetArgs(exception: *mut PyObject) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: a valid object (caller contract).
    let Ok(target) = (unsafe { mirror::value(rt, exception) }) else {
        return null_mut();
    };
    let key = rt.name(Name::Args);
    let args = attribute::getattr(rt, target, key);
    // SAFETY: after init.
    unsafe { mirror::ret(rt, args) }
}

/// `PyException_SetArgs`: replaces `exception.args` (borrowed).
///
/// # Safety
/// Exported-function contract; `exception` is an exception instance, `args` a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyException_SetArgs(exception: *mut PyObject, args: *mut PyObject) {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: valid objects (caller contract).
    let converted = unsafe { (mirror::value(rt, exception), mirror::value(rt, args)) };
    if let (Ok(target), Ok(args)) = converted {
        let key = rt.name(Name::Args);
        let pending = rt.take_exception();
        if attribute::setattr(rt, target, key, args).is_err() {
            rt.clear_exception();
        }
        if !pending.is_none() {
            let _ = rt.raise_value(pending);
        }
    }
}

/// `PyExceptionClass_Name`: the class's `tp_name`.
///
/// # Safety
/// `exception` is an exception class (a valid type object).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyExceptionClass_Name(exception: *mut PyObject) -> *const c_char {
    // SAFETY: a valid type object (caller contract).
    unsafe { (*exception.cast::<PyTypeObject>()).tp_name }
}

// ---------------------------------------------------------------------------------------------
// New exception classes.

/// CPython's `PyErr_NewException(WithDoc)`: `type(class_name, bases, dict)` where `name` is
/// `module.class_name`, `base` defaults to `Exception` (a tuple is used as the bases), `dict`
/// to a new dict which receives `__doc__` (when given) and `__module__` (unless present).
fn new_exception(
    rt: &mut Rt,
    name: &CStr,
    doc: Option<&CStr>,
    base: Value,
    namespace: Value,
) -> PyResult<Value> {
    let namespace = if namespace.is_none() {
        dict::new(rt)?
    } else {
        namespace
    };
    if let Some(doc) = doc {
        let Some(target) = as_dict(namespace) else {
            return Err(rt.raise(Exc::SystemError, NOT_A_DICT));
        };
        // SAFETY: a NUL-terminated string.
        let doc = unsafe { utf8_str(rt, doc.as_ptr()) }?;
        dict_set(rt, target, "__doc__", doc)?;
    }
    let full = name.to_bytes();
    let Some(dot) = full.iter().rposition(|&byte| byte == b'.') else {
        return Err(rt.raise(
            Exc::SystemError,
            "PyErr_NewException: name must be module.class",
        ));
    };
    let base = if base.is_none() {
        rt.ty(BuiltinType::Exception).value(rt)
    } else {
        base
    };
    let Some(target) = as_dict(namespace) else {
        return Err(rt.raise(Exc::SystemError, NOT_A_DICT));
    };
    if !dict_has(rt, target, "__module__")? {
        let module = crate::errors::decode_utf8(rt, &full[..dot], "strict")?;
        dict_set(rt, target, "__module__", module)?;
    }
    let bases = if Gc::<Tuple>::downcast(base).is_some() {
        base
    } else {
        tuple::from_slice(rt, &[base])?
    };
    let class_name = crate::errors::decode_utf8(rt, &full[dot + 1..], "strict")?;
    let metatype = rt.ty(BuiltinType::Type).value(rt);
    call::call(rt, metatype, &[class_name, bases, namespace], Value::NONE)
}

/// `PyErr_NewException`: a new exception class `name` (`"module.Class"`), new reference.
///
/// It derives from `base` (null → `Exception`; a class or tuple of classes) with namespace
/// `dict` (null → new); null with the error on failure.
///
/// # Safety
/// Exported-function contract; `name` is a NUL-terminated string, `base` and `dict` null or
/// valid objects.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_NewException(
    name: *const c_char,
    base: *mut PyObject,
    dict: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { PyErr_NewExceptionWithDoc(name, core::ptr::null(), base, dict) }
}

/// `PyErr_NewExceptionWithDoc`: [`PyErr_NewException`] with a docstring (`__doc__`, UTF-8;
/// null for none).
///
/// # Safety
/// As for [`PyErr_NewException`]; `doc` is null or a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyErr_NewExceptionWithDoc(
    name: *const c_char,
    doc: *const c_char,
    base: *mut PyObject,
    dict: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    if name.is_null() {
        let _ = rt.raise(
            Exc::SystemError,
            "PyErr_NewException: name must be module.class",
        );
        return null_mut();
    }
    // SAFETY: valid objects or null (caller contract).
    let converted = unsafe { (value_or_none(rt, base), value_or_none(rt, dict)) };
    let (Ok(base), Ok(namespace)) = converted else {
        return null_mut();
    };
    // SAFETY: NUL-terminated strings (caller contract).
    let (name, doc) = unsafe {
        (
            CStr::from_ptr(name),
            (!doc.is_null()).then(|| CStr::from_ptr(doc)),
        )
    };
    let result = new_exception(rt, name, doc, base, namespace);
    // SAFETY: after init.
    unsafe { mirror::ret(rt, result) }
}

// ---------------------------------------------------------------------------------------------
// UnicodeError accessors.

/// What `%T` prints for the type of `value`: `tp_name` for static types, `module.qualname`
/// for heap types (the module omitted for `builtins` and `__main__`).
fn type_name_t(rt: &mut Rt, value: Value) -> PyResult<String> {
    let ty: Gc<Type> = rt.type_of(value);
    if !ty.has_flags(TypeFlags::HEAP_TYPE) {
        return Ok(ty.display_name().to_string());
    }
    let class = ty.value(rt);
    let qualname = text_of(get_attr(rt, class, "__qualname__")?);
    let module = get_attr(rt, class, "__module__")?;
    match Gc::<Str>::downcast(module).map(|text| text.to_string()) {
        Some(module) if module != "builtins" && module != "__main__" => {
            Ok(format!("{module}.{qualname}"))
        }
        _ => Ok(qualname),
    }
}

/// The value of `op` when it is a `UnicodeError` instance; `TypeError("expecting a <expect>
/// object, got <type>")` otherwise.
///
/// # Safety
/// After init; `op` is null or a valid object.
unsafe fn unicode_error(rt: &mut Rt, op: *mut PyObject, expect: &str) -> PyResult<Value> {
    // SAFETY: forwarded caller contract.
    let value = unsafe { mirror::value(rt, op) }?;
    if !mro::is_subtype(rt.type_of(value), rt.ty(BuiltinType::UnicodeError)) {
        let shown = type_name_t(rt, value)?;
        return Err(rt.raise(
            Exc::TypeError,
            format!("expecting a {expect} object, got {shown}"),
        ));
    }
    Ok(value)
}

/// CPython's `as_unicode_error_attribute`: attribute `name` of a `UnicodeError`, which must be
/// set and a bytes (`as_bytes`) or str.
fn unicode_attribute(
    rt: &mut Rt,
    exception: Value,
    name: &'static str,
    as_bytes: bool,
) -> PyResult<Value> {
    let value = get_attr(rt, exception, name)?;
    if value.is_none() {
        return Err(rt.raise(
            Exc::TypeError,
            format!("UnicodeError '{name}' attribute is not set"),
        ));
    }
    let matches = if as_bytes {
        Gc::<Bytes>::downcast(value).is_some()
    } else {
        Gc::<Str>::downcast(value).is_some()
    };
    if !matches {
        let kind = if as_bytes { "bytes" } else { "string" };
        return Err(rt.raise(
            Exc::TypeError,
            format!("UnicodeError '{name}' attribute must be a {kind}"),
        ));
    }
    Ok(value)
}

/// The length of a `UnicodeError`'s `object` (bytes for decode errors, str otherwise).
fn object_length(rt: &mut Rt, exception: Value, as_bytes: bool) -> PyResult<Py_ssize_t> {
    let object = unicode_attribute(rt, exception, "object", as_bytes)?;
    let length = if let Some(data) = Gc::<Bytes>::downcast(object) {
        bytes::as_bytes(&data).len()
    } else if let Some(text) = Gc::<Str>::downcast(object) {
        objects::string::len(text)
    } else {
        0
    };
    Ok(Py_ssize_t::try_from(length).unwrap_or(Py_ssize_t::MAX))
}

/// `start` or `end` of a `UnicodeError`, clamped to its object as CPython 3.15 does.
///
/// # Safety
/// After init; `op` is null or a valid object; `out` is valid for writes.
unsafe fn get_bound(
    op: *mut PyObject,
    out: *mut Py_ssize_t,
    expect: &str,
    as_bytes: bool,
    end: bool,
) -> c_int {
    // SAFETY: exported-function contract of the callers.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded caller contract.
    let result = unsafe { bound_value(rt, op, expect, as_bytes, end) };
    match result {
        Ok(value) => {
            // SAFETY: valid output pointer (caller contract).
            unsafe { *out = value };
            0
        }
        Err(_) => -1,
    }
}

/// The clamped `start` or `end` of the `UnicodeError` `op`.
///
/// # Safety
/// After init; `op` is null or a valid object.
unsafe fn bound_value(
    rt: &mut Rt,
    op: *mut PyObject,
    expect: &str,
    as_bytes: bool,
    end: bool,
) -> PyResult<Py_ssize_t> {
    // SAFETY: forwarded caller contract.
    let exception = unsafe { unicode_error(rt, op, expect) }?;
    let size = object_length(rt, exception, as_bytes)?;
    let raw = get_attr(rt, exception, if end { "end" } else { "start" })?;
    let raw = ssize_of(rt, raw)?;
    Ok(if end {
        raw.max(1).min(size)
    } else if raw < 0 {
        0
    } else if raw >= size {
        (size - 1).max(0)
    } else {
        raw
    })
}

/// Stores `start` or `end` of a `UnicodeError` unchecked (CPython stores the raw value).
///
/// # Safety
/// After init; `op` is null or a valid object.
unsafe fn set_bound(op: *mut PyObject, value: Py_ssize_t, expect: &str, end: bool) -> c_int {
    // SAFETY: exported-function contract of the callers.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded caller contract.
    let result = unsafe { unicode_error(rt, op, expect) }.and_then(|exception| {
        let number = objects::int::from_i64(rt, i64::try_from(value).unwrap_or(i64::MAX))?;
        set_attr(rt, exception, if end { "end" } else { "start" }, number)
    });
    mirror::ret_int(result)
}

/// A str attribute (`encoding`, `reason`) or the `object` of a `UnicodeError`, new reference.
///
/// # Safety
/// After init; `op` is null or a valid object.
unsafe fn get_attribute(
    op: *mut PyObject,
    expect: &str,
    name: &'static str,
    as_bytes: bool,
) -> *mut PyObject {
    // SAFETY: exported-function contract of the callers.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded caller contract.
    let result = unsafe { unicode_error(rt, op, expect) }
        .and_then(|exception| unicode_attribute(rt, exception, name, as_bytes));
    // SAFETY: after init.
    unsafe { mirror::ret(rt, result) }
}

/// Sets `reason` of a `UnicodeError` from UTF-8 text.
///
/// # Safety
/// After init; `op` is null or a valid object; `reason` null or a NUL-terminated string.
unsafe fn set_reason(op: *mut PyObject, reason: *const c_char, expect: &str) -> c_int {
    // SAFETY: exported-function contract of the callers.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded caller contract.
    let result = unsafe { unicode_error(rt, op, expect) }.and_then(|exception| {
        // SAFETY: forwarded caller contract.
        let text = unsafe { utf8_str(rt, reason) }?;
        set_attr(rt, exception, "reason", text)
    });
    mirror::ret_int(result)
}

/// `PyUnicodeDecodeError_Create`: `UnicodeDecodeError(encoding, object[:length], start, end,
/// reason)`, new reference.
///
/// # Safety
/// Exported-function contract; `encoding`/`reason` are NUL-terminated UTF-8 strings, `object`
/// points to `length` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicodeDecodeError_Create(
    encoding: *const c_char,
    object: *const c_char,
    length: Py_ssize_t,
    start: Py_ssize_t,
    end: Py_ssize_t,
    reason: *const c_char,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: forwarded caller contract.
    let result = unsafe { decode_error(rt, encoding, object, length, start, end, reason) };
    // SAFETY: after init.
    unsafe { mirror::ret(rt, result) }
}

/// The body of [`PyUnicodeDecodeError_Create`].
///
/// # Safety
/// As for [`PyUnicodeDecodeError_Create`].
unsafe fn decode_error(
    rt: &mut Rt,
    encoding: *const c_char,
    object: *const c_char,
    length: Py_ssize_t,
    start: Py_ssize_t,
    end: Py_ssize_t,
    reason: *const c_char,
) -> PyResult<Value> {
    let Ok(length) = usize::try_from(length) else {
        return Err(rt.raise(
            Exc::SystemError,
            "Negative size passed to PyBytes_FromStringAndSize",
        ));
    };
    let data: &[u8] = if length == 0 || object.is_null() {
        &[]
    } else {
        // SAFETY: `length` readable bytes (caller contract).
        unsafe { core::slice::from_raw_parts(object.cast::<u8>(), length) }
    };
    // SAFETY: NUL-terminated strings (caller contract).
    let encoding = unsafe { utf8_str(rt, encoding) }?;
    let object = bytes::from_bytes(rt, data)?;
    let start = objects::int::from_i64(rt, i64::try_from(start).unwrap_or(i64::MAX))?;
    let end = objects::int::from_i64(rt, i64::try_from(end).unwrap_or(i64::MAX))?;
    // SAFETY: as above.
    let reason = unsafe { utf8_str(rt, reason) }?;
    let class = rt.ty(BuiltinType::UnicodeDecodeError).value(rt);
    call::call(
        rt,
        class,
        &[encoding, object, start, end, reason],
        Value::NONE,
    )
}

/// `PyUnicodeEncodeError_GetEncoding`: new reference to the `encoding` str.
///
/// # Safety
/// Exported-function contract (interpreter thread, after init); `exception` is null or a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicodeEncodeError_GetEncoding(
    exception: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { get_attribute(exception, "UnicodeEncodeError", "encoding", false) }
}

/// `PyUnicodeEncodeError_GetObject`: new reference to the `object` str.
///
/// # Safety
/// Exported-function contract (interpreter thread, after init); `exception` is null or a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicodeEncodeError_GetObject(exception: *mut PyObject) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { get_attribute(exception, "UnicodeEncodeError", "object", false) }
}

/// `PyUnicodeEncodeError_GetStart`: writes `start` clamped to `0..len(object)` to `out`; 0, or -1 with the error.
///
/// # Safety
/// Exported-function contract (interpreter thread, after init); `exception` is null or a valid object. `out` is valid for writes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicodeEncodeError_GetStart(
    exception: *mut PyObject,
    out: *mut Py_ssize_t,
) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { get_bound(exception, out, "UnicodeEncodeError", false, false) }
}

/// `PyUnicodeEncodeError_SetStart`: stores `start` unchecked; 0, or -1 with the error.
///
/// # Safety
/// Exported-function contract (interpreter thread, after init); `exception` is null or a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicodeEncodeError_SetStart(
    exception: *mut PyObject,
    value: Py_ssize_t,
) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { set_bound(exception, value, "UnicodeEncodeError", false) }
}

/// `PyUnicodeEncodeError_GetEnd`: writes `end` clamped to `1..=len(object)` to `out`; 0, or -1 with the error.
///
/// # Safety
/// Exported-function contract (interpreter thread, after init); `exception` is null or a valid object. `out` is valid for writes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicodeEncodeError_GetEnd(
    exception: *mut PyObject,
    out: *mut Py_ssize_t,
) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { get_bound(exception, out, "UnicodeEncodeError", false, true) }
}

/// `PyUnicodeEncodeError_SetEnd`: stores `end` unchecked; 0, or -1 with the error.
///
/// # Safety
/// Exported-function contract (interpreter thread, after init); `exception` is null or a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicodeEncodeError_SetEnd(
    exception: *mut PyObject,
    value: Py_ssize_t,
) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { set_bound(exception, value, "UnicodeEncodeError", true) }
}

/// `PyUnicodeEncodeError_GetReason`: new reference to the `reason` str.
///
/// # Safety
/// Exported-function contract (interpreter thread, after init); `exception` is null or a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicodeEncodeError_GetReason(exception: *mut PyObject) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { get_attribute(exception, "UnicodeEncodeError", "reason", false) }
}

/// `PyUnicodeEncodeError_SetReason`: sets `reason` from UTF-8 text; 0, or -1 with the error.
///
/// # Safety
/// Exported-function contract (interpreter thread, after init); `exception` is null or a valid object. `reason` is null or a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicodeEncodeError_SetReason(
    exception: *mut PyObject,
    reason: *const c_char,
) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { set_reason(exception, reason, "UnicodeEncodeError") }
}

/// `PyUnicodeDecodeError_GetEncoding`: new reference to the `encoding` str.
///
/// # Safety
/// Exported-function contract (interpreter thread, after init); `exception` is null or a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicodeDecodeError_GetEncoding(
    exception: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { get_attribute(exception, "UnicodeDecodeError", "encoding", false) }
}

/// `PyUnicodeDecodeError_GetObject`: new reference to the `object` bytes.
///
/// # Safety
/// Exported-function contract (interpreter thread, after init); `exception` is null or a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicodeDecodeError_GetObject(exception: *mut PyObject) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { get_attribute(exception, "UnicodeDecodeError", "object", true) }
}

/// `PyUnicodeDecodeError_GetStart`: writes `start` clamped to `0..len(object)` to `out`; 0, or -1 with the error.
///
/// # Safety
/// Exported-function contract (interpreter thread, after init); `exception` is null or a valid object. `out` is valid for writes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicodeDecodeError_GetStart(
    exception: *mut PyObject,
    out: *mut Py_ssize_t,
) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { get_bound(exception, out, "UnicodeDecodeError", true, false) }
}

/// `PyUnicodeDecodeError_SetStart`: stores `start` unchecked; 0, or -1 with the error.
///
/// # Safety
/// Exported-function contract (interpreter thread, after init); `exception` is null or a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicodeDecodeError_SetStart(
    exception: *mut PyObject,
    value: Py_ssize_t,
) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { set_bound(exception, value, "UnicodeDecodeError", false) }
}

/// `PyUnicodeDecodeError_GetEnd`: writes `end` clamped to `1..=len(object)` to `out`; 0, or -1 with the error.
///
/// # Safety
/// Exported-function contract (interpreter thread, after init); `exception` is null or a valid object. `out` is valid for writes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicodeDecodeError_GetEnd(
    exception: *mut PyObject,
    out: *mut Py_ssize_t,
) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { get_bound(exception, out, "UnicodeDecodeError", true, true) }
}

/// `PyUnicodeDecodeError_SetEnd`: stores `end` unchecked; 0, or -1 with the error.
///
/// # Safety
/// Exported-function contract (interpreter thread, after init); `exception` is null or a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicodeDecodeError_SetEnd(
    exception: *mut PyObject,
    value: Py_ssize_t,
) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { set_bound(exception, value, "UnicodeDecodeError", true) }
}

/// `PyUnicodeDecodeError_GetReason`: new reference to the `reason` str.
///
/// # Safety
/// Exported-function contract (interpreter thread, after init); `exception` is null or a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicodeDecodeError_GetReason(exception: *mut PyObject) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { get_attribute(exception, "UnicodeDecodeError", "reason", false) }
}

/// `PyUnicodeDecodeError_SetReason`: sets `reason` from UTF-8 text; 0, or -1 with the error.
///
/// # Safety
/// Exported-function contract (interpreter thread, after init); `exception` is null or a valid object. `reason` is null or a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicodeDecodeError_SetReason(
    exception: *mut PyObject,
    reason: *const c_char,
) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { set_reason(exception, reason, "UnicodeDecodeError") }
}

/// `PyUnicodeTranslateError_GetObject`: new reference to the `object` str.
///
/// # Safety
/// Exported-function contract (interpreter thread, after init); `exception` is null or a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicodeTranslateError_GetObject(
    exception: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { get_attribute(exception, "UnicodeTranslateError", "object", false) }
}

/// `PyUnicodeTranslateError_GetStart`: writes `start` clamped to `0..len(object)` to `out`; 0, or -1 with the error.
///
/// # Safety
/// Exported-function contract (interpreter thread, after init); `exception` is null or a valid object. `out` is valid for writes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicodeTranslateError_GetStart(
    exception: *mut PyObject,
    out: *mut Py_ssize_t,
) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { get_bound(exception, out, "UnicodeTranslateError", false, false) }
}

/// `PyUnicodeTranslateError_SetStart`: stores `start` unchecked; 0, or -1 with the error.
///
/// # Safety
/// Exported-function contract (interpreter thread, after init); `exception` is null or a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicodeTranslateError_SetStart(
    exception: *mut PyObject,
    value: Py_ssize_t,
) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { set_bound(exception, value, "UnicodeTranslateError", false) }
}

/// `PyUnicodeTranslateError_GetEnd`: writes `end` clamped to `1..=len(object)` to `out`; 0, or -1 with the error.
///
/// # Safety
/// Exported-function contract (interpreter thread, after init); `exception` is null or a valid object. `out` is valid for writes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicodeTranslateError_GetEnd(
    exception: *mut PyObject,
    out: *mut Py_ssize_t,
) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { get_bound(exception, out, "UnicodeTranslateError", false, true) }
}

/// `PyUnicodeTranslateError_SetEnd`: stores `end` unchecked; 0, or -1 with the error.
///
/// # Safety
/// Exported-function contract (interpreter thread, after init); `exception` is null or a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicodeTranslateError_SetEnd(
    exception: *mut PyObject,
    value: Py_ssize_t,
) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { set_bound(exception, value, "UnicodeTranslateError", true) }
}

/// `PyUnicodeTranslateError_GetReason`: new reference to the `reason` str.
///
/// # Safety
/// Exported-function contract (interpreter thread, after init); `exception` is null or a valid object.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicodeTranslateError_GetReason(
    exception: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: forwarded caller contract.
    unsafe { get_attribute(exception, "UnicodeTranslateError", "reason", false) }
}

/// `PyUnicodeTranslateError_SetReason`: sets `reason` from UTF-8 text; 0, or -1 with the error.
///
/// # Safety
/// Exported-function contract (interpreter thread, after init); `exception` is null or a valid object. `reason` is null or a NUL-terminated string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnicodeTranslateError_SetReason(
    exception: *mut PyObject,
    reason: *const c_char,
) -> c_int {
    // SAFETY: forwarded caller contract.
    unsafe { set_reason(exception, reason, "UnicodeTranslateError") }
}

// ---------------------------------------------------------------------------------------------
// except* support.

/// `PyUnstable_Exc_PrepReraiseStar`: what an `except*` statement re-raises (new reference).
///
/// That is `None` when nothing, the single new exception, or a group combining new
/// exceptions with the parts of `orig` that were re-raised. `orig` must be a raised exception
/// instance and `excs` a list of exception instances or `None`.
///
/// # Safety
/// Exported-function contract (interpreter thread, after init); both are null or valid
/// objects.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyUnstable_Exc_PrepReraiseStar(
    orig: *mut PyObject,
    excs: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let vm = unsafe { crate::vm() };
    // SAFETY: valid objects or null (caller contract).
    let converted = unsafe {
        (
            value_or_none(&mut vm.rt, orig),
            value_or_none(&mut vm.rt, excs),
        )
    };
    let (Ok(original), Ok(raised)) = converted else {
        return null_mut();
    };
    let result = prep_reraise_star(vm, original, raised);
    // SAFETY: after init.
    unsafe { mirror::ret(&mut vm.rt, result) }
}

/// The checks of CPython's public `PyUnstable_Exc_PrepReraiseStar`, then the interpreter's
/// `except*` recombination.
fn prep_reraise_star(vm: &mut vm::VmThread, original: Value, raised: Value) -> PyResult<Value> {
    let rt = &mut vm.rt;
    if original.is_none() || !is_exception_instance(rt, original) {
        return Err(rt.raise(Exc::TypeError, "orig must be an exception instance"));
    }
    let Some(items) = Gc::<List>::downcast(raised) else {
        return Err(rt.raise(Exc::TypeError, "excs must be a list of exception instances"));
    };
    let mut index = 0;
    while let Some(item) = list::item_at(items, index) {
        if !item.is_none() && !is_exception_instance(rt, item) {
            return Err(rt.raise(
                Exc::TypeError,
                format!("item {index} of excs is not an exception"),
            ));
        }
        index += 1;
    }
    if traceback_of(original).is_none() {
        return Err(rt.raise(Exc::ValueError, "orig must be a raised exception"));
    }
    let raised = if Gc::<List>::exact(raised).is_some() {
        raised
    } else {
        let copy = list::from_slice(rt, &[])?;
        let target = Gc::<List>::exact(copy)
            .ok_or_else(|| rt.raise(Exc::SystemError, "list copy failed"))?;
        let mut index = 0;
        while let Some(item) = list::item_at(items, index) {
            list::append(rt, target, item)?;
            index += 1;
        }
        copy
    };
    vm::exc::merge_group(vm, original, raised)
}
