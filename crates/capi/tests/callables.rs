//! C functions, descriptors and calls (W5): `PyMethodDef` conventions called from x2 with
//! CPython's argument and result errors, `PyCFunction_*` accessors, calls from C into x2
//! (`PyObject_Call*`, vectorcall) and `PyMember_GetOne/SetOne`. Messages are CPython 3.15.2's
//! (`capi/tests/callables*.c` check the full matrix byte for byte through the harness).

use core::ffi::c_int;
use core::ptr::null_mut;
use std::sync::Mutex;

use abi::Value;
use capi::call::{
    PY_VECTORCALL_ARGUMENTS_OFFSET, PyCallable_Check, PyObject_Call, PyObject_CallNoArgs,
    PyObject_CallObject, PyObject_Vectorcall, PyObject_VectorcallDict, PyVectorcall_NARGS,
};
use capi::cfunction::{
    PyCFunction_GetFlags, PyCFunction_GetFunction, PyCFunction_GetSelf, PyCFunction_New,
    PyCMethod_New,
};
use capi::descr::{PyMember_GetOne, PyMember_SetOne};
use capi::ffi::{
    METH_FASTCALL, METH_KEYWORDS, METH_METHOD, METH_NOARGS, METH_O, METH_VARARGS, Py_READONLY,
    Py_RELATIVE_OFFSET, Py_T_BOOL, Py_T_INT, Py_T_OBJECT_EX, Py_T_SHORT, PyMemberDef, PyMethodDef,
    PyObject,
};
use capi::{mirror, refcnt};
use objects::string::{self, Str};
use objects::{BuiltinType, Gc, Rt, dict, int, repr, tuple};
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

/// `repr(value)`.
fn show(rt: &mut Rt, value: Value) -> String {
    let text = repr::repr(rt, value).expect("repr");
    Gc::<Str>::downcast(text).expect("a str").to_string()
}

/// `repr()` of a new reference, which is released.
///
/// # Safety
/// C API bound on this thread; `op` is a new reference or null.
unsafe fn show_op(rt: &mut Rt, op: *mut PyObject) -> String {
    assert!(!op.is_null(), "unexpected error: {}", take_message(rt));
    // SAFETY: caller contract.
    let value = unsafe { mirror::steal(rt, op) }.expect("a value");
    show(rt, value)
}

unsafe extern "C" fn noargs(_self: *mut PyObject, _unused: *mut PyObject) -> *mut PyObject {
    let none = capi::statics::none();
    // SAFETY: the static None object.
    unsafe { refcnt::incref(none) };
    none
}

const unsafe extern "C" fn echo(_self: *mut PyObject, arg: *mut PyObject) -> *mut PyObject {
    // SAFETY: a live argument.
    unsafe { refcnt::incref(arg) };
    arg
}

unsafe extern "C" fn varargs_kw(
    _self: *mut PyObject,
    args: *mut PyObject,
    kwargs: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: called by the C API; the arguments are live.
    unsafe {
        let rt = capi::rt();
        let positional = mirror::value(rt, args).expect("args");
        let keywords = if kwargs.is_null() {
            Value::NONE
        } else {
            mirror::value(rt, kwargs).expect("kwargs")
        };
        let pair = tuple::from_slice(rt, &[positional, keywords]).expect("tuple");
        mirror::new_ref(rt, pair)
    }
}

unsafe extern "C" fn fast_kw(
    _self: *mut PyObject,
    args: *const *mut PyObject,
    nargs: isize,
    kwnames: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: called by the C API with `nargs` positionals and one value per keyword name.
    unsafe {
        let rt = capi::rt();
        let names = if kwnames.is_null() {
            Value::NONE
        } else {
            mirror::value(rt, kwnames).expect("names")
        };
        let keywords = Gc::<tuple::Tuple>::downcast(names).map_or(0, tuple::len);
        let mut values = Vec::new();
        for index in 0..nargs as usize + keywords {
            values.push(mirror::value(rt, *args.add(index)).expect("arg"));
        }
        let items = tuple::from_slice(rt, &values).expect("tuple");
        let pair = tuple::from_slice(rt, &[items, names]).expect("tuple");
        mirror::new_ref(rt, pair)
    }
}

const unsafe extern "C" fn defining(
    _self: *mut PyObject,
    class: *mut capi::ffi::PyTypeObject,
    _args: *const *mut PyObject,
    _nargs: isize,
    _kwnames: *mut PyObject,
) -> *mut PyObject {
    // SAFETY: a live class.
    unsafe { refcnt::incref(class.cast()) };
    class.cast()
}

