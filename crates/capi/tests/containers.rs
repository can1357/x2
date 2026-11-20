//! The container API (W11): tuples and struct sequences, lists, dicts (frozendict and
//! watchers included), sets and cells, and the survival of their borrowed results under GC
//! stress. Expected values and messages come from CPython 3.15.2 (`capi/tests/w11_containers.c`
//! checks the full matrix byte for byte through the harness).

use core::ffi::c_int;
use core::ptr::null_mut;
use core::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use abi::Value;
use capi::cell::{_PyX2_CellGet, PyCell_Get, PyCell_New, PyCell_Set};
use capi::dict::{
    PyDict_AddWatcher, PyDict_ClearWatcher, PyDict_Contains, PyDict_DelItemString, PyDict_GetItem,
    PyDict_GetItemString, PyDict_GetItemWithError, PyDict_Merge, PyDict_New, PyDict_Next,
    PyDict_Pop, PyDict_SetItem, PyDict_SetItemString, PyDict_Size, PyDict_Unwatch, PyDict_Watch,
    PyFrozenDict_New,
};
use capi::ffi::{
    Py_TPFLAGS_DISALLOW_INSTANTIATION, Py_hash_t, Py_ssize_t, PyObject, PyStructSequence_Desc,
    PyStructSequence_Field,
};
use capi::list::{
    _PyX2_ListItems, _PyX2_ListSetItem, PyList_Append, PyList_AsTuple, PyList_Clear,
    PyList_GetItem, PyList_GetItemRef, PyList_GetSlice, PyList_Insert, PyList_New, PyList_Reverse,
    PyList_SetItem, PyList_SetSlice, PyList_Size, PyList_Sort,
};
use capi::set::{
    _PySet_NextEntry, PyFrozenSet_New, PySet_Add, PySet_Clear, PySet_Contains, PySet_Discard,
    PySet_New, PySet_Pop, PySet_Size,
};
use capi::tuple::{
    _PyStructSequence_NewType, _PyTuple_Resize, PyStructSequence_New, PyStructSequence_NewType,
    PyStructSequence_SetItem, PyTuple_GetItem, PyTuple_GetSlice, PyTuple_New, PyTuple_SetItem,
};
use capi::{mirror, refcnt};
use objects::string::{self, Str};
use objects::{Gc, Rt, dict, list, repr, tuple};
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

/// `repr()` of an object C holds (the reference is not consumed).
///
/// # Safety
/// C API bound on this thread; `op` is a valid object.
unsafe fn repr_borrowed(rt: &mut Rt, op: *mut PyObject) -> String {
    assert!(!op.is_null(), "unexpected error: {}", take_message(rt));
    // SAFETY: caller contract.
    let value = unsafe { mirror::value(rt, op) }.expect("a value");
    let text = repr::repr(rt, value).expect("repr");
    Gc::<Str>::downcast(text).expect("a str").to_string()
}

/// `repr()` of a new reference, which is released.
///
/// # Safety
/// C API bound on this thread; `op` is a new reference.
unsafe fn repr_of(rt: &mut Rt, op: *mut PyObject) -> String {
    // SAFETY: caller contract.
    let text = unsafe { repr_borrowed(rt, op) };
    // SAFETY: the caller's reference.
    unsafe { refcnt::decref(op) };
    text
}

/// `"<type>: <message>"` of the pending exception, cleared.
fn take_message(rt: &mut Rt) -> String {
    let exc = rt.take_exception();
    assert!(!exc.is_none(), "an exception is pending");
    let name = rt.type_name(exc).to_string();
    let text = repr::to_str(rt, exc).expect("str of the exception");
    format!("{name}: {}", *Gc::<Str>::downcast(text).expect("a str"))
}

/// A new reference to the int `n`.
///
/// # Safety
/// C API bound on this thread.
unsafe fn int(rt: &mut Rt, n: i64) -> *mut PyObject {
    // SAFETY: caller contract.
    unsafe { mirror::new_ref(rt, Value::int(n).expect("immediate")) }
}

/// A new reference to the str `text`.
///
/// # Safety
/// C API bound on this thread.
unsafe fn text(rt: &mut Rt, text: &str) -> *mut PyObject {
    let value = string::from_str(rt, text).expect("str");
    // SAFETY: caller contract.
    unsafe { mirror::new_ref(rt, value) }
}

