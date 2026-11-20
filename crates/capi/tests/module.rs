//! Modules (W6): module objects and their accessors, `PyModule_Add*`, single- and multi-phase
//! creation, the module slot iterator's checks, module state and `m_free` at module death,
//! `PyModuleDef_Init` and `PyState_*`. Messages are CPython 3.15.2's (`capi/tests/w6_module.c`
//! checks the same paths byte for byte through the harness).

use core::ffi::{CStr, c_char, c_int, c_long, c_void};
use core::ptr::null_mut;
use core::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};

use abi::Value;
use capi::ffi::{
    _Py_STATIC_IMMORTAL_INITIAL_REFCNT, Py_mod_abi, Py_mod_doc, Py_mod_exec, Py_mod_state_free,
    Py_mod_state_size, Py_ssize_t, PyABIInfo, PyABIInfo_GIL, PyModuleDef, PyModuleDef_Base,
    PyModuleDef_Slot, PyObject, PySlot, PySlot_value, PyTypeObject,
};
use capi::{mirror, refcnt};
use objects::dict::{self, Dict};
use objects::string::{self, Str};
use objects::{Gc, Rt, repr};
use vm::{Interpreter, VmConfig};

unsafe extern "C" {
    static mut PyModuleDef_Type: PyTypeObject;
    fn PyModule_New(name: *const c_char) -> *mut PyObject;
    fn PyModule_GetDict(m: *mut PyObject) -> *mut PyObject;
    fn PyModule_GetName(m: *mut PyObject) -> *const c_char;
    fn PyModule_GetNameObject(m: *mut PyObject) -> *mut PyObject;
    fn PyModule_GetFilenameObject(m: *mut PyObject) -> *mut PyObject;
    fn PyModule_GetState(m: *mut PyObject) -> *mut c_void;
    fn PyModule_GetDef(m: *mut PyObject) -> *mut PyModuleDef;
    fn PyModule_GetStateSize(m: *mut PyObject, size: *mut Py_ssize_t) -> c_int;
    fn PyModule_GetToken(m: *mut PyObject, token: *mut *mut c_void) -> c_int;
    fn PyModule_AddIntConstant(m: *mut PyObject, name: *const c_char, value: c_long) -> c_int;
    fn PyModule_AddStringConstant(
        m: *mut PyObject,
        name: *const c_char,
        value: *const c_char,
    ) -> c_int;
    fn PyModule_AddObjectRef(m: *mut PyObject, name: *const c_char, value: *mut PyObject) -> c_int;
    fn PyModule_Add(m: *mut PyObject, name: *const c_char, value: *mut PyObject) -> c_int;
    fn PyModule_FromSlotsAndSpec(slots: *const PySlot, spec: *mut PyObject) -> *mut PyObject;
    fn PyModule_Exec(m: *mut PyObject) -> c_int;
    fn PyModule_Create2(def: *mut PyModuleDef, api: c_int) -> *mut PyObject;
    fn PyModuleDef_Init(def: *mut PyModuleDef) -> *mut PyObject;
    fn PyState_FindModule(def: *mut PyModuleDef) -> *mut PyObject;
    fn PyState_AddModule(m: *mut PyObject, def: *mut PyModuleDef) -> c_int;
    fn PyState_RemoveModule(def: *mut PyModuleDef) -> c_int;
    fn PyABIInfo_Check(info: *mut PyABIInfo, name: *const c_char) -> c_int;
    fn PyImport_GetMagicNumber() -> c_long;
    fn PyImport_GetMagicTag() -> *const c_char;
    fn PyImport_ImportFrozenModule(name: *const c_char) -> c_int;
    fn PySys_GetObject(name: *const c_char) -> *mut PyObject;
    fn PySys_GetAttrString(name: *const c_char) -> *mut PyObject;
}

/// The tests take turns with the process-wide C API statics.
static LOCK: Mutex<()> = Mutex::new(());

/// Runs `body` on a fresh interpreter with the C API bound (no call scope: exported functions
/// reach the runtime through the published pointer; the test uses it only between calls).
fn with_capi(body: impl FnOnce(&mut Rt)) {
    let _guard = LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let mut interp = Interpreter::new(VmConfig::default()).expect("interpreter");
    let vm = interp.main_context_mut();
    capi::init(vm).expect("C API init");
    body(&mut vm.rt);
}

