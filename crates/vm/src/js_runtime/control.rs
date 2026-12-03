//! Iteration-based destructuring, `for … in` cursors, static switch lookup and the async
//! iteration steps of `for await` and `yield*` (`asyncfn`).

use std::cmp::Ordering;

use abi::Value;
use compiler::CodeFlags;
use compiler::opflags::JsControlOp;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::tuple::{self, Tuple};
use gc::Tracer;
use objects::native::{self, NativeObject};
use objects::{BuiltinType, Gc, MethodDef, NativeFn, PyResult, Rt, Type, TypeFlags, attribute, container, descr, instance, typeops};

use super::iterators::{self, NativeKind};
use super::ops_helpers::{get_prop, number_of};
use super::properties::{CONFIGURABLE, Property, WRITABLE};
use super::{JS_ARRAY_PROTO_KEY, JS_GENERATOR_PROTO_KEY, JS_OBJECT_PROTO_KEY, JS_STRING_PROTO_KEY,
    StateKey, TypeKey, call_this, int_value, is_callable, is_js_object, js_truthy,
    name, new_str, registered, state_rt, type_error, vm_of};
use crate::generator::AnyGen;
use crate::state::VmThread;

static ENUM_TYPE: TypeKey = TypeKey::new("JsForInIterator");
static EMPTY_ENUM: StateKey = StateKey::new("js.emptyForInIterator");
static BIND_TYPE: TypeKey = TypeKey::new("JsArrayBindingIterator");
static DESCRIBED_ITERATOR_TYPE: TypeKey = TypeKey::new("JsIteratorProperty");
static DEFAULT_ITERATOR: StateKey = StateKey::new("js.defaultIterator");
pub(super) static ARRAY_VALUES: StateKey = StateKey::new("js.Array.values builtin");
static RETURN_NAME: StateKey = StateKey::new("js.IteratorClose.return");

/// The proof that default array iteration is intact, read with loads and compares alone: no
/// state-table lookup and no downcast. `chain` is the array iterator prototype, its parent
/// and `Object.prototype` as [`refresh_array_binding`] walked them (`None`: unproved); the
/// nonzero, unique `keys` versions pin their keys (none has `return`, `next` is the data
/// entry at `next_index`), and `next` is the builtin that entry must still hold. `values`
/// records that `Array.prototype[Symbol.iterator]` is the builtin `values`; [`store_slot`]
/// drops the proof when that slot changes.
///
/// Invariant: the first and last dictionaries are state roots, and the parent is read only
/// after the first one's raw prototype link still names it, so no pointer is followed dead.
#[derive(Clone, Copy, Default)]
pub(crate) struct ArrayBindingGuard {
    chain: Option<[Gc<Dict>; 3]>,
    keys: [u32; 3],
    next_index: u32,
    next: Option<Value>,
    values: bool,
    /// The proofs of [`plain_table`] for `Set` and `Map`, in that order.
    tables: [Option<TableProof>; 2],
    /// The type versions at which `Set` and `Map`, in that order, had their builtin `add`
    /// and `set` ([`builtin_adder_version`]); 0 while unknown.
    adders: [u32; 2],
    /// The versions of `Set` and `Map`, in that order, each with its metatype's, at which
    /// the class constructed natively ([`native_constructor_versions`]); 0 while unknown.
    constructors: [(u32, u32); 2],
}

/// The proof that iterating an exact `Set` or `Map` without own properties runs no code:
/// `class` at the type version that pins the builtin `@@iterator` in its namespace, and the
/// builtin `next` as the data entry `next_index` of its iterator prototype `proto` under the
/// keys version `keys`. The class is compared before anything is read through it, and the
/// prototype is a state root.
#[derive(Clone, Copy)]
struct TableProof {
    class: Gc<Type>,
    version: u32,
    proto: Gc<Dict>,
    keys: u32,
    next_index: u32,
    next: Value,
}
// The own `@@iterator` of each builtin prototype below: the only storage of that property
// (the prototype's dict never holds the key). `UNBOUND` while absent; the value itself for
// the builtin's attributes (a writable, non-enumerable, configurable data property), which
// the iteration fast paths compare; else a [`DescribedIterator`]. `properties`' dict
// operations (`own`, `save`, `remove`, `assign`, `seal`) read and write it.
static ARRAY_ITERATOR_PROPERTY: StateKey = StateKey::new("js.Array.prototype Symbol.iterator");
static STRING_ITERATOR_PROPERTY: StateKey = StateKey::new("js.String.prototype Symbol.iterator");
static GENERATOR_ITERATOR_PROPERTY: StateKey = StateKey::new("js.Generator.prototype Symbol.iterator");
static OBJECT_ITERATOR_PROPERTY: StateKey = StateKey::new("js.Object.prototype Symbol.iterator");
static ARRAY_KEYS_VERSION: StateKey = StateKey::new("js.Array.prototype enumerable keys");
static STRING_KEYS_VERSION: StateKey = StateKey::new("js.String.prototype enumerable keys");
static OBJECT_KEYS_VERSION: StateKey = StateKey::new("js.Object.prototype enumerable keys");

pub(super) static CONTROL: MethodDef = MethodDef::method(
    "_js_control", NativeFn::Positional { min: 2, max: 4, f: dispatch },
)
.as_intrinsic(objects::Intrinsic::JsControl)
.with_trace(trace_control)
.with_probe(probe_control);

/// The literal's array and whether the source is a `Map` when a control call runs no guest
/// code where the recorder has no lowering of its own: `[...source]` of a `Map` or `Set`
/// that its builtin iterator walks natively ([`plain_table`]).
fn plain_spread(rt: &Rt, args: &[Value], names: Value) -> Option<(Gc<List>, bool)> {
    let &[op, target, source] = args else { return None };
    if !names.is_none() || !op.is_int() || op.as_int() != JsControlOp::ArraySpread as i64 {
        return None;
    }
    Some((Gc::<List>::exact(target)?, plain_table(rt, source)?))
}

fn probe_control(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> bool {
    plain_spread(rt, args, names).is_some()
}

fn trace_control(rt: &mut Rt, _: Value, args: &[Value], names: Value) -> Option<PyResult<Value>> {
    let (target, map) = plain_spread(rt, args, names)?;
    Some(super::collections::spread_plain(rt, args[2], map, target).map(|()| args[1]))
}
static DEFAULT_ITERATOR_DEF: MethodDef = MethodDef::method(
    "[Symbol.iterator]", NativeFn::Positional { min: 1, max: 1, f: default_iterator },
)
.with_js_receiver();
static BIND_METHODS: &[MethodDef] = &[
    MethodDef::method("next", NativeFn::JsNoArgs(bind_next_object)),
];

/// A builtin prototype's own `@@iterator` whose attributes are not the builtin's, as its
/// slot holds it.
struct DescribedIterator(Property);

// SAFETY: the property's values are immutable after allocation and reported here.
unsafe impl NativeObject for DescribedIterator {
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.0.value());
        tracer.value(self.0.getter());
        tracer.value(self.0.setter());
    }
}

/// The attributes of a builtin prototype's `@@iterator`.
const BUILTIN_ITERATOR_FLAGS: u32 = WRITABLE | CONFIGURABLE;

pub(super) fn install(vm: &mut VmThread) -> PyResult<()> {
    let base = vm.rt.ty(BuiltinType::Object);
    let described = typeops::new_static_type(
        &mut vm.rt,
        &typeops::StaticTypeSpec {
            name: "JsIteratorProperty",
            module: "js",
            doc: Some("A builtin prototype's @@iterator with other than its builtin attributes."),
            layout: native::layout(0),
            flags: TypeFlags::DISALLOW_INSTANTIATION,
            methods: &[],
        },
        &[base],
    )?;
    vm.register_type(&DESCRIBED_ITERATOR_TYPE, described);
    for (key, name, fields, methods) in [
        (&ENUM_TYPE, "JsForInIterator", 7, &[][..]),
        (&BIND_TYPE, "JsArrayBindingIterator", 4, BIND_METHODS),
    ] {
        let create = if core::ptr::eq(key, &BIND_TYPE) {
            super::native_expando::new_type
        } else {
            typeops::new_static_type
        };
        let ty = create(
            &mut vm.rt,
            &typeops::StaticTypeSpec {
                name,
                module: "js",
                doc: None,
                layout: instance::layout(fields),
                flags: TypeFlags::NONE,
                methods,
            },
            &[base],
        )?;
        if core::ptr::eq(key, &ENUM_TYPE) {
            ty.iternext.set(Some(enum_next));
            ty.iternext_fast.set(Some(enum_next_fast));
        } else {
            NativeKind::String.mark(ty);
            ty.iternext.set(Some(bind_next_native));
        }
        vm.register_type(key, ty);
    }
    Ok(())
}

/// Installs default iterator methods after the runtime's well-known symbols exist.
pub(super) fn install_iterator_methods(rt: &mut Rt) -> PyResult<()> {
    let method = descr::new_native_function(rt, &DEFAULT_ITERATOR_DEF, Value::NONE)?;
    vm_of(rt).set_state(&DEFAULT_ITERATOR, method);
    let key = name(rt, "return")?;
    vm_of(rt).set_state(&RETURN_NAME, key);
    let array = Gc::<Dict>::downcast(state_rt(rt, &JS_ARRAY_PROTO_KEY)).expect("installed array prototype");
    let values = name(rt, "values")?;
    let values = dict::lookup(rt, array, values)?.expect("installed Array.prototype.values");
    for (key, value) in [
        (&ARRAY_VALUES, values),
        (&ARRAY_ITERATOR_PROPERTY, values),
        (&STRING_ITERATOR_PROPERTY, method),
        (&GENERATOR_ITERATOR_PROPERTY, method),
    ] {
        vm_of(rt).set_state(key, value);
    }
    for (key, tag) in [
        (&BIND_TYPE, "String Iterator"),
        (&super::protos::ARRAY_ITER_TYPE, "Array Iterator"),
        (&super::buffers::JS_TYPED_ARRAY_ITERATOR_TYPE, "Array Iterator"),
    ] {
        let ty = registered(rt, key)?;
        super::iterators::install_iterator_symbols(rt, ty, tag)?;
    }
    record_prototype_versions(rt);
    Ok(())
}

/// Records the keys versions of the builtin prototypes whose installed keys are all
/// non-enumerable, which `for … in` then skips while they are unchanged.
pub(super) fn record_prototype_versions(rt: &mut Rt) {
    for (proto, recorded) in [
        (&JS_ARRAY_PROTO_KEY, &ARRAY_KEYS_VERSION),
        (&JS_STRING_PROTO_KEY, &STRING_KEYS_VERSION),
        (&JS_OBJECT_PROTO_KEY, &OBJECT_KEYS_VERSION),
    ] {
        let proto = Gc::<Dict>::exact(state_rt(rt, proto)).expect("installed prototype");
        let version = dict::keys_version(rt, proto);
        vm_of(rt).set_state(recorded, int_value(i64::from(version)));
    }
    refresh_array_binding(rt);
}

pub(super) fn is_iterator_key(rt: &Rt, key: Value) -> bool {
    key.is_obj() && key == super::symbols::iterator(rt, false)
}

/// The slot holding the own `@@iterator` of the builtin prototype `proto`.
fn iterator_property_slot(rt: &Rt, proto: Value) -> Option<&'static StateKey> {
    [
        (&JS_ARRAY_PROTO_KEY, &ARRAY_ITERATOR_PROPERTY),
        (&JS_STRING_PROTO_KEY, &STRING_ITERATOR_PROPERTY),
        (&JS_GENERATOR_PROTO_KEY, &GENERATOR_ITERATOR_PROPERTY),
        (&JS_OBJECT_PROTO_KEY, &OBJECT_ITERATOR_PROPERTY),
    ].into_iter().find_map(|(key, slot)| (state_rt(rt, key) == proto).then_some(slot))
}

