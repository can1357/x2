//! The object/abstract/slice C API (contract area W9) called through its exported symbols on
//! x2 values. Expected values and messages were recorded with CPython 3.15.2 through
//! `capi/tests/w9_api.c` (see `run_w9_api.py`).

use core::ffi::{CStr, c_char, c_int};
use core::ptr::null_mut;
use std::sync::{Mutex, PoisonError};

use abi::Value;
use capi::CallScope;
use capi::ffi::{Py_EQ, Py_LT, Py_ssize_t, PyObject};
use capi::{mirror, refcnt};
use objects::dict::{self, Dict};
use objects::string::Str;
use objects::{Gc, Rt, hashing, list, repr, slice, string, tuple};
use vm::{Interpreter, VmConfig};

unsafe extern "C" {
    fn PyObject_GetAttrString(v: *mut PyObject, name: *const c_char) -> *mut PyObject;
    fn PyObject_GetOptionalAttrString(
        v: *mut PyObject,
        name: *const c_char,
        out: *mut *mut PyObject,
    ) -> c_int;
    fn PyObject_HasAttrString(v: *mut PyObject, name: *const c_char) -> c_int;
    fn PyObject_RichCompare(v: *mut PyObject, w: *mut PyObject, op: c_int) -> *mut PyObject;
    fn PyObject_RichCompareBool(v: *mut PyObject, w: *mut PyObject, op: c_int) -> c_int;
    fn PyObject_Hash(v: *mut PyObject) -> isize;
    fn PyObject_Repr(v: *mut PyObject) -> *mut PyObject;
    fn PyObject_Bytes(v: *mut PyObject) -> *mut PyObject;
    fn PyObject_IsTrue(v: *mut PyObject) -> c_int;
    fn PyObject_Not(v: *mut PyObject) -> c_int;
    fn PyObject_GetIter(v: *mut PyObject) -> *mut PyObject;
    fn PyIter_Next(v: *mut PyObject) -> *mut PyObject;
    fn PySequence_GetItem(s: *mut PyObject, i: Py_ssize_t) -> *mut PyObject;
    fn PySequence_SetItem(s: *mut PyObject, i: Py_ssize_t, v: *mut PyObject) -> c_int;
    fn PySequence_Size(s: *mut PyObject) -> Py_ssize_t;
    fn PySequence_Index(s: *mut PyObject, v: *mut PyObject) -> Py_ssize_t;
    fn PySequence_Contains(s: *mut PyObject, v: *mut PyObject) -> c_int;
    fn PySequence_GetSlice(s: *mut PyObject, i1: Py_ssize_t, i2: Py_ssize_t) -> *mut PyObject;
    fn PySequence_Fast(s: *mut PyObject, m: *const c_char) -> *mut PyObject;
    fn PySequence_Tuple(s: *mut PyObject) -> *mut PyObject;
    fn PyMapping_GetOptionalItem(
        o: *mut PyObject,
        k: *mut PyObject,
        out: *mut *mut PyObject,
    ) -> c_int;
    fn PyMapping_GetItemString(o: *mut PyObject, k: *const c_char) -> *mut PyObject;
    fn PyMapping_SetItemString(o: *mut PyObject, k: *const c_char, v: *mut PyObject) -> c_int;
    fn PyMapping_HasKeyString(o: *mut PyObject, k: *const c_char) -> c_int;
    fn PyMapping_Keys(o: *mut PyObject) -> *mut PyObject;
    fn PyMapping_Size(o: *mut PyObject) -> Py_ssize_t;
    fn PySlice_New(a: *mut PyObject, b: *mut PyObject, c: *mut PyObject) -> *mut PyObject;
    fn PySlice_Unpack(
        s: *mut PyObject,
        a: *mut Py_ssize_t,
        b: *mut Py_ssize_t,
        c: *mut Py_ssize_t,
    ) -> c_int;
    fn PySlice_GetIndicesEx(
        s: *mut PyObject,
        length: Py_ssize_t,
        a: *mut Py_ssize_t,
        b: *mut Py_ssize_t,
        c: *mut Py_ssize_t,
        n: *mut Py_ssize_t,
    ) -> c_int;
    fn PySlice_GetIndices(
        s: *mut PyObject,
        length: Py_ssize_t,
        a: *mut Py_ssize_t,
        b: *mut Py_ssize_t,
        c: *mut Py_ssize_t,
    ) -> c_int;
}