const unsafe extern "C" fn null_without_error(
    _self: *mut PyObject,
    _unused: *mut PyObject,
) -> *mut PyObject {
    null_mut()
}

/// The C function signature a `PyMethodDef` stores every calling convention under.
type MethFn = unsafe extern "C" fn(*mut PyObject, *mut PyObject) -> *mut PyObject;

/// A C function of any calling convention as the function a `PyMethodDef` stores.
fn as_meth(function: *const ()) -> MethFn {
    // SAFETY: `function` is a C function; PyMethodDef stores every convention under this type
    // and the C API calls it with the signature its flags select.
    unsafe { core::mem::transmute::<*const (), MethFn>(function) }
}

macro_rules! method_def {
    ($name:literal, $meth:expr, $flags:expr) => {
        PyMethodDef {
            ml_name: $name.as_ptr(),
            ml_meth: Some(as_meth($meth as *const ())),
            ml_flags: $flags,
            ml_doc: core::ptr::null(),
        }
    };
}

/// A builtin function made by `PyCFunction_New` (self NULL), as a value.
///
/// # Safety
/// C API bound on this thread; `def` outlives the test.
unsafe fn function(rt: &mut Rt, def: *mut PyMethodDef) -> (Value, *mut PyObject) {
    // SAFETY: caller contract.
    unsafe {
        let op = PyCFunction_New(def, null_mut());
        assert!(!op.is_null(), "{}", take_message(rt));
        (mirror::value(rt, op).expect("value"), op)
    }
}

fn call(rt: &mut Rt, callable: Value, args: &[Value], kwnames: Value) -> Result<String, String> {
    match objects::call::call(rt, callable, args, kwnames) {
        Ok(value) => Ok(show(rt, value)),
        Err(_) => Err(take_message(rt)),
    }
}

#[test]
fn conventions_check_arguments_and_results_like_cpython() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    let rt = &mut vm.rt;
    let mut defs = [
        method_def!(c"noargs", noargs, METH_NOARGS),
        method_def!(c"echo", echo, METH_O),
        method_def!(c"varargs_kw", varargs_kw, METH_VARARGS | METH_KEYWORDS),
        method_def!(c"fast_kw", fast_kw, METH_FASTCALL | METH_KEYWORDS),
        method_def!(c"broken", null_without_error, METH_NOARGS),
    ];
    // SAFETY: the C API is bound to this interpreter on this thread; the definitions live on
    // this frame until the interpreter is dropped below.
    unsafe {
        let (f_noargs, op_noargs) = function(rt, &raw mut defs[0]);
        let (f_echo, op_echo) = function(rt, &raw mut defs[1]);
        let (f_varargs, op_varargs) = function(rt, &raw mut defs[2]);
        let (f_fast, op_fast) = function(rt, &raw mut defs[3]);
        let (f_broken, op_broken) = function(rt, &raw mut defs[4]);
        let one = int::from_i64(rt, 1).expect("int");
        let two = int::from_i64(rt, 2).expect("int");
        let key = string::from_str(rt, "k").expect("str");
        let kwnames = tuple::from_slice(rt, &[key]).expect("tuple");

        assert_eq!(call(rt, f_noargs, &[], Value::NONE), Ok("None".to_owned()));
        assert_eq!(
            call(rt, f_noargs, &[one], Value::NONE),
            Err("TypeError: noargs() takes no arguments (1 given)".to_owned())
        );
        assert_eq!(
            call(rt, f_noargs, &[one], kwnames),
            Err("TypeError: noargs() takes no keyword arguments".to_owned())
        );
        assert_eq!(call(rt, f_echo, &[two], Value::NONE), Ok("2".to_owned()));
        assert_eq!(
            call(rt, f_echo, &[], Value::NONE),
            Err("TypeError: echo() takes exactly one argument (0 given)".to_owned())
        );
        assert_eq!(
            call(rt, f_varargs, &[one, two], kwnames),
            Ok("((1,), {'k': 2})".to_owned())
        );
        assert_eq!(
            call(rt, f_varargs, &[], Value::NONE),
            Ok("((), None)".to_owned())
        );
        assert_eq!(
            call(rt, f_fast, &[one, two], kwnames),
            Ok("((1, 2), ('k',))".to_owned())
        );
        assert_eq!(
            call(rt, f_broken, &[], Value::NONE),
            Err("SystemError: <built-in function broken> returned NULL without setting an exception".to_owned())
        );

        assert_eq!(PyCFunction_GetFlags(op_echo), METH_O);
        assert!(PyCFunction_GetSelf(op_echo).is_null());
        assert!(PyCFunction_GetFunction(op_echo).is_some());
        assert_eq!(PyCFunction_GetFlags(one_op(rt)), -1);
        assert_eq!(
            take_message(rt),
            "SystemError: Objects/methodobject.c:148: bad argument to internal function"
        );

        let mut bad = method_def!(c"bad", noargs, METH_NOARGS | METH_O);
        assert!(PyCFunction_New(&raw mut bad, null_mut()).is_null());
        assert_eq!(
            take_message(rt),
            "SystemError: bad() method: bad call flags"
        );
        let mut with_class = method_def!(
            c"defining",
            defining,
            METH_METHOD | METH_FASTCALL | METH_KEYWORDS
        );
        assert!(PyCMethod_New(&raw mut with_class, null_mut(), null_mut(), null_mut()).is_null());
        assert_eq!(
            take_message(rt),
            "SystemError: attempting to create PyCMethod with a METH_METHOD flag but no class"
        );

        for op in [op_noargs, op_echo, op_varargs, op_fast, op_broken] {
            refcnt::decref(op);
        }
    }
}