/// The slot standing for the property `key` of the dict `target`: the own `@@iterator` of a
/// builtin prototype that keeps it in a slot.
pub(super) fn iterator_slot(rt: &Rt, target: Gc<Dict>, key: Value) -> Option<&'static StateKey> {
    if !is_iterator_key(rt, key) {
        return None;
    }
    iterator_property_slot(rt, target.value(rt))
}

/// The slot holding the own `@@iterator` of the builtin prototype `target`, if it has one.
pub(super) fn prototype_iterator_slot(rt: &Rt, target: Gc<Dict>) -> Option<&'static StateKey> {
    iterator_property_slot(rt, target.value(rt))
}

/// Whether neither the plain object `object` (inheriting from `Object.prototype`) nor
/// `Object.prototype` has `@@iterator`: `Array.from` then takes `object` as an array-like,
/// decided here without running code.
pub(super) fn plain_without_iterator(rt: &Rt, object: Gc<Dict>) -> bool {
    state_rt(rt, &OBJECT_ITERATOR_PROPERTY).is_unbound()
        && dict::lookup_fast(rt, object, super::symbols::iterator(rt, false)) == Some(None)
}

/// The property a slot holds, `None` while absent.
pub(super) fn slot_property(rt: &Rt, slot: &'static StateKey) -> Option<Property> {
    let held = state_rt(rt, slot);
    if held.is_unbound() {
        return None;
    }
    Some(match native::get::<DescribedIterator>(&held) {
        Some(described) => described.0,
        None => Property::from_parts(BUILTIN_ITERATOR_FLAGS, held, Value::UNDEFINED, Value::UNDEFINED),
    })
}

/// Stores `property` (`None`: deletes it) in the slot of the builtin prototype `target`.
pub(super) fn store_slot(rt: &mut Rt, target: Gc<Dict>, slot: &'static StateKey, property: Option<Property>) -> PyResult<()> {
    let held = match property {
        None => Value::UNBOUND,
        Some(property) if !property.accessor() && property.flags() == BUILTIN_ITERATOR_FLAGS => property.value(),
        Some(property) => {
            let ty = registered(rt, &DESCRIBED_ITERATOR_TYPE)?;
            native::alloc(rt, ty, DescribedIterator(property))?
        }
    };
    vm_of(rt).set_state(slot, held);
    if core::ptr::eq(slot, &ARRAY_ITERATOR_PROPERTY) {
        // The kept proof of default array iteration records this slot's value.
        let guard = &vm_of(rt).interpreter().js_array_binding;
        guard.set(ArrayBindingGuard { chain: None, ..guard.get() });
    }
    // The slot stands for a key of the prototype: compiled code that guards the
    // prototype's keys (or depends on them) relies on the slot too.
    dict::invalidate_keys_version(rt, target);
    Ok(())
}

/// Assigns (`Some`) or deletes (`None`) the `@@iterator` of `obj`, an array or a dict;
/// `false` for other values. A refused assignment or deletion is the strict `TypeError`.
pub(super) fn set_iterator_property(rt: &mut Rt, obj: Value, value: Option<Value>) -> PyResult<bool> {
    if let Some(items) = Gc::<List>::exact(obj) {
        super::array_props::set_symbol_iterator(rt, items, value)?;
        return Ok(true);
    }
    if let Some(storage) = Gc::<Dict>::downcast(obj) {
        let key = super::symbols::iterator(rt, false);
        if let Some(value) = value {
            super::properties::set(rt, storage, key, value)?;
        } else {
            super::properties::delete(rt, storage, key)?;
        }
        return Ok(true);
    }
    Ok(false)
}

/// Both lookups elided when opening a fresh array value iterator still find their
/// original methods. Changing `@@iterator` invalidates the array prototype's keys; an
/// ordinary overwrite of the iterator prototype's `next` need not change its keys.
pub fn default_array_iteration(rt: &Rt) -> bool {
    array_iteration_intact(rt) || (builtin_array_values(rt) && NativeKind::Array.pristine_next(rt))
}

fn builtin_array_values(rt: &Rt) -> bool {
    state_rt(rt, &ARRAY_ITERATOR_PROPERTY) == state_rt(rt, &ARRAY_VALUES)
}

/// The current slot and expected value of the public `next` data property of a fresh
/// Array iterator. An ordinary overwrite preserves both the key and its index.
pub fn array_iterator_next_plan(rt: &Rt) -> Option<(Gc<Dict>, u32, Value)> {
    NativeKind::Array.next_slot(rt)
}

/// Follow the actual links, not the installation-time parents: reparenting a
/// `JsProtoDict` can change its link without changing its key layout.
fn array_iterator_chain(rt: &Rt) -> Option<[Gc<Dict>; 3]> {
    let a = super::exact_js_dict(rt, NativeKind::Array.prototype(rt))?;
    let b = super::exact_js_dict(rt, super::properties::prototype_or_default(rt, a))?;
    let c = super::exact_js_dict(rt, super::properties::prototype_or_default(rt, b))?;
    super::properties::prototype_or_default(rt, c).is_none().then_some([a, b, c])
}

/// Dictionaries whose keys establish that a fresh array iterator has no `return`.
/// A trace must also guard the links stored as `JsProtoDict` fields.
pub fn array_iterator_close_keys(rt: &Rt) -> Option<[Gc<Dict>; 3]> {
    let chain = array_iterator_chain(rt)?;
    let key = state_rt(rt, &RETURN_NAME);
    chain.iter().all(|&dict| dict::lookup_fast(rt, dict, key) == Some(None)).then_some(chain)
}

/// Whether a fresh array iterator has no `return` to call: the keys the binding guard
/// last proved for [`array_iterator_close_keys`]'s chain, else the chain itself.
pub(super) fn array_iterator_close_absent(rt: &mut Rt) -> bool {
    array_binding_intact(rt) || refresh_array_binding(rt) || array_iterator_close_keys(rt).is_some()
}

/// Whether a fresh array iterator still steps through the builtin `next` and has no `return`
/// to call, by the kept proof ([`ArrayBindingGuard`]): three keys versions, one raw
/// prototype link and the live `next` value.
#[inline]
fn array_binding_intact(rt: &Rt) -> bool {
    // SAFETY: JS helpers execute on the thread owning this Rt.
    let guard = unsafe { VmThread::from_rt_ref(rt) }.interpreter().js_array_binding.get();
    array_chain_intact(rt, guard)
}

#[inline]
fn array_chain_intact(rt: &Rt, guard: ArrayBindingGuard) -> bool {
    let Some([proto, parent, root]) = guard.chain else { return false };
    // The cached layout has one mutable raw link. In the exact parent dict, changing
    // its prototype override invalidates its keys. Object.prototype always ends the walk.
    let intact = proto.keys_version.get() == guard.keys[0]
        && proto.fields().get(super::PROTO_FIELD as usize) == parent.value(rt)
        && parent.keys_version.get() == guard.keys[1]
        && root.keys_version.get() == guard.keys[2]
        // SAFETY: the unique nonzero keys version still identifies this dict and slot.
        && Some(unsafe { dict::value_at(proto, guard.next_index) }) == guard.next;
    debug_assert!(!intact || (NativeKind::Array.pristine_next(rt) && array_iterator_close_keys(rt).is_some()));
    intact
}

/// Whether default array iteration is intact, by the kept proof: `Array.prototype`'s
/// `@@iterator` is the builtin `values`, the array iterator prototype's `next` is the
/// builtin, and no prototype of a fresh array iterator has `return`. `false` may only mean
/// the proof is out of date: a caller then decides by the lookups it replaces.
#[inline]
pub(super) fn array_iteration_intact(rt: &Rt) -> bool {
    // SAFETY: JS helpers execute on the thread owning this Rt.
    let guard = unsafe { VmThread::from_rt_ref(rt) }.interpreter().js_array_binding.get();
    let intact = guard.values && array_chain_intact(rt, guard);
    debug_assert!(!intact || builtin_array_values(rt));
    intact
}

#[cold]
fn refresh_array_binding(rt: &mut Rt) -> bool {
    let Some((_, next_index, next)) = array_iterator_next_plan(rt) else { return false };
    let Some(chain) = array_iterator_close_keys(rt) else { return false };
    let [proto, parent, root] = chain;
    if super::is_proto_dict(rt, proto.value(rt)) && parent.value(rt).is_dict()
        && proto.fields().get(super::PROTO_FIELD as usize) == parent.value(rt)
        && root.value(rt) == state_rt(rt, &JS_OBJECT_PROTO_KEY)
    {
        let keys = chain.map(|dict| dict::keys_version(rt, dict));
        if !keys.contains(&0) {
            let values = builtin_array_values(rt);
            let guard = &vm_of(rt).interpreter().js_array_binding;
            guard.set(ArrayBindingGuard { chain: Some(chain), keys, next_index, next: Some(next), values, ..guard.get() });
        }
    }
    true
}

fn unobserved_binding(rt: &Rt) -> bool {
    // SAFETY: JS helpers execute on the thread owning this Rt.
    let vm = unsafe { VmThread::from_rt_ref(rt) };
    !vm.tracing_active() && !vm.config().step_reenter
}

/// The outer iterator record already captured its native method. Check the fresh
/// inner row's protocol before (and never after) changing the table cursor.
pub(crate) fn next_binding_pair(rt: &mut Rt, state: Value) -> Option<(Value, Value)> {
    let (_, source) = native_binding(rt, state)?;
    if !builtin_array_values(rt) || !(array_binding_intact(rt) || refresh_array_binding(rt)) {
        return None;
    }
    super::collections::next_entry_pair(rt, source)
}

/// Whether `BindStart` of `value` for a pattern of `need` leading elements answers `value`
/// itself, so the pattern indexes it directly: an exact array without holes, own properties
/// or locks (its header's `aux` word is 0) and with at least `need` elements, while
/// [`default_array_iteration`].
pub fn binds_directly(rt: &Rt, value: Value, need: usize) -> bool {
    Gc::<List>::exact(value).is_some_and(|items| items.header().aux() == 0 && need <= list::len(items))
        && unobserved_binding(rt) && array_iteration_intact(rt)
}

/// The interpreter's answer to a call of the control helper with `args` (the operation, then
/// its operands) that needs no call: `BindStart` of an array that [`binds_directly`] (the
/// array) and `ArrayIntact`. `None` for every other call, which runs the helper.
#[inline]
pub fn control_quick(rt: &Rt, args: &[Value]) -> Option<Value> {
    const BIND_START: i64 = JsControlOp::BindStart as i64;
    const ARRAY_INTACT: i64 = JsControlOp::ArrayIntact as i64;
    let op = *args.first()?;
    if !op.is_int() {
        return None;
    }
    match (op.as_int(), args.len()) {
        (BIND_START, 3) => {
            let (value, count) = (args[1], args[2]);
            (count.is_int()
                && usize::try_from(count.as_int()).is_ok_and(|need| binds_directly(rt, value, need)))
            .then_some(value)
        }
        (ARRAY_INTACT, 2) if !unobserved_binding(rt) => Some(Value::FALSE),
        (ARRAY_INTACT, 2) if array_iteration_intact(rt) => Some(Value::TRUE),
        (ARRAY_INTACT, 2) if !builtin_array_values(rt) => Some(Value::FALSE),
        _ => None,
    }
}

