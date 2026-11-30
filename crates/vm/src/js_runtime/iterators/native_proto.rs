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
        // A versioned prototype lets `pristine_next` prove its `next` without lookups.
        dict::keys_version(&mut vm.rt, storage);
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
        // SAFETY: JS helpers execute on the thread owning this Rt.
        let guard = &unsafe { VmThread::from_rt_ref(rt) }.interpreter().js_native_next[self as usize];
        let (version, index) = guard.get();
        let current = map.keys_version.get();
        if version != 0 && current == version {
            // SAFETY: the unique nonzero keys version still identifies this dict, its `next`
            // entry at `index` and that entry's data (not accessor) metadata.
            return unsafe { dict::value_at(map, index) } == self.original_next(rt);
        }
        let key = next_name(rt);
        if properties::is_accessor(rt, map, key) { return false; }
        let Some(Some(index)) = dict::find_fast(rt, map, key) else { return false };
        let Ok(index) = u32::try_from(index) else { return false };
        if current != dict::KEYS_UNCACHEABLE {
            guard.set((current, index));
        }
        // SAFETY: `find_fast` just resolved this entry index.
        unsafe { dict::value_at(map, index) == self.original_next(rt) }
    }

    /// Whether an iterator of this family without own properties gets its `@@iterator`
    /// from `%IteratorPrototype%` as the builtin that answers the receiver: the family
    /// prototype has no own `@@iterator` and still inherits from `%IteratorPrototype%`,
    /// whose `@@iterator` is that builtin data property. The keys versions of both
    /// prototypes pin a proof, with the family prototype's raw link and the entry's value.
    pub(in crate::js_runtime) fn iterates_itself(self, rt: &mut Rt) -> bool {
        let Some(family) = Gc::<Dict>::downcast(self.prototype(rt)) else { return false };
        let Some(parent) = Gc::<Dict>::exact(js::state_rt(rt, &super::ITERATOR_PROTO)) else { return false };
        fn guard(rt: &Rt, kind: NativeKind) -> &core::cell::Cell<(u32, u32, u32)> {
            // SAFETY: JS helpers execute on the thread owning this Rt.
            &unsafe { VmThread::from_rt_ref(rt) }.interpreter().js_native_self[kind as usize]
        }
        let (family_version, parent_version, index) = guard(rt, self).get();
        let is_self = |value: Value| descr::native_def(value).is_some_and(|def| core::ptr::eq(def, &super::ITERATOR_SELF));
        if family_version != 0
            && family.keys_version.get() == family_version
            && parent.keys_version.get() == parent_version
            && js::proto_dict_proto(rt, family.value(rt)) == parent.value(rt)
        {
            // SAFETY: the unique nonzero keys version still identifies `parent`, the entry
            // of its `@@iterator` at `index` and that entry's data (not accessor) metadata.
            return is_self(unsafe { dict::value_at(parent, index) });
        }
        let key = js::symbols::iterator(rt, false);
        if dict::lookup_fast(rt, family, key) != Some(None)
            || properties::prototype(rt, family) != Some(parent.value(rt))
            || properties::is_accessor(rt, parent, key)
        {
            return false;
        }
        let Some(Some(index)) = dict::find_fast(rt, parent, key) else { return false };
        let Ok(index) = u32::try_from(index) else { return false };
        let family_version = dict::keys_version(rt, family);
        let parent_version = dict::keys_version(rt, parent);
        if family_version != 0 && parent_version != 0 {
            guard(rt, self).set((family_version, parent_version, index));
        }
        // SAFETY: `find_fast` just resolved this entry index.
        is_self(unsafe { dict::value_at(parent, index) })
    }

    /// The proof [`Self::iterates_itself`] keeps while it holds: the family prototype and its
    /// keys version, `%IteratorPrototype%` and its keys version, and the entry index and value
    /// of the latter's `@@iterator`. A trace guards each, with the family's prototype link.
    pub(in crate::js_runtime) fn self_proof(self, rt: &mut Rt) -> Option<(Gc<Dict>, u32, Gc<Dict>, u32, u32, Value)> {
        if !self.iterates_itself(rt) {
            return None;
        }
        let family = Gc::<Dict>::downcast(self.prototype(rt))?;
        let parent = Gc::<Dict>::exact(js::state_rt(rt, &super::ITERATOR_PROTO))?;
        // SAFETY: JS helpers execute on the thread owning this Rt.
        let (family_version, parent_version, index) =
            unsafe { VmThread::from_rt_ref(rt) }.interpreter().js_native_self[self as usize].get();
        if family_version == 0 || family.keys_version.get() != family_version || parent.keys_version.get() != parent_version {
            return None;
        }
        // SAFETY: the unique nonzero keys version still identifies the entry at `index`.
        let method = unsafe { dict::value_at(parent, index) };
        Some((family, family_version, parent, parent_version, index, method))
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
