//! Argument parsing, value building and C-string formatting (W8): `PyArg_*`, `Py_BuildValue`,
//! the format calls, `PyUnicode_FromFormat`, `PyBytes_FromFormat` and `PyOS_snprintf`.
//! Expected values and messages come from CPython 3.15.2 (`capi/tests/w8_getargs.c` and
//! `capi/tests/w8_format.c` check the full matrix byte for byte through the harness).

use core::ffi::{c_char, c_int, c_long, c_void};
use core::ptr::null_mut;
use std::sync::Mutex;

use abi::Value;
use capi::buildvalue::{
    Py_BuildValue, PyObject_CallFunction, PyObject_CallFunctionObjArgs, PyObject_CallMethod,
    PyTuple_Pack,
};
use capi::ffi::PyObject;
use capi::format::{PyBytes_FromFormat, PyOS_snprintf, PyUnicode_FromFormat};
use capi::getargs::{
    _PyArg_CheckPositional, PyArg_ParseTuple, PyArg_ParseTupleAndKeywords, PyArg_UnpackTuple,
};
use capi::{mirror, refcnt};
use objects::string::{self, Str};
use objects::{Gc, Rt, bytes, dict, repr, tuple};
use vm::{Interpreter, VmConfig};

/// One C API interpreter per process: tests take turns.
static SERIAL: Mutex<()> = Mutex::new(());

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

/// `repr()` of a new reference, which is released.
///
/// # Safety
/// C API bound on this thread; `op` is a new reference.
unsafe fn repr_of(rt: &mut Rt, op: *mut PyObject) -> String {
    assert!(!op.is_null(), "unexpected error: {}", take_message(rt));
    // SAFETY: caller contract.
    let value = unsafe { mirror::steal(rt, op) }.expect("a value");
    let text = repr::repr(rt, value).expect("repr");
    Gc::<Str>::downcast(text).expect("a str").to_string()
}

/// `"<type>: <message>"` of the pending exception, cleared.
fn take_message(rt: &mut Rt) -> String {
    let exc = rt.take_exception();
    assert!(!exc.is_none(), "an exception is pending");
    let name = rt.type_name(exc).to_string();
    let text = repr::to_str(rt, exc).expect("str of the exception");
    format!("{name}: {}", *Gc::<Str>::downcast(text).expect("a str"))
}

/// A new C reference to a tuple of the given values.
///
/// # Safety
/// C API bound on this thread.
unsafe fn args(rt: &mut Rt, items: &[Value]) -> *mut PyObject {
    let value = tuple::from_slice(rt, items).expect("tuple");
    // SAFETY: caller contract.
    unsafe { mirror::new_ref(rt, value) }
}

fn text(rt: &mut Rt, value: &str) -> Value {
    string::from_str(rt, value).expect("str")
}

