//! The number API (W10): int conversions and their CPython messages, native bytes, digit
//! export and import, float mirrors and packing, the `PyOS` double conversions, complex
//! arithmetic and the `PyNumber` protocol. Expected values come from CPython 3.15.2 (see
//! `capi/tests/t_numbers.c`, which checks the same functions byte for byte through the
//! harness).

use core::ffi::{CStr, c_char, c_void};
use core::ptr::{self, null_mut};
use std::sync::Mutex;

use abi::Value;
use capi::complex::{_Py_c_abs, _Py_c_pow, _Py_c_quot};
use capi::ffi::{Py_complex, PyFloatObject, PyObject};
use capi::float::{
    PyFloat_AsDouble, PyFloat_FromDouble, PyFloat_Pack2, PyFloat_Pack4, PyFloat_Unpack2,
    PyOS_double_to_string, PyOS_string_to_double,
};
use capi::long::{
    _PyX2_LongCompactValue, _PyX2_LongIsCompact, PyLong_AsInt32, PyLong_AsLong,
    PyLong_AsLongAndOverflow, PyLong_AsNativeBytes, PyLong_AsUnsignedLong,
    PyLong_AsUnsignedLongMask, PyLong_Export, PyLong_FreeExport, PyLong_FromLong,
    PyLong_FromNativeBytes, PyLong_FromString, PyLong_FromUnsignedLongLong, PyLongExport,
    PyLongWriter_Create, PyLongWriter_Finish, PyOS_strtol,
};
use capi::number::{
    PyIndex_Check, PyNumber_Add, PyNumber_AsSsize_t, PyNumber_Check, PyNumber_Power,
    PyNumber_ToBase,
};
use capi::{mirror, refcnt};
use objects::string::{self, Str};
use objects::{Gc, Rt, int};
use vm::{Interpreter, VmConfig};

/// One C API interpreter per process: tests take turns.
static SERIAL: Mutex<()> = Mutex::new(());

fn interpreter(gc_stress: bool) -> Box<Interpreter> {
    let mut interp = Interpreter::new(VmConfig {
        hash_seed: Some(0),
        native_stack_bytes: 1 << 20,
        stack_bytes: 1 << 20,
        gc_stress,
        ..VmConfig::default()
    })
    .expect("interpreter starts");
    capi::init(interp.main_context_mut()).expect("the C API binds");
    interp
}

/// The pending exception's `str()`, cleared.
fn take_message(rt: &mut Rt) -> String {
    let exc = rt.take_exception();
    assert!(!exc.is_none(), "an exception is pending");
    let text = objects::repr::to_str(rt, exc).expect("str of the exception");
    Gc::<Str>::downcast(text).expect("a str").to_string()
}

/// The x2 value of a new reference, which is released.
///
/// # Safety
/// C API bound on this thread.
unsafe fn steal(rt: &mut Rt, op: *mut PyObject) -> Value {
    // SAFETY: caller contract.
    unsafe { mirror::steal(rt, op) }.expect("a value")
}

fn big(rt: &mut Rt, text: &str) -> Value {
    int::from_str_radix(rt, text, 10).expect("int")
}