/// A new reference to the int 1 (not a builtin function).
///
/// # Safety
/// C API bound on this thread.
unsafe fn one_op(rt: &mut Rt) -> *mut PyObject {
    let one = int::from_i64(rt, 1).expect("int");
    // SAFETY: caller contract.
    unsafe { mirror::new_ref(rt, one) }
}

#[test]
fn calls_from_c_reach_x2_callables() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    let rt = &mut vm.rt;
    // SAFETY: the C API is bound to this interpreter on this thread.
    unsafe {
        let int_type = rt.ty(BuiltinType::Int).value(rt);
        let callable = mirror::new_ref(rt, int_type);
        let text = string::from_str(rt, "ff").expect("str");
        let sixteen = int::from_i64(rt, 16).expect("int");
        let base = string::from_str(rt, "base").expect("str");
        let names = tuple::from_slice(rt, &[base]).expect("tuple");
        let text_op = mirror::new_ref(rt, text);
        let sixteen_op = mirror::new_ref(rt, sixteen);
        let names_op = mirror::new_ref(rt, names);
        let stack = [null_mut(), text_op, sixteen_op];
        let result = PyObject_Vectorcall(
            callable,
            stack.as_ptr().add(1),
            1 | PY_VECTORCALL_ARGUMENTS_OFFSET,
            names_op,
        );
        assert_eq!(show_op(rt, result), "255");
        assert!(stack[0].is_null());

        let kwargs = dict::new(rt).expect("dict");
        let kwargs_gc = Gc::<dict::Dict>::downcast(kwargs).expect("dict");
        dict::setitem(rt, kwargs_gc, base, sixteen).expect("setitem");
        let kwargs_op = mirror::new_ref(rt, kwargs);
        let result = PyObject_VectorcallDict(callable, stack.as_ptr().add(1), 1, kwargs_op);
        assert_eq!(show_op(rt, result), "255");
        let args = tuple::from_slice(rt, &[text]).expect("tuple");
        let args_op = mirror::new_ref(rt, args);
        let result = PyObject_Call(callable, args_op, kwargs_op);
        assert_eq!(show_op(rt, result), "255");
        assert_eq!(show_op(rt, PyObject_CallNoArgs(callable)), "0");
        assert!(PyObject_CallObject(callable, text_op).is_null());
        assert_eq!(take_message(rt), "TypeError: argument list must be a tuple");

        let bad_key = int::from_i64(rt, 3).expect("int");
        let bad = dict::new(rt).expect("dict");
        dict::setitem(
            rt,
            Gc::<dict::Dict>::downcast(bad).expect("dict"),
            bad_key,
            bad_key,
        )
        .expect("setitem");
        let bad_op = mirror::new_ref(rt, bad);
        assert!(PyObject_Call(callable, args_op, bad_op).is_null());
        assert_eq!(take_message(rt), "TypeError: keywords must be strings");

        let five = one_op(rt);
        assert!(PyObject_CallNoArgs(five).is_null());
        assert_eq!(take_message(rt), "TypeError: 'int' object is not callable");
        assert_eq!(PyCallable_Check(callable), 1);
        assert_eq!(PyCallable_Check(five), 0);
        assert_eq!(PyCallable_Check(null_mut()), 0);
        assert_eq!(PyVectorcall_NARGS(3 | PY_VECTORCALL_ARGUMENTS_OFFSET), 3);

        for op in [
            callable, text_op, sixteen_op, names_op, kwargs_op, args_op, bad_op, five,
        ] {
            refcnt::decref(op);
        }
    }
}