#[test]
fn tuples_and_struct_sequences_follow_cpython() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut interp = interpreter(false);
    let vm = interp.main_context_mut();
    let rt = &mut vm.rt;
    // SAFETY: the C API is bound to this interpreter on this thread.
    unsafe {
        let mut t = PyTuple_New(2);
        assert_eq!(PyTuple_SetItem(t, 0, int(rt, 1)), 0);
        assert_eq!(PyTuple_SetItem(t, 1, text(rt, "b")), 0);
        assert_eq!(_PyTuple_Resize(&raw mut t, 3), 0);
        assert_eq!(PyTuple_SetItem(t, 2, int(rt, 3)), 0);
        assert_eq!(repr_borrowed(rt, PyTuple_GetItem(t, 1)), "'b'");
        assert!(PyTuple_GetItem(t, 3).is_null());
        assert_eq!(take_message(rt), "IndexError: tuple index out of range");
        assert_eq!(repr_of(rt, PyTuple_GetSlice(t, 1, 10)), "('b', 3)");
        assert_eq!(repr_of(rt, t), "(1, 'b', 3)");
        let l = PyList_New(0);
        assert!(PyTuple_GetItem(l, 0).is_null());
        assert_eq!(
            take_message(rt),
            "SystemError: Objects/tupleobject.c:107: bad argument to internal function"
        );
        refcnt::decref(l);

        let mut fields = [
            PyStructSequence_Field {
                name: c"x".as_ptr(),
                doc: null_mut(),
            },
            PyStructSequence_Field {
                name: c"y".as_ptr(),
                doc: c"why".as_ptr(),
            },
            PyStructSequence_Field {
                name: null_mut(),
                doc: null_mut(),
            },
        ];
        let mut desc = PyStructSequence_Desc {
            name: c"w11.Point".as_ptr(),
            doc: c"A point.".as_ptr(),
            fields: fields.as_mut_ptr(),
            n_in_sequence: 2,
        };
        let point_type = PyStructSequence_NewType(&raw mut desc);
        assert!(!point_type.is_null(), "{}", take_message(rt));
        let point = PyStructSequence_New(point_type);
        PyStructSequence_SetItem(point, 0, int(rt, 1));
        PyStructSequence_SetItem(point, 1, text(rt, "z"));
        assert_eq!(repr_of(rt, point), "w11.Point(x=1, y='z')");
    }
}

#[test]
fn struct_sequences_can_disallow_instantiation() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut interp = interpreter(false);
    let vm = interp.main_context_mut();
    let rt = &mut vm.rt;
    // SAFETY: the C API is bound to this interpreter on this thread.
    unsafe {
        let mut fields = [
            PyStructSequence_Field {
                name: c"major".as_ptr(),
                doc: null_mut(),
            },
            PyStructSequence_Field {
                name: null_mut(),
                doc: null_mut(),
            },
        ];
        let mut desc = PyStructSequence_Desc {
            name: c"w11.version".as_ptr(),
            doc: null_mut(),
            fields: fields.as_mut_ptr(),
            n_in_sequence: 1,
        };
        let version_type =
            _PyStructSequence_NewType(&raw mut desc, Py_TPFLAGS_DISALLOW_INSTANTIATION);
        assert!(!version_type.is_null(), "{}", take_message(rt));
        let version = PyStructSequence_New(version_type);
        PyStructSequence_SetItem(version, 0, int(rt, 6));
        assert_eq!(repr_of(rt, version), "w11.version(major=6)");
        let class = mirror::value(rt, version_type.cast()).expect("a type");
        assert!(rt.call(class, &[]).is_err());
        assert_eq!(
            take_message(rt),
            "TypeError: cannot create 'w11.version' instances"
        );
        let open_type = _PyStructSequence_NewType(&raw mut desc, 0);
        let class = mirror::value(rt, open_type.cast()).expect("a type");
        let args = tuple::from_slice(rt, &[Value::int(6).expect("small")]).expect("a tuple");
        let made = rt.call(class, &[args]).expect("an instance");
        let text = repr::repr(rt, made).expect("repr");
        assert_eq!(
            Gc::<Str>::downcast(text).expect("a str").to_string(),
            "w11.version(major=6)"
        );
    }
}