#[test]
fn build_value_covers_scalars_containers_and_errors() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    let rt = &mut vm.rt;
    // SAFETY: the C API is bound to this interpreter on this thread.
    unsafe {
        let built = Py_BuildValue(c"".as_ptr());
        assert_eq!(repr_of(rt, built), "None");
        let built = Py_BuildValue(c"i".as_ptr(), 5 as c_int);
        assert_eq!(repr_of(rt, built), "5");
        let built = Py_BuildValue(c"(i)".as_ptr(), 5 as c_int);
        assert_eq!(repr_of(rt, built), "(5,)");
        let built = Py_BuildValue(c"ii".as_ptr(), 1 as c_int, 2 as c_int);
        assert_eq!(repr_of(rt, built), "(1, 2)");
        let built = Py_BuildValue(
            c"{s:i,s:[d,s#],s:(zy#)}".as_ptr(),
            c"a".as_ptr(),
            -7 as c_int,
            c"b".as_ptr(),
            0.25_f64,
            c"xyz".as_ptr(),
            2 as c_long,
            c"c".as_ptr(),
            core::ptr::null::<c_char>(),
            c"q".as_ptr(),
            1 as c_long,
        );
        assert_eq!(
            repr_of(rt, built),
            "{'a': -7, 'b': [0.25, 'xy'], 'c': (None, b'q')}"
        );
        let built = Py_BuildValue(
            c"(kKLC)".as_ptr(),
            u64::MAX,
            u64::MAX,
            i64::MIN,
            0x263a as c_int,
        );
        assert_eq!(
            repr_of(rt, built),
            "(18446744073709551615, 18446744073709551615, -9223372036854775808, '\u{263a}')"
        );
        let stolen = text(rt, "stolen");
        let owned = mirror::new_ref(rt, stolen);
        let built = Py_BuildValue(c"[N,O]".as_ptr(), owned, owned);
        assert_eq!(repr_of(rt, built), "['stolen', 'stolen']");
        let built = Py_BuildValue(c"s".as_ptr(), c"\xff".as_ptr());
        assert!(built.is_null());
        assert_eq!(
            take_message(rt),
            "UnicodeDecodeError: 'utf-8' codec can't decode byte 0xff in position 0: invalid start byte"
        );
        let built = Py_BuildValue(c"(O)".as_ptr(), null_mut::<PyObject>());
        assert!(built.is_null());
        assert_eq!(
            take_message(rt),
            "SystemError: NULL object passed to Py_BuildValue"
        );
        let built = Py_BuildValue(c"(i".as_ptr(), 1 as c_int);
        assert!(built.is_null());
        assert_eq!(take_message(rt), "SystemError: unmatched paren in format");
        let built = Py_BuildValue(c"{i}".as_ptr(), 1 as c_int);
        assert!(built.is_null());
        assert_eq!(take_message(rt), "SystemError: Bad dict format");
        let built = Py_BuildValue(c"x".as_ptr());
        assert!(built.is_null());
        assert_eq!(
            take_message(rt),
            "SystemError: bad format char passed to Py_BuildValue"
        );
        let item = mirror::new_ref(rt, Value::int(3).expect("small"));
        let packed = PyTuple_Pack(2, item, item);
        assert_eq!(repr_of(rt, packed), "(3, 3)");
        refcnt::decref(item);
    }
}

#[test]
fn parse_tuple_converts_units_and_reports_cpython_messages() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    let rt = &mut vm.rt;
    // SAFETY: the C API is bound to this interpreter on this thread.
    unsafe {
        let name = text(rt, "caf\u{e9}");
        let call = args(
            rt,
            &[Value::int(300).expect("small"), name, Value::from_f64(1.5)],
        );
        let (mut i, mut s, mut d): (c_int, *const c_char, f64) = (0, core::ptr::null(), 0.0);
        let mut h: i16 = 0;
        assert_eq!(
            PyArg_ParseTuple(call, c"isd".as_ptr(), &raw mut i, &raw mut s, &raw mut d),
            1
        );
        assert_eq!(
            (i, core::ffi::CStr::from_ptr(s).to_bytes(), d),
            (300, "café".as_bytes(), 1.5)
        );
        assert_eq!(
            PyArg_ParseTuple(call, c"hsd:f".as_ptr(), &raw mut h, &raw mut s, &raw mut d),
            1
        );
        assert_eq!(
            PyArg_ParseTuple(call, c"bsd:f".as_ptr(), &raw mut h, &raw mut s, &raw mut d),
            0
        );
        assert_eq!(
            take_message(rt),
            "OverflowError: unsigned byte integer is greater than maximum"
        );
        assert_eq!(
            PyArg_ParseTuple(call, c"ii:named".as_ptr(), &raw mut i, &raw mut i),
            0
        );
        assert_eq!(
            take_message(rt),
            "TypeError: named() takes exactly 2 arguments (3 given)"
        );
        assert_eq!(
            PyArg_ParseTuple(call, c"ii;custom".as_ptr(), &raw mut i, &raw mut i),
            0
        );
        assert_eq!(take_message(rt), "TypeError: custom");
        assert_eq!(
            PyArg_ParseTuple(call, c"iid:g".as_ptr(), &raw mut i, &raw mut i, &raw mut d),
            0
        );
        assert_eq!(
            take_message(rt),
            "TypeError: 'str' object cannot be interpreted as an integer"
        );
        let mut o: *mut PyObject = null_mut();
        assert_eq!(
            PyArg_ParseTuple(call, c"iSd:g".as_ptr(), &raw mut i, &raw mut o, &raw mut d),
            0
        );
        assert_eq!(
            take_message(rt),
            "TypeError: g() argument 2 must be bytes, not str"
        );
        assert_eq!(
            PyArg_ParseTuple(
                call,
                c"i(ii)d".as_ptr(),
                &raw mut i,
                &raw mut i,
                &raw mut i,
                &raw mut d
            ),
            0
        );
        assert_eq!(
            take_message(rt),
            "TypeError: argument 2 must be 2-item tuple, not str"
        );
        assert_eq!(
            PyArg_ParseTuple(call, c"iUd!".as_ptr(), &raw mut i, &raw mut o, &raw mut d),
            0
        );
        assert_eq!(take_message(rt), "SystemError: bad format string: iUd!");
        let mut a: *mut PyObject = null_mut();
        let mut b: *mut PyObject = null_mut();
        assert_eq!(
            PyArg_UnpackTuple(call, c"u".as_ptr(), 1, 2, &raw mut a, &raw mut b),
            0
        );
        assert_eq!(
            take_message(rt),
            "TypeError: u expected at most 2 arguments, got 3"
        );
        assert_eq!(_PyArg_CheckPositional(core::ptr::null(), 1, 2, 2), 0);
        assert_eq!(
            take_message(rt),
            "TypeError: unpacked tuple should have 2 elements, but has 1"
        );
        refcnt::decref(call);
    }
}