/// A C struct with members, laid out after an object header.
#[repr(C)]
struct Record {
    header: PyObject,
    short: i16,
    int: c_int,
    flag: i8,
    object: *mut PyObject,
}

#[test]
fn members_read_and_write_with_cpython_errors() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    let rt = &mut vm.rt;
    let mut record = Record {
        header: PyObject::ZERO,
        short: 0,
        int: 5,
        flag: 1,
        object: null_mut(),
    };
    let member =
        |name: &'static core::ffi::CStr, kind: c_int, offset: usize, flags: c_int| PyMemberDef {
            name: name.as_ptr(),
            r#type: kind,
            offset: offset as isize,
            flags,
            doc: core::ptr::null(),
        };
    let mut short = member(
        c"short",
        Py_T_SHORT,
        core::mem::offset_of!(Record, short),
        0,
    );
    let mut int_member = member(c"int", Py_T_INT, core::mem::offset_of!(Record, int), 0);
    let mut readonly = member(
        c"int",
        Py_T_INT,
        core::mem::offset_of!(Record, int),
        Py_READONLY,
    );
    let mut relative = member(c"int", Py_T_INT, 0, Py_RELATIVE_OFFSET);
    let mut flag = member(c"flag", Py_T_BOOL, core::mem::offset_of!(Record, flag), 0);
    let mut object = member(
        c"object",
        Py_T_OBJECT_EX,
        core::mem::offset_of!(Record, object),
        0,
    );
    let base = (&raw mut record).cast::<core::ffi::c_char>();
    // SAFETY: the C API is bound to this interpreter on this thread; `base` is a struct with
    // the members at their offsets.
    unsafe {
        assert_eq!(show_op(rt, PyMember_GetOne(base, &raw mut int_member)), "5");
        assert_eq!(show_op(rt, PyMember_GetOne(base, &raw mut flag)), "True");
        let seven = int::from_i64(rt, 7).expect("int");
        let seven_op = mirror::new_ref(rt, seven);
        assert_eq!(PyMember_SetOne(base, &raw mut int_member, seven_op), 0);
        assert_eq!(record.int, 7);
        let wide = int::from_i64(rt, 40000).expect("int");
        let wide_op = mirror::new_ref(rt, wide);
        assert_eq!(PyMember_SetOne(base, &raw mut short, wide_op), 0);
        assert_eq!(record.short, -25536);
        assert_eq!(PyMember_SetOne(base, &raw mut readonly, seven_op), -1);
        assert_eq!(take_message(rt), "AttributeError: readonly attribute");
        assert_eq!(PyMember_SetOne(base, &raw mut int_member, null_mut()), -1);
        assert_eq!(
            take_message(rt),
            "TypeError: can't delete numeric/char attribute"
        );
        assert_eq!(PyMember_SetOne(base, &raw mut flag, seven_op), -1);
        assert_eq!(
            take_message(rt),
            "TypeError: attribute value type must be bool"
        );
        assert!(PyMember_GetOne(base, &raw mut relative).is_null());
        assert_eq!(
            take_message(rt),
            "SystemError: PyMember_GetOne used with Py_RELATIVE_OFFSET"
        );
        assert_eq!(PyMember_SetOne(base, &raw mut object, seven_op), 0);
        assert_eq!(record.object, seven_op);
        assert_eq!(PyMember_SetOne(base, &raw mut object, null_mut()), 0);
        assert!(record.object.is_null());
        assert_eq!(PyMember_SetOne(base, &raw mut object, null_mut()), -1);
        assert_eq!(take_message(rt), "AttributeError: object");
        refcnt::decref(seven_op);
        refcnt::decref(wide_op);
    }
}

#[test]
fn builtin_functions_survive_collections() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let mut interp = interpreter();
    let vm = interp.main_context_mut();
    let rt = &mut vm.rt;
    rt.heap_mut().set_stress(gc::Stress::On);
    let mut def = method_def!(c"echo", echo, METH_O);
    // SAFETY: the C API is bound to this interpreter on this thread; `def` outlives it.
    unsafe {
        let (callable, op) = function(rt, &raw mut def);
        for round in 0..20 {
            let value = int::from_i64(rt, round).expect("int");
            let boxed = tuple::from_slice(rt, &[value]).expect("tuple");
            assert_eq!(
                call(rt, callable, &[boxed], Value::NONE),
                Ok(format!("({round},)"))
            );
            rt.collect();
        }
        refcnt::decref(op);
    }
    rt.heap_mut().set_stress(gc::Stress::Off);
}
