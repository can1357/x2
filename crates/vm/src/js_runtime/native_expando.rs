//! Ordinary own properties of JS receivers with a native layout. Registration reserves
//! one traced trailing field, not a dictionary. JS subclasses with native storage can
//! reuse it; ordinary class instances and Python classes keep their own protocols.

use abi::{ObjKind, Value};
use objects::dict::{self, Dict};
use objects::typeobj::Type;
use objects::native::{self, Native};
use objects::{Gc, PyResult, Rt, attrs, descr, typeops};

use crate::generator::AnyGen;

/// Creates a JS builtin with ordinary own properties. Reuse an existing instance-dict
/// field (including an inherited exception dict); otherwise append it after all private
/// fields. The exact-type marker is set before the type can acquire any instances.
pub(crate) fn new_type(rt: &mut Rt, spec: &typeops::StaticTypeSpec<'_>, bases: &[Gc<Type>]) -> PyResult<Gc<Type>> {
    let mut spec = *spec;
    if !spec.layout.has_dict() {
        spec.layout.dict_field = spec.layout.fields;
        spec.layout.fields += 1;
    }
    debug_assert!(spec.layout.dict_field < spec.layout.fields);
    let ty = typeops::new_static_type(rt, &spec, bases)?;
    ty.js_native_expando.set(true);
    Ok(ty)
}

/// Called only when a JS class is created. Normal `Instance`-family subclasses already
/// have the JS class descriptor protocol; `List`-family subclasses use the array exotic.
pub(super) fn enroll_subclass(ty: Gc<Type>) {
    let layout = ty.layout();
    if layout.has_dict()
        && !matches!(layout.kind, None | Some(ObjKind::Instance | ObjKind::List))
        && objects::mro::mro_types(ty)
            .skip(1)
            .any(|base| base.js_native_expando.get() && base.layout().kind == layout.kind)
    {
        ty.js_native_expando.set(true);
    }
}

#[inline]
fn generator(obj: Value) -> Option<AnyGen> {
    AnyGen::downcast(obj).filter(|generator| generator.has_js_expando_slot())
}

#[inline]
pub(super) fn accepts(rt: &Rt, obj: Value) -> bool {
    obj.is_obj() && (rt.type_of(obj).js_native_expando.get() || generator(obj).is_some())
}

#[inline]
pub(super) fn storage(rt: &Rt, obj: Value) -> Option<Gc<Dict>> {
    if !obj.is_obj() {
        return None;
    }
    let ty = rt.type_of(obj);
    if ty.js_native_expando.get() {
        if let Some(native) = Gc::<Native>::downcast(obj) {
            return Gc::<Dict>::downcast(native::field(native, usize::from(ty.layout().dict_field)));
        }
        return attrs::existing_dict(rt, obj);
    }
    Gc::<Dict>::downcast(generator(obj)?.js_expando())
}

/// Whether `obj` is an instance of a JS builtin with a native layout (or of a class extending
/// one), a generator or a native function, whose own-property table can also hold a
/// `[[Prototype]]` override.
#[inline]
pub(super) fn holds_prototype(rt: &Rt, obj: Value) -> bool {
    obj.is_obj()
        && (rt.type_of(obj).js_native_expando.get() || generator(obj).is_some() || descr::native_def(obj).is_some())
}

/// The `[[Prototype]]` `Object.setPrototypeOf` stored with the own properties of `obj`
/// ([`holds_prototype`]); `None` while it keeps its type's prototype. A receiver with one
/// takes the ordinary lookup from itself (`ops_helpers::lookup_chain`): its own properties,
/// then that object's chain. Caches decline such a receiver: its table carries metadata.
#[inline]
pub(super) fn prototype_override(rt: &Rt, obj: Value) -> Option<Value> {
    if !holds_prototype(rt, obj) {
        return None;
    }
    let map = if descr::native_def(obj).is_some() {
        descr::native_js_properties(obj).and_then(Gc::<Dict>::exact)
    } else {
        storage(rt, obj)
    };
    map.and_then(|map| super::properties::prototype(rt, map))
}

pub(super) fn materialize(rt: &mut Rt, obj: Value) -> PyResult<Option<Gc<Dict>>> {
    if !obj.is_obj() {
        return Ok(None);
    }
    if rt.type_of(obj).js_native_expando.get() {
        if let Some(listener) = super::node::events::once_listener(obj) {
            return super::node::events::materialize_once(rt, obj, listener).map(Some);
        }
        return attrs::instance_dict(rt, obj);
    }
    let Some(generator) = generator(obj) else { return Ok(None) };
    if let Some(dict) = Gc::<Dict>::downcast(generator.js_expando()) {
        return Ok(Some(dict));
    }
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, obj);
        let own = dict::new(rt)?;
        // An allocation observer can publish a dict and write to it during allocation.
        let generator = AnyGen::downcast(roots[0]).expect("rooted generator");
        if let Some(existing) = Gc::<Dict>::downcast(generator.js_expando()) {
            return Ok(Some(existing));
        }
        generator.set_js_expando(rt, own);
        Ok(Gc::<Dict>::downcast(own))
    })
}