#[test]
fn keyword_parsing_matches_cpython() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    let rt = &mut vm.rt;
    let kwlist: [*const c_char; 5] = [
        c"".as_ptr(),
        c"a".as_ptr(),
        c"b".as_ptr(),
        c"c".as_ptr(),
        core::ptr::null(),
    ];
    // SAFETY: the C API is bound to this interpreter on this thread.
    unsafe {
        let call = args(rt, &[Value::int(1).expect("small")]);
        let mapping = dict::new(rt).expect("dict");
        let entries = Gc::<dict::Dict>::downcast(mapping).expect("dict");
        let key = text(rt, "b");
        dict::setitem(rt, entries, key, Value::int(3).expect("small")).expect("setitem");
        let kwargs = mirror::new_ref(rt, mapping);
        let (mut p, mut a, mut b): (c_int, c_int, c_int) = (-1, -1, -1);
        let mut c: *mut PyObject = null_mut();
        let ok = PyArg_ParseTupleAndKeywords(
            call,
            kwargs,
            c"i|ii$O:kw".as_ptr(),
            kwlist.as_ptr(),
            &raw mut p,
            &raw mut a,
            &raw mut b,
            &raw mut c,
        );
        assert_eq!((ok, p, a, b), (1, 1, -1, 3));
        let key = text(rt, "bb");
        dict::setitem(rt, entries, key, Value::int(4).expect("small")).expect("setitem");
        let ok = PyArg_ParseTupleAndKeywords(
            call,
            kwargs,
            c"i|ii$O:kw".as_ptr(),
            kwlist.as_ptr(),
            &raw mut p,
            &raw mut a,
            &raw mut b,
            &raw mut c,
        );
        assert_eq!(ok, 0);
        assert_eq!(
            take_message(rt),
            "TypeError: kw() got an unexpected keyword argument 'bb'. Did you mean 'b'?"
        );
        let ok = PyArg_ParseTupleAndKeywords(
            call,
            null_mut(),
            c"i".as_ptr(),
            kwlist.as_ptr(),
            &raw mut p,
        );
        assert_eq!(ok, 0);
        assert_eq!(
            take_message(rt),
            "SystemError: More keyword list entries (4) than format specifiers (1)"
        );
        refcnt::decref(kwargs);
        refcnt::decref(call);
    }
}