/// The `@@iterator` of `value` when finding it reads one prototype slot and runs no code: an
/// exact array without own properties (its prototype is `Array.prototype`) or an exact string,
/// while that prototype's slot is set. The first case of [`iterator_property`].
fn plain_iterator_method(rt: &Rt, value: Value) -> Option<Value> {
    let slot = if let Some(items) = Gc::<List>::exact(value) {
        if list::js_properties(items).is_some() {
            return None;
        }
        &ARRAY_ITERATOR_PROPERTY
    } else if Gc::<Str>::exact(value).is_some() {
        &STRING_ITERATOR_PROPERTY
    } else {
        return None;
    };
    let method = state_rt(rt, slot);
    (!method.is_unbound() && native::get::<DescribedIterator>(&method).is_none()).then_some(method)
}

/// The Symbol.iterator property bypasses string coercion and is not a string key.
pub(super) fn iterator_property(rt: &mut Rt, obj: Value) -> PyResult<Option<Value>> {
    iterator_lookup(rt, obj, false)
}

/// [`iterator_property`] for `GetIterator`, which only calls the method with `obj` as its
/// receiver: a class's method may come back unbound ([`super::symbols::get_for_call`]).
fn iterator_method(rt: &mut Rt, obj: Value) -> PyResult<Option<Value>> {
    iterator_lookup(rt, obj, true)
}

fn iterator_lookup(rt: &mut Rt, obj: Value, for_call: bool) -> PyResult<Option<Value>> {
    if let Some(method) = plain_iterator_method(rt, obj) {
        return Ok(Some(method));
    }
    if obj.is_none() || obj.is_undefined() {
        return Err(type_error(rt, "Cannot read Symbol.iterator of null or undefined"));
    }
    if AnyGen::downcast(obj).is_some_and(|generator| !is_js_generator(generator)) {
        return Ok(None);
    }
    let key = super::symbols::iterator(rt, false);
    if super::proxy::is_proxy(rt, obj) {
        let method = super::proxy::get(rt, obj, key, obj)?;
        return Ok((!method.is_undefined() && !method.is_none()).then_some(method));
    }
    if iterators::native_kind(rt, obj).is_some() {
        return super::ops_helpers::lookup_chain(rt, obj, obj, key, true);
    }
    if let Some(property) = super::native_props::expando_own(rt, obj, key)? {
        return property.read(rt, obj).map(Some);
    }
    if super::typed_array::is_buffer_family(obj) {
        if let Some(Some(property)) = super::typed_array::own_named(rt, obj, key)? {
            return property.read(rt, obj).map(Some);
        }
        let proto = super::properties::object_prototype(rt, obj)?;
        let method = super::ops_helpers::lookup_chain(rt, proto, obj, key, true)?;
        return Ok(Some(method.unwrap_or(Value::UNDEFINED)));
    }
    if let Some(items) = super::arguments::items(rt, obj) {
        // A missing method here is JS `undefined`, not the Python iterator fallback.
        let method = super::arguments::lookup(rt, items, key, true)?;
        return Ok(Some(method.unwrap_or(Value::UNDEFINED)));
    }
    let current = if Gc::<Dict>::downcast(obj).is_some() {
        obj
    } else if let Some(items) = Gc::<List>::exact(obj) {
        if let Some(method) = super::array_props::get_own(rt, items, key, obj)? {
            return Ok(Some(method));
        }
        super::array_props::array_prototype(rt, items)?
    } else if Gc::<Str>::exact(obj).is_some() {
        state_rt(rt, &JS_STRING_PROTO_KEY)
    } else if AnyGen::downcast(obj).is_some_and(is_js_generator) {
        state_rt(rt, &JS_GENERATOR_PROTO_KEY)
    } else {
        // A JS class instance and any other non-dict heap object keeps `@@iterator` as an
        // actual symbol-keyed member of its class MRO, its instance storage or an iterator
        // prototype view. Resolving it through `get_prop` would re-enter this function, so
        // the key is looked up directly; a miss still lets `bind_start_method` fall back to
        // the native `__iter__` interop path.
        return symbol_iterator_property(rt, obj, key, for_call);
    };
    super::ops_helpers::lookup_chain(rt, current, obj, key, true)
}

/// `@@iterator` of a non-dict JS object: its own and inherited symbol members as stored on
/// the class MRO, with the receiver still bound by the caller when it invokes the method.
fn symbol_iterator_property(rt: &mut Rt, obj: Value, key: Value, for_call: bool) -> PyResult<Option<Value>> {
    if let Some(proto) = super::iterators::instance_proto(rt, obj) {
        return super::ops_helpers::lookup_chain(rt, proto, obj, key, true);
    }
    if let Some(found) = super::class_prototype::property(rt, obj, key, true)? {
        return Ok(found.filter(|method| !method.is_undefined()));
    }
    if let Some(function) = super::function_props::js_function(obj)
        && let Some(found) = super::function_props::lookup(rt, function, obj, key, true)?
    {
        return Ok(found.filter(|method| !method.is_undefined()));
    }
    let method = if for_call {
        super::symbols::get_for_call(rt, obj, key)?
    } else {
        super::symbols::get(rt, obj, key)?
    };
    if let Some(method) = method {
        return Ok(Some(method));
    }
    Ok(super::class_prototype::instance_lookup(rt, obj, key, true)?.flatten().filter(|method| !method.is_undefined()))
}

/// Whether the builtin prototype `proto` has its own `@@iterator` in a slot, which its
/// own keys list first among its symbols.
pub(super) fn builtin_iterator_own(rt: &Rt, proto: Value) -> bool {
    iterator_property_slot(rt, proto).is_some_and(|slot| slot_property(rt, slot).is_some())
}

fn dispatch(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let op = args[0].is_int().then(|| JsControlOp::from_i64(args[0].as_int())).flatten();
    let obj = args[1];
    if let (Some(JsControlOp::SuperGet), Some(class), &[receiver, key]) =
        (op, Gc::<Type>::downcast(obj), &args[2..])
    {
        return super::class_prototype::super_get(rt, class, receiver, key);
    }
    if args.len() > 3 {
        return Err(type_error(rt, "Invalid JS control operation or arguments"));
    }
    match (op, args.get(2).copied()) {
        (Some(JsControlOp::Enum), None) => enumerate(rt, obj),
        (Some(JsControlOp::LoopIter), None) => loop_iterator(rt, obj),
        (Some(JsControlOp::ArrayElide), Some(n)) if n.is_int() && n.as_int() >= 0
            && let Some(target) = Gc::<List>::exact(obj) =>
        {
            let length = usize::try_from(n.as_int()).ok()
                .and_then(|n| list::len(target).checked_add(n))
                .filter(|&len| len <= u32::MAX as usize)
                .ok_or_else(|| super::range_error(rt, "Invalid array length"))?;
            list::resize_js(rt, target, length)?;
            Ok(obj)
        }
        (Some(JsControlOp::ArraySpread), Some(source)) if let Some(target) = Gc::<List>::exact(obj) => {
            spread_into(rt, target, source)?;
            Ok(obj)
        }
        (Some(JsControlOp::BindStart), Some(count)) if count.is_int() => {
            bind_start(rt, obj, usize::try_from(count.as_int()).ok())
        }
        (Some(JsControlOp::BindNext | JsControlOp::BindSkip | JsControlOp::BindRest), Some(index))
            if index.is_int() && index.as_int() >= 0 && is_binding(rt, obj) =>
        {
            let index = usize::try_from(index.as_int())
                .map_err(|_| super::range_error(rt, "Invalid binding index"))?;
            match op {
                Some(JsControlOp::BindRest) => bind_rest(rt, obj, index),
                Some(JsControlOp::BindSkip) => Ok(bind_step(rt, obj, index, false)?.unwrap_or(Value::UNDEFINED)),
                _ => Ok(bind_step(rt, obj, index, true)?.unwrap_or(Value::UNDEFINED)),
            }
        }
        (Some(JsControlOp::BindClose | JsControlOp::BindAbort), None) if is_binding(rt, obj) => {
            let closed = bind_close(rt, obj);
            if matches!(op, Some(JsControlOp::BindAbort)) {
                if closed.is_err() {
                    rt.clear_exception();
                }
            } else {
                closed?;
            }
            Ok(Value::UNDEFINED)
        }
        (Some(JsControlOp::Switch), Some(keys)) if let Some(keys) = Gc::<Tuple>::exact(keys) => {
            Ok(switch_lookup(obj, keys))
        }
        (Some(JsControlOp::TemplateObject), Some(raw))
            if let (Some(cooked), Some(raw)) = (Gc::<Tuple>::exact(obj), Gc::<Tuple>::exact(raw)) =>
        {
            super::array_props::template_object(rt, cooked, raw)
        }
        (Some(JsControlOp::YieldIterator), None) => super::iterators::yield_iterator(rt, obj),
        (Some(JsControlOp::YieldNext), Some(received)) => super::asyncfn::yield_next(vm_of(rt), obj, received),
        (Some(JsControlOp::YieldAbrupt), Some(exception)) => {
            super::asyncfn::yield_abrupt(vm_of(rt), obj, exception)
        }
        (Some(JsControlOp::AsyncNext), received) => super::asyncfn::async_next(vm_of(rt), obj, received),
        (Some(JsControlOp::AsyncDone), None) => super::asyncfn::async_done(rt, obj),
        (Some(JsControlOp::AsyncAbrupt), Some(exception)) => {
            super::asyncfn::async_abrupt(vm_of(rt), obj, exception)
        }
        (Some(JsControlOp::AsyncIsReturn), None) => Ok(Value::from_bool(super::asyncfn::is_async_return(rt, obj))),
        (Some(JsControlOp::AsyncReturn), None) => Err(super::asyncfn::raise_return(rt, obj)),
        (Some(JsControlOp::ArrayIntact), None) => Ok(Value::from_bool(unobserved_binding(rt)
            && builtin_array_values(rt) && (array_binding_intact(rt) || refresh_array_binding(rt)))),
        (Some(JsControlOp::NewTarget), None) => Ok(super::new_target::read(rt, obj)),
        _ => Err(type_error(rt, "Invalid JS control operation or arguments")),
    }
}

// Static switch tables are sorted by the identical order in TS codegen, then dispatched by
// ordinal. Neither lookup nor its ordinal branch can invoke user code or perform coercion.
fn switch_rank(key: Value) -> Option<u8> {
    if key.is_undefined() { Some(0) }
    else if key.is_none() { Some(1) }
    else if key.is_bool() { Some(2) }
    else if number_of(key).is_some_and(|n| !n.is_nan()) { Some(3) }
    else if Gc::<Str>::exact(key).is_some() { Some(4) }
    else { None }
}

/// Longest `switch` table [`switch_lookup`] scans for the scrutinee's identity first.
const IDENTITY_SCAN: usize = 32;