#[test]
fn lists_follow_cpython() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut interp = interpreter(false);
    let vm = interp.main_context_mut();
    let rt = &mut vm.rt;
    // SAFETY: the C API is bound to this interpreter on this thread.
    unsafe {
        let l = PyList_New(2);
        _PyX2_ListSetItem(l, 0, int(rt, 1));
        _PyX2_ListSetItem(l, 1, int(rt, 2));
        assert_eq!(refcnt::Py_SIZE(l), 2);
        let three = int(rt, 3);
        assert_eq!(PyList_Append(l, three), 0);
        refcnt::decref(three);
        let zero = int(rt, 0);
        assert_eq!(PyList_Insert(l, -100, zero), 0);
        refcnt::decref(zero);
        assert_eq!(repr_borrowed(rt, l), "[0, 1, 2, 3]");
        assert_eq!(refcnt::Py_SIZE(l), 4);
        assert_eq!(PyList_Reverse(l), 0);
        assert_eq!(repr_borrowed(rt, l), "[3, 2, 1, 0]");
        assert_eq!(PyList_Sort(l), 0);
        assert_eq!(repr_of(rt, PyList_GetSlice(l, 1, 3)), "[1, 2]");
        assert_eq!(PyList_SetSlice(l, 0, 2, null_mut()), 0);
        assert_eq!(repr_of(rt, PyList_AsTuple(l)), "(2, 3)");
        let items = _PyX2_ListItems(l);
        assert_eq!(repr_borrowed(rt, *items.add(1)), "3");
        assert_eq!(repr_borrowed(rt, PyList_GetItem(l, 0)), "2");
        assert!(PyList_GetItem(l, 5).is_null());
        assert_eq!(take_message(rt), "IndexError: list index out of range");
        assert_eq!(PyList_SetItem(l, 5, int(rt, 9)), -1);
        assert_eq!(
            take_message(rt),
            "IndexError: list assignment index out of range"
        );
        assert_eq!(PyList_SetItem(l, 0, int(rt, 9)), 0);
        assert_eq!(repr_of(rt, PyList_GetItemRef(l, 0)), "9");
        let t = PyTuple_New(0);
        assert_eq!(PyList_Size(t), -1);
        assert_eq!(
            take_message(rt),
            "SystemError: Objects/listobject.c:333: bad argument to internal function"
        );
        assert!(PyList_GetItemRef(t, 0).is_null());
        assert_eq!(take_message(rt), "TypeError: expected a list");
        refcnt::decref(t);
        assert_eq!(PyList_Clear(l), 0);
        assert_eq!(PyList_Size(l), 0);
        refcnt::decref(l);
    }
}

/// Events seen by [`count_events`].
static EVENTS: AtomicUsize = AtomicUsize::new(0);

/// A dict watcher counting its events.
unsafe extern "C" fn count_events(
    _event: c_int,
    _dict: *mut PyObject,
    _key: *mut PyObject,
    _value: *mut PyObject,
) -> c_int {
    EVENTS.fetch_add(1, Ordering::SeqCst);
    0
}

