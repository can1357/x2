//! Builds the JS class of an [`OpenClass`] (ADR 0200, `vm::binding::open`).
//!
//! The class is the one a TS class body would make: `type(name, bases, namespace)` followed
//! by [`mark_class`](super::mark_class), so JS subclasses (`class X extends Readable`) get
//! inline values and `super(...)` reaches the native `__init__`, which is marked
//! [`MethodDef::js_es5_init`] so that `F.call(obj, ...)` runs it on `obj`. The members are
//! then defined through the prototype and constructor views in declaration order, after
//! the class's setup function has added its data properties (Node assigns those first).

use abi::Value;
use objects::dict::{self, Dict};
use objects::{BuiltinType, Gc, MethodDef, PyResult, Rt, Type, call, descr, tuple};

use super::ops_helpers::get_prop;
use super::properties::{self, Descriptor};
use super::{name, new_str, symbols};
use crate::binding::{Member, MemberKind, OpenClass};

/// Builds `class`'s JS class extending `base` (`None`: no `extends`).
///
/// # Errors
/// Allocation and class-creation failures; a base that is not a class; what `setup` raises.
pub(crate) fn build(rt: &mut Rt, class: &'static OpenClass, base: Option<Value>) -> PyResult<Gc<Type>> {
    abi::rooted(rt, 5, |rt, roots| {
        if let Some(base) = base {
            roots.set(4, base);
        }
        let namespace = dict::new(rt)?;
        roots.set(0, namespace);
        let namespace = Gc::<Dict>::exact(namespace).expect("fresh dict");
        if let Some(init) = class.init {
            let init = descr::new_native_function(rt, init, Value::NONE)?;
            let key = rt.name(objects::Name::Init);
            dict::setitem(rt, namespace, key, init)?;
        }
        let module = new_str(rt, class.module)?;
        let key = rt.name(objects::Name::Module);
        dict::setitem(rt, namespace, key, module)?;
        let class_name = new_str(rt, class.name)?;
        roots.set(1, class_name);
        let key = rt.name(objects::Name::QualName);
        dict::setitem(rt, namespace, key, class_name)?;
        // `[description]` entries are symbol-keyed properties: counted, not named.
        let named = || class.fields.iter().filter(|field| !field.starts_with('['));
        let symbol_fields = class.fields.len() - named().count();
        let fields = abi::rooted(rt, named().count(), |rt, names| {
            for (index, &field) in named().enumerate() {
                let field = name(rt, field)?;
                names.set(index, field);
            }
            tuple::from_slice(rt, names)
        })?;
        let key = rt.name(objects::Name::StaticAttributes);
        dict::setitem(rt, namespace, key, fields)?;
        let bases = match base {
            Some(_) => tuple::from_slice(rt, &[roots[4]])?,
            None => tuple::from_slice(rt, &[])?,
        };
        roots.set(2, bases);
        let metatype = rt.ty(BuiltinType::Type).value(rt);
        let made = call::call(rt, metatype, &[roots[1], roots[2], roots[0]], Value::NONE)?;
        roots.set(3, made);
        let ty = Gc::<Type>::downcast(made).expect("type() makes a class");
        let computed = Value::int(i64::try_from(symbol_fields).unwrap_or(i64::MAX)).unwrap_or(Value::NONE);
        super::mark_class(rt, ty, computed)?;
        let prototype_key = rt.name(objects::Name::Prototype);
        let prototype = get_prop(rt, made, prototype_key)?;
        roots.set(0, prototype);
        if let Some(setup) = class.setup {
            setup(rt, roots[3], roots[0])?;
        }
        define_members(rt, roots[0], class.prototype)?;
        define_members(rt, roots[3], class.statics)?;
        Ok(ty)
    })
}

/// Defines `members` on `target` in order.
fn define_members(rt: &mut Rt, target: Value, members: &'static [Member]) -> PyResult<()> {
    for member in members {
        let key = key_value(rt, member.key)?;
        let value = abi::rooted(rt, 1, |rt, held| {
            held.set(0, key);
            match member.kind {
                MemberKind::Method { def, enumerable } => {
                    let function = descr::new_native_function(rt, def, Value::NONE)?;
                    define(rt, target, held[0], &Descriptor::full_data(function, true, enumerable, true))?;
                    Ok(Some((function, enumerable)))
                }
                MemberKind::Accessor { get, set, enumerable } => {
                    define_accessor(rt, target, held[0], get, set, enumerable)?;
                    Ok(None)
                }
            }
        })?;
        if let Some((function, enumerable)) = value {
            abi::rooted(rt, 1, |rt, held| {
                held.set(0, function);
                for &alias in member.aliases {
                    let key = name(rt, alias)?;
                    define(rt, target, key, &Descriptor::full_data(held[0], true, enumerable, true))?;
                }
                Ok(())
            })?;
        }
    }
    Ok(())
}

/// `Object.defineProperty(target, key, descriptor)` from native code.
///
/// # Errors
/// `TypeError` when the definition is refused (a non-configurable property).
pub(crate) fn define(rt: &mut Rt, target: Value, key: Value, descriptor: &Descriptor) -> PyResult<()> {
    let outcome = properties::define_own(rt, target, key, descriptor)?;
    properties::strict(rt, outcome)
}

/// Defines a configurable accessor of native getter and setter definitions (either may be
/// absent: `undefined`).
///
/// # Errors
/// As [`define`]; allocation failures.
pub(crate) fn define_accessor(
    rt: &mut Rt,
    target: Value,
    key: Value,
    get: Option<&'static MethodDef>,
    set: Option<&'static MethodDef>,
    enumerable: bool,
) -> PyResult<()> {
    abi::rooted(rt, 3, |rt, held| {
        held.set(0, key);
        held.set(1, Value::UNDEFINED);
        held.set(2, Value::UNDEFINED);
        if let Some(def) = get {
            let getter = descr::new_native_function(rt, def, Value::NONE)?;
            held.set(1, getter);
        }
        if let Some(def) = set {
            let setter = descr::new_native_function(rt, def, Value::NONE)?;
            held.set(2, setter);
        }
        define(rt, target, held[0], &Descriptor::full_accessor(held[1], held[2], enumerable, true))
    })
}

/// A member key: a name, or `[Symbol.name]` for a well-known symbol.
fn key_value(rt: &mut Rt, key: &'static str) -> PyResult<Value> {
    match key.strip_circumfix("[Symbol.", "]") {
        Some(symbol) => Ok(symbols::well_known(rt, symbol)),
        None => name(rt, key),
    }
}