/// Match the compiler's sorted table of primitive switch cases, with the same
/// numeric and string ordering as the ordinary Switch control instruction.
pub fn switch_lookup(value: Value, keys: Gc<Tuple>) -> Value {
    let miss = || int_value(-1);
    let keys = tuple::as_slice(&keys);
    if let Some(header) = keys.first().and_then(|&v| Gc::<objects::bytes::Bytes>::downcast(v)) {
        let Some(text) = Gc::<Str>::exact(value) else { return miss() };
        let [initial, lo, slots @ ..] = objects::bytes::as_bytes(&header) else { return miss() };
        let unit = match initial {
            0 => string::len(text),
            1 if string::len(text) != 0 => string::code_point_at(text, 0) as usize,
            _ => return miss(),
        };
        let Some(&index) = slots.get(unit.wrapping_sub(usize::from(*lo))) else { return miss() };
        if let Some(key) = keys.get(usize::from(index)).and_then(|&v| Gc::<Str>::exact(v))
            && string::eq(text, key)
        {
            return int_value(i64::from(index) - 1);
        }
        return miss();
    }
    // An interned scrutinee is most often the constant of its case label: identity
    // answers a small table without an ordering comparison.
    if keys.len() <= IDENTITY_SCAN
        && Gc::<Str>::exact(value).is_some_and(string::is_interned)
        && let Some(index) = keys.iter().position(|&key| key == value)
    {
        return int_value(index as i64);
    }
    let Some(rank) = switch_rank(value) else { return miss() };
    let ordinal = keys.binary_search_by(|&key| {
        // A pair of immediate numbers is exact and has the same rank. Avoid
        // converting both to a double and checking their ranks at every probe.
        if key.is_int() && value.is_int() {
            return key.as_int().cmp(&value.as_int());
        }
        let order = switch_rank(key).cmp(&Some(rank));
        if order != Ordering::Equal {
            return order;
        }
        match rank {
            2 => key.as_bool().cmp(&value.as_bool()),
            3 => number_of(key).partial_cmp(&number_of(value)).unwrap_or(Ordering::Less),
            4 => string::compare(Gc::<Str>::exact(key).expect("rank checked"), Gc::<Str>::exact(value).expect("rank checked")),
            _ => Ordering::Equal,
        }
    });
    ordinal.map_or_else(|_| miss(), |i| int_value(i as i64))
}

// Array destructuring uses direct indexing only for exact lists with the still-current builtin
// iterator and a pattern without reentrant operations between reads. All other paths keep
// the iterator, cached next method, current position and sticky done state.
const BIND_SOURCE: u32 = 0;
const BIND_NEXT: u32 = 1;
const BIND_KIND: u32 = 2;
const BIND_INDEX: u32 = 3;
const DONE: i64 = 0;
const TEXT: i64 = 2;
const JS: i64 = 3;
const NATIVE: i64 = 4;
const PYTHON: i64 = 5;
/// Steps a generator source whose captured `next` is the pristine `Generator.prototype.next`.
const GENERATOR: i64 = 6;

/// Field of a binding state holding the iterator it steps.
pub const BINDING_SOURCE: u32 = BIND_SOURCE;
/// Field of a binding state holding how it steps its source (an int).
pub const BINDING_KIND: u32 = BIND_KIND;
/// [`BINDING_KIND`] of a state stepping a builtin `Map`/`Set` or typed-array iterator by its
/// native step.
pub const BINDING_NATIVE: i64 = NATIVE;

/// Field holding the method for a custom iterator (`None` for text).
pub const BINDING_NEXT: u32 = BIND_NEXT;
/// Next code-point index of a string binding.
pub const BINDING_INDEX: u32 = BIND_INDEX;
/// A binding that steps its string source directly.
pub const BINDING_TEXT: i64 = TEXT;
/// An exhausted binding; exhaustion remains sticky.
pub const BINDING_DONE: i64 = DONE;

/// Recorded state of the native string binding's next step.
pub enum TextStep {
    /// Return an in-bounds Latin-1 character.
    Item {
        /// Whether the source's units are inline, not out of line
        /// ([`objects::string::Str::PREFIX_FLAG`]).
        inline: bool,
    },
    /// Mark the binding exhausted without returning a character.
    End,
    /// Already exhausted.
    Done,
}

/// Prototype entry proving that acquisition of an exact string constructs the native
/// string record. The caller guards String.prototype's keys (including its iterator
/// slot), and the returned iterator prototype's keys and live `next` value.
pub fn string_iterator_plan(rt: &Rt) -> Option<(Gc<Type>, Gc<Dict>, u32, Value)> {
    if state_rt(rt, &STRING_ITERATOR_PROPERTY) != state_rt(rt, &DEFAULT_ITERATOR) { return None; }
    let class = super::type_rt(rt, &BIND_TYPE)?;
    let layout = instance::fresh_layout(class)?;
    if layout.fields_offset != abi::GcHeader::SIZE || layout.capacity != 0 { return None; }
    let (proto, slot, method) = NativeKind::String.next_slot(rt)?;
    Some((class, proto, slot, method))
}

/// What a trace needs to make, as the interpreter's `LoopIter` does, the binding of an exact
/// `Map` or `Set` whose iteration runs no code ([`super::collections::plain_iteration`]): a
/// fresh iterator over its table stepped natively ([`BINDING_NATIVE`]).
#[derive(Clone, Copy, Debug)]
pub struct TableLoopPlan {
    /// Whether the collection is a `Map` (iterating its entries) or a `Set` (its values).
    pub map: bool,
    /// The collection's exact class, whose version pins its `@@iterator`.
    pub class: Gc<Type>,
    /// The iterator class: fields `JsLeaf::ITERATOR_*` inline, no slots.
    pub iterator: Gc<Type>,
    /// The binding class: fields [`BINDING_SOURCE`] … inline, no slots.
    pub binding: Gc<Type>,
    /// The iterator prototype, the entry index of its `next` and the builtin `next` there,
    /// whose keys version and entry value the trace guards.
    pub iter_proto: Gc<Dict>,
    /// See [`Self::iter_proto`].
    pub next: u32,
    /// See [`Self::iter_proto`].
    pub builtin: Value,
}

/// The [`TableLoopPlan`] of `value` when `LoopIter` of it makes a native binding of a fresh
/// iterator without running code and its table exists; `None` otherwise.
pub fn table_loop_plan(rt: &Rt, value: Value) -> Option<TableLoopPlan> {
    let map = super::collections::plain_iteration(rt, value)?;
    super::collections::trace_storage(rt, value, map)?;
    let class = rt.type_of(value);
    if class.version.get() == 0 {
        return None;
    }
    let iterator = super::collections::trace_iterator_type(rt, map)?;
    let binding = super::type_rt(rt, &BIND_TYPE)?;
    let layout = instance::fresh_layout(binding)?;
    if layout.fields_offset != abi::GcHeader::SIZE || layout.capacity != 0 {
        return None;
    }
    let kind = if map { NativeKind::Map } else { NativeKind::Set };
    let (iter_proto, next, builtin) = kind.next_slot(rt)?;
    Some(TableLoopPlan { map, class, iterator, binding, iter_proto, next, builtin })
}

/// What a trace needs to make, as the interpreter's `LoopIter` does, the native binding of a
/// `Map`/`Set` iterator ([`BINDING_NATIVE`]) whose own `@@iterator` answers itself without
/// running code (`for (const k of map.keys())`).
#[derive(Clone, Copy, Debug)]
pub struct TableSelfPlan {
    /// The iterator's exact class: fields `JsLeaf::ITERATOR_*` inline, no slots.
    pub iterator: Gc<Type>,
    /// The binding class: fields [`BINDING_SOURCE`] … inline, no slots.
    pub binding: Gc<Type>,
    /// The iterator family's prototype and its keys version, which pin its builtin `next`
    /// (entry [`Self::next`], value [`Self::builtin`]) and its lack of an own `@@iterator`.
    pub family: Gc<Dict>,
    /// See [`Self::family`].
    pub family_keys: u32,
    /// See [`Self::family`].
    pub next: u32,
    /// See [`Self::family`].
    pub builtin: Value,
    /// `%IteratorPrototype%`, the family prototype's prototype, and its keys version, which
    /// pin its `@@iterator` (entry [`Self::self_index`], the builtin [`Self::self_method`]).
    pub parent: Gc<Dict>,
    /// See [`Self::parent`].
    pub parent_keys: u32,
    /// See [`Self::parent`].
    pub self_index: u32,
    /// See [`Self::parent`].
    pub self_method: Value,
}

/// The [`TableSelfPlan`] of `value` when `LoopIter` of it binds the `Map`/`Set` iterator
/// itself natively without running code; `None` otherwise.
pub fn table_self_plan(rt: &mut Rt, value: Value) -> Option<TableSelfPlan> {
    if !super::collections::is_iterator(rt, value) || super::native_expando::storage(rt, value).is_some() {
        return None;
    }
    let iterator = rt.type_of(value);
    let map = super::collections::trace_iterator_type(rt, true) == Some(iterator);
    if super::collections::trace_iterator_type(rt, map) != Some(iterator) {
        return None;
    }
    let kind = if map { NativeKind::Map } else { NativeKind::Set };
    let (family, family_keys, parent, parent_keys, self_index, self_method) = kind.self_proof(rt)?;
    let (proto, next, builtin) = kind.next_slot(rt)?;
    if proto != family {
        return None;
    }
    let binding = super::type_rt(rt, &BIND_TYPE)?;
    let layout = instance::fresh_layout(binding)?;
    if layout.fields_offset != abi::GcHeader::SIZE || layout.capacity != 0 {
        return None;
    }
    Some(TableSelfPlan {
        iterator, binding, family, family_keys, next, builtin, parent, parent_keys, self_index, self_method,
    })
}

/// An existing binding whose captured step is the builtin string step; its
/// public `next` may already have changed without affecting its captured method.
pub fn text_binding(rt: &Rt, value: Value) -> Option<(Gc<Type>, TextStep)> {
    if !is_text_iterator(rt, value) { return None; }
    let class = rt.type_of(value);
    let layout = instance::fresh_layout(class)?;
    if layout.fields_offset != abi::GcHeader::SIZE || layout.capacity != 0 { return None; }
    let kind = instance::field(rt, value, BIND_KIND);
    if kind == int_value(DONE) { return Some((class, TextStep::Done)); }
    if kind != int_value(TEXT) { return None; }
    let text = Gc::<Str>::exact(instance::field(rt, value, BIND_SOURCE))?;
    let index = instance::field(rt, value, BIND_INDEX);
    if !index.is_int() || index.as_int() < 0 || string::unit_width(text) != 1 {
        return None;
    }
    let step = if index.as_int() as usize >= string::len(text) {
        TextStep::End
    } else {
        TextStep::Item { inline: text.has_inline_units() }
    };
    Some((class, step))
}

/// The exact class of the binding state `value` and the iterator in its [`BINDING_SOURCE`],
/// when it steps that iterator natively ([`BINDING_NATIVE`]) and keeps its fields inline at
/// the fixed offsets a trace loads them from.
pub fn native_binding(rt: &Rt, value: Value) -> Option<(Gc<Type>, Value)> {
    let class = super::type_rt(rt, &BIND_TYPE)?;
    let layout = instance::fresh_layout(class)?;
    let plain = value.is_obj()
        && rt.type_of(value) == class
        && layout.capacity == 0
        && layout.fields_offset == abi::GcHeader::SIZE;
    let native = plain && instance::field(rt, value, BIND_KIND).as_int() == NATIVE;
    native.then(|| (class, instance::field(rt, value, BIND_SOURCE)))
}

/// Only real string iterators carry a string as their source, also after their last step.
pub(super) fn is_text_iterator(rt: &Rt, value: Value) -> bool {
    value.is_obj() && super::type_rt(rt, &BIND_TYPE) == Some(rt.type_of(value))
        && instance::field(rt, value, BIND_SOURCE).is_str()
}

fn is_binding(rt: &Rt, value: Value) -> bool {
    value.is_list() || super::protos::is_array_iterator(rt, value)
        || (value.is_obj() && super::type_rt(rt, &BIND_TYPE) == Some(rt.type_of(value)))
}

fn is_js_generator(generator: AnyGen) -> bool {
    generator.func().code().has_flags(CodeFlags::JS)
}

fn binder(rt: &mut Rt, source: Value, next: Value, kind: i64) -> PyResult<Value> {
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, source);
        roots.set(1, next);
        let ty = registered(rt, &BIND_TYPE)?;
        let state = instance::new(rt, ty)?;
        instance::set_field(rt, state, BIND_SOURCE, source);
        instance::set_field(rt, state, BIND_NEXT, next);
        instance::set_field(rt, state, BIND_KIND, int_value(kind));
        instance::set_field(rt, state, BIND_INDEX, int_value(0));
        Ok(state)
    })
}