/// `Type: message` of the pending exception, which is cleared.
fn error(rt: &mut Rt) -> String {
    if !rt.is_pending() {
        return String::from("<no exception>");
    }
    let exception = rt.take_exception();
    let name = rt.type_name(exception).to_string();
    let shown = repr::to_str(rt, exception).expect("str()");
    format!("{name}: {}", *Gc::<Str>::downcast(shown).expect("a str"))
}

fn text(op: *const c_char) -> String {
    assert!(!op.is_null());
    // SAFETY: a NUL-terminated string from the C API.
    unsafe { CStr::from_ptr(op) }.to_string_lossy().into_owned()
}

fn value(rt: &mut Rt, op: *mut PyObject) -> Value {
    assert!(!op.is_null(), "unexpected NULL: {}", error(rt));
    // SAFETY: a valid object.
    unsafe { mirror::value(rt, op) }.expect("value")
}

/// `module.__dict__[key]` through `PyModule_GetDict`.
fn lookup(rt: &mut Rt, module: *mut PyObject, key: &str) -> Option<Value> {
    // SAFETY: a module object.
    let dict_op = unsafe { PyModule_GetDict(module) };
    let namespace = Gc::<Dict>::downcast(value(rt, dict_op)).expect("a dict");
    let key = string::from_str(rt, key).expect("str");
    dict::lookup(rt, namespace, key).expect("lookup")
}

/// A spec-like object: a module whose `name` attribute is `name`.
fn spec(rt: &mut Rt, name: &str) -> *mut PyObject {
    let spec_name = string::from_str(rt, "spec").expect("str");
    let module = vm::module::new(rt, spec_name).expect("module");
    let key = string::from_str(rt, "name").expect("str");
    let name = string::from_str(rt, name).expect("str");
    dict::setitem(rt, vm::module::namespace(module), key, name).expect("setitem");
    let module = module.value(rt);
    // SAFETY: the C API is initialized on this thread.
    unsafe { mirror::new_ref(rt, module) }
}

const fn data_slot(id: c_int, ptr: *mut c_void) -> PySlot {
    PySlot {
        sl_id: id as u16,
        sl_flags: 0,
        sl_reserved: 0,
        sl_value: PySlot_value { sl_ptr: ptr },
    }
}

const fn size_slot(id: c_int, size: Py_ssize_t) -> PySlot {
    PySlot {
        sl_id: id as u16,
        sl_flags: 0,
        sl_reserved: 0,
        sl_value: PySlot_value { sl_size: size },
    }
}

const fn end_slot() -> PySlot {
    data_slot(0, null_mut())
}

static mut ABI: PyABIInfo = PyABIInfo {
    abiinfo_major_version: 1,
    abiinfo_minor_version: 0,
    flags: PyABIInfo_GIL,
    build_version: 0x030f_02f0,
    abi_version: 0x030f_02f0,
};

fn abi_slot() -> PySlot {
    data_slot(Py_mod_abi, (&raw mut ABI).cast())
}

static EXECS: AtomicUsize = AtomicUsize::new(0);
static FREES: AtomicUsize = AtomicUsize::new(0);

unsafe extern "C" fn exec_module(module: *mut PyObject) -> c_int {
    EXECS.fetch_add(1, Ordering::SeqCst);
    // SAFETY: a module with 16 bytes of state.
    unsafe {
        let state = PyModule_GetState(module).cast::<u64>();
        assert!(!state.is_null());
        *state = 7;
        PyModule_AddIntConstant(module, c"EXECUTED".as_ptr(), 1)
    }
}

unsafe extern "C" fn free_module(_module: *mut c_void) {
    FREES.fetch_add(1, Ordering::SeqCst);
}

fn exec_slot() -> PySlot {
    data_slot(Py_mod_exec, exec_module as *mut c_void)
}

