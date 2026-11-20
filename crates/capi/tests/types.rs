//! The type bridge (W3): the builtin statics bound at init, `PyType_Ready` of static
//! extension types (numpy's `float64(floating, float)` layout, `tp_new` rules), heap types
//! from specs (negative basic size, special members, slot errors) and mirrors of Python
//! classes (`docs/contracts/capi.md` §8). Values and messages are CPython 3.15.2's
//! (`capi/tests/w3_types.c` checks the full matrix byte for byte through the harness).

use core::ffi::{c_int, c_uint, c_void};
use core::ptr::null_mut;
use std::sync::Mutex;

use abi::Value;
use capi::ffi::{
    _Py_STATIC_IMMORTAL_INITIAL_REFCNT, Py_READONLY, Py_RELATIVE_OFFSET, Py_T_LONG, Py_T_PYSSIZET,
    Py_TPFLAGS_BASETYPE, Py_TPFLAGS_DEFAULT, Py_TPFLAGS_DISALLOW_INSTANTIATION, Py_TPFLAGS_HAVE_GC,
    Py_TPFLAGS_HEAPTYPE, Py_TPFLAGS_IMMUTABLETYPE, Py_TPFLAGS_LONG_SUBCLASS,
    Py_TPFLAGS_MANAGED_DICT, Py_TPFLAGS_READY, Py_tp_doc, Py_tp_members, PyFloatObject,
    PyMemberDef, PyObject, PyType_Slot, PyType_Spec, PyTypeObject, PyVarObject,
};
use capi::types::builtin::{PyBaseObject_Type, PyBool_Type, PyFloat_Type, PyLong_Type};
use capi::types::ready::PyType_Ready;
use capi::types::spec::{PyType_FromSpec, PyType_GetSlot, PyType_GetTypeDataSize};
use capi::types::{PyType_GetFlags, PyType_GetName, PyType_IsSubtype};
use capi::{mirror, refcnt};
use objects::string::{self, Str};
use objects::{BuiltinType, Gc, Rt, Type, call, dict, repr, tuple};
use vm::{Interpreter, VmConfig};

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

/// `"<type>: <message>"` of the pending exception, cleared.
fn take_message(rt: &mut Rt) -> String {
    let exc = rt.take_exception();
    assert!(!exc.is_none(), "an exception is pending");
    let name = rt.type_name(exc).to_string();
    let text = repr::to_str(rt, exc).expect("str of the exception");
    format!("{name}: {}", *Gc::<Str>::downcast(text).expect("a str"))
}

/// The text of a `str` new reference, released.
///
/// # Safety
/// C API bound on this thread; `op` is a new reference to a `str` or null.
unsafe fn text_of(rt: &mut Rt, op: *mut PyObject) -> String {
    assert!(!op.is_null(), "unexpected error: {}", take_message(rt));
    // SAFETY: caller contract.
    let value = unsafe { mirror::steal(rt, op) }.expect("a value");
    Gc::<Str>::downcast(value).expect("a str").to_string()
}

/// The `__name__`s of a type's MRO.
fn mro_names(ty: Gc<Type>) -> Vec<String> {
    objects::mro::mro_types(ty)
        .map(|class| class.display_name().to_string())
        .collect()
}

/// A static type object header as `PyVarObject_HEAD_INIT(NULL, 0)` writes it.
const HEAD: PyVarObject = PyVarObject {
    ob_base: PyObject {
        ob_refcnt: _Py_STATIC_IMMORTAL_INITIAL_REFCNT,
        ob_type: null_mut(),
    },
    ob_size: 0,
};

static mut GENERIC: PyTypeObject = PyTypeObject {
    ob_base: HEAD,
    tp_name: c"m.generic".as_ptr(),
    tp_basicsize: size_of::<PyObject>() as isize,
    tp_flags: Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE,
    ..PyTypeObject::ZERO
};

static mut FLOATING: PyTypeObject = PyTypeObject {
    ob_base: HEAD,
    tp_name: c"m.floating".as_ptr(),
    tp_basicsize: size_of::<PyObject>() as isize,
    tp_flags: Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE,
    ..PyTypeObject::ZERO
};

static mut FLOAT64: PyTypeObject = PyTypeObject {
    ob_base: HEAD,
    tp_name: c"m.float64".as_ptr(),
    tp_basicsize: size_of::<PyFloatObject>() as isize,
    tp_flags: Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE,
    ..PyTypeObject::ZERO
};