fn bind_start(rt: &mut Rt, value: Value, fast: Option<usize>) -> PyResult<Value> {
    if fast.is_some_and(|need| binds_directly(rt, value, need)) {
        return Ok(value);
    }
    if let Some(binding) = quick_binding(rt, value) {
        return binding;
    }
    let method = iterator_method(rt, value)?;
    bind_start_method(rt, value, fast, method)
}

/// The binding of `value` when its `@@iterator` is a builtin that need not be looked up or
/// called: a plain `Map` or `Set` ([`super::collections::plain_iterator`]), or a builtin
/// iterator without own properties that is its own iterator
/// ([`iterators::NativeKind::iterates_itself`]).
fn quick_binding(rt: &mut Rt, value: Value) -> Option<PyResult<Value>> {
    if let Some(iterator) = super::collections::plain_iterator(rt, value) {
        return Some(iterator.and_then(|iterator| custom_binder(rt, iterator)));
    }
    let kind = iterators::native_kind(rt, value)?;
    (super::native_expando::storage(rt, value).is_none() && kind.iterates_itself(rt))
        .then(|| custom_binder(rt, value))
}

/// Acquire the iterator of a previously resolved @@iterator getter.
pub(super) fn bind_start_method(
    rt: &mut Rt,
    value: Value,
    fast: Option<usize>,
    method: Option<Value>,
) -> PyResult<Value> {
    if let Some(items) = Gc::<List>::exact(value)
        && method == Some(state_rt(rt, &ARRAY_VALUES))
    {
        if fast.is_some_and(|need| items.header().aux() == 0 && need <= list::len(items))
            && unobserved_binding(rt) && (array_binding_intact(rt) || refresh_array_binding(rt))
        {
            return Ok(value);
        }
        return fresh_array_binding(rt, items);
    }
    if method == Some(state_rt(rt, &ARRAY_VALUES))
        && let Some(items) = super::arguments::items(rt, value)
    {
        return fresh_array_binding(rt, items);
    }
    if method == Some(state_rt(rt, &DEFAULT_ITERATOR)) {
        if Gc::<Str>::exact(value).is_some() {
            let it = binder(rt, value, Value::NONE, TEXT)?;
            return if NativeKind::String.pristine_next(rt) { Ok(it) } else { custom_binder(rt, it) };
        }
        if AnyGen::downcast(value).is_some_and(is_js_generator) {
            // Even the builtin @@iterator reads `next` from its result once, and a user may
            // have replaced Generator.prototype.next.
            return custom_binder(rt, value);
        }
    }
    if let Some(method) = method.filter(|method| !method.is_none() && !method.is_undefined()) {
        if !is_callable(rt, method) {
            return Err(type_error(rt, "Symbol.iterator is not callable"));
        }
        let iterator = call_this(rt, method, value, &[])?;
        return custom_binder(rt, iterator);
    }
    // Python iterator/sequence slots are the interop path, not an implicit iterator for JS
    // object dictionaries or for arrays/strings whose @@iterator has been removed.
    if !python_iteration_fallback(rt, value) || method.is_some() {
        return Err(type_error(rt, "Value is not iterable"));
    }
    let iterator = container::iter(rt, value)?;
    binder(rt, iterator, Value::NONE, PYTHON)
}

/// A previously resolved method will produce a fresh array iterator with native next.
pub(super) fn array_values_method(rt: &Rt, method: Option<Value>) -> bool {
    method == Some(state_rt(rt, &ARRAY_VALUES)) && (array_iteration_intact(rt) || NativeKind::Array.pristine_next(rt))
}

/// Whether iterating `value` runs no code: an exact array without own properties or holes
/// under the pristine array iterator, which [`for_each_value`] walks by index.
pub(super) fn plain_array_iteration(rt: &Rt, value: Value) -> bool {
    Gc::<List>::exact(value).is_some_and(|items| {
        // A zero header word: no holes, no own properties (so no own `@@iterator`), not locked.
        (items.header().aux() == 0 && array_iteration_intact(rt))
            || (array_values_method(rt, plain_iterator_method(rt, value)) && !list::has_holes(items))
    })
}

/// A missing JS method may use Python iteration only on interop objects, never on a
/// JS iterable whose public method was removed.
pub(super) fn python_iteration_fallback(rt: &Rt, value: Value) -> bool {
    value.is_heap() && !value.is_str() && !value.is_list() && Gc::<Dict>::downcast(value).is_none()
        && !AnyGen::downcast(value).is_some_and(is_js_generator) && !super::proxy::is_proxy(rt, value)
        && !super::native_expando::accepts(rt, value) && iterators::native_kind(rt, value).is_none()
        && !super::collections::is_map(rt, value) && !super::collections::is_set(rt, value)
        && super::buffers::typed_array(&value).is_none()
}

fn fresh_array_binding(rt: &mut Rt, items: Gc<List>) -> PyResult<Value> {
    let it = super::protos::array_value_iterator(rt, items)?;
    if array_binding_intact(rt) || NativeKind::Array.pristine_next(rt) {
        Ok(it)
    } else {
        custom_binder(rt, it)
    }
}

/// Append a JS iterable to a fresh literal or argument array. A still-default dense
/// list iterator cannot invoke user code, so its source can be copied in bulk.
pub(crate) fn spread_into(rt: &mut Rt, target: Gc<List>, source: Value) -> PyResult<()> {
    if let Some(map) = plain_table(rt, source) {
        return super::collections::spread_plain(rt, source, map, target);
    }
    if self_table_iterator(rt, source) {
        return super::collections::drain_iterator(rt, source, |rt, value| list::append(rt, target, value));
    }
    if let Some(binding) = quick_binding(rt, source) {
        return drain_binding(rt, binding?, |rt, value| list::append(rt, target, value));
    }
    let method = iterator_method(rt, source)?;
    if let Some(items) = Gc::<List>::exact(source)
        && items.header().aux() == 0 && array_values_method(rt, method)
    {
        return list::extend(rt, target, source);
    }
    for_each_value(rt, source, method, |rt, value| list::append(rt, target, value))
}


/// Visits values from a resolved JS iterator. An untouched builtin array iterator is
/// equivalent to reading the current index and length before each step.
pub(super) fn for_each_value(
    rt: &mut Rt,
    source: Value,
    method: Option<Value>,
    mut visit: impl FnMut(&mut Rt, Value) -> PyResult<()>,
) -> PyResult<()> {
    if let Some(items) = Gc::<List>::exact(source)
        && array_values_method(rt, method)
    {
        return abi::rooted(rt, 2, |rt, roots| {
            roots.set(0, source);
            let mut index = 0;
            while index < list::len(items) {
                let value = super::ops_helpers::lookup_array_index(rt, items, index)?
                    .unwrap_or(Value::UNDEFINED);
                roots.set(1, value);
                if let Err(raised) = visit(rt, value) {
                    // Until now the iterator had no observable identity. Materialize it
                    // at the consumed index only when its `return` might be observable.
                    if array_iterator_close_keys(rt).is_none() {
                        roots.set(1, rt.take_exception());
                        if let Ok(it) = super::protos::array_value_iterator(rt, items) {
                            roots.set(0, it);
                            instance::set_field(rt, it, super::protos::ARRAY_ITER_INDEX, int_value(index as i64 + 1));
                            let _ = iterator_close_source(rt, it);
                        }
                        rt.clear_exception();
                        return Err(rt.raise_value(roots[1]));
                    }
                    return Err(raised);
                }
                index += 1;
            }
            Ok(())
        });
    }
    if let Some(map) = plain_table(rt, source) {
        // `method` is the collection's own builtin `@@iterator`, which `plain_table` checks.
        return super::collections::drain_plain(rt, source, map, visit);
    }
    let iterator = bind_start_method(rt, source, None, method)?;
    drain_binding(rt, iterator, visit)
}

/// Whether `source` is a `Map`/`Set` iterator that [`quick_binding`] binds natively without
/// running code: no own properties, the builtin `@@iterator` answering itself and its
/// family's builtin `next` ([`super::collections::drain_iterator`] steps it directly).
fn self_table_iterator(rt: &mut Rt, source: Value) -> bool {
    matches!(iterators::native_kind(rt, source), Some(kind @ (NativeKind::Map | NativeKind::Set))
        if super::native_expando::storage(rt, source).is_none() && kind.iterates_itself(rt) && kind.pristine_next(rt))
}

/// Whether iterating `source` runs no code and makes a native binding of a fresh `Map`
/// (`Some(true)`) or `Set` (`Some(false)`) iterator ([`super::collections::plain_iteration`],
/// the builtin `next` in place), which [`super::collections::drain_plain`] walks without the
/// iterator or binding.
fn plain_table(rt: &Rt, source: Value) -> Option<bool> {
    if !source.is_obj() {
        return None;
    }
    let class = rt.type_of(source);
    // SAFETY: JS helpers execute on the thread owning this Rt.
    let guard = unsafe { VmThread::from_rt_ref(rt) }.interpreter().js_array_binding.get();
    for (map, proof) in [false, true].into_iter().zip(guard.tables) {
        if let Some(proof) = proof
            && proof.class == class
            && class.version.get() == proof.version
            && proof.proto.keys_version.get() == proof.keys
            // SAFETY: the unique nonzero keys version still identifies this dict and slot.
            && unsafe { dict::value_at(proof.proto, proof.next_index) } == proof.next
            && super::native_expando::storage(rt, source).is_none()
        {
            debug_assert_eq!(plain_table_lookups(rt, source), Some(map));
            return Some(map);
        }
    }
    let map = plain_table_lookups(rt, source)?;
    prove_plain_table(rt, class, map);
    Some(map)
}

/// The nonzero type version at which the exact `Map` (`map`) or `Set` class was last seen to
/// hold its builtin `set` or `add`, which its constructor then need not look up; 0 when
/// unknown.
pub(super) fn builtin_adder_version(rt: &Rt, map: bool) -> u32 {
    // SAFETY: JS helpers execute on the thread owning this Rt.
    unsafe { VmThread::from_rt_ref(rt) }.interpreter().js_array_binding.get().adders[usize::from(map)]
}

/// Records `version` for [`builtin_adder_version`].
pub(super) fn note_builtin_adder(rt: &Rt, map: bool, version: u32) {
    // SAFETY: JS helpers execute on the thread owning this Rt.
    let guard = &unsafe { VmThread::from_rt_ref(rt) }.interpreter().js_array_binding;
    let mut noted = guard.get();
    noted.adders[usize::from(map)] = version;
    guard.set(noted);
}

/// The nonzero versions of the exact `Map` (`map`) or `Set` class and of its metatype at
/// which the class was last seen to construct through its builtin `__new__` and initializer
/// under the default type call; zeros when unknown.
pub(super) fn native_constructor_versions(rt: &Rt, map: bool) -> (u32, u32) {
    // SAFETY: JS helpers execute on the thread owning this Rt.
    unsafe { VmThread::from_rt_ref(rt) }.interpreter().js_array_binding.get().constructors[usize::from(map)]
}

/// Records `versions` for [`native_constructor_versions`].
pub(super) fn note_native_constructor(rt: &Rt, map: bool, versions: (u32, u32)) {
    // SAFETY: JS helpers execute on the thread owning this Rt.
    let guard = &unsafe { VmThread::from_rt_ref(rt) }.interpreter().js_array_binding;
    let mut noted = guard.get();
    noted.constructors[usize::from(map)] = versions;
    guard.set(noted);
}

