//! `pycapsule.h`: capsules wrapping a C pointer, a name, a context and a destructor.
//!
//! A capsule is an x2 object of the native type `PyCapsule` (bound to the exported static
//! `PyCapsule_Type`); its fields live in the object's payload and C sees it through an
//! ordinary mirror. The destructor runs from the type's `__del__` finalizer, inside a call
//! scope, with the capsule's C object (ADR 0070: at the next safe point after the capsule
//! became unreachable rather than at its last C reference).

use core::cell::Cell;
use core::ffi::{CStr, c_char, c_int, c_void};
use core::ptr::{self, null_mut};

use abi::Value;
use objects::native::{self, NativeObject};
use objects::typeops::{self, StaticTypeSpec};
use objects::{Exc, MethodDef, NativeFn, PyResult, Raised, Rt, TypeFlags, attribute, string};

use crate::CallScope;
use crate::ffi::{
    Py_TPFLAGS_DEFAULT, Py_TPFLAGS_DISALLOW_INSTANTIATION, Py_TPFLAGS_IMMUTABLETYPE, PyObject,
    PyTypeObject,
};
use crate::mirror::{self, ret};
use crate::unicode::c_bytes;

/// C `PyCapsule_Destructor`.
#[expect(non_camel_case_types, reason = "the CPython C API name")]
pub type PyCapsule_Destructor = Option<unsafe extern "C" fn(*mut PyObject)>;

const CAPSULE_DOC: &str = "Capsule objects let you wrap a C \"void *\" pointer in a Python\nobject.  They're a way of passing data through the Python interpreter\nwithout creating your own custom type.\n\nCapsules are used for communication between extension modules.\nThey provide a way for an extension module to export a C interface\nto other extension modules, so that extension modules can use the\nPython import mechanism to link to one another.\n";

/// `PyCapsule_Type`: the C face of x2's `PyCapsule` type.
#[unsafe(no_mangle)]
pub static mut PyCapsule_Type: PyTypeObject = PyTypeObject {
    tp_name: c"PyCapsule".as_ptr(),
    tp_basicsize: size_of::<PyObject>() as isize,
    tp_flags: Py_TPFLAGS_DEFAULT | Py_TPFLAGS_IMMUTABLETYPE | Py_TPFLAGS_DISALLOW_INSTANTIATION,
    tp_doc: c"Capsule objects let you wrap a C \"void *\" pointer in a Python\nobject.  They're a way of passing data through the Python interpreter\nwithout creating your own custom type.\n\nCapsules are used for communication between extension modules.\nThey provide a way for an extension module to export a C interface\nto other extension modules, so that extension modules can use the\nPython import mechanism to link to one another.\n".as_ptr(),
    ..crate::types::STATIC_TYPE_INIT
};

/// The payload of a capsule.
struct Capsule {
    pointer: Cell<*mut c_void>,
    name: Cell<*const c_char>,
    context: Cell<*mut c_void>,
    destructor: Cell<PyCapsule_Destructor>,
}

// SAFETY: the payload holds only C pointers (no GC values); its drop releases nothing.
unsafe impl NativeObject for Capsule {}

/// Creates the x2 `PyCapsule` type and binds `PyCapsule_Type` to it.
pub(crate) fn init(rt: &mut Rt) -> PyResult<()> {
    let ty = typeops::new_static_type(
        rt,
        &StaticTypeSpec {
            name: "PyCapsule",
            module: "builtins",
            doc: Some(CAPSULE_DOC),
            layout: native::layout(0),
            flags: TypeFlags::DISALLOW_INSTANTIATION,
            methods: METHODS,
        },
        &[],
    )?;
    // SAFETY: the static is only touched on the interpreter thread; W3's adoption fills the
    // remaining fields and binds it.
    unsafe { crate::types::adopt_static(rt, &raw mut PyCapsule_Type, ty) }
}

/// The capsule behind `op`, or `ValueError("<function> called with invalid PyCapsule
/// object")` (also for a capsule whose pointer is NULL).
unsafe fn capsule_value(rt: &mut Rt, op: *mut PyObject, function: &str) -> PyResult<Value> {
    let value = if op.is_null() {
        None
    } else {
        // SAFETY: valid object (caller contract).
        if let Ok(value) = unsafe { mirror::value(rt, op) } {
            Some(value)
        } else {
            rt.clear_exception();
            None
        }
    };
    match value {
        Some(value)
            if native::get::<Capsule>(&value).is_some_and(|c| !c.pointer.get().is_null()) =>
        {
            Ok(value)
        }
        _ => Err(invalid(rt, function)),
    }
}

/// `ValueError("<function> called with invalid PyCapsule object")`.
fn invalid(rt: &mut Rt, function: &str) -> Raised {
    rt.raise(
        Exc::ValueError,
        format!("{function} called with invalid PyCapsule object"),
    )
}