#[test]
fn module_objects_and_accessors() {
    with_capi(|rt| {
        // SAFETY: valid arguments; results are checked.
        unsafe {
            let m = PyModule_New(c"pkg.sub".as_ptr());
            assert!(!m.is_null(), "{}", error(rt));
            assert_eq!(text(PyModule_GetName(m)), "pkg.sub");
            let name = value(rt, PyModule_GetNameObject(m));
            assert_eq!(
                Gc::<Str>::downcast(name).expect("str").to_string(),
                "pkg.sub"
            );
            let dict_a = PyModule_GetDict(m);
            assert_eq!(dict_a, PyModule_GetDict(m));
            assert!(lookup(rt, m, "__doc__").is_some_and(Value::is_none));
            assert!(PyModule_GetState(m).is_null() && !rt.is_pending());
            assert!(PyModule_GetDef(m).is_null() && !rt.is_pending());
            let mut size: Py_ssize_t = 99;
            assert_eq!(PyModule_GetStateSize(m, &raw mut size), 0);
            assert_eq!(size, 0);
            assert!(PyModule_GetFilenameObject(m).is_null());
            assert_eq!(error(rt), "SystemError: module filename missing");

            let number = mirror::new_ref(rt, Value::int(5).expect("int"));
            assert!(PyModule_GetDict(number).is_null());
            assert_eq!(
                error(rt),
                "SystemError: Objects/moduleobject.c:833: bad argument to internal function"
            );
            assert!(PyModule_GetName(number).is_null());
            assert_eq!(
                error(rt),
                "TypeError: bad argument type for built-in operation"
            );
            let mut token: *mut c_void = core::ptr::dangling_mut();
            assert_eq!(PyModule_GetToken(number, &raw mut token), -1);
            assert!(token.is_null());
            assert_eq!(error(rt), "TypeError: expected module, got int");
            refcnt::decref(number);
            refcnt::decref(m);
        }
    });
}

#[test]
fn adding_to_modules() {
    with_capi(|rt| {
        // SAFETY: valid arguments; results are checked.
        unsafe {
            let m = PyModule_New(c"target".as_ptr());
            assert_eq!(PyModule_AddIntConstant(m, c"INT".as_ptr(), -7), 0);
            assert_eq!(
                PyModule_AddStringConstant(m, c"TEXT".as_ptr(), c"caf\xc3\xa9".as_ptr()),
                0
            );
            let three = mirror::new_ref(rt, Value::int(3).expect("int"));
            assert_eq!(PyModule_Add(m, c"ADDED".as_ptr(), three), 0);
            assert_eq!(lookup(rt, m, "INT"), Value::int(-7));
            let shown = lookup(rt, m, "TEXT").expect("TEXT");
            assert_eq!(Gc::<Str>::downcast(shown).expect("str").to_string(), "café");
            assert_eq!(lookup(rt, m, "ADDED"), Value::int(3));

            let number = mirror::new_ref(rt, Value::int(1).expect("int"));
            assert_eq!(PyModule_AddObjectRef(number, c"X".as_ptr(), number), -1);
            assert_eq!(
                error(rt),
                "TypeError: PyModule_AddObjectRef() first argument must be a module"
            );
            assert_eq!(PyModule_AddObjectRef(m, c"X".as_ptr(), null_mut()), -1);
            assert_eq!(
                error(rt),
                "SystemError: PyModule_AddObjectRef() must be called with an exception raised if value is NULL"
            );
            refcnt::decref(number);
            refcnt::decref(m);
        }
    });
}

#[test]
fn multi_phase_from_slots_with_state_and_exec() {
    with_capi(|rt| {
        EXECS.store(0, Ordering::SeqCst);
        let slots = [
            abi_slot(),
            data_slot(Py_mod_doc, c"slot doc".as_ptr().cast_mut().cast()),
            size_slot(Py_mod_state_size, 16),
            exec_slot(),
            end_slot(),
        ];
        let spec = spec(rt, "slotmod");
        // SAFETY: valid slot array and spec.
        unsafe {
            let m = PyModule_FromSlotsAndSpec(slots.as_ptr(), spec);
            assert!(!m.is_null(), "{}", error(rt));
            assert_eq!(text(PyModule_GetName(m)), "slotmod");
            let mut size: Py_ssize_t = 0;
            assert_eq!(PyModule_GetStateSize(m, &raw mut size), 0);
            assert_eq!(size, 16);
            assert!(PyModule_GetState(m).is_null());
            assert_eq!(PyModule_Exec(m), 0, "{}", error(rt));
            assert_eq!(EXECS.load(Ordering::SeqCst), 1);
            assert_eq!(*PyModule_GetState(m).cast::<u64>(), 7);
            // CPython's PyModule_Exec runs the exec slot again (only `_imp.exec_dynamic`
            // skips modules whose state exists).
            assert_eq!(PyModule_Exec(m), 0);
            assert_eq!(EXECS.load(Ordering::SeqCst), 2);
            assert_eq!(lookup(rt, m, "EXECUTED"), Value::int(1));
            let doc = lookup(rt, m, "__doc__").expect("doc");
            assert_eq!(
                Gc::<Str>::downcast(doc).expect("str").to_string(),
                "slot doc"
            );
            refcnt::decref(m);
            refcnt::decref(spec);
        }
    });
}