/// [`plain_table`] by the lookups its kept proof stands for.
fn plain_table_lookups(rt: &Rt, source: Value) -> Option<bool> {
    let map = super::collections::plain_iteration(rt, source)?;
    (if map { NativeKind::Map } else { NativeKind::Set }).pristine_next(rt).then_some(map)
}

/// Keeps the proof of [`plain_table`] for `class` (`Map` when `map`, else `Set`), whose
/// instance just passed its lookups, once both versions it rests on are assigned.
#[cold]
fn prove_plain_table(rt: &Rt, class: Gc<Type>, map: bool) {
    let kind = if map { NativeKind::Map } else { NativeKind::Set };
    let Some((proto, next_index, next)) = kind.next_slot(rt) else { return };
    let (version, keys) = (class.version.get(), proto.keys_version.get());
    if version != 0 && keys != 0 && keys != dict::KEYS_UNCACHEABLE {
        // SAFETY: JS helpers execute on the thread owning this Rt.
        let guard = &unsafe { VmThread::from_rt_ref(rt) }.interpreter().js_array_binding;
        let mut proofs = guard.get();
        proofs.tables[usize::from(map)] = Some(TableProof { class, version, proto, keys, next_index, next });
        guard.set(proofs);
    }
}

/// Visits the values of the binding `iterator` until it is done; a failed visit closes it.
fn drain_binding(
    rt: &mut Rt,
    iterator: Value,
    mut visit: impl FnMut(&mut Rt, Value) -> PyResult<()>,
) -> PyResult<()> {
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, iterator);
        while let Some(value) = bind_step(rt, iterator, 0, true)? {
            roots.set(1, value);
            if visit(rt, value).is_err() {
                roots.set(1, rt.take_exception());
                let _ = bind_close(rt, iterator);
                rt.clear_exception();
                return Err(rt.raise_value(roots[1]));
            }
        }
        Ok(())
    })
}

fn custom_binder(rt: &mut Rt, iterator: Value) -> PyResult<Value> {
    if !is_js_object(iterator) {
        return Err(type_error(rt, "Symbol.iterator did not return an object"));
    }
    let kind = iterators::native_kind(rt, iterator);
    if let Some(kind) = kind
        && super::native_expando::storage(rt, iterator).is_none()
        && kind.pristine_next(rt)
    {
        // No expando dictionary means no own next or explicit prototype override.
        return binder(rt, iterator, Value::NONE, NATIVE);
    }
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, iterator);
        let next = get_prop(rt, iterator, iterators::next_name(rt))?;
        // A public iterator may have an own method or accessor. Compare only after
        // its one observable Get; mutation after this point cannot change the record.
        if kind.is_some_and(|kind| next == kind.original_next(rt)) {
            binder(rt, iterator, Value::NONE, NATIVE)
        } else {
            method_binder(rt, iterator, next)
        }
    })
}

/// A record of `iterator` and its once-read `next`. The pristine generator `next` keeps no
/// identity in the record: the step resumes the generator directly.
fn method_binder(rt: &mut Rt, iterator: Value, next: Value) -> PyResult<Value> {
    if super::is_generator_next(next) && AnyGen::downcast(iterator).is_some() {
        binder(rt, iterator, Value::NONE, GENERATOR)
    } else {
        binder(rt, iterator, next, JS)
    }
}

fn default_iterator(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let obj = args[0];
    if Gc::<Str>::exact(obj).is_some() {
        binder(rt, obj, Value::NONE, TEXT)
    } else if AnyGen::downcast(obj).is_some_and(is_js_generator) {
        Ok(obj)
    } else {
        Err(type_error(rt, "Invalid builtin iterator receiver"))
    }
}

pub(super) fn bind_step(rt: &mut Rt, state: Value, fast_index: usize, read: bool) -> PyResult<Option<Value>> {
    if let Some(items) = Gc::<List>::exact(state) {
        return Ok(list::item_at(items, fast_index));
    }
    if super::protos::is_array_iterator(rt, state) {
        let step = rt.type_of(state).iternext.get().expect("array iterator step")(rt, state);
        if step.is_err() {
            // The private binding record is done on a failed step, too.
            instance::set_field(rt, state, super::protos::ARRAY_ITER_SOURCE, Value::NONE);
        }
        return step;
    }
    binding_step(rt, state, read)
}

// The exact binding state's native iterator hook starts here; it cannot be a
// direct-index array or a builtin array iterator.
fn binding_step(rt: &mut Rt, state: Value, read: bool) -> PyResult<Option<Value>> {
    let source = instance::field(rt, state, BIND_SOURCE);
    let kind = instance::field(rt, state, BIND_KIND).as_int();
    let result = match kind {
        DONE => return Ok(None),
        TEXT => text_step(rt, state, Gc::<Str>::exact(source).expect("string binding source"), read),
        NATIVE => rt.type_of(source).iternext.get().expect("captured native iterator")(rt, source),
        PYTHON => container::next(rt, source),
        JS => js_step(rt, source, instance::field(rt, state, BIND_NEXT), read),
        GENERATOR => super::protos::generator_step(rt, AnyGen::downcast(source).expect("generator binding source")),
        _ => return Err(type_error(rt, "Invalid JS binding iterator")),
    };
    if !matches!(result, Ok(Some(_))) {
        instance::set_field(rt, state, BIND_KIND, int_value(DONE));
    }
    result
}

fn binding_index(rt: &Rt, state: Value) -> usize {
    instance::field(rt, state, BIND_INDEX).as_int() as usize
}

fn set_index(state: Value, index: usize) {
    let wrote = instance::set_immediate_field(state, BIND_INDEX, int_value(index as i64));
    debug_assert!(wrote, "the string binding has an index field");
}

fn text_step(rt: &mut Rt, state: Value, text: Gc<Str>, read: bool) -> PyResult<Option<Value>> {
    let index = binding_index(rt, state);
    if index >= string::len(text) {
        return Ok(None);
    }
    if let Some(ch) = string::char_at(rt, text, index) {
        set_index(state, index + 1);
        return Ok(Some(if read { ch } else { Value::UNDEFINED }));
    }
    let mut point = string::code_point_at(text, index);
    let mut next = index + 1;
    // Python interop may supply two separately stored surrogate code points.
    if (0xD800..0xDC00).contains(&point) && next < string::len(text) {
        let low = string::code_point_at(text, next);
        if (0xDC00..0xE000).contains(&low) {
            point = 0x10000 + ((point - 0xD800) << 10) + low - 0xDC00;
            next += 1;
        }
    }
    set_index(state, next);
    if !read {
        return Ok(Some(Value::UNDEFINED));
    }
    string::from_code_points(rt, &[point]).map(Some)
}

fn js_step(rt: &mut Rt, iterator: Value, next: Value, read: bool) -> PyResult<Option<Value>> {
    if !is_callable(rt, next) {
        return Err(type_error(rt, "Iterator next is not callable"));
    }
    let result = call_this(rt, next, iterator, &[])?;
    if !is_js_object(result) {
        return Err(type_error(rt, "Iterator result is not an object"));
    }
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, result);
        let done = name(rt, "done")?;
        if js_truthy(get_prop(rt, result, done)?) {
            return Ok(None);
        }
        if !read {
            return Ok(Some(Value::UNDEFINED));
        }
        let value = name(rt, "value")?;
        get_prop(rt, result, value).map(Some)
    })
}

fn loop_iterator(rt: &mut Rt, value: Value) -> PyResult<Value> {
    if let Some(binding) = quick_binding(rt, value) {
        return binding;
    }
    // The iterator, not just its initial source, remains JS-aware: the array can
    // grow holes or inherit keys while the body is running.
    let method = iterator_method(rt, value)?;
    if method == Some(state_rt(rt, &DEFAULT_ITERATOR))
        && AnyGen::downcast(value).is_some_and(is_js_generator)
    {
        let key = name(rt, "next")?;
        let next = get_prop(rt, value, key)?;
        if super::is_generator_next(next) && AnyGen::downcast(value)
            .is_some_and(|g| g.func().code().exceptions().is_empty()) {
            return Ok(value);
        }
        // Cache the actual next once, including a getter's non-builtin result.
        return method_binder(rt, value, next);
    }
    bind_start_method(rt, value, None, method)
}

fn bind_next_native(rt: &mut Rt, state: Value) -> PyResult<Option<Value>> {
    binding_step(rt, state, true)
}

fn bind_next_object(rt: &mut Rt, state: Value) -> PyResult<Value> {
    let item = bind_step(rt, state, 0, true)?;
    super::iterator_result(rt, item.unwrap_or(Value::UNDEFINED), item.is_none())
}

fn bind_rest(rt: &mut Rt, state: Value, index: usize) -> PyResult<Value> {
    if let Some(items) = Gc::<List>::exact(state) {
        return list::get_slice(rt, items, int_value(index as i64), Value::NONE, Value::NONE);
    }
    abi::rooted(rt, 2, |rt, roots| {
        let out = list::with_capacity(rt, 0)?;
        roots.set(0, out.value(rt));
        while let Some(item) = bind_step(rt, state, 0, true)? {
            roots.set(1, item);
            list::append(rt, out, item)?;
        }
        Ok(out.value(rt))
    })
}

/// A native `for…of` loop iterator which the scoped cleanup can close.
pub(super) fn is_loop_iterator(rt: &Rt, value: Value) -> bool {
    AnyGen::downcast(value).is_some_and(is_js_generator)
        || super::protos::is_array_iterator(rt, value)
        || (value.is_obj() && super::type_rt(rt, &BIND_TYPE) == Some(rt.type_of(value)))
}

pub(super) fn bind_close(rt: &mut Rt, state: Value) -> PyResult<()> {
    if AnyGen::downcast(state).is_some_and(is_js_generator) {
        return iterator_close_source(rt, state);
    }
    if super::protos::is_array_iterator(rt, state) {
        // A loop's array iterator is the fresh one `BindStart` made: no code saw it, so it
        // has no own `return`, and its chain has none while the guarded keys say so.
        return if instance::field(rt, state, super::protos::ARRAY_ITER_SOURCE).is_none()
            || array_binding_intact(rt)
            || array_iterator_close_keys(rt).is_some()
        {
            Ok(())
        } else {
            iterator_close_source(rt, state)
        };
    }
    if state.is_list() {
        return Ok(());
    }
    let kind = instance::field(rt, state, BIND_KIND).as_int();
    if kind == TEXT {
        // Here `state` is the string iterator itself. Its return method can call next.
        return iterator_close_source(rt, state);
    }
    if kind == JS || kind == NATIVE || kind == GENERATOR {
        instance::set_field(rt, state, BIND_KIND, int_value(DONE));
        return iterator_close_source(rt, instance::field(rt, state, BIND_SOURCE));
    }
    Ok(())
}


pub(super) fn iterator_close_source(rt: &mut Rt, iterator: Value) -> PyResult<()> {
    let close = get_prop(rt, iterator, state_rt(rt, &RETURN_NAME))?;
    if close.is_undefined() || close.is_none() {
        return Ok(());
    }
    if !is_callable(rt, close) {
        return Err(type_error(rt, "Iterator return is not callable"));
    }
    if !is_js_object(call_this(rt, close, iterator, &[])?) {
        return Err(type_error(rt, "Iterator return result is not an object"));
    }
    Ok(())
}

// For-in remembers immutable candidates, then tests ownership immediately before yielding
// them. Inline literal keys already have an immutable owner; strings and lists use a range.
// General dict storage can be compacted by the loop body and needs an immutable key snapshot.
const ENUM_SOURCE: u32 = 0;
const ENUM_STORAGE: u32 = 1;
const ENUM_KEYS: u32 = 2;
const ENUM_SEEN: u32 = 3;
const ENUM_INDEX: u32 = 4;
const ENUM_DEPTH: u32 = 5;
const ENUM_HAS_PROTO: u32 = 6;