#[test]
fn format_functions_follow_cpython() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    let rt = &mut vm.rt;
    // SAFETY: the C API is bound to this interpreter on this thread.
    unsafe {
        let made = PyUnicode_FromFormat(
            c"[%5d|%-5d|%05d|%.3d|%x|%c|%s|%.2s|%zd|%%]".as_ptr(),
            42 as c_int,
            42 as c_int,
            -42 as c_int,
            7 as c_int,
            255 as c_int,
            0x263a as c_int,
            c"caf\xc3\xa9".as_ptr(),
            c"\xc3\xa9x".as_ptr(),
            -5 as c_long,
        );
        assert_eq!(
            repr_of(rt, made),
            "'[   42|42   |-0042|007|ff|\u{263a}|caf\u{e9}|\u{e9}|-5|%]'"
        );
        let value = text(rt, "t\u{e9}xt");
        let op = mirror::new_ref(rt, value);
        let made = PyUnicode_FromFormat(c"%R/%S/%A/%.2U/%5U".as_ptr(), op, op, op, op, op);
        assert_eq!(
            repr_of(rt, made),
            "\"'t\u{e9}xt'/t\u{e9}xt/'t\\\\xe9xt'/t\u{e9}/ t\u{e9}xt\""
        );
        let made = PyUnicode_FromFormat(c"%T".as_ptr(), op);
        assert_eq!(repr_of(rt, made), "'str'");
        refcnt::decref(op);
        let made = PyUnicode_FromFormat(c"[%k]".as_ptr());
        assert!(made.is_null());
        assert_eq!(take_message(rt), "SystemError: invalid format string: %k]");
        let made = PyUnicode_FromFormat(c"[%c]".as_ptr(), 0x110000 as c_int);
        assert!(made.is_null());
        assert_eq!(
            take_message(rt),
            "OverflowError: character argument not in range(0x110000)"
        );
        let made = PyBytes_FromFormat(
            c"[%d|%s|%.2s|%c] then %q rest".as_ptr(),
            -1 as c_int,
            c"ab".as_ptr(),
            c"abc".as_ptr(),
            0x7a as c_int,
        );
        let value = mirror::steal(rt, made).expect("bytes");
        assert_eq!(
            bytes::as_vec(value).expect("bytes"),
            b"[-1|ab|ab|z] then %q rest"
        );
        let mut buffer = [0x55_u8; 8];
        let written = PyOS_snprintf(
            buffer.as_mut_ptr().cast(),
            buffer.len(),
            c"%s-%d".as_ptr(),
            c"abc".as_ptr(),
            12345 as c_int,
        );
        assert_eq!(written, 9);
        assert_eq!(&buffer, b"abc-123\0");
    }
}

#[test]
fn format_calls_unpack_a_single_tuple() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    let rt = &mut vm.rt;
    // SAFETY: the C API is bound to this interpreter on this thread.
    unsafe {
        let int_type = rt.ty(objects::BuiltinType::Int).value(rt);
        let int_type = mirror::new_ref(rt, int_type);
        let result = PyObject_CallFunction(int_type, c"s".as_ptr(), c"42".as_ptr());
        assert_eq!(repr_of(rt, result), "42");
        let result = PyObject_CallFunction(int_type, c"(si)".as_ptr(), c"ff".as_ptr(), 16 as c_int);
        assert_eq!(repr_of(rt, result), "255");
        let result = PyObject_CallFunction(int_type, core::ptr::null());
        assert_eq!(repr_of(rt, result), "0");
        let three = mirror::new_ref(rt, Value::int(3).expect("small"));
        let result = PyObject_CallFunctionObjArgs(int_type, three, null_mut::<c_void>());
        assert_eq!(repr_of(rt, result), "3");
        let value = text(rt, "a-b");
        let target = mirror::new_ref(rt, value);
        let result = PyObject_CallMethod(target, c"split".as_ptr(), c"s".as_ptr(), c"-".as_ptr());
        assert_eq!(repr_of(rt, result), "['a', 'b']");
        let result = PyObject_CallMethod(target, c"missing".as_ptr(), core::ptr::null());
        assert!(result.is_null());
        assert_eq!(
            take_message(rt),
            "AttributeError: 'str' object has no attribute 'missing'"
        );
        let result = PyObject_CallFunction(null_mut(), core::ptr::null());
        assert!(result.is_null());
        assert_eq!(
            take_message(rt),
            "SystemError: null argument to internal routine"
        );
        refcnt::decref(target);
        refcnt::decref(three);
        refcnt::decref(int_type);
    }
}