/// The tests take turns with the process-wide C API statics.
static LOCK: Mutex<()> = Mutex::new(());

/// Runs `body` on a fresh interpreter with the C API bound and a call scope entered.
fn with_capi(stress: bool, body: impl FnOnce(&mut Rt)) {
    let _guard = LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let mut interp = Interpreter::new(VmConfig::default()).expect("interpreter");
    let vm = interp.main_context_mut();
    capi::init(vm).expect("C API init");
    if stress {
        vm.rt.heap_mut().set_stress(gc::Stress::On);
    }
    let rt: *mut Rt = &raw mut vm.rt;
    // SAFETY: the runtime outlives the scope; exported functions reach it through the
    // published pointer, the test uses it only between their calls.
    let _scope = CallScope::enter(unsafe { &mut *rt });
    // SAFETY: as above.
    body(unsafe { &mut *rt });
}

const fn c(text: &CStr) -> *const c_char {
    text.as_ptr()
}

const fn int(n: i64) -> Value {
    Value::int(n).expect("small int")
}

fn text(rt: &mut Rt, s: &str) -> Value {
    string::from_str(rt, s).expect("str")
}

fn obj(rt: &mut Rt, value: Value) -> *mut PyObject {
    // SAFETY: the C API is initialized on this thread.
    let op = unsafe { mirror::new_ref(rt, value) };
    assert!(!op.is_null());
    op
}

fn val(rt: &mut Rt, op: *mut PyObject) -> Value {
    assert!(!op.is_null(), "unexpected NULL: {}", error(rt));
    // SAFETY: a valid object.
    unsafe { mirror::value(rt, op) }.expect("value")
}

fn to_text(rt: &mut Rt, value: Value) -> String {
    let shown = repr::to_str(rt, value).expect("str()");
    Gc::<Str>::downcast(shown).expect("a str").to_string()
}

/// `repr()` of the result object, which is released.
fn shown(rt: &mut Rt, op: *mut PyObject) -> String {
    let value = val(rt, op);
    let shown = repr::repr(rt, value).expect("repr()");
    // SAFETY: the caller's reference.
    unsafe { refcnt::decref(op) };
    Gc::<Str>::downcast(shown).expect("a str").to_string()
}

/// `Type: message` of the pending exception, which is cleared.
fn error(rt: &mut Rt) -> String {
    if !rt.is_pending() {
        return String::from("<no exception>");
    }
    let exception = rt.take_exception();
    let name = rt.type_name(exception).to_string();
    format!("{name}: {}", to_text(rt, exception))
}

#[test]
fn attributes() {
    with_capi(false, |rt| {
        let s = text(rt, "abc");
        let op = obj(rt, s);
        // SAFETY: valid object and C strings.
        unsafe {
            let upper = PyObject_GetAttrString(op, c(c"upper"));
            assert!(!upper.is_null());
            refcnt::decref(upper);
            assert!(PyObject_GetAttrString(op, c(c"nope")).is_null());
            assert_eq!(
                error(rt),
                "AttributeError: 'str' object has no attribute 'nope'"
            );
            assert_eq!(PyObject_HasAttrString(op, c(c"upper")), 1);
            assert_eq!(PyObject_HasAttrString(op, c(c"nope")), 0);
            assert!(!rt.is_pending());
            let mut out = op;
            assert_eq!(
                PyObject_GetOptionalAttrString(op, c(c"nope"), &raw mut out),
                0
            );
            assert!(out.is_null());
            assert!(!rt.is_pending());
            refcnt::decref(op);
        }
    });
}

