//! ECMAScript iterator prototypes, distinct from the immutable VM types that
//! implement their internal slots. An iterator record caches `next` at acquisition;
//! direct member reads continue to observe the live prototype on every access.

use abi::Value;
use objects::dict::{self, Dict};
use objects::{Gc, MethodDef, PyResult, Rt, Type, descr};

use crate::js_runtime::{self as js, properties};
use crate::registry::StateKey;
use crate::VmThread;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub(in crate::js_runtime) enum NativeKind { Array, Map, Set, String, RegExp }

struct Family {
    prototype: StateKey,
    original: StateKey,
    tag: &'static str,
    next: MethodDef,
}

impl Family {
    const fn new(tag: &'static str, next: fn(&mut Rt, Value, &[Value]) -> PyResult<Value>) -> Self {
        Self { prototype: StateKey::new(tag), original: StateKey::new(tag), tag,
            next: super::proto_method("next", next).with_js_receiver().with_js_length(0) }
    }
}

static NEXT_NAME: StateKey = StateKey::new("js.iteratorNextName");
static FAMILIES: [Family; 5] = [
    Family::new("Array Iterator", next::<{ NativeKind::Array as usize }>),
    Family::new("Map Iterator", next::<{ NativeKind::Map as usize }>),
    Family::new("Set Iterator", next::<{ NativeKind::Set as usize }>),
    Family::new("String Iterator", next::<{ NativeKind::String as usize }>),
    Family::new("RegExp String Iterator", next::<{ NativeKind::RegExp as usize }>),
];

fn next<const KIND: usize>(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let object = args[0];
    if native_kind(rt, object).is_none_or(|kind| kind as usize != KIND) {
        return Err(js::type_error(rt, "Iterator.prototype.next called on an incompatible receiver"));
    }
    // Use the branded internal step directly. Python `next` translates a
    // StopIteration from user code to exhaustion; JS `next()` must propagate it.
    let step = rt.type_of(object).iternext.get().expect("native iterator step");
    let item = step(rt, object)?;
    js::iterator_result(rt, item.unwrap_or(Value::UNDEFINED), item.is_none())
}

pub(super) fn install(vm: &mut VmThread) -> PyResult<()> {
    let parent = vm.state(&super::ITERATOR_PROTO);
    let key = js::name(&mut vm.rt, "next")?;
    vm.set_state(&NEXT_NAME, key);
    for family in &FAMILIES {
        let proto = properties::create(&mut vm.rt, parent)?;
        vm.set_state(&family.prototype, proto);
        let storage = Gc::<Dict>::downcast(proto).expect("iterator prototype dictionary");
        let method = descr::new_native_function(&mut vm.rt, &family.next, Value::NONE)?;
        vm.set_state(&family.original, method);
        properties::install_data(&mut vm.rt, storage, key, method, super::BUILTIN)?;
        let tag_key = js::symbols::to_string_tag(&vm.rt);
        let tag = js::new_str(&mut vm.rt, family.tag)?;
        properties::install_data(&mut vm.rt, storage, tag_key, tag, super::TAG)?;
    }
    Ok(())
}

pub(in crate::js_runtime) fn next_name(rt: &Rt) -> Value { js::state_rt(rt, &NEXT_NAME) }

impl NativeKind {
    /// Native data is private to these immutable implementation types. A cheap
    /// negative check keeps ordinary JS property reads off the registry path.
    pub(in crate::js_runtime) fn mark(self, ty: Gc<Type>) {
        ty.native_data.set_immediate(Value::int(self as i64).expect("small brand"));
    }
    pub(in crate::js_runtime) fn prototype(self, rt: &Rt) -> Value { js::state_rt(rt, &FAMILIES[self as usize].prototype) }
    pub(in crate::js_runtime) fn original_next(self, rt: &Rt) -> Value { js::state_rt(rt, &FAMILIES[self as usize].original) }
    pub(in crate::js_runtime) fn next_slot(self, rt: &Rt) -> Option<(Gc<Dict>, u32, Value)> {
        let proto = js::exact_js_dict(rt, self.prototype(rt))?;
        let key = next_name(rt);
        if properties::is_accessor(rt, proto, key) { return None; }
        let (index, _, next) = dict::str_entry_slot(rt, proto, Gc::<objects::string::Str>::exact(key)?)?;
        (next == self.original_next(rt)).then_some((proto, index, next))
    }
    pub(in crate::js_runtime) fn pristine_next(self, rt: &Rt) -> bool {
        let Some(map) = Gc::<Dict>::downcast(self.prototype(rt)) else { return false };
        let key = next_name(rt);
        !properties::is_accessor(rt, map, key) && dict::lookup_fast(rt, map, key).flatten() == Some(self.original_next(rt))
    }
}

pub(in crate::js_runtime) fn native_kind(rt: &Rt, object: Value) -> Option<NativeKind> {
    if !object.is_obj() { return None; }
    let ty = rt.type_of(object);
    let tag = ty.native_data.get();
    if !tag.is_int() { return None; }
    // Other native type owners can store integers too. Validate the exact
    // registered class; the tag is a filter, not an identity proof.
    let class = Some(ty);
    match tag.as_int() {
        0 if class == js::type_rt(rt, &js::protos::ARRAY_ITER_TYPE)
            || class == js::type_rt(rt, &js::buffers::JS_TYPED_ARRAY_ITERATOR_TYPE) => Some(NativeKind::Array),
        1 if class == js::type_rt(rt, &js::collections::MAP_ITERATOR_TYPE) => Some(NativeKind::Map),
        2 if class == js::type_rt(rt, &js::collections::SET_ITERATOR_TYPE) => Some(NativeKind::Set),
        3 if js::control::is_text_iterator(rt, object) => Some(NativeKind::String),
        4 if js::regexp::is_match_iterator(rt, object) => Some(NativeKind::RegExp),
        _ => None,
    }
}

fn collection_kind(rt: &Rt, obj: Value) -> Option<NativeKind> {
    native_kind(rt, obj).filter(|k| matches!(k, NativeKind::Map | NativeKind::Set))
}

/// Training-time proof for a direct `it.next` lookup. Callers must guard the
/// exact receiver class, absence of own storage (also excludes reparenting),
/// the prototype's keys version and, if specializing the call, its live value.
pub fn collection_next_slot(rt: &Rt, obj: Value, name: Value) -> Option<(Gc<Dict>, u32, Value)> {
    if name != next_name(rt) || js::native_expando_storage(rt, obj).is_some() { return None; }
    collection_kind(rt, obj)?.next_slot(rt)
}

/// Match the immutable definition *and its required receiver brand*. Borrowing
/// Map Iterator.prototype.next for a Set iterator must still throw.
pub fn collection_next_def(rt: &Rt, obj: Value, def: &MethodDef) -> bool {
    collection_kind(rt, obj).is_some_and(|kind| core::ptr::eq(def, &FAMILIES[kind as usize].next))
}

pub(in crate::js_runtime) fn prototype_for(rt: &Rt, kind: NativeKind, obj: Value) -> Value {
    js::native_expando::storage(rt, obj)
        .and_then(|map| properties::prototype(rt, map))
        .unwrap_or_else(|| kind.prototype(rt))
}