/// Whether starting `for … in` over `source` runs no user code: a JS object dictionary that
/// is not a proxy, an exact list or an exact str. Any other source has its `__dict__` read
/// or proxy traps called.
pub fn plain_for_in_source(rt: &Rt, source: Value) -> bool {
    (Gc::<Dict>::downcast(source).is_some() && !super::proxy::is_proxy(rt, source))
        || Gc::<List>::exact(source).is_some()
        || Gc::<Str>::exact(source).is_some()
}

/// The `for … in` key iterator over a [`plain_for_in_source`]; `None` (nothing done) for any
/// other source.
pub fn for_in_iterator(rt: &mut Rt, source: Value) -> Option<PyResult<Value>> {
    plain_for_in_source(rt, source).then(|| enumerate(rt, source))
}

fn enumerate(rt: &mut Rt, source: Value) -> PyResult<Value> {
    let ty = registered(rt, &ENUM_TYPE)?;
    if let Some(map) = Gc::<Dict>::exact(source)
        && dict::metadata(map).is_none()
        && let Some(base) = Gc::<Dict>::exact(state_rt(rt, &JS_OBJECT_PROTO_KEY))
        && source != base.value(rt)
        && !rt.heap().alloc_observed()
        && state_rt(rt, &OBJECT_KEYS_VERSION) == int_value(i64::from(base.keys_version.get()))
        && !super::lazy_globals::is_global(rt, source)
    {
        // An exact dictionary without metadata inherits the default prototype, whose
        // unchanged keys are all non-enumerable. No layer of this walk can run JS.
        let empty = dict::len(map) == 0;
        if empty {
            let cached = state_rt(rt, &EMPTY_ENUM);
            if cached.is_obj() { return Ok(cached); }
        }
        let keys = if empty {
            Some(Value::NONE)
        } else {
            dict::ordered_literal_keys(map).and_then(|_| dict::inline_key_owner(map))
        };
        if let Some(keys) = keys {
            let state = instance::new(rt, ty)?;
            // SAFETY: ENUM_TYPE is our seven-field instance type. The empty cursor
            // never advances or consults a source; sharing it retains no guest object.
            unsafe {
                let source = if empty { Value::NONE } else { source };
                instance::set_field_unchecked(rt, state, ENUM_SOURCE, source);
                instance::set_field_unchecked(rt, state, ENUM_STORAGE, source);
                instance::set_field_unchecked(rt, state, ENUM_KEYS, keys);
                instance::set_immediate_field_unchecked(state, ENUM_SEEN, Value::NONE);
                instance::set_immediate_field_unchecked(state, ENUM_INDEX, int_value(0));
                instance::set_immediate_field_unchecked(state, ENUM_DEPTH, int_value(0));
                instance::set_immediate_field_unchecked(state, ENUM_HAS_PROTO, Value::FALSE);
            }
            if empty { vm_of(rt).set_state(&EMPTY_ENUM, state); }
            return Ok(state);
        }
    }
    let state = instance::new(rt, ty)?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, state);
        instance::set_field(rt, state, ENUM_SEEN, Value::NONE);
        instance::set_field(rt, state, ENUM_DEPTH, int_value(0));
        start_layer(rt, state, source)?;
        Ok(state)
    })
}

/// Whether `object`'s own keys come from its internal methods rather than a dict: proxies,
/// buffer-family objects, class views, compiled functions, arrays with descriptors or named properties
/// (their dict is `array_props`' sidecar) and instances of classes extending `Array`.
fn generic_layer(rt: &Rt, object: Value) -> bool {
    super::proxy::is_proxy(rt, object)
        || super::native_expando::accepts(rt, object)
        || super::typed_array::is_buffer_family(object)
        || super::class_prototype::uses_class_prototype_protocol(rt, object)
        || super::function_props::js_function(object).is_some()
        || super::js_array(rt, object).is_some_and(|items| {
            Gc::<List>::exact(object).is_none() || super::array_props::storage(items).is_some()
        })
}

fn start_layer(rt: &mut Rt, state: Value, source: Value) -> PyResult<()> {
    if generic_layer(rt, source) {
        return start_proxy_layer(rt, state, source);
    }
    let storage = if Gc::<Dict>::downcast(source).is_some() {
        source
    } else if source.is_obj() && !source.is_list() && !source.is_str() && !source.is_bigint() {
        let key = name(rt, "__dict__")?;
        attribute::getattr_opt(rt, source, key)?.unwrap_or(Value::NONE)
    } else {
        Value::NONE
    };
    instance::set_field(rt, state, ENUM_SOURCE, source);
    instance::set_field(rt, state, ENUM_STORAGE, storage);
    let prototype = next_enumerable_proto(rt, source)?;
    instance::set_field(rt, state, ENUM_HAS_PROTO, Value::from_bool(!prototype.is_none()));
    let keys = if let Some(storage) = Gc::<Dict>::downcast(storage) {
        if let Some(owner) = dict::inline_key_owner(storage)
            && dict::ordered_literal_keys(storage).is_some()
        {
            owner
        } else {
            snapshot_keys(rt, state, source, storage)?
        }
    } else if let Some(list) = Gc::<List>::exact(source) {
        int_value(list::len(list) as i64)
    } else if let Some(text) = Gc::<Str>::exact(source) {
        int_value(string::utf16_len(text) as i64)
    } else {
        Value::NONE
    };
    instance::set_field(rt, state, ENUM_KEYS, keys);
    instance::set_field(rt, state, ENUM_INDEX, int_value(0));
    Ok(())
}

/// A proxy layer of `for … in`: a snapshot of its own string keys from its `ownKeys` trap.
/// Each key is checked with its `getOwnPropertyDescriptor` trap right before it would be
/// yielded (`enum_next`), so a key removed during the loop is skipped. The proxy itself is
/// the layer's storage; its `getPrototypeOf` trap leads to the next layer.
fn start_proxy_layer(rt: &mut Rt, state: Value, source: Value) -> PyResult<()> {
    instance::set_field(rt, state, ENUM_SOURCE, source);
    instance::set_field(rt, state, ENUM_STORAGE, source);
    instance::set_field(rt, state, ENUM_KEYS, Value::NONE);
    instance::set_field(rt, state, ENUM_INDEX, int_value(0));
    let prototype = next_enumerable_proto(rt, source)?;
    instance::set_field(rt, state, ENUM_HAS_PROTO, Value::from_bool(!prototype.is_none()));
    let keys = super::proxy::string_keys(rt, source, false)?;
    let keys = abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, keys.value(rt));
        let items: Vec<Value> = (0..list::len(keys))
            .map(|index| list::item_at(keys, index).expect("own key"))
            .collect();
        tuple::from_slice(rt, &items)
    })?;
    instance::set_field(rt, state, ENUM_KEYS, keys);
    Ok(())
}

fn builtin_prototype(rt: &Rt, object: Value) -> Option<(&'static StateKey, &'static [MethodDef])> {
    [
        (&JS_ARRAY_PROTO_KEY, &ARRAY_KEYS_VERSION, super::protos::ARRAY_METHODS),
        (&JS_STRING_PROTO_KEY, &STRING_KEYS_VERSION, super::protos::STRING_METHODS),
        (&JS_OBJECT_PROTO_KEY, &OBJECT_KEYS_VERSION, super::protos::OBJECT_METHODS),
    ]
    .into_iter()
    .find_map(|(proto, key, methods)| (object == state_rt(rt, proto)).then_some((key, methods)))
}

fn enum_proto(rt: &mut Rt, object: Value) -> PyResult<Value> {
    let base = state_rt(rt, &JS_OBJECT_PROTO_KEY);
    Ok(if object == base || object.is_none() || object.is_undefined() {
        Value::NONE
    } else if super::proxy::is_proxy(rt, object) {
        super::proxy::get_prototype_of(rt, object)?
    } else if let Some(storage) = Gc::<Dict>::downcast(object) {
        super::properties::prototype_or_default(rt, storage)
    } else if let Some(items) = Gc::<List>::exact(object) {
        super::array_props::array_prototype(rt, items)?
    } else if Gc::<Str>::exact(object).is_some() {
        state_rt(rt, &JS_STRING_PROTO_KEY)
    } else if generic_layer(rt, object) || super::class_prototype::has_view(rt.type_of(object)) {
        super::proxy::get_prototype_of(rt, object)?
    } else {
        base
    })
}

fn next_enumerable_proto(rt: &mut Rt, object: Value) -> PyResult<Value> {
    let mut proto = enum_proto(rt, object)?;
    while is_js_object(proto) {
        if let Some((key, _)) = builtin_prototype(rt, proto) {
            let baseline = state_rt(rt, key);
            let storage = Gc::<Dict>::exact(proto).expect("builtin prototype dict");
            // Updating a builtin value doesn't make its non-enumerable name visible.
            if baseline.is_int() && i64::from(storage.keys_version.get()) == baseline.as_int() {
                proto = enum_proto(rt, proto)?;
                continue;
            }
        }
        return Ok(proto);
    }
    Ok(Value::NONE)
}

fn index_key(key: Value) -> Option<u32> {
    let text = Gc::<Str>::exact(key)?;
    let mut value = 0u32;
    for (i, cp) in string::code_points(text).enumerate() {
        let digit = cp.checked_sub(u32::from(b'0')).filter(|&n| n < 10)?;
        if i == 0 && digit == 0 && string::len(text) != 1 {
            return None;
        }
        value = value.checked_mul(10)?.checked_add(digit)?;
    }
    (string::len(text) != 0 && value != u32::MAX).then_some(value)
}

fn snapshot_keys(rt: &mut Rt, state: Value, source: Value, storage: Gc<Dict>) -> PyResult<Value> {
    let mut keys = Vec::with_capacity(dict::len(storage));
    // A non-enumerable own key is never yielded, but it still hides an enumerable property
    // of the same name on the prototype chain, so it is recorded as visited up front.
    let mut visited = Vec::new();
    let mark_visited = instance::field(rt, state, ENUM_HAS_PROTO).as_bool();
    let mut cursor = 0;
    let described = dict::metadata(storage).is_some();
    let methods = builtin_prototype(rt, source).map_or(&[][..], |(_, methods)| methods);
    while let Some((key, _)) = dict::next_item(storage, &mut cursor) {
        if super::symbols::is_symbol_value(key) || super::globals::is_stack_slot(rt, key) {
            continue;
        }
        let text = Gc::<Str>::exact(key);
        let non_enumerable = text.is_some_and(|text| methods.iter().any(|def| super::str_is(text, def.name)))
            || (described
                && !super::properties::own_attributes(rt, storage, key)?
                    .is_some_and(super::properties::Property::enumerable));
        if non_enumerable {
            if mark_visited && text.is_some() {
                visited.push(key);
            }
            continue;
        }
        keys.push((index_key(key), key));
    }
    if super::lazy_globals::is_global(rt, source) {
        // The global object's host globals not loaded yet are enumerated too, and Node's
        // `process` and `Buffer` keep their place, as its own keys list them.
        keys = abi::rooted(rt, 1, |rt, roots| {
            let names = list::with_capacity(rt, keys.len())?;
            roots.set(0, names.value(rt));
            for &(_, key) in &keys {
                list::append(rt, names, key)?;
            }
            super::lazy_globals::append_names(rt, source, names, true)?;
            Ok((0..list::len(names))
                .filter_map(|index| list::item_at(names, index))
                .map(|key| (index_key(key), key))
                .collect::<Vec<_>>())
        })?;
    }
    // All raw values are rooted by the source dict (pending host globals' names are
    // interned), and nothing invokes user code until the snapshot is a GC-managed
    // tuple. The insertion order of nonindices is stable.
    keys.sort_by_key(|&(index, _)| index.unwrap_or(u32::MAX));
    let out = tuple::new_uninitialized(rt, keys.len())?;
    for (index, (_, key)) in keys.into_iter().enumerate() {
        // SAFETY: `out` is still private, and indices are in bounds.
        unsafe { tuple::set_initial_item(rt, out, index, key) };
    }
    if !visited.is_empty() {
        // The keys stay rooted by the source dict. The seen dict is reachable from the state
        // as soon as it is stored, so the entry inserts need no further roots of their own.
        abi::rooted(rt, 2, |rt, roots| {
            roots.set(0, out.value(rt));
            let seen = match Gc::<Dict>::exact(instance::field(rt, state, ENUM_SEEN)) {
                Some(seen) => seen,
                None => dict::with_capacity(rt, visited.len())?,
            };
            instance::set_field(rt, state, ENUM_SEEN, seen.value(rt));
            roots.set(1, seen.value(rt));
            for key in visited {
                dict::setitem(rt, seen, key, Value::TRUE)?;
            }
            Ok(())
        })?;
    }
    Ok(out.value(rt))
}