#[test]
fn comparison_hash_and_conversions() {
    with_capi(false, |rt| {
        let (one, two) = (obj(rt, int(1)), obj(rt, int(2)));
        let items = [int(1), text(rt, "a")];
        let items = list::from_slice(rt, &items).expect("list");
        let items = obj(rt, items);
        let s = text(rt, "hash me");
        let hashed = hashing::hash(rt, s).expect("hash");
        let s = obj(rt, s);
        // SAFETY: valid objects.
        unsafe {
            assert_eq!(PyObject_RichCompareBool(one, two, Py_LT), 1);
            assert_eq!(PyObject_RichCompareBool(items, items, Py_EQ), 1);
            assert_eq!(shown(rt, PyObject_RichCompare(one, two, Py_EQ)), "False");
            assert!(PyObject_RichCompare(null_mut(), two, Py_EQ).is_null());
            assert_eq!(
                error(rt),
                "SystemError: Objects/object.c:1107: bad argument to internal function"
            );
            assert_eq!(PyObject_Hash(s) as i64, hashed);
            assert_eq!(PyObject_Hash(items), -1);
            assert_eq!(error(rt), "TypeError: unhashable type: 'list'");
            assert_eq!(shown(rt, PyObject_Repr(items)), "\"[1, 'a']\"");
            assert_eq!(shown(rt, PyObject_Repr(null_mut())), "'<NULL>'");
            assert_eq!(shown(rt, PyObject_Bytes(null_mut())), "b'<NULL>'");
            assert_eq!(PyObject_Bytes(one), null_mut());
            assert_eq!(error(rt), "TypeError: cannot convert 'int' object to bytes");
            assert_eq!(PyObject_IsTrue(items), 1);
            assert_eq!(PyObject_Not(items), 0);
            for op in [one, two, items, s] {
                refcnt::decref(op);
            }
        }
    });
}

#[test]
fn sequences() {
    with_capi(false, |rt| {
        let values = [int(10), int(20), int(30)];
        let items = list::from_slice(rt, &values).expect("list");
        let items = obj(rt, items);
        let pair = tuple::from_slice(rt, &values[..2]).expect("tuple");
        let pair = obj(rt, pair);
        let map = dict::new(rt).expect("dict");
        let map = obj(rt, map);
        let (twenty, ninety_nine) = (obj(rt, int(20)), obj(rt, int(99)));
        // SAFETY: valid objects.
        unsafe {
            assert_eq!(shown(rt, PySequence_GetItem(items, -1)), "30");
            assert!(PySequence_GetItem(items, 5).is_null());
            assert_eq!(error(rt), "IndexError: list index out of range");
            assert_eq!(PySequence_SetItem(items, 0, ninety_nine), 0);
            assert_eq!(PySequence_Size(items), 3);
            assert_eq!(PySequence_Index(items, twenty), 1);
            assert_eq!(PySequence_Contains(items, ninety_nine), 1);
            assert_eq!(shown(rt, PySequence_GetSlice(items, 0, 2)), "[99, 20]");
            assert!(PySequence_GetItem(map, 0).is_null());
            assert_eq!(error(rt), "TypeError: dict is not a sequence");
            assert_eq!(PySequence_Size(map), -1);
            assert_eq!(error(rt), "TypeError: dict is not a sequence");
            let fast = PySequence_Fast(pair, c(c"message"));
            assert_eq!(fast, pair);
            refcnt::decref(fast);
            assert!(PySequence_Fast(twenty, c(c"custom message")).is_null());
            assert_eq!(error(rt), "TypeError: custom message");
            let same = PySequence_Tuple(pair);
            assert_eq!(same, pair);
            refcnt::decref(same);
            assert_eq!(shown(rt, PySequence_Tuple(items)), "(99, 20, 30)");
            for op in [items, pair, map, twenty, ninety_nine] {
                refcnt::decref(op);
            }
        }
    });
}