#[test]
fn long_conversions_follow_cpython() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut interp = interpreter(false);
    let vm = interp.main_context_mut();
    let rt = &mut vm.rt;
    // SAFETY: the C API is bound to this interpreter on this thread.
    unsafe {
        let op = PyLong_FromLong(i64::MIN);
        assert_eq!(PyLong_AsLong(op), i64::MIN);
        refcnt::decref(op);
        let huge = big(rt, "9223372036854775808");
        let op = mirror::new_ref(rt, huge);
        assert_eq!(PyLong_AsLong(op), -1);
        assert_eq!(
            take_message(rt),
            "Python int too large to convert to C long"
        );
        let mut overflow = 0;
        assert_eq!(PyLong_AsLongAndOverflow(op, &raw mut overflow), -1);
        assert_eq!(overflow, 1);
        assert!(!rt.is_pending());
        assert_eq!(PyLong_AsUnsignedLong(op), 1 << 63);
        assert_eq!(PyLong_AsUnsignedLongMask(op), 1 << 63);
        let mut out = 7_i32;
        assert_eq!(PyLong_AsInt32(op, &raw mut out), -1);
        assert_eq!(
            take_message(rt),
            "Python int too large to convert to C int32_t"
        );
        refcnt::decref(op);
        let minus = mirror::new_ref(rt, Value::int(-1).expect("small"));
        assert_eq!(PyLong_AsUnsignedLong(minus), u64::MAX);
        assert_eq!(
            take_message(rt),
            "can't convert negative value to unsigned int"
        );
        assert_eq!(PyLong_AsUnsignedLongMask(minus), u64::MAX);
        assert!(!rt.is_pending());
        let float = PyFloat_FromDouble(1.5);
        assert_eq!(PyLong_AsLong(float), -1);
        assert_eq!(
            take_message(rt),
            "'float' object cannot be interpreted as an integer"
        );
        assert_eq!(PyLong_AsLong(null_mut()), -1);
        assert_eq!(
            take_message(rt),
            "Objects/longobject.c:604: bad argument to internal function"
        );
        refcnt::decref(float);
        let max = PyLong_FromUnsignedLongLong(u64::MAX);
        assert_eq!(int::decimal_text(steal(rt, max)), "18446744073709551615");
        for (value, compact) in [
            (0, true),
            (1_073_741_823, true),
            (-1_073_741_823, true),
            (1_073_741_824, false),
        ] {
            let op = PyLong_FromLong(value);
            assert_eq!(_PyX2_LongIsCompact(op) != 0, compact, "{value}");
            if compact {
                assert_eq!(_PyX2_LongCompactValue(op), value as isize);
            }
            refcnt::decref(op);
        }
    }
}

#[test]
fn native_bytes_and_digit_export_round_trip() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut interp = interpreter(false);
    let vm = interp.main_context_mut();
    let rt = &mut vm.rt;
    // SAFETY: the C API is bound to this interpreter on this thread.
    unsafe {
        let op = PyLong_FromLong(255);
        let mut buffer = [0xcc_u8; 2];
        // CPython: compact values report 8 without a buffer; 255 needs 2 signed bytes.
        assert_eq!(PyLong_AsNativeBytes(op, null_mut(), 0, -1), 8);
        assert_eq!(
            PyLong_AsNativeBytes(op, buffer.as_mut_ptr().cast(), 1, 0),
            2
        );
        assert_eq!(buffer[0], 0xff);
        assert_eq!(
            PyLong_AsNativeBytes(op, buffer.as_mut_ptr().cast(), 1, -1),
            1
        );
        assert_eq!(
            PyLong_AsNativeBytes(op, buffer.as_mut_ptr().cast(), 2, 0),
            2
        );
        assert_eq!(buffer, [0x00, 0xff]);
        refcnt::decref(op);
        let bytes = [0x80_u8, 0x00];
        let back = PyLong_FromNativeBytes(bytes.as_ptr().cast(), 2, 0);
        assert_eq!(int::decimal_text(steal(rt, back)), "-32768");

        let value = big(rt, "-1267650600228229401496703205376"); // -2**100
        let op = mirror::new_ref(rt, value);
        let mut export = PyLongExport {
            value: 0,
            negative: 0,
            ndigits: 0,
            digits: ptr::null(),
            reserved: 0,
        };
        assert_eq!(PyLong_Export(op, &raw mut export), 0);
        assert_eq!(export.negative, 1);
        let digits =
            core::slice::from_raw_parts(export.digits.cast::<u32>(), export.ndigits as usize);
        assert_eq!(digits, [0, 0, 0, 1024]);
        let copy = digits.to_vec();
        PyLong_FreeExport(&raw mut export);
        refcnt::decref(op);
        let mut slot: *mut c_void = null_mut();
        let writer = PyLongWriter_Create(1, copy.len() as isize, &raw mut slot);
        ptr::copy_nonoverlapping(copy.as_ptr(), slot.cast::<u32>(), copy.len());
        let rebuilt = steal(rt, PyLongWriter_Finish(writer));
        assert_eq!(int::decimal_text(rebuilt), int::decimal_text(value));
        let none = PyLongWriter_Create(0, 0, &raw mut slot);
        assert!(none.is_null());
        assert_eq!(take_message(rt), "ndigits must be positive");
    }
}