/// The payload of a validated capsule value.
fn payload(value: &Value) -> &Capsule {
    native::get::<Capsule>(value).expect("validated capsule")
}

/// CPython's `name_matches`: both NULL, or equal C strings.
unsafe fn name_matches(name1: *const c_char, name2: *const c_char) -> bool {
    match (name1.is_null(), name2.is_null()) {
        (true, true) => true,
        (false, false) => {
            // SAFETY: valid C strings (caller contract).
            unsafe { CStr::from_ptr(name1) == CStr::from_ptr(name2) }
        }
        _ => false,
    }
}

/// `PyCapsule_New`: a capsule of a non-NULL pointer (new reference).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyCapsule_New(
    pointer: *mut c_void,
    name: *const c_char,
    destructor: PyCapsule_Destructor,
) -> *mut PyObject {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        if pointer.is_null() {
            return Err(rt.raise(Exc::ValueError, "PyCapsule_New called with null pointer"));
        }
        // SAFETY: `init` bound the static type.
        let Some(ty) = (unsafe { mirror::type_of_c(&raw mut PyCapsule_Type) }) else {
            return Err(rt.raise(Exc::SystemError, "PyCapsule_Type is not ready"));
        };
        native::alloc(
            rt,
            ty,
            Capsule {
                pointer: Cell::new(pointer),
                name: Cell::new(name),
                context: Cell::new(null_mut()),
                destructor: Cell::new(destructor),
            },
        )
    })();
    // SAFETY: after init.
    unsafe { ret(rt, result) }
}

/// `PyCapsule_GetPointer`: the pointer, when `name` matches the capsule's name.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyCapsule_GetPointer(
    capsule: *mut PyObject,
    name: *const c_char,
) -> *mut c_void {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: null or valid object (C contract).
    let Ok(value) = (unsafe { capsule_value(rt, capsule, "PyCapsule_GetPointer") }) else {
        return null_mut();
    };
    let capsule = payload(&value);
    // SAFETY: valid or null C strings.
    if !unsafe { name_matches(capsule.name.get(), name) } {
        let _ = rt.raise(
            Exc::ValueError,
            "PyCapsule_GetPointer called with incorrect name",
        );
        return null_mut();
    }
    capsule.pointer.get()
}

/// `PyCapsule_GetName`: the capsule's name (may be NULL without an error).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyCapsule_GetName(capsule: *mut PyObject) -> *const c_char {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: null or valid object (C contract).
    match unsafe { capsule_value(rt, capsule, "PyCapsule_GetName") } {
        Ok(value) => payload(&value).name.get(),
        Err(_) => ptr::null(),
    }
}

/// `PyCapsule_GetContext`: the capsule's context (may be NULL without an error).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyCapsule_GetContext(capsule: *mut PyObject) -> *mut c_void {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: null or valid object (C contract).
    match unsafe { capsule_value(rt, capsule, "PyCapsule_GetContext") } {
        Ok(value) => payload(&value).context.get(),
        Err(_) => null_mut(),
    }
}

/// `PyCapsule_GetDestructor`: the capsule's destructor (may be NULL without an error).
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyCapsule_GetDestructor(capsule: *mut PyObject) -> PyCapsule_Destructor {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: null or valid object (C contract).
    match unsafe { capsule_value(rt, capsule, "PyCapsule_GetDestructor") } {
        Ok(value) => payload(&value).destructor.get(),
        Err(_) => None,
    }
}

/// `PyCapsule_IsValid`: 1 for a valid capsule whose name matches; never raises.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyCapsule_IsValid(capsule: *mut PyObject, name: *const c_char) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: null or valid object (C contract).
    if let Ok(value) = unsafe { capsule_value(rt, capsule, "PyCapsule_IsValid") } {
        // SAFETY: valid or null C strings.
        c_int::from(unsafe { name_matches(payload(&value).name.get(), name) })
    } else {
        rt.clear_exception();
        0
    }
}

/// `PyCapsule_SetPointer`: replaces the (non-NULL) pointer; 0 or -1.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyCapsule_SetPointer(
    capsule: *mut PyObject,
    pointer: *mut c_void,
) -> c_int {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    // SAFETY: null or valid object (C contract).
    match unsafe { capsule_value(rt, capsule, "PyCapsule_SetPointer") } {
        Ok(_) if pointer.is_null() => {
            let _ = rt.raise(
                Exc::ValueError,
                "PyCapsule_SetPointer called with null pointer",
            );
            -1
        }
        Ok(value) => {
            payload(&value).pointer.set(pointer);
            0
        }
        Err(_) => -1,
    }
}