#[test]
fn mappings() {
    with_capi(false, |rt| {
        let map = dict::new(rt).expect("dict");
        let key = text(rt, "a");
        dict::setitem(rt, Gc::<Dict>::downcast(map).expect("dict"), key, int(1)).expect("setitem");
        let map = obj(rt, map);
        let (key, missing, five) = (obj(rt, key), text(rt, "b"), obj(rt, int(5)));
        let missing = obj(rt, missing);
        // SAFETY: valid objects and C strings.
        unsafe {
            let mut out = null_mut();
            assert_eq!(PyMapping_GetOptionalItem(map, key, &raw mut out), 1);
            assert_eq!(shown(rt, out), "1");
            assert_eq!(PyMapping_GetOptionalItem(map, missing, &raw mut out), 0);
            assert!(out.is_null() && !rt.is_pending());
            assert_eq!(shown(rt, PyMapping_GetItemString(map, c(c"a"))), "1");
            assert!(PyMapping_GetItemString(map, c(c"b")).is_null());
            assert_eq!(error(rt), "KeyError: 'b'");
            assert_eq!(PyMapping_SetItemString(map, c(c"k"), five), 0);
            assert_eq!(PyMapping_HasKeyString(map, c(c"k")), 1);
            assert_eq!(PyMapping_Size(map), 2);
            assert_eq!(shown(rt, PyMapping_Keys(map)), "['a', 'k']");
            assert_eq!(PyMapping_Size(five), -1);
            assert_eq!(error(rt), "TypeError: object of type 'int' has no len()");
            for op in [map, key, missing, five] {
                refcnt::decref(op);
            }
        }
    });
}

#[test]
fn iteration() {
    with_capi(false, |rt| {
        let values = [int(1), int(2), int(3)];
        let items = list::from_slice(rt, &values).expect("list");
        let items = obj(rt, items);
        // SAFETY: valid objects.
        unsafe {
            let iterator = PyObject_GetIter(items);
            assert!(!iterator.is_null());
            let mut seen = Vec::new();
            loop {
                let item = PyIter_Next(iterator);
                if item.is_null() {
                    break;
                }
                seen.push(shown(rt, item));
            }
            assert!(!rt.is_pending());
            assert_eq!(seen, ["1", "2", "3"]);
            let five = obj(rt, int(5));
            assert!(PyObject_GetIter(five).is_null());
            assert_eq!(error(rt), "TypeError: 'int' object is not iterable");
            for op in [iterator, items, five] {
                refcnt::decref(op);
            }
        }
    });
}

#[test]
fn slices() {
    with_capi(false, |rt| {
        let five = obj(rt, int(5));
        // SAFETY: valid objects and out pointers.
        unsafe {
            let s = PySlice_New(null_mut(), five, null_mut());
            let value = val(rt, s);
            let (start, stop, step) = slice::parts(Gc::downcast(value).expect("a slice"));
            assert!(start.is_none() && step.is_none() && stop == int(5));
            // PySliceObject: start, stop and step follow the 16-byte header.
            let fields = s.cast::<*mut PyObject>();
            assert_eq!(val(rt, *fields.add(2)), Value::NONE);
            assert_eq!(val(rt, *fields.add(3)), int(5));
            let (mut a, mut b, mut c, mut n) = (0, 0, 0, 0);
            assert_eq!(PySlice_Unpack(s, &raw mut a, &raw mut b, &raw mut c), 0);
            assert_eq!((a, b, c), (0, 5, 1));
            assert_eq!(
                PySlice_GetIndicesEx(s, 3, &raw mut a, &raw mut b, &raw mut c, &raw mut n),
                0
            );
            assert_eq!((a, b, c, n), (0, 3, 1, 3));
            assert_eq!(shown(rt, s), "slice(None, 5, None)");
            let start = obj(rt, int(1));
            let stop = obj(rt, int(8));
            let step = obj(rt, int(2));
            let s = PySlice_New(start, stop, step);
            // A stop beyond the length fails without an exception (CPython: (-1, 1, 8, 2)).
            assert_eq!(
                PySlice_GetIndices(s, 5, &raw mut a, &raw mut b, &raw mut c),
                -1
            );
            assert!(!rt.is_pending());
            assert_eq!((a, b, c), (1, 8, 2));
            for op in [s, start, stop, step, five] {
                refcnt::decref(op);
            }
        }
    });
}

#[test]
fn items_under_gc_stress() {
    with_capi(true, |rt| {
        let mut values = Vec::new();
        for n in 0..20 {
            values.push(int(n * 7));
        }
        let items = list::from_slice(rt, &values).expect("list");
        let items = obj(rt, items);
        // SAFETY: valid objects.
        unsafe {
            for n in 0..20_isize {
                let item = PySequence_GetItem(items, n);
                assert_eq!(shown(rt, item), (n * 7).to_string());
            }
            assert_eq!(shown(rt, PySequence_GetSlice(items, 18, 99)), "[126, 133]");
            refcnt::decref(items);
        }
    });
}