#[test]
fn slot_errors_match_cpython() {
    with_capi(|rt| {
        let spec = spec(rt, "bad");
        let cases: [(Vec<PySlot>, &str); 5] = [
            (
                vec![exec_slot(), end_slot()],
                "SystemError: module bad does not define Py_mod_abi, which is mandatory for modules defined from slots only.",
            ),
            (
                vec![abi_slot(), exec_slot(), exec_slot(), end_slot()],
                "SystemError: module bad has multiple Py_mod_exec slots",
            ),
            (
                vec![abi_slot(), size_slot(Py_mod_state_size, -1), end_slot()],
                "SystemError: module bad: m_size may not be negative for multi-phase initialization",
            ),
            (
                vec![
                    abi_slot(),
                    data_slot(56, c"x".as_ptr().cast_mut().cast()),
                    end_slot(),
                ],
                "SystemError: invalid module slot 56 (Py_tp_doc)",
            ),
            (
                vec![
                    abi_slot(),
                    data_slot(Py_mod_doc, c"a".as_ptr().cast_mut().cast()),
                    data_slot(Py_mod_doc, c"b".as_ptr().cast_mut().cast()),
                    end_slot(),
                ],
                "SystemError: module bad has multiple Py_mod_doc (101) slots",
            ),
        ];
        for (slots, expected) in cases {
            // SAFETY: valid slot array and spec.
            let m = unsafe { PyModule_FromSlotsAndSpec(slots.as_ptr(), spec) };
            assert!(m.is_null());
            assert_eq!(error(rt), expected);
        }
        // SAFETY: as above.
        unsafe {
            assert!(PyModule_FromSlotsAndSpec(core::ptr::null(), spec).is_null());
            assert_eq!(
                error(rt),
                "SystemError: PyModule_FromSlotsAndSpec called with NULL slots"
            );
            refcnt::decref(spec);
        }
    });
}

/// Creates and executes a module with freeing state, then drops every C reference to it.
#[inline(never)]
fn create_dying_module(rt: &mut Rt) {
    let slots = [
        abi_slot(),
        size_slot(Py_mod_state_size, 8),
        data_slot(Py_mod_state_free, free_module as *mut c_void),
        end_slot(),
    ];
    let spec = spec(rt, "dying");
    // SAFETY: valid slot array and spec.
    unsafe {
        let m = PyModule_FromSlotsAndSpec(slots.as_ptr(), spec);
        assert!(!m.is_null(), "{}", error(rt));
        assert_eq!(PyModule_Exec(m), 0);
        refcnt::decref(m);
        refcnt::decref(spec);
    }
}

#[test]
fn module_state_is_freed_when_the_module_dies() {
    let _guard = LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let mut interp = Interpreter::new(VmConfig::default()).expect("interpreter");
    let vm = interp.main_context_mut();
    capi::init(vm).expect("C API init");
    FREES.store(0, Ordering::SeqCst);
    create_dying_module(&mut vm.rt);
    assert_eq!(FREES.load(Ordering::SeqCst), 0);
    // Stale native-stack words may keep the module alive for a collection (gc.md).
    for _ in 0..5 {
        vm.rt.collect();
        vm.service_collector_queues().expect("queues");
        if FREES.load(Ordering::SeqCst) == 1 {
            break;
        }
    }
    assert_eq!(FREES.load(Ordering::SeqCst), 1);
}

static mut LEGACY_SLOTS: [PyModuleDef_Slot; 1] = [PyModuleDef_Slot::SENTINEL];

static mut DEF: PyModuleDef = PyModuleDef {
    m_base: PyModuleDef_Base {
        ob_base: PyObject {
            ob_refcnt: _Py_STATIC_IMMORTAL_INITIAL_REFCNT,
            ob_type: null_mut(),
        },
        m_init: None,
        m_index: 0,
        m_copy: null_mut(),
    },
    m_name: c"w6_single".as_ptr(),
    m_doc: c"single doc".as_ptr(),
    m_size: 8,
    m_methods: null_mut(),
    m_slots: null_mut(),
    m_traverse: None,
    m_clear: None,
    m_free: None,
};