#[test]
fn dicts_follow_cpython() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut interp = interpreter(false);
    let vm = interp.main_context_mut();
    let rt = &mut vm.rt;
    // SAFETY: the C API is bound to this interpreter on this thread.
    unsafe {
        let d = PyDict_New();
        let one = int(rt, 1);
        let two = int(rt, 2);
        assert_eq!(PyDict_SetItemString(d, c"a".as_ptr(), one), 0);
        assert_eq!(PyDict_SetItemString(d, c"b".as_ptr(), two), 0);
        refcnt::decref(one);
        refcnt::decref(two);
        assert_eq!(PyDict_Size(d), 2);
        assert_eq!(
            repr_borrowed(rt, PyDict_GetItemString(d, c"b".as_ptr())),
            "2"
        );

        let mut pos: Py_ssize_t = 0;
        let mut key = null_mut();
        let mut value = null_mut();
        let mut seen = Vec::new();
        while PyDict_Next(d, &raw mut pos, &raw mut key, &raw mut value) != 0 {
            seen.push((pos, repr_borrowed(rt, key), repr_borrowed(rt, value)));
        }
        assert_eq!(
            seen,
            [
                (1, "'a'".to_owned(), "1".to_owned()),
                (2, "'b'".to_owned(), "2".to_owned())
            ]
        );

        let missing = text(rt, "zz");
        assert!(PyDict_GetItemWithError(d, missing).is_null());
        assert!(!rt.is_pending());
        refcnt::decref(missing);
        assert_eq!(PyDict_DelItemString(d, c"zz".as_ptr()), -1);
        assert_eq!(take_message(rt), "KeyError: 'zz'");
        let unhashable = PyList_New(0);
        assert!(PyDict_GetItem(d, unhashable).is_null());
        assert!(
            !rt.is_pending(),
            "PyDict_GetItem reports errors as unraisable"
        );
        assert_eq!(PyDict_Contains(unhashable, unhashable), -1);
        assert_eq!(
            take_message(rt),
            "SystemError: Objects/dictobject.c:5251: bad argument to internal function"
        );

        let a = text(rt, "a");
        let mut popped = null_mut();
        assert_eq!(PyDict_Pop(d, a, &raw mut popped), 1);
        assert_eq!(repr_of(rt, popped), "1");
        assert_eq!(PyDict_Pop(d, a, &raw mut popped), 0);
        assert!(popped.is_null());

        let other_value = dict::new(rt).expect("dict");
        let other_dict = Gc::<dict::Dict>::downcast(other_value).expect("a dict");
        let b = string::from_str(rt, "b").expect("str");
        let c = string::from_str(rt, "c").expect("str");
        dict::setitem(rt, other_dict, b, Value::int(9).expect("int")).expect("store");
        dict::setitem(rt, other_dict, c, Value::int(3).expect("int")).expect("store");
        let other = mirror::new_ref(rt, other_value);
        assert_eq!(PyDict_Merge(d, other, 0), 0);
        assert_eq!(repr_borrowed(rt, d), "{'b': 2, 'c': 3}");
        assert_eq!(PyDict_Merge(d, other, 2), -1);
        assert_eq!(take_message(rt), "KeyError: 'b'");

        let frozen = PyFrozenDict_New(d);
        assert_eq!(PyDict_Size(frozen), 2);
        assert_eq!(PyDict_SetItem(frozen, a, a), -1);
        assert_eq!(
            take_message(rt),
            "TypeError: frozendict object does not support item assignment"
        );
        refcnt::decref(frozen);

        let id = PyDict_AddWatcher(Some(count_events));
        assert!(id >= 3, "ids 0-2 are CPython's");
        EVENTS.store(0, Ordering::SeqCst);
        assert_eq!(PyDict_Watch(id, d), 0);
        assert_eq!(PyDict_SetItem(d, a, a), 0);
        assert_eq!(PyDict_DelItemString(d, c"a".as_ptr()), 0);
        assert_eq!(EVENTS.load(Ordering::SeqCst), 2);
        assert_eq!(PyDict_Unwatch(id, d), 0);
        assert_eq!(PyDict_SetItem(d, a, a), 0);
        assert_eq!(EVENTS.load(Ordering::SeqCst), 2);
        assert_eq!(PyDict_Watch(id, unhashable), -1);
        assert_eq!(take_message(rt), "ValueError: Cannot watch non-dictionary");
        assert_eq!(PyDict_ClearWatcher(id), 0);
        assert_eq!(PyDict_ClearWatcher(id), -1);
        assert_eq!(
            take_message(rt),
            format!("ValueError: No dict watcher set for ID {id}")
        );
        refcnt::decref(a);
        refcnt::decref(other);
        refcnt::decref(unhashable);
        refcnt::decref(d);
    }
}