#[test]
fn c_primary_long_rejects_digits_outside_requested_extent() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut interp = interpreter(false);
    let vm = interp.main_context_mut();
    let rt = &mut vm.rt;
    // SAFETY: the C API is bound, the raw allocation holds one initialized digit and the tag.
    unsafe {
        let exemplar = PyLong_FromLong(0);
        let tp = (*exemplar).ob_type;
        let raw = capi::mem::PyObject_Calloc(1, 28).cast::<PyObject>();
        assert!(!raw.is_null());
        let op = capi::alloc::PyObject_Init(raw, tp);
        assert_eq!(op, raw);
        // The size-class block is physically rounded, so checking only the class would
        // mistakenly accept this tag's second digit in the allocator's padding.
        op.cast::<u8>().add(16).cast::<usize>().write(2 << 3);
        op.cast::<u8>().add(24).cast::<u32>().write(17);
        assert!(mirror::value(rt, op).is_err());
        assert_eq!(take_message(rt), "invalid C int payload");
        refcnt::decref(op);
        refcnt::decref(exemplar);
    }
}

#[test]
fn strings_parse_like_cpython() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut interp = interpreter(false);
    let vm = interp.main_context_mut();
    let rt = &mut vm.rt;
    // SAFETY: the C API is bound to this interpreter on this thread.
    unsafe {
        let text = c"  -0x1f  ";
        let mut end: *mut c_char = null_mut();
        let op = PyLong_FromString(text.as_ptr(), &raw mut end, 0);
        assert_eq!(steal(rt, op).as_int(), -31);
        assert_eq!(end.offset_from(text.as_ptr()), 9);
        assert!(PyLong_FromString(c"12abc".as_ptr(), null_mut(), 10).is_null());
        assert_eq!(
            take_message(rt),
            "invalid literal for int() with base 10: '12abc'"
        );
        assert!(PyLong_FromString(c"10".as_ptr(), null_mut(), 1).is_null());
        assert_eq!(take_message(rt), "int() arg 2 must be >= 2 and <= 36");
        assert_eq!(PyOS_strtol(c"  12".as_ptr(), &raw mut end, 10), 12);

        let mut end: *mut c_char = null_mut();
        let value = PyOS_string_to_double(c"1.5abc".as_ptr(), &raw mut end, null_mut());
        assert_eq!(value, 1.5);
        assert_eq!(end.offset_from(c"1.5abc".as_ptr()), 3);
        assert_eq!(
            PyOS_string_to_double(c"  1.5".as_ptr(), null_mut(), null_mut()),
            -1.0
        );
        assert_eq!(
            take_message(rt),
            "could not convert string to float: '  1.5'"
        );
        for (value, code, precision, flags, expected) in [
            (1.0, b'r', 0, 0, "1"),
            (1.0, b'r', 0, 2, "1.0"),
            (1e16, b'r', 0, 0, "1e+16"),
            (-0.0, b'g', 5, 8, "0"),
            (123.456, b'e', 3, 1, "+1.235e+02"),
            (f64::INFINITY, b'F', 2, 0, "INF"),
        ] {
            let mut kind = -1;
            let text =
                PyOS_double_to_string(value, code as c_char, precision, flags, &raw mut kind);
            assert_eq!(CStr::from_ptr(text).to_str().expect("ascii"), expected);
            libc::free(text.cast());
        }
        assert!(PyOS_double_to_string(1.0, b'r' as c_char, 3, 0, null_mut()).is_null());
        assert_eq!(
            take_message(rt),
            "Python/pystrtod.c:1292: bad argument to internal function"
        );
    }
}