static mut DEF_WITH_SLOTS: PyModuleDef = PyModuleDef {
    m_base: PyModuleDef_Base {
        ob_base: PyObject {
            ob_refcnt: _Py_STATIC_IMMORTAL_INITIAL_REFCNT,
            ob_type: null_mut(),
        },
        m_init: None,
        m_index: 0,
        m_copy: null_mut(),
    },
    m_name: c"w6_slots".as_ptr(),
    m_doc: core::ptr::null(),
    m_size: 0,
    m_methods: null_mut(),
    m_slots: null_mut(),
    m_traverse: None,
    m_clear: None,
    m_free: None,
};

#[test]
fn single_phase_definitions_and_state_registry() {
    with_capi(|rt| {
        // SAFETY: the static definitions are only used by this test (serialized by LOCK).
        unsafe {
            let def = &raw mut DEF;
            let init = PyModuleDef_Init(def);
            assert_eq!(init, def.cast());
            assert_eq!((*def).m_base.ob_base.ob_type, &raw mut PyModuleDef_Type);
            let index = (*def).m_base.m_index;
            assert!(index > 0);
            PyModuleDef_Init(def);
            assert_eq!((*def).m_base.m_index, index);

            let m = PyModule_Create2(def, 1013);
            assert!(!m.is_null(), "{}", error(rt));
            assert_eq!(PyModule_GetDef(m), def);
            assert!(!PyModule_GetState(m).is_null());
            let doc = lookup(rt, m, "__doc__").expect("doc");
            assert_eq!(
                Gc::<Str>::downcast(doc).expect("str").to_string(),
                "single doc"
            );

            assert!(PyState_FindModule(def).is_null());
            assert_eq!(PyState_AddModule(m, def), 0);
            assert_eq!(PyState_FindModule(def), m);
            assert_eq!(PyState_RemoveModule(def), 0);
            assert!(PyState_FindModule(def).is_null());

            let with_slots = &raw mut DEF_WITH_SLOTS;
            (*with_slots).m_slots = (&raw mut LEGACY_SLOTS).cast();
            assert!(PyModule_Create2(with_slots, 1013).is_null());
            assert_eq!(
                error(rt),
                "SystemError: module w6_slots: PyModule_Create is incompatible with m_slots"
            );
            assert_eq!(PyState_AddModule(m, with_slots), -1);
            assert_eq!(
                error(rt),
                "SystemError: PyState_AddModule called on module with slots"
            );
            refcnt::decref(m);
        }
    });
}

#[test]
fn abi_info_check() {
    with_capi(|rt| {
        // SAFETY: valid infos and names.
        unsafe {
            assert_eq!(PyABIInfo_Check(&raw mut ABI, c"abimod".as_ptr()), 0);
            let mut future = PyABIInfo {
                abiinfo_major_version: 1,
                abiinfo_minor_version: 0,
                flags: 0x0003,
                build_version: 0,
                abi_version: 0x0400_0000,
            };
            assert_eq!(PyABIInfo_Check(&raw mut future, c"abimod".as_ptr()), -1);
            assert_eq!(
                error(rt),
                "ImportError: abimod: incompatible future stable ABI version (4.0)"
            );
            assert_eq!(PyABIInfo_Check(null_mut(), c"abimod".as_ptr()), -1);
            assert_eq!(error(rt), "ImportError: abimod: NULL PyABIInfo");
            let mut minor = PyABIInfo {
                abiinfo_major_version: 1,
                abiinfo_minor_version: 0,
                flags: PyABIInfo_GIL,
                build_version: 0,
                abi_version: 0x030e_0000,
            };
            assert_eq!(PyABIInfo_Check(&raw mut minor, core::ptr::null()), -1);
            assert_eq!(error(rt), "ImportError: incompatible ABI version (3.14)");
        }
    });
}

#[test]
fn import_constants_and_sys_without_a_sys_module() {
    with_capi(|rt| {
        // SAFETY: valid C strings; a bare interpreter has no `sys` module.
        unsafe {
            assert_eq!(
                PyImport_GetMagicNumber(),
                c_long::from(vm::source::pyc_magic_number_token())
            );
            assert_eq!(text(PyImport_GetMagicTag()), vm::source::CACHE_TAG);
            assert_eq!(PyImport_ImportFrozenModule(c"__hello__".as_ptr()), 0);
            assert!(PySys_GetObject(c"maxsize".as_ptr()).is_null());
            assert!(!rt.is_pending());
            assert!(PySys_GetAttrString(c"maxsize".as_ptr()).is_null());
            assert_eq!(error(rt), "RuntimeError: no sys module");
        }
    });
}