#[test]
fn builtin_statics_are_the_x2_builtins() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    let rt = &mut vm.rt;
    // SAFETY: the C API is bound to this interpreter on this thread.
    unsafe {
        let int_tp = &raw mut PyLong_Type;
        assert_eq!(mirror::type_of_c(int_tp), Some(rt.ty(BuiltinType::Int)));
        let flags = PyType_GetFlags(int_tp);
        assert_ne!(flags & Py_TPFLAGS_LONG_SUBCLASS, 0);
        assert_ne!(flags & Py_TPFLAGS_READY, 0);
        assert_ne!(flags & Py_TPFLAGS_IMMUTABLETYPE, 0);
        assert_eq!(flags & Py_TPFLAGS_HEAPTYPE, 0);
        assert_eq!((*int_tp).tp_basicsize, 24);
        assert_eq!((*int_tp).tp_itemsize, 4);
        let float_basic = PyFloat_Type.tp_basicsize;
        assert_eq!(float_basic, 24);
        let big = Value::int(1 << 40).expect("an immediate int");
        let op = mirror::new_ref(rt, big);
        assert_eq!((*op).ob_type, int_tp);
        refcnt::decref(op);
        assert_eq!(PyType_IsSubtype(&raw mut PyBool_Type, int_tp), 1);
        assert_eq!(PyType_IsSubtype(int_tp, &raw mut PyBool_Type), 0);
        assert_eq!(text_of(rt, PyType_GetName(int_tp)), "int");
        assert_eq!(
            (*int_tp).ob_base.ob_base.ob_type,
            &raw mut capi::types::builtin::PyType_Type
        );
    }
}

#[test]
fn ready_static_types_with_two_c_bases() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    let rt = &mut vm.rt;
    // SAFETY: the C API is bound to this interpreter; the statics are only used here.
    unsafe {
        let generic = &raw mut GENERIC;
        let floating = &raw mut FLOATING;
        let float64 = &raw mut FLOAT64;
        (*floating).tp_base = generic;
        (*float64).tp_base = floating;
        assert_eq!(PyType_Ready(generic), 0, "{}", take_message(rt));
        assert_eq!(PyType_Ready(floating), 0, "{}", take_message(rt));
        // generic: no tp_new over object, so instantiation is disallowed.
        assert_ne!((*generic).tp_flags & Py_TPFLAGS_DISALLOW_INSTANTIATION, 0);
        assert_eq!((*floating).tp_flags & Py_TPFLAGS_DISALLOW_INSTANTIATION, 0);
        assert_eq!((*generic).tp_base, &raw mut PyBaseObject_Type);
        let floating_ty = mirror::type_of_c(floating).expect("floating is bound");
        let pair = [floating_ty.value(rt), rt.ty(BuiltinType::Float).value(rt)];
        let bases = tuple::from_slice(rt, &pair).expect("bases tuple");
        (*float64).tp_bases = mirror::new_ref(rt, bases);
        assert_eq!(PyType_Ready(float64), 0, "{}", take_message(rt));
        let ty = mirror::type_of_c(float64).expect("float64 is bound");
        assert_eq!(
            mro_names(ty),
            ["m.float64", "m.floating", "m.generic", "float", "object"]
        );
        // The C base stays CPython's tp_base; the x2 solid base is float.
        assert_eq!((*float64).tp_base, floating);
        assert_eq!(ty.base.get(), Some(rt.ty(BuiltinType::Float)));
        assert_eq!(PyType_IsSubtype(float64, &raw mut PyFloat_Type), 1);
        assert_eq!(PyType_IsSubtype(float64, generic), 1);
        assert_eq!((*float64).tp_flags & Py_TPFLAGS_READY, Py_TPFLAGS_READY);
        // tp_new stays NULL (inherited from floating): calling the type fails.
        let callable = ty.value(rt);
        assert!(call::call(rt, callable, &[], Value::NONE).is_err());
        assert_eq!(
            take_message(rt),
            "TypeError: cannot create 'm.float64' instances"
        );
        // Readying again is a no-op.
        assert_eq!(PyType_Ready(float64), 0);
    }
}

/// The type data of the spec type below.
#[repr(C)]
struct HeapData {
    payload: core::ffi::c_long,
    weaklist: *mut PyObject,
    dict: *mut PyObject,
}

