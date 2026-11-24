//! Runtime brands for `node:util/types`. No `instanceof`, prototype lookup or public tag:
//! the tests use the same payloads and registered types as the builtins themselves.

use abi::{Thread, Value};
use compiler::CodeFlags;
use objects::descr::BoundMethod;
use objects::string::Str;
use objects::{
    BuiltinType, Gc, MethodDef, Name, NativeFn, NativeSig, PyResult, Rt, SigArg, SigEffects,
    SigRet, TypeFlags, attribute, typeops,
};

use super::buffers::{ElemKind, array_buffer, data_view, typed_array};
use super::{
    arguments, asyncfn, collections, date, globals, is_callable, modules, promise, proxy, regexp,
    str_is, type_rt, weak_collections,
};
use crate::function::Function;
use crate::state::VmThread;

// `JsOneArg` supplies undefined when omitted and ignores extra arguments. An exact
// one-argument call in compiled code needs only the typed entry, no argument window.
macro_rules! predicate {
    ($name:literal, |$v:ident| $test:expr) => {
        predicate!($name, PURE, |$v| $test)
    };
    ($name:literal, $effect:ident, |$v:ident| $test:expr) => {{
        extern "C" fn typed($v: Value) -> bool { $test }
        fn boxed(_: &mut Rt, _: Value, v: Value) -> PyResult<Value> { Ok(Value::from_bool(typed(v))) }
        definition!($name, boxed, typed, false, Bool, SigEffects::$effect)
    }};
    ($name:literal, |$rt:ident, $v:ident| $test:expr) => {{
        fn check($rt: &Rt, $v: Value) -> bool { $test }
        extern "C" fn typed(th: *mut Thread, v: Value) -> bool {
            // SAFETY: compiled code passes the running thread and does not access it during this call.
            check(&unsafe { VmThread::from_thread(th) }.rt, v)
        }
        fn boxed(rt: &mut Rt, _: Value, v: Value) -> PyResult<Value> { Ok(Value::from_bool(check(rt, v))) }
        definition!($name, boxed, typed, true, Bool, SigEffects::READS)
    }};
    ($name:literal, inspect $check:ident) => {{
        fn boxed(rt: &mut Rt, _: Value, v: Value) -> PyResult<Value> { $check(rt, v).map(Value::from_bool) }
        extern "C" fn typed(th: *mut Thread, v: Value) -> Value {
            // SAFETY: the running thread is exclusively available for this call.
            boxed(&mut unsafe { VmThread::from_thread(th) }.rt, Value::NONE, v).unwrap_or(Value::ERR)
        }
        definition!($name, boxed, typed, true, Value, SigEffects::CALLBACKS.union(SigEffects::THROWS))
    }};
}

macro_rules! definition {
    ($name:literal, $boxed:ident, $typed:ident, $thread:literal, $ret:ident, $effects:expr) => {{
        static SIG: NativeSig = NativeSig {
            entry: $typed as *const (),
            thread: $thread,
            args: &[SigArg::Value],
            ret: SigRet::$ret,
            effects: $effects,
        };
        MethodDef::method($name, NativeFn::JsOneArg($boxed))
            .with_js_length(1)
            .with_sig(&SIG)
    }};
}

macro_rules! typed_array_kind {
    ($name:literal, $kind:ident) => {
        predicate!($name, |v| typed_array(&v)
            .is_some_and(|a| a.kind() == ElemKind::$kind))
    };
}

