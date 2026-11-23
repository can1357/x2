//! `class X extends F` where `F` is a function rather than a class: a JS function, a native
//! or Node-API function, a bound function, the `Function` constructor.
//!
//! JS classes are Python types, so `F` cannot be a base itself. The class gets a base type
//! made for `F` (one per function, held in a weak map keyed by it): its namespace keeps `F`
//! under [`CONSTRUCTOR`] and `F.prototype` as its `prototype`. Its `__new__` allocates a
//! plain instance of the class being constructed (the type is static, so without one its
//! subclasses could not be instantiated), and its `__init__`, which the derived
//! constructor's `super(...)` reaches, constructs `F` with the new instance as `this` and the
//! class as `new.target` ([`super::construct_with_receiver`]). Instances inherit
//! `F.prototype`'s members after their class's own ([`instance_proto`]).

use abi::Value;
use objects::dict;
use objects::string::Str;
use objects::typeobj::Type;
use objects::{BuiltinType, Gc, MethodDef, NativeFn, PyResult, Rt, TypeFlags, instance, mro, typeops};

use super::ops_helpers::get_prop;
use super::{is_js_object, name, state_rt, type_namespace, vm_of, weak_collections};
use crate::registry::StateKey;

/// The weak map from each extended function to its base type.
static BASES: StateKey = StateKey::new("js.FunctionBase.bases");
/// The interned [`CONSTRUCTOR`] name (set with the first function base).
static CONSTRUCTOR_NAME: StateKey = StateKey::new("js.FunctionBase.constructor");

/// The namespace key of a function base holding the function.
const CONSTRUCTOR: &str = "__js_constructor__";

/// A function base's `__new__` (the allocation of `new X(...)`) and `__init__`
/// (`super(...args)` of the class extending the function, which runs the function, so no
/// `NativeSig`).
static METHODS: &[MethodDef] = &[
    MethodDef::new(NativeFn::Keywords(allocate)),
    MethodDef::method("__init__", NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: init }),
];

/// Whether `base` of a JS class is a function that needs a base type: callable, not a type.
pub(crate) fn needs_base(rt: &Rt, base: Value) -> bool {
    Gc::<Type>::downcast(base).is_none_or(|ty| super::dynamic_source::is_function_ctor(rt, ty.value(rt)))
        && super::is_callable(rt, base)
}

/// The base type standing for the function `function` in a class's bases.
///
/// # Errors
/// Allocation and type-creation failures; whatever reading `function.prototype` throws.
pub(crate) fn base_for(rt: &mut Rt, function: Value) -> PyResult<Value> {
    let mut map = state_rt(rt, &BASES);
    if map.is_unbound() {
        map = weak_collections::new_map(rt)?;
        vm_of(rt).set_state(&BASES, map);
    }
    if let Some(base) = weak_collections::get(rt, map, function)? {
        return Ok(base);
    }
    let key = rt.name(objects::Name::Prototype);
    let prototype = get_prop(rt, function, key)?;
    if !prototype.is_none() && !is_js_object(prototype) {
        return Err(super::type_error(rt, "Class extends value does not have valid prototype property"));
    }
    let object = rt.ty(BuiltinType::Object);
    let ty = typeops::new_static_type(
        rt,
        &typeops::StaticTypeSpec {
            name: "FunctionBase",
            module: "js",
            doc: None,
            layout: object.layout(),
            flags: TypeFlags::BASE_TYPE,
            methods: METHODS,
        },
        &[object],
    )?;
    let namespace = type_namespace(ty);
    let key = name(rt, CONSTRUCTOR)?;
    vm_of(rt).set_state(&CONSTRUCTOR_NAME, key);
    dict::setitem(rt, namespace, key, function)?;
    super::put(rt, namespace, "prototype", prototype)?;
    let base = ty.value(rt);
    weak_collections::put(rt, map, function, base)?;
    Ok(base)
}

/// The function a function base stands for, when `ty` is one.
pub(crate) fn function_of(rt: &Rt, ty: Gc<Type>) -> Option<Value> {
    let key = Gc::<Str>::exact(state_rt(rt, &CONSTRUCTOR_NAME))?;
    mro::own_attribute(ty, key)
}

/// The extended function's `prototype` an instance of a class extending a function
/// inherits after its class members: the `prototype` of the nearest function base.
pub(crate) fn instance_proto(rt: &Rt, value: Value) -> Option<Value> {
    if !value.is_obj() || state_rt(rt, &BASES).is_unbound() {
        return None;
    }
    let prototype = Gc::<Str>::exact(rt.name(objects::Name::Prototype))?;
    mro::mro_types(rt.type_of(value))
        .find(|&base| function_of(rt, base).is_some())
        .and_then(|base| mro::own_attribute(base, prototype))
        .filter(|&proto| is_js_object(proto))
}

/// `new X(...)` of a class `X` extending a function: a plain instance of `X`, which the
/// function initializes when `X`'s constructor calls `super(...)` (the arguments are its).
fn allocate(rt: &mut Rt, _: Value, args: &[Value], _: Value) -> PyResult<Value> {
    let Some(class) = args.first().copied().and_then(Gc::<Type>::downcast) else {
        return Err(super::type_error(rt, "FunctionBase.__new__ needs a class"));
    };
    instance::new(rt, class)
}

/// `super(...args)` reaching a function base: constructs the function with the instance
/// as `this`; its object result (if any) replaces the instance.
fn init(rt: &mut Rt, this: Value, args: &[Value]) -> PyResult<Value> {
    let class = rt.type_of(this);
    let Some(function) = mro::mro_types(class).find_map(|base| function_of(rt, base)) else {
        return Ok(Value::NONE);
    };
    let result = super::construct_with_receiver(rt, function, this, args)?;
    if !is_js_object(result) || result == this {
        return Ok(Value::NONE);
    }
    // An object a JS function returns stays as it is. A native constructor (`Function`,
    // a Node-API function) made its object for `new.target`: it inherits the class's
    // prototype, as `OrdinaryCreateFromConstructor(newTarget)` would have given it.
    if super::function_props::js_function(function).is_some() {
        return Ok(result);
    }
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, result);
        let key = rt.name(objects::Name::Prototype);
        let class_value = class.value(rt);
        let prototype = get_prop(rt, class_value, key)?;
        if is_js_object(prototype) {
            let _ = super::properties::object_set_prototype(rt, roots[0], prototype)?;
        }
        Ok(roots[0])
    })
}