/// Records `key` as visited by a `for … in` with prototype layers still to come.
fn mark_seen(rt: &mut Rt, state: Value, key: Value) -> PyResult<()> {
    if !instance::field(rt, state, ENUM_HAS_PROTO).as_bool() {
        return Ok(());
    }
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, key);
        let seen = match Gc::<Dict>::exact(instance::field(rt, state, ENUM_SEEN)) {
            Some(seen) => seen,
            None => {
                let seen = dict::with_capacity(rt, 1)?;
                instance::set_field(rt, state, ENUM_SEEN, seen.value(rt));
                seen
            }
        };
        dict::setitem(rt, seen, key, Value::TRUE)
    })
}

fn array_key(rt: &mut Rt, mut index: usize) -> PyResult<Value> {
    // `usize` needs at most twenty decimal ASCII digits. Avoid making a temporary Rust
    // String for each emitted index; the only allocation is the JS string itself.
    let mut digits = [0u8; 20];
    let mut start = digits.len();
    loop {
        start -= 1;
        digits[start] = b'0' + (index % 10) as u8;
        index /= 10;
        if index == 0 {
            break;
        }
    }
    new_str(rt, std::str::from_utf8(&digits[start..]).expect("ASCII decimal"))
}

/// The next key candidate of the `for … in` layer `state` walks, the index past it and
/// whether the live storage still has the candidate's frozen key owner (so it is present);
/// `None` at the layer's end. Nothing is stored.
fn layer_candidate(rt: &mut Rt, state: Value) -> PyResult<(Option<Value>, usize, bool)> {
    let source = instance::field(rt, state, ENUM_SOURCE);
    let keys = instance::field(rt, state, ENUM_KEYS);
    let mut index = instance::field(rt, state, ENUM_INDEX).as_int() as usize;
    let mut owns_candidate = false;
    let candidate = if let Some(owner) = dict::frozen_storage(keys) {
        let live = Gc::<Dict>::downcast(source).and_then(dict::inline_key_owner);
        owns_candidate = live == Some(keys);
        dict::next_item(owner, &mut index).map(|(k, _)| k)
    } else if let Some(keys) = Gc::<Tuple>::exact(keys) {
        let key = tuple::item_at(keys, index);
        index += 1;
        key
    } else if keys.is_int() {
        let list = Gc::<List>::exact(source);
        let limit = keys.as_int() as usize;
        let limit = list.map_or(limit, |items| limit.min(list::len(items)));
        while index < limit && list.is_some_and(|items| !list::has_own_index(items, index)) {
            index += 1;
        }
        if index < limit {
            let key = array_key(rt, index)?;
            index += 1;
            Some(key)
        } else {
            None
        }
    } else {
        None
    };
    Ok((candidate, index, owns_candidate))
}

/// Whether the `for … in` state `state` already yielded `key` (an exact str); records it
/// when prototype layers are still to come. Runs no user code.
fn enum_seen(rt: &mut Rt, state: Value, key: Value) -> PyResult<bool> {
    if let Some(seen) = Gc::<Dict>::exact(instance::field(rt, state, ENUM_SEEN)) {
        if dict::contains(rt, seen, key)? {
            return Ok(true);
        }
        dict::setitem(rt, seen, key, Value::TRUE)?;
    } else if instance::field(rt, state, ENUM_HAS_PROTO).as_bool() {
        abi::rooted(rt, 1, |rt, roots| {
            roots.set(0, key);
            let seen = dict::with_capacity(rt, 1)?;
            instance::set_field(rt, state, ENUM_SEEN, seen.value(rt));
            dict::setitem(rt, seen, key, Value::TRUE)
        })?;
    }
    Ok(false)
}

/// The `iternext_fast` step of a `for … in` state: the next key of the current layer when
/// that runs no user code and needs no descriptor check (no generic layer, a string
/// candidate); `None` at the layer's end
/// (the next layer's start may reach a proxy trap) or for any other candidate, with the
/// state as the full step ([`enum_next`]) would continue from.
fn enum_next_fast(rt: &mut Rt, state: Value) -> Option<PyResult<Value>> {
    let storage = instance::field(rt, state, ENUM_STORAGE);
    if generic_layer(rt, storage) {
        return None;
    }
    let step = |rt: &mut Rt| -> PyResult<Option<Value>> {
        loop {
            let (candidate, index, owns_candidate) = layer_candidate(rt, state)?;
            let Some(candidate) = candidate.filter(|candidate| candidate.is_str()) else {
                return Ok(None);
            };
            instance::set_field(rt, state, ENUM_INDEX, int_value(index as i64));
            if !owns_candidate
                && let Some(storage) = Gc::<Dict>::downcast(storage)
                && !dict::contains(rt, storage, candidate)?
                && !super::lazy_globals::pending(rt, storage.value(rt), candidate)
            {
                continue;
            }
            if !enum_seen(rt, state, candidate)? {
                return Ok(Some(candidate));
            }
        }
    };
    step(rt).transpose()
}

/// A reader of the fields of `state` when it is a `for … in` cursor, without the generic
/// per-read layout lookup: these helpers run once per key of every traced loop.
#[inline(always)]
fn enum_fields(rt: &Rt, state: Value) -> Option<impl Fn(u32) -> Value> {
    (state.is_obj() && super::type_rt(rt, &ENUM_TYPE) == Some(rt.type_of(state))).then_some(
        // SAFETY: ENUM_TYPE is our seven-field instance type, checked just above.
        move |field| unsafe { instance::field_unchecked(state, field) },
    )
}

/// A single enumerable string on the iterator's current plain dictionary layer.
fn for_in_key(rt: &Rt, state: Value) -> Option<(Value, usize)> {
    let field = enum_fields(rt, state)?;
    if field(ENUM_HAS_PROTO).as_bool() || !field(ENUM_SEEN).is_none() {
        return None;
    }
    let source = Gc::<Dict>::exact(field(ENUM_SOURCE))?;
    if field(ENUM_STORAGE) != source.value(rt) { return None; }
    let keys = field(ENUM_KEYS);
    let mut index = field(ENUM_INDEX).as_int() as usize;
    let (candidate, own) = if let Some(owner) = dict::frozen_storage(keys) {
        (dict::next_item(owner, &mut index)?.0, dict::inline_key_owner(source) == Some(keys))
    } else {
        let candidate = tuple::item_at(Gc::<Tuple>::exact(keys)?, index)?;
        index += 1;
        (candidate, false)
    };
    // A deleted candidate or ambiguous key comparison leaves the cursor for the
    // full step. On a positive match we still yield the original snapshotted key.
    (candidate.is_str() && (own || dict::lookup_fast(rt, source, candidate)?.is_some()))
        .then_some((candidate, index))
}

/// Read-only eligibility check for a non-callback step of a plain for-in cursor.
pub fn for_in_key_available(rt: &Rt, state: Value) -> bool { for_in_key(rt, state).is_some() }

/// Advances exactly one current dictionary key; every refusal leaves the state intact.
pub fn next_for_in_key(rt: &Rt, state: Value) -> Option<Value> {
    let (value, next) = for_in_key(rt, state)?;
    // SAFETY: for_in_key proved the exact iterator type and its index field.
    unsafe { instance::set_immediate_field_unchecked(state, ENUM_INDEX, int_value(next as i64)) };
    Some(value)
}

/// Cursor the ordinary final-layer step stores when it exhausts this `for … in`
/// iterator. Inspect only immutable key snapshots and ranges; never invoke a
/// descriptor, prototype walk, indexed getter, or iterator hook.
pub fn for_in_end(rt: &Rt, state: Value) -> Option<usize> {
    let field = enum_fields(rt, state)?;
    if field(ENUM_HAS_PROTO).as_bool() {
        return None;
    }
    let keys = field(ENUM_KEYS);
    let index = field(ENUM_INDEX).as_int() as usize;
    if let Some(owner) = dict::frozen_storage(keys) {
        (index >= dict::entries_end(owner)).then_some(index)
    } else if let Some(items) = Gc::<Tuple>::exact(keys) {
        (index >= tuple::len(items)).then_some(index + 1)
    } else if keys.is_int() {
        (index >= keys.as_int() as usize).then_some(index)
    } else {
        keys.is_none().then_some(index)
    }
}

/// Complete only the terminal step proved by [`for_in_end`]. On decline all
/// state remains unchanged for the interpreter's normal step.
pub fn finish_for_in(rt: &Rt, state: Value) -> bool {
    let Some(index) = for_in_end(rt, state) else { return false };
    // SAFETY: for_in_end proved the exact iterator type and its index field.
    unsafe { instance::set_immediate_field_unchecked(state, ENUM_INDEX, int_value(index as i64)) };
    true
}

fn enum_next(rt: &mut Rt, state: Value) -> PyResult<Option<Value>> {
    loop {
        let source = instance::field(rt, state, ENUM_SOURCE);
        let (candidate, index, owns_candidate) = layer_candidate(rt, state)?;
        instance::set_field(rt, state, ENUM_INDEX, int_value(index as i64));
        if let Some(candidate) = candidate {
            let storage = instance::field(rt, state, ENUM_STORAGE);
            if !owns_candidate
                && let Some(storage) = Gc::<Dict>::downcast(storage)
                && !dict::contains(rt, storage, candidate)?
                && !super::lazy_globals::pending(rt, storage.value(rt), candidate)
            {
                continue;
            }
            if generic_layer(rt, storage) {
                let enumerable = abi::rooted(rt, 1, |rt, roots| {
                    roots.set(0, candidate);
                    super::properties::reflect_own(rt, storage, candidate)
                })?;
                match enumerable {
                    None => continue,
                    Some(property) if !property.enumerable() => {
                        // A non-enumerable own key still hides the prototypes' keys.
                        mark_seen(rt, state, candidate)?;
                        continue;
                    }
                    Some(_) => {}
                }
            }
            let key = if candidate.is_str() { candidate } else { super::js_to_string(rt, candidate)? };
            if enum_seen(rt, state, key)? {
                continue;
            }
            return Ok(Some(key));
        }
        let depth = instance::field(rt, state, ENUM_DEPTH).as_int();
        if depth >= 10_000 || !instance::field(rt, state, ENUM_HAS_PROTO).as_bool() {
            return Ok(None);
        }
        let proto = next_enumerable_proto(rt, source)?;
        if proto.is_none() {
            return Ok(None);
        }
        instance::set_field(rt, state, ENUM_DEPTH, int_value(depth + 1));
        start_layer(rt, state, proto)?;
    }
}