macro_rules! setter {
    ($function:ident, $field:ident, $ty:ty, $name:literal, $doc:literal) => {
        #[doc = $doc]
        #[doc = ""]
        #[doc = "# Safety"]
        #[doc = "Exported-function contract: the arguments are valid as CPython documents them."]
        #[unsafe(no_mangle)]
        pub unsafe extern "C" fn $function(capsule: *mut PyObject, new: $ty) -> c_int {
            // SAFETY: exported-function contract.
            let rt = unsafe { crate::rt() };
            // SAFETY: null or valid object (C contract).
            match unsafe { capsule_value(rt, capsule, $name) } {
                Ok(value) => {
                    payload(&value).$field.set(new);
                    0
                }
                Err(_) => -1,
            }
        }
    };
}

setter!(
    PyCapsule_SetName,
    name,
    *const c_char,
    "PyCapsule_SetName",
    "`PyCapsule_SetName`: replaces the name; 0 or -1."
);
setter!(
    PyCapsule_SetContext,
    context,
    *mut c_void,
    "PyCapsule_SetContext",
    "`PyCapsule_SetContext`: replaces the context; 0 or -1."
);
setter!(
    PyCapsule_SetDestructor,
    destructor,
    PyCapsule_Destructor,
    "PyCapsule_SetDestructor",
    "`PyCapsule_SetDestructor`: replaces the destructor; 0 or -1."
);

/// `PyCapsule_Import`: the pointer of the capsule at the dotted path `name` (module, then
/// attributes), whose name must equal `name`.
///
/// # Safety
/// Exported-function contract: the arguments are valid as CPython documents them.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn PyCapsule_Import(name: *const c_char, _no_block: c_int) -> *mut c_void {
    // SAFETY: exported-function contract.
    let rt = unsafe { crate::rt() };
    let result = (|| {
        // SAFETY: valid C string (C contract).
        let full = String::from_utf8_lossy(unsafe { c_bytes(name) }).into_owned();
        let mut parts = full.split('.');
        let first = parts.next().unwrap_or("");
        let Ok(mut object) = crate::codecs::import(rt, first) else {
            rt.clear_exception();
            return Err(rt.raise(
                Exc::ImportError,
                format!("PyCapsule_Import could not import module \"{first}\""),
            ));
        };
        if full == "datetime.datetime_CAPI" {
            crate::datetime::install(rt, object)?;
        }
        for part in parts {
            let key = string::from_str(rt, part)?;
            object = attribute::getattr(rt, object, key)?;
        }
        let valid = native::get::<Capsule>(&object)
            // SAFETY: valid or null C strings.
            .filter(|capsule| unsafe { name_matches(capsule.name.get(), name) } && !capsule.pointer.get().is_null())
            .map(|capsule| capsule.pointer.get());
        valid.ok_or_else(|| {
            rt.raise(
                Exc::AttributeError,
                format!("PyCapsule_Import \"{full}\" is not valid"),
            )
        })
    })();
    result.unwrap_or(null_mut())
}

/// `PyCapsule.__repr__`: `<capsule object "NAME" at 0x...>`.
fn capsule_repr(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let Some(capsule) = native::get::<Capsule>(&this) else {
        return Err(rt.raise(Exc::TypeError, "descriptor requires a 'PyCapsule' object"));
    };
    let name = capsule.name.get();
    let quoted = if name.is_null() {
        "NULL".to_owned()
    } else {
        // SAFETY: a capsule name is a valid C string while the capsule lives.
        format!("\"{}\"", String::from_utf8_lossy(unsafe { c_bytes(name) }))
    };
    // SAFETY: after init.
    let address = unsafe { mirror::lookup(this) }.map_or_else(|| this.addr(), |op| op.addr());
    string::from_str(rt, &format!("<capsule object {quoted} at {address:#x}>"))
}

/// `PyCapsule.__del__`: runs the C destructor once, with the capsule's C object.
fn capsule_del(rt: &mut Rt, this: Value) -> PyResult<Value> {
    let Some(capsule) = native::get::<Capsule>(&this) else {
        return Ok(Value::NONE);
    };
    let Some(destructor) = capsule.destructor.replace(None) else {
        return Ok(Value::NONE);
    };
    // SAFETY: after init.
    let op = unsafe { mirror::try_new_ref(rt, this) }?;
    {
        let _scope = CallScope::enter(rt);
        // SAFETY: the capsule's destructor with its capsule (CPython's contract).
        unsafe { destructor(op) };
    }
    // SAFETY: our reference.
    unsafe { crate::refcnt::decref(op) };
    Ok(Value::NONE)
}

static METHODS: &[MethodDef] = &[
    MethodDef::method("__repr__", NativeFn::NoArgs(capsule_repr)),
    MethodDef::method("__del__", NativeFn::NoArgs(capsule_del)),
];