#[test]
fn float_mirrors_and_packing() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut interp = interpreter(false);
    let vm = interp.main_context_mut();
    let rt = &mut vm.rt;
    // SAFETY: the C API is bound to this interpreter on this thread.
    unsafe {
        let op = PyFloat_FromDouble(2.5);
        assert_eq!((*op.cast::<PyFloatObject>()).ob_fval, 2.5);
        assert_eq!(PyFloat_AsDouble(op), 2.5);
        refcnt::decref(op);
        assert_eq!(PyFloat_AsDouble(null_mut()), -1.0);
        assert_eq!(take_message(rt), "bad argument type for built-in operation");
        let mut half = [0 as c_char; 2];
        assert_eq!(PyFloat_Pack2(65504.0, half.as_mut_ptr(), 0), 0);
        assert_eq!(PyFloat_Unpack2(half.as_ptr(), 0), 65504.0);
        assert_eq!(PyFloat_Pack2(65520.0, half.as_mut_ptr(), 0), -1);
        assert_eq!(take_message(rt), "float too large to pack with e format");
        let mut single = [0 as c_char; 4];
        assert_eq!(PyFloat_Pack4(1e300, single.as_mut_ptr(), 1), -1);
        assert_eq!(take_message(rt), "float too large to pack with f format");
        let text = string::from_str(rt, "x").expect("str");
        let op = mirror::new_ref(rt, text);
        assert_eq!(PyFloat_AsDouble(op), -1.0);
        assert_eq!(take_message(rt), "must be real number, not str");
        refcnt::decref(op);
    }
}

#[test]
fn complex_arithmetic_sets_errno() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let _vm = interpreter(false);
    let zero = || Py_complex {
        real: 0.0,
        imag: 0.0,
    };
    let quotient = _Py_c_quot(
        Py_complex {
            real: 1.0,
            imag: 2.0,
        },
        zero(),
    );
    assert_eq!((quotient.real, quotient.imag), (0.0, 0.0));
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::EDOM)
    );
    let power = _Py_c_pow(
        zero(),
        Py_complex {
            real: -1.0,
            imag: 0.0,
        },
    );
    assert_eq!((power.real, power.imag), (0.0, 0.0));
    assert_eq!(
        _Py_c_abs(Py_complex {
            real: 3.0,
            imag: 4.0
        }),
        5.0
    );
    assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(0));
}

#[test]
fn number_protocol_dispatches() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut interp = interpreter(true);
    let vm = interp.main_context_mut();
    let rt = &mut vm.rt;
    // SAFETY: the C API is bound to this interpreter on this thread.
    unsafe {
        let seven = PyLong_FromLong(7);
        let two = PyLong_FromLong(2);
        assert_eq!(steal(rt, PyNumber_Add(seven, two)).as_int(), 9);
        let modulus = PyLong_FromLong(5);
        assert_eq!(steal(rt, PyNumber_Power(two, seven, modulus)).as_int(), 3);
        let text = steal(rt, PyNumber_ToBase(seven, 16));
        assert_eq!(Gc::<Str>::downcast(text).expect("str").to_string(), "0x7");
        assert!(PyNumber_ToBase(seven, 3).is_null());
        assert_eq!(
            take_message(rt),
            "PyNumber_ToBase: base must be 2, 8, 10 or 16"
        );
        let none = mirror::new_ref(rt, Value::NONE);
        assert!(PyNumber_Add(seven, none).is_null());
        assert_eq!(
            take_message(rt),
            "unsupported operand type(s) for +: 'int' and 'NoneType'"
        );
        assert_eq!(PyNumber_Check(seven), 1);
        assert_eq!(PyNumber_Check(none), 0);
        assert_eq!(PyIndex_Check(seven), 1);
        let huge = big(rt, "1180591620717411303424");
        let huge = mirror::new_ref(rt, huge);
        assert_eq!(PyNumber_AsSsize_t(huge, null_mut()), isize::MAX);
        for op in [seven, two, modulus, none, huge] {
            refcnt::decref(op);
        }
    }
}