#[test]
fn heap_types_from_specs() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    let rt = &mut vm.rt;
    let mut members = [
        PyMemberDef {
            name: c"payload".as_ptr(),
            r#type: Py_T_LONG,
            offset: core::mem::offset_of!(HeapData, payload) as isize,
            flags: Py_RELATIVE_OFFSET,
            doc: core::ptr::null(),
        },
        PyMemberDef {
            name: c"__weaklistoffset__".as_ptr(),
            r#type: Py_T_PYSSIZET,
            offset: core::mem::offset_of!(HeapData, weaklist) as isize,
            flags: Py_READONLY | Py_RELATIVE_OFFSET,
            doc: core::ptr::null(),
        },
        PyMemberDef::SENTINEL,
    ];
    let mut slots = [
        PyType_Slot {
            slot: Py_tp_members,
            pfunc: members.as_mut_ptr().cast(),
        },
        PyType_Slot {
            slot: Py_tp_doc,
            pfunc: c"Heap(...)\n--\n\nA heap type.".as_ptr().cast_mut().cast(),
        },
        PyType_Slot::SENTINEL,
    ];
    let mut spec = PyType_Spec {
        name: c"pkg.mod.Heap".as_ptr(),
        basicsize: -(size_of::<HeapData>() as c_int),
        itemsize: 0,
        flags: (Py_TPFLAGS_DEFAULT | Py_TPFLAGS_BASETYPE) as c_uint,
        slots: slots.as_mut_ptr(),
    };
    // SAFETY: the C API is bound to this interpreter; the spec outlives the call.
    unsafe {
        let op = PyType_FromSpec(&raw mut spec);
        assert!(!op.is_null(), "{}", take_message(rt));
        let tp = op.cast::<PyTypeObject>();
        assert_ne!((*tp).tp_flags & Py_TPFLAGS_HEAPTYPE, 0);
        // The data is rounded up to `_Alignof(max_align_t)`: 8 on Apple arm64, 16 elsewhere.
        let max_align = if cfg!(all(target_vendor = "apple", target_arch = "aarch64")) {
            8
        } else {
            16
        };
        let data = size_of::<HeapData>().next_multiple_of(max_align) as isize;
        assert_eq!(PyType_GetTypeDataSize(tp), data);
        assert_eq!((*tp).tp_basicsize, 16 + data);
        assert_eq!((*tp).tp_weaklistoffset, 16 + 8);
        assert_eq!(c_str((*tp).tp_name), "pkg.mod.Heap");
        let ty = mirror::type_of_c(tp).expect("bound");
        // x2 stores CPython's tp_name (ADR 0072); the Python-visible names derive from it.
        assert_eq!(ty.display_name().to_string(), "pkg.mod.Heap");
        let class = ty.value(rt);
        for (attr, expected) in [
            ("__name__", "Heap"),
            ("__qualname__", "Heap"),
            ("__module__", "pkg.mod"),
            ("__doc__", "A heap type."),
            ("__text_signature__", "(...)"),
        ] {
            let key = string::from_str(rt, attr).expect("str");
            let value = objects::attribute::getattr(rt, class, key).expect("attribute");
            assert_eq!(
                Gc::<Str>::downcast(value).expect("str").to_string(),
                expected,
                "{attr}"
            );
        }
        let ns = Gc::<objects::dict::Dict>::downcast(ty.dict.get()).expect("a dict");
        let weak_key = string::from_str(rt, "__weaklistoffset__").expect("str");
        assert!(dict::lookup(rt, ns, weak_key).expect("lookup").is_none());
        assert!(!PyType_GetSlot(tp, Py_tp_doc).is_null());
        assert!(PyType_GetSlot(tp, 95).is_null());
        assert_eq!(
            take_message(rt),
            "SystemError: invalid PyType_GetSlot slot 95 (Py_tp_name)"
        );
        refcnt::decref(op);
    }
    let mut bad_slots = [
        PyType_Slot {
            slot: 200,
            pfunc: null_mut::<c_void>(),
        },
        PyType_Slot::SENTINEL,
    ];
    let mut bad = PyType_Spec {
        name: c"pkg.Bad".as_ptr(),
        basicsize: 0,
        itemsize: 0,
        flags: Py_TPFLAGS_DEFAULT as c_uint,
        slots: bad_slots.as_mut_ptr(),
    };
    // SAFETY: as above.
    unsafe {
        assert!(PyType_FromSpec(&raw mut bad).is_null());
    }
    assert_eq!(take_message(rt), "SystemError: unknown type slot ID 200");
}

/// The text of a C string.
///
/// # Safety
/// `text` is NUL-terminated.
unsafe fn c_str(text: *const core::ffi::c_char) -> String {
    // SAFETY: caller contract.
    unsafe { core::ffi::CStr::from_ptr(text) }
        .to_string_lossy()
        .into_owned()
}

#[test]
fn mirrors_of_python_classes() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    let rt = &mut vm.rt;
    let name = string::from_str(rt, "P").expect("str");
    let object = rt.ty(BuiltinType::Object).value(rt);
    let bases = tuple::from_slice(rt, &[object]).expect("tuple");
    let namespace = objects::dict::new(rt).expect("dict");
    let metatype = rt.ty(BuiltinType::Type).value(rt);
    let class = call::call(rt, metatype, &[name, bases, namespace], Value::NONE).expect("class");
    // SAFETY: the C API is bound to this interpreter.
    unsafe {
        let op = mirror::new_ref(rt, class);
        assert!(!op.is_null(), "{}", take_message(rt));
        let tp = op.cast::<PyTypeObject>();
        let flags = (*tp).tp_flags;
        assert_ne!(flags & Py_TPFLAGS_HEAPTYPE, 0);
        assert_ne!(flags & Py_TPFLAGS_HAVE_GC, 0);
        assert_ne!(flags & Py_TPFLAGS_MANAGED_DICT, 0);
        assert_eq!((*tp).tp_basicsize, 16);
        assert_eq!((*tp).tp_base, &raw mut PyBaseObject_Type);
        assert_eq!(c_str((*tp).tp_name), "P");
        assert_eq!(text_of(rt, PyType_GetName(tp)), "P");
        // The same mirror on every crossing.
        let again = mirror::new_ref(rt, class);
        assert_eq!(again, op);
        refcnt::decref(again);
        refcnt::decref(op);
    }
}