#[test]
fn sets_and_cells_follow_cpython() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut interp = interpreter(false);
    let vm = interp.main_context_mut();
    let rt = &mut vm.rt;
    // SAFETY: the C API is bound to this interpreter on this thread.
    unsafe {
        let s = PySet_New(null_mut());
        let one = int(rt, 1);
        let two = int(rt, 2);
        assert_eq!(PySet_Add(s, one), 0);
        assert_eq!(PySet_Add(s, two), 0);
        assert_eq!(PySet_Contains(s, one), 1);
        assert_eq!(PySet_Discard(s, one), 1);
        assert_eq!(PySet_Discard(s, one), 0);
        assert_eq!(PySet_Size(s), 1);
        assert_eq!(repr_of(rt, PySet_Pop(s)), "2");
        assert!(PySet_Pop(s).is_null());
        assert_eq!(take_message(rt), "KeyError: 'pop from an empty set'");
        let unhashable = PyList_New(0);
        assert_eq!(PySet_Add(s, unhashable), -1);
        assert_eq!(
            take_message(rt),
            "TypeError: cannot use 'list' as a set element (unhashable type: 'list')"
        );

        let frozen = PyFrozenSet_New(null_mut());
        let five = int(rt, 5);
        assert_eq!(PySet_Add(frozen, five), 0);
        assert_eq!(repr_borrowed(rt, frozen), "frozenset({5})");
        assert_eq!(PySet_Clear(frozen), -1);
        assert_eq!(
            take_message(rt),
            "SystemError: Objects/setobject.c:3052: bad argument to internal function"
        );
        let mut pos: Py_ssize_t = 0;
        let mut key = null_mut();
        let mut hash: Py_hash_t = 0;
        assert_eq!(
            _PySet_NextEntry(frozen, &raw mut pos, &raw mut key, &raw mut hash),
            1
        );
        assert_eq!((repr_borrowed(rt, key), hash), ("5".to_owned(), 5));
        assert_eq!(
            _PySet_NextEntry(frozen, &raw mut pos, &raw mut key, &raw mut hash),
            0
        );
        for op in [s, one, two, unhashable, frozen, five] {
            refcnt::decref(op);
        }

        let cell = PyCell_New(null_mut());
        assert!(PyCell_Get(cell).is_null());
        assert!(!rt.is_pending());
        let seven = int(rt, 7);
        assert_eq!(PyCell_Set(cell, seven), 0);
        refcnt::decref(seven);
        assert_eq!(repr_borrowed(rt, _PyX2_CellGet(cell)), "7");
        assert_eq!(repr_of(rt, PyCell_Get(cell)), "7");
        let t = PyTuple_New(0);
        assert!(PyCell_Get(t).is_null());
        assert_eq!(
            take_message(rt),
            "SystemError: Objects/cellobject.c:59: bad argument to internal function"
        );
        refcnt::decref(t);
        refcnt::decref(cell);
    }
}

/// A list and a dict of fresh heap objects, as new C references; nothing else refers to the
/// items.
///
/// # Safety
/// C API bound on this thread.
unsafe fn heap_containers(rt: &mut Rt) -> (*mut PyObject, *mut PyObject) {
    let first = string::from_str(rt, "first item").expect("str");
    let pair = tuple::from_slice(rt, &[first, first]).expect("tuple");
    let values = list::from_slice(rt, &[pair, first]).expect("list");
    let mapping = dict::new(rt).expect("dict");
    let key = string::from_str(rt, "key").expect("str");
    let stored = tuple::from_slice(rt, &[key]).expect("tuple");
    let table = Gc::<dict::Dict>::downcast(mapping).expect("a dict");
    dict::setitem(rt, table, key, stored).expect("store");
    // SAFETY: caller contract.
    unsafe { (mirror::new_ref(rt, values), mirror::new_ref(rt, mapping)) }
}

#[test]
fn borrowed_container_items_survive_gc_stress() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut interp = interpreter(true);
    let vm = interp.main_context_mut();
    let rt = &mut vm.rt;
    // SAFETY: the C API is bound to this interpreter on this thread.
    unsafe {
        let (values, mapping) = heap_containers(rt);
        let item = PyList_GetItem(values, 0);
        let items = _PyX2_ListItems(values);
        let found = PyDict_GetItemString(mapping, c"key".as_ptr());
        let mut pos: Py_ssize_t = 0;
        let mut key = null_mut();
        let mut value = null_mut();
        assert_eq!(
            PyDict_Next(mapping, &raw mut pos, &raw mut key, &raw mut value),
            1
        );
        let cell = PyCell_New(item);
        let content = _PyX2_CellGet(cell);
        for _ in 0..64 {
            string::from_str(rt, "garbage to trigger collections").expect("str");
        }
        rt.collect();
        assert_eq!(repr_borrowed(rt, item), "('first item', 'first item')");
        assert_eq!(repr_borrowed(rt, *items.add(1)), "'first item'");
        assert_eq!(repr_borrowed(rt, found), "('key',)");
        assert_eq!(repr_borrowed(rt, key), "'key'");
        assert_eq!(repr_borrowed(rt, value), "('key',)");
        assert_eq!(repr_borrowed(rt, content), "('first item', 'first item')");
        for op in [cell, mapping, values] {
            refcnt::decref(op);
        }
    }
}