pub(super) static PREDICATES: &[MethodDef] = &[
    predicate!("isArgumentsObject", |rt, v| arguments::items(rt, v)
        .is_some()),
    predicate!("isArrayBuffer", |v| array_buffer(&v)
        .is_some_and(|b| !b.is_shared())),
    predicate!("isSharedArrayBuffer", |v| array_buffer(&v)
        .is_some_and(|b| b.is_shared())),
    predicate!("isAnyArrayBuffer", |v| array_buffer(&v).is_some()),
    predicate!("isArrayBufferView", |v| typed_array(&v).is_some()
        || data_view(&v).is_some()),
    predicate!("isDataView", |v| data_view(&v).is_some()),
    predicate!("isTypedArray", |v| typed_array(&v).is_some()),
    typed_array_kind!("isInt8Array", I8),
    typed_array_kind!("isUint8Array", U8),
    typed_array_kind!("isUint8ClampedArray", U8Clamped),
    typed_array_kind!("isInt16Array", I16),
    typed_array_kind!("isUint16Array", U16),
    typed_array_kind!("isInt32Array", I32),
    typed_array_kind!("isUint32Array", U32),
    typed_array_kind!("isFloat16Array", F16),
    typed_array_kind!("isFloat32Array", F32),
    typed_array_kind!("isFloat64Array", F64),
    typed_array_kind!("isBigInt64Array", BigI64),
    typed_array_kind!("isBigUint64Array", BigU64),
    predicate!("isAsyncFunction", READS, |v| function_flags(v)
        & (CodeFlags::COROUTINE | CodeFlags::ASYNC_GENERATOR).bits()
        != 0),
    predicate!("isGeneratorFunction", READS, |v| function_flags(v)
        & (CodeFlags::GENERATOR | CodeFlags::ASYNC_GENERATOR).bits()
        != 0),
    predicate!("isGeneratorObject", |rt, v| generator_object(rt, v)),
    predicate!("isPromise", |rt, v| promise::is_promise(rt, v)),
    predicate!("isRegExp", |rt, v| regexp::is_regexp(rt, v)),
    predicate!("isDate", |rt, v| date::is_date(rt, v)),
    predicate!("isNativeError", |rt, v| v.is_obj()
        && rt.type_of(v).has_flags(TypeFlags::BASE_EXC_SUBCLASS)),
    predicate!("isMap", |rt, v| collections::is_map(rt, v)),
    predicate!("isSet", |rt, v| collections::is_set(rt, v)),
    predicate!("isMapIterator", |rt, v| v.is_obj()
        && type_rt(rt, &collections::MAP_ITERATOR_TYPE)
            == Some(rt.type_of(v))),
    predicate!("isSetIterator", |rt, v| v.is_obj()
        && type_rt(rt, &collections::SET_ITERATOR_TYPE)
            == Some(rt.type_of(v))),
    predicate!("isWeakMap", |rt, v| weak_collections::is_weak_map(rt, v)),
    predicate!("isWeakSet", |rt, v| weak_collections::is_weak_set(rt, v)),
    predicate!("isProxy", |v| proxy::is_real_proxy(v)),
    predicate!("isModuleNamespaceObject", |v| modules::is_namespace(v)),
    predicate!("isStringObject", |rt, v| globals::string_object_data(rt, v)
        .is_some()),
    predicate!("isNumberObject", |rt, v| number_object(rt, v)),
    predicate!("isBooleanObject", |rt, v| globals::is_boolean_object(rt, v)),
    predicate!("isBoxedPrimitive", |rt, v| v.is_obj()
        && (number_object(rt, v)
            || globals::string_object_data(rt, v).is_some()
            || globals::is_boolean_object(rt, v))),
    // None of these four object kinds has a runtime representation.
    predicate!("isBigIntObject", |_v| false),
    predicate!("isSymbolObject", |_v| false),
    predicate!("isExternal", |_v| false),
    predicate!("isKeyObject", |_v| false),
    predicate!("isPlainObject", inspect plain_object),
    predicate!("isForeignPython", inspect foreign_python),
];

fn number_object(rt: &Rt, v: Value) -> bool {
    v.is_obj() && globals::number_value_of(rt, v).is_some()
}

fn generator_object(rt: &Rt, v: Value) -> bool {
    v.is_obj()
        && (rt.is_exact(v, BuiltinType::Generator)
            || type_rt(rt, &asyncfn::JS_ASYNC_GENERATOR_TYPE) == Some(rt.type_of(v)))
}

/// Use a Python bound method's underlying function; a JS `bind` wrapper is not itself a
/// generator/async function. Function code can change (`__code__`), so the sig reads.
fn function_flags(v: Value) -> u32 {
    let func = Gc::<BoundMethod>::downcast(v).map_or(v, |method| method.function());
    Gc::<Function>::exact(func).map_or(0, |f| f.code().flags())
}

/// Preserve Python's `__class__` protocol for interop values, without running it for
/// exact plain objects or arrays. These helpers belong to inspection, not JS brand tests.
fn py_instance(rt: &mut Rt, v: Value, builtin: BuiltinType) -> PyResult<bool> {
    let class = rt.ty(builtin).value(rt);
    typeops::isinstance_quick(rt, v, class).map_or_else(|| typeops::isinstance(rt, v, class), Ok)
}

fn plain_object(rt: &mut Rt, v: Value) -> PyResult<bool> {
    Ok(v.is_dict() || (py_instance(rt, v, BuiltinType::Dict)? && !proxy::is_array(rt, v)?))
}

fn foreign_python(rt: &mut Rt, v: Value) -> PyResult<bool> {
    if v.is_dict() || v.is_list() || is_callable(rt, v) || proxy::is_array(rt, v)? {
        return Ok(false);
    }
    if py_instance(rt, v, BuiltinType::Module)? {
        return Ok(true);
    }
    if py_instance(rt, v, BuiltinType::Dict)?
        || attribute::getattr_opt(rt, v, rt.name(Name::Dict))?.is_some()
        || generator_object(rt, v)
    {
        return Ok(false);
    }
    let class = rt.type_of(v).value(rt);
    let module = attribute::getattr(rt, class, rt.name(Name::Module))?;
    Ok(!Gc::<Str>::exact(module).is_some_and(|s| str_is(s, "js")))
}
