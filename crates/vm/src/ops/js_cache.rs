//! JavaScript quickening plans for the dedicated runtime-only opcode bytes:
//! a guarded hit touches live storage directly and never repeats coercion or descriptor lookup.

use abi::{Op, Value};
use gc::Tracer;
use objects::attrs::{LoadPlan, ShadowCheck, StorePlan};
use objects::dict::{self, Dict};
use objects::instance::Instance;
use objects::list::{self, List};
use objects::native::Native;
use objects::string::{self, Str};
use objects::{Gc, Rt, Type, attrs, descr, instance};

use super::items_cached::{indexed_store, string_slot, watched_store};
use crate::code::{AttrCache, Code, DictGuard, ItemCache, POLY_WAYS, SiteState};
use crate::function::Function;
use crate::generator::AnyGen;
use crate::js_runtime::{
    self, JS_ARRAY_PROTO_KEY, JS_GENERATOR_PROTO_KEY, JS_NUMBER_PROTO_KEY, JS_OBJECT_PROTO_KEY,
    JS_PROTO_DICT_TYPE, JS_STRING_PROTO_KEY,
};
use crate::js_runtime::{buffers::ElemKind, typed_array};
use crate::quicken::{self, SPECIALISED};
use crate::registry::StateKey;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BinaryAction {
    None,
    IntAdd,
    IntSub,
    IntMul,
    Int,
    Float,
    Number,
}

impl BinaryAction {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::None => "poisoned",
            Self::IntAdd => "int-add",
            Self::IntSub => "int-sub",
            Self::IntMul => "int-mul",
            Self::Int => "int",
            Self::Float => "float",
            Self::Number => "number",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ProtoStart {
    // A named site owns the key when it has to check an array's own table for shadows.
    Array(Option<Value>),
    String,
    Object(DictGuard),
    // A compiled JS function with no expando storage, or storage proven to
    // lack the immutable site name and any custom prototype.
    Function(Option<DictGuard>),
    Promise(u32),
    Builtin(BuiltinReceiver),
}

/// A receiver kind whose methods `js_load_method_slow` looks up on a fixed native prototype
/// before anything of its own: the kind alone decides where the lookup starts, so a hit
/// re-checks only the kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BuiltinReceiver {
    /// Any generator-family object: `Generator.prototype` (`next`, `return`, `throw`).
    Generator,
    /// An immediate int, a float or a big int: `Number.prototype`.
    Number,
    /// A native function without JS own properties (so without a `[[Prototype]]`
    /// override): `Function.prototype` (`call`, `apply`, `bind`), never for its virtual
    /// `length` and `name`.
    NativeFunction,
}

impl BuiltinReceiver {
    /// The kind of `object`, in `js_load_method_slow`'s order; `None` for any other value.
    #[inline(always)]
    fn of(object: Value) -> Option<Self> {
        if object.is_int() || object.is_float() || object.is_bigint() {
            Some(Self::Number)
        } else if AnyGen::downcast(object).is_some() {
            Some(Self::Generator)
        } else if descr::native_def(object).is_some() && descr::native_js_properties(object).is_none() {
            Some(Self::NativeFunction)
        } else {
            None
        }
    }

    #[inline(always)]
    fn matches(self, object: Value) -> bool {
        Self::of(object) == Some(self)
    }

    fn prototype_key(self) -> &'static StateKey {
        match self {
            Self::Generator => &JS_GENERATOR_PROTO_KEY,
            Self::Number => &JS_NUMBER_PROTO_KEY,
            Self::NativeFunction => &js_runtime::JS_FUNCTION_PROTO_KEY,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Prototype {
    owner: Value,
    guard: DictGuard,
    index: u32,
}

impl Prototype {
    #[inline(always)]
    fn value(self) -> Option<Value> {
        let map = Gc::<Dict>::exact(self.owner)?;
        // SAFETY: a matching guard pins the entry on this live prototype.
        self.guard.matches(map).then(|| unsafe { self.guard.value_at(map, self.index) })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Plan {
    // `address` identifies a type only to replace a stale way; it is never dereferenced.
    Inline { address: usize, version: u32, index: u32 },
    // The attribute site's interned name remains rooted by its Code.
    Namespace { address: usize, version: u32, keys: u32, index: u32, name: Value },
    Method { address: usize, version: u32, function: Value, shadow: ShadowCheck, name: Value },
    // A `Method` of the JS async generator type, whose objects inherit from their function's
    // `prototype` first: valid while that is the untouched default, which neither the type
    // version nor the object records (`js_runtime::async_generator_customized`, checked per
    // hit). Never a baseline hint.
    AsyncGeneratorMethod { version: u32, function: Value, shadow: ShadowCheck, name: Value },
    // Only fixed-name sites carry a name; Code already roots it. Computed sites
    // compare the operand to the key in the live, version-pinned entry.
    NativeEntry { version: u32, keys: u32, index: u32, name: Option<Value> },
    NativePlain { version: u32, index: u32, name: Value },
    // A named read of an own data entry of a native receiver whose table no plain-table
    // certificate covers (an error's, with its hidden stack key and `message` attributes):
    // the entry at `index` must hold the site's very name, and `proof` its data attributes.
    NativeData { version: u32, index: u32, name: Value, proof: js_runtime::DataProof },
    // A named read of an own entry of an exact dict with a descriptor table no keys version
    // covers (one holding an accessor): the entry at `index` must hold the site's very name,
    // and `proof` its data attributes. Receivers of one key and descriptor layout share it.
    DictData { index: u32, name: Value, proof: js_runtime::DataProof },
    // As `DictData` for an own accessor: the descriptor `proof` locates must be an accessor,
    // whose getter of `this` alone the interpreter runs as a frame above the read.
    DictGetter { index: u32, name: Value, proof: js_runtime::GetterProof },
    // As `DictData` and `DictGetter` for a member the receiver, an exact `JsProtoDict`
    // without the key, inherits from its prototype (`js_runtime::proto_holder`): the index
    // and proof are checked on that live holder. Neither object is retained.
    ProtoData { index: u32, name: Value, proof: js_runtime::DataProof },
    ProtoGetter { index: u32, name: Value, proof: js_runtime::GetterProof },
    // A private symbol miss on an exact Map/Set. The symbol is strong; the
    // receiver is never retained. A zero own version means no attached storage.
    NativeSymbolMiss { version: u32, own: u32, root: DictGuard, key: Value },
    // An ordinary symbol on any exact plain dict whose symbol entries read as raw data
    // (`js_runtime::plain_symbol_own`): a probe of the receiver's own table, never a
    // recorded position, so differently shaped receivers share it. `root` pins the key's
    // absence from `Object.prototype` for an own miss. The symbol is strong.
    DictSymbol { key: Value, root: DictGuard },
    // A new symbol pair on a plain JS class instance (`this[kType] = t`): the class
    // version pins its symbol mask and descriptor-free MRO; the receiver must still have
    // `used` inline values and lack the key. The symbol is strong.
    AddSymbol { version: u32, used: u32, index: u32, key: Value },
    ClassStatic { version: u32, member: js_runtime::ClassStatic },
    /// A constructor's own accessor property: the accessor object is weak, pinned by the
    /// matching live class version, and its getter is read on each hit.
    ClassGetter { version: u32, accessor: Value },
    ClassPrototype { version: u32, prototype: Value },
    NativeGetter { address: usize, version: u32, descriptor: Value },
    Getter { version: u32, descriptor: Value },
    AbsentDict { receiver: DictGuard, prototype: DictGuard, plain_name: Option<Value> },
    // An own miss on a receiver that shares its accessor layout: the layout version names
    // its keys and admits no `[[Prototype]]` override, so the chain ends at the guarded
    // `Object.prototype`, where the name was absent too.
    AbsentShared { layout: u32, prototype: DictGuard },
    // The sealed template identifies both the prior shape and the single added key.
    AddDict { template: Value, prototype: DictGuard },
    // A named site on materialized objects: the index is a hint, not a guard.
    PlainEntry { index: u32, name: Value },
    // `proto_type == 0` means exact dict; the only other permitted type is JsProtoDict
    // itself, never its accessor-bearing subtype.
    Dict { guard: DictGuard, index: u32, proto_type: usize },
    // `prior` is the exact Array/String prototype whose missing key makes the Object hit win.
    Prototype { start: ProtoStart, prior: Option<Prototype>, owner: Prototype },
    // Both class and prototype are realm roots. The version pins only the
    // prototype slot; its current value is read at every hit.
    IteratorNext { class: usize, proto: Value, keys: u32, index: u32 },
    // An own data entry of a compiled JS function's property storage (`Foo.create`,
    // `Buffer.from`), read at every hit: the storage's unique keys version pins the storage,
    // so its function, the entry and the absence of descriptor metadata.
    FunctionOwn { keys: u32, index: u32 },
    // As `FunctionOwn` for a storage no keys version covers (one holding an accessor, such
    // as `Buffer[Symbol.species]`): the entry at `index` must hold the site's very name,
    // without descriptor metadata of its own, which an unchanged `metadata_keys` proves
    // (`js_runtime::function_own_data`).
    FunctionData { index: u32, name: Value, metadata_keys: u32 },
    // `ns.name` of a module namespace whose export `name` is a local binding of its own
    // module (`js_runtime::local_export_slot`): the export table's keys version
    // pins the namespace and its name map, the environment's the binding's entry `index`.
    NamespaceLocal { exports: u32, env: u32, index: u32 },
    // A typed array's named read or method load past its own properties, on an exact
    // instance or a subclass instance (`typed_array::member_plan` states the guards): the
    // class version pins its MRO, namespaces and prototype views; the receiver must lack
    // own storage holding `name` and keep its prototype; a set `prototype` (the kind's)
    // must keep its keys and parent. `function` is a load's method; a read's `field` is
    // the live metadata (the shared getter). `dict_field` is the class's `__dict__` field
    // (`NO_DICT_FIELD`: own properties are payload expandos), for compilers' hints.
    // Never retain a view, backing pointer, or extent.
    TypedMember {
        version: u32,
        keys: u32,
        prototype: Value,
        parent: Value,
        name: Value,
        function: Value,
        field: Option<MetadataField>,
        dict_field: u16,
    },
    // A named read or method load on an instance of a JS class extending `Array`, past its
    // own properties (none, or a plain storage without `name`): the class version pins the
    // prototype views of its class chain (`js_runtime::view_chain_member`), where `found`
    // is a data member (weak: the version pins it), or the walk leaves them for
    // `Array.prototype`, guarded as `Plan::Prototype` guards it.
    ArrayMember { version: u32, name: Value, found: ArrayFound },
    ArrayLength,
    StringLength,
    ArrayIndex,
    TypedIndex(TypedIndex),
    // `text[i]` of a string without astral code points: a shared one-character string.
    StringIndex,
    // A read of a computed string key absent from an ordinary exact object whose chain ends
    // at the guarded `Object.prototype`, where the key was absent too: `undefined`, or the
    // own data entry the key has since gained. The way follows the current key; no operand,
    // receiver or entry position is retained.
    AbsentElement { root: DictGuard },
    Symbol { version: u32, index: u32 },
}

/// Where a [`Plan::ArrayMember`] found its member.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ArrayFound {
    /// A data member of a prototype view of the class chain.
    View(Value),
    /// An entry of `Array.prototype` (`prior: None`), or of `Object.prototype` past it.
    Chain { prior: Option<Prototype>, owner: Prototype },
}

/// The live typed-array metadata a [`Plan::TypedMember`] read returns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MetadataField {
    /// `length`: the element count.
    Length,
    /// `byteLength`: the element count shifted by the kind's width.
    ByteLength,
    /// `byteOffset`.
    ByteOffset,
}

impl MetadataField {
    fn of(name: Value) -> Option<Self> {
        match string::narrow_units(&Gc::<Str>::exact(name)?)? {
            b"length" => Some(Self::Length),
            b"byteLength" => Some(Self::ByteLength),
            b"byteOffset" => Some(Self::ByteOffset),
            _ => None,
        }
    }
}

/// Sampled layout for a numeric-key typed-array site. Generated code must check the heap
/// family, operations pointer, kind, view flags, and live bounds before accessing bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TypedIndex {
    /// A static operations table observed on a validated typed-array payload; never dereferenced.
    pub operations: usize,
    /// Element interpretation at the sampled site.
    pub kind: ElemKind,
}

impl Plan {
    fn same_way(self, other: Self) -> bool {
        match (self, other) {
            (
                Self::Inline { address: a, .. } | Self::Method { address: a, .. },
                Self::Inline { address: b, .. } | Self::Method { address: b, .. },
            ) => a == b,
            (Self::NativeGetter { address: a, .. }, Self::NativeGetter { address: b, .. }) => a == b,
            // One type: a newer version replaces the way.
            (Self::AsyncGeneratorMethod { .. }, Self::AsyncGeneratorMethod { .. }) => true,
            (
                Self::Prototype { start: a, .. }, Self::Prototype { start: b, .. },
            ) => a == b,
            (Self::IteratorNext { class: a, .. }, Self::IteratorNext { class: b, .. }) => a == b,
            _ => self == other,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct JsCache {
    len: u8,
    plans: [Plan; POLY_WAYS],
    // Fixed-name sites only. Each entry packs a shared materialized layout id
    // (0 = empty) and this name's index (255 = absent). No receiver is retained.
    named: [u16; 8],
}

impl JsCache {
    fn new() -> Self {
        Self { len: 0, plans: [Plan::ArrayIndex; POLY_WAYS], named: [0; 8] }
    }

    #[inline(always)]
    pub(crate) const fn len(&self) -> usize {
        self.len as usize
    }

    #[inline(always)]
    fn plans(&self) -> &[Plan] {
        &self.plans[..self.len()]
    }

    #[inline(always)]
    fn named_slot(&self, layout: u8) -> usize {
        usize::from(layout) & (self.named.len() - 1)
    }

    /// The outer None means no proof; the inner None certifies absence.
    #[inline(always)]
    fn predicted(&self, layout: u8) -> Option<Option<u32>> {
        let slot = self.named[self.named_slot(layout)];
        if layout == 0 || slot >> 8 != u16::from(layout) { return None; }
        let index = slot as u8;
        Some((index != u8::MAX).then_some(u32::from(index)))
    }

    fn predict(&mut self, layout: u8, index: Option<u32>) {
        // `learn_plain_table` limits live and dead entries to 128. Only common
        // layouts receive a nonzero id, never reused by another ordered string layout.
        let index = index.map_or(u8::MAX, |i| i as u8);
        let slot = self.named_slot(layout);
        self.named[slot] = u16::from(layout) << 8 | u16::from(index);
    }

    #[inline(always)]
    fn predicted_value(&self, rt: &Rt, map: Gc<Dict>, index: Option<u32>) -> Option<Value> {
        if let Some(index) = index {
            // SAFETY: the matching shared layout pins precisely this site's
            // name at this initialized entry, independent of the receiver.
            return Some(unsafe { dict::value_at(map, index) });
        }
        // This certificate concerns only the receiver's string keys. Only a
        // current prototype guard can turn an own miss into `undefined`.
        let object = map.value(rt);
        if object == js_runtime::state_rt(rt, &js_runtime::JS_BUILTINS_KEY) { return None; }
        let proto = Gc::<Dict>::exact(js_runtime::state_rt(rt, &JS_OBJECT_PROTO_KEY))?;
        self.plans().iter().any(|p| matches!(p, Plan::AbsentDict { prototype, .. } if prototype.matches(proto)))
            .then_some(Value::UNDEFINED)
    }

    pub(crate) fn trace(&self, tracer: &mut Tracer) {
        for plan in self.plans() {
            if let Plan::Prototype { prior, owner, .. } = *plan {
                tracer.value(owner.owner);
                if let Some(prior) = prior {
                    tracer.value(prior.owner);
                }
            }
            // The method is weak: the matching live class version pins it.
            if let Plan::TypedMember { prototype, parent, .. } = *plan {
                tracer.value(prototype);
                tracer.value(parent);
            }
            if let Plan::IteratorNext { proto, .. } = *plan {
                tracer.value(proto);
            }
            if let Plan::FunctionData { name, .. } = *plan {
                tracer.value(name);
            }
            // A view member is weak: the matching live class version pins it.
            if let Plan::ArrayMember { found: ArrayFound::Chain { prior, owner }, .. } = *plan {
                tracer.value(owner.owner);
                if let Some(prior) = prior {
                    tracer.value(prior.owner);
                }
            }
            if let Plan::AddDict { template, .. } = *plan {
                tracer.value(template);
            }
            if let Plan::NativeSymbolMiss { key, .. } | Plan::DictSymbol { key, .. } | Plan::AddSymbol { key, .. } = *plan {
                tracer.value(key);
            }
            // Wrappers and native getters are weak: a matching live type version pins them.
        }
    }

    fn insert(&mut self, plan: Plan) {
        if let Some(i) = self.plans().iter().position(|old| old.same_way(plan)) {
            self.plans[i] = plan;
        } else if self.len() == POLY_WAYS {
            // An unstable or megamorphic site eventually disables via the miss budget.
            self.plans[0] = plan;
            self.len = 1;
        } else {
            self.plans[self.len()] = plan;
            self.len += 1;
        }
    }
}

/// Completes an attempt, attaching the guarded plans before patching the opcode byte.
///
/// # Safety
/// `state` and `storage` are the live site fields of `owner`, rooted by the published frame.
pub(super) unsafe fn install(
    rt: &mut Rt,
    owner: Gc<Code>,
    form: Op,
    state: *mut SiteState,
    storage: *mut *mut JsCache,
    plan: Option<Plan>,
) {
    let Some(plan) = plan else {
        // SAFETY: caller contract.
        unsafe { quicken::failed(&raw mut rt.th, state, form.canonical()) };
        return;
    };
    // SAFETY: the site pointer belongs to the rooted code and isn't borrowed across allocation.
    if unsafe { (*storage).is_null() } {
        let Ok(buffer) = rt.buffer_alloc::<JsCache>(1) else {
            rt.clear_exception();
            // SAFETY: caller contract.
            unsafe { quicken::failed(&raw mut rt.th, state, form.canonical()) };
            return;
        };
        // SAFETY: one newly allocated record, published exactly once.
        unsafe {
            buffer.write(JsCache::new());
            *storage = buffer.as_ptr();
        }
    }
    // SAFETY: caller contract; `storage` now holds its initialized buffer.
    unsafe {
        let cache = &mut **storage;
        if quicken::poisoned(&raw mut rt.th) {
            cache.len = 0;
        } else {
            cache.insert(plan);
            if matches!(
                plan,
                Plan::Prototype { .. } | Plan::AddDict { .. } | Plan::NativeSymbolMiss { .. }
                    | Plan::DictSymbol { .. } | Plan::AddSymbol { .. } | Plan::IteratorNext { .. }
                    | Plan::FunctionData { .. } | Plan::TypedMember { .. } | Plan::ArrayMember { .. }
            ) {
                rt.barrier(owner);
            }
        }
        quicken::install(&raw mut rt.th, rt.th.pc, form, state);
    }
}

// Use `find_fast` rather than comparing names in an arbitrary dict: a Python key with a
// coincident hash could run equality before the requested key is reached.
fn exact_entry(rt: &Rt, map: Gc<Dict>, key: Value) -> Option<u32> {
    Gc::<Str>::exact(key)?;
    u32::try_from(dict::find_fast(rt, map, key)??).ok()
}

/// Find a primitive symbol by live identity, without running hash/equality.
/// A foreign key anywhere in a general table could have intercepted the hash
/// probe before the entry. Only all-string/symbol tables certify this shortcut.
fn symbol_entry(rt: &Rt, map: Gc<Dict>, key: Value) -> Option<Option<u32>> {
    if dict::has_only_exact_str_keys(&map) {
        return Some(None);
    }
    let mut cursor = 0;
    let mut found = None;
    while let Some((stored, _)) = dict::next_item(map, &mut cursor) {
        if stored == key {
            found = Some(u32::try_from(cursor - 1).ok()?);
            if map.shape.plain_table() { break; }
        } else if !map.shape.plain_table() && !stored.is_str() && !js_runtime::napi_api::is_symbol(rt, stored) {
            return None;
        }
    }
    Some(found)
}

fn collection_type(rt: &Rt, object: Value) -> bool {
    let ty = Some(rt.type_of(object));
    ty == js_runtime::type_rt(rt, &js_runtime::JS_MAP_TYPE)
        || ty == js_runtime::type_rt(rt, &js_runtime::JS_SET_TYPE)
}

/// The generic symbol walk on an exact collection checks the type namespaces
/// and class prototype views before Object.prototype. A class version pins all
/// of those except Object.prototype, which has its own keys guard.
fn native_symbol_miss(rt: &mut Rt, object: Value, key: Value, own: u32) -> Option<Plan> {
    if !collection_type(rt, object) { return None; }
    let class = rt.type_of(object);
    let version = class.version.get();
    if version == 0 { return None; }
    for base in objects::mro::mro_types(class) {
        if symbol_entry(rt, js_runtime::type_namespace(base), key)?.is_some() { return None; }
    }
    if !js_runtime::instance_lookup_misses(rt, class, key) { return None; }
    let root = Gc::<Dict>::exact(js_runtime::state_rt(rt, &JS_OBJECT_PROTO_KEY))?;
    if symbol_entry(rt, root, key)?.is_some() { return None; }
    Some(Plan::NativeSymbolMiss { version, own, root: absent_guard(rt, root)?, key })
}

/// A [`Plan::DictSymbol`] read: `key` is an ordinary symbol, the receiver's symbol entries
/// read as raw data, and `Object.prototype` lacks the key.
fn dict_symbol(rt: &mut Rt, object: Value, key: Value) -> Option<Plan> {
    if !js_runtime::ordinary_symbol_key(rt, key) { return None; }
    js_runtime::plain_symbol_own(rt, object, key, true)?;
    let root = Gc::<Dict>::exact(js_runtime::state_rt(rt, &JS_OBJECT_PROTO_KEY))?;
    if symbol_entry(rt, root, key)?.is_some() { return None; }
    Some(Plan::DictSymbol { key, root: absent_guard(rt, root)? })
}

fn native_entry(
    rt: &mut Rt, object: Value, key: Value, map: Option<Gc<Dict>>, named: bool, read: bool,
) -> Option<Plan> {
    if !js_runtime::native_expando_cacheable_key(rt, object, key) { return None; }
    let version = rt.type_of(object).version.get();
    if version == 0 { return None; }
    let symbol = js_runtime::napi_api::is_symbol(rt, key);
    let Some(map) = map else {
        return (symbol && read).then(|| native_symbol_miss(rt, object, key, 0)).flatten();
    };
    Gc::<Dict>::exact(map.value(rt))?;
    if named && dict::learn_plain_table(rt, map) && let Some(index) = exact_entry(rt, map, key) {
        return Some(Plan::NativePlain { version, index, name: key });
    }
    // Any integrity/descriptor change invalidates the keys version. Decline
    // metadata even for a writable slot: a miss must let JS call the setter.
    if dict::metadata(map).is_some() { return None; }
    let keys = dict::keys_version(rt, map);
    if keys == 0 { return None; }
    let index = if symbol {
        let Some(index) = symbol_entry(rt, map, key)? else {
            return read.then(|| native_symbol_miss(rt, object, key, keys)).flatten();
        };
        index
    } else { exact_entry(rt, map, key)? };
    Some(Plan::NativeEntry { version, keys, index, name: named.then_some(key) })
}

fn namespace_plan(rt: &Rt, object: Value, name: Value, version: u32, keys: u32, index: u32) -> Option<Plan> {
    let map = attrs::existing_dict(rt, object)?;
    // A mixed-key table can contain an intervening key whose equality runs Python.
    Gc::<Dict>::exact(map.value(rt))?;
    (exact_entry(rt, map, name)? == index).then(|| Plan::Namespace {
        address: rt.type_of(object).as_ptr().addr(), version, keys, index, name,
    })
}

/// [`Plan::NativeData`] for a named read of `object`, a native receiver, when its storage
/// holds `name` as a data property and no plain-table certificate covers the storage
/// ([`Plan::NativePlain`] serves those).
fn native_data(rt: &mut Rt, object: Value, name: Value) -> Option<Plan> {
    if !js_runtime::native_expando_own_key(rt, object, name) { return None; }
    let version = rt.type_of(object).version.get();
    if version == 0 { return None; }
    let map = js_runtime::native_expando_storage(rt, object)?;
    if Gc::<Dict>::exact(map.value(rt)).is_none() || dict::learn_plain_table(rt, map) { return None; }
    let index = exact_entry(rt, map, name)?;
    let value = dict::identical_entry(map, index, name)?;
    if rt.is_lazy_import(value) { return None; }
    let proof = js_runtime::data_proof(rt, map, name)?;
    Some(Plan::NativeData { version, index, name, proof })
}

/// [`Plan::NativeData`]'s entry index and proof for a named read of `object`, packed for
/// [`native_data_entry`]: the trace recorder's form of the plan, whose class guard
/// replaces the version.
pub fn native_data_bits(rt: &mut Rt, object: Value, name: Value) -> Option<u64> {
    let Plan::NativeData { index, proof, .. } = native_data(rt, object, name)? else { return None };
    Some(u64::from(index) | (u64::from(proof.to_bits()) << 32))
}

/// [`native_data_bits`] for an own named data property `name` of the exact JS array `object`,
/// held in its JS-properties dict (an `exec` or `match` result's `index`, `input` and
/// `groups`): for [`native_data_entry`] on the live array's properties slot. `None` for
/// another receiver or key: an element index or `length` (never in that dict), a missing or
/// accessor property, or a lazy import.
pub fn array_data_bits(rt: &mut Rt, object: Value, name: Value) -> Option<u64> {
    let items = Gc::<List>::exact(object)?;
    let map = Gc::<Dict>::exact(list::js_properties(items)?)?;
    let text = Gc::<Str>::exact(name)?;
    if js_runtime::canonical_index(name).is_some() || string::narrow_units(&text) == Some(b"length".as_slice()) {
        return None;
    }
    let index = exact_entry(rt, map, name)?;
    let value = dict::identical_entry(map, index, name)?;
    if rt.is_lazy_import(value) { return None; }
    let proof = js_runtime::data_proof(rt, map, name)?;
    Some(u64::from(index) | (u64::from(proof.to_bits()) << 32))
}

/// The own data entry `bits` ([`native_data_bits`]) locate in `storage`, or `MISSING`.
///
/// `storage` is the live storage of a receiver of the trained class; `MISSING` when it no
/// longer holds `name` there as a data property. Calls nothing: a compiled read's leaf.
#[inline]
#[expect(clippy::cast_possible_truncation, reason = "unpacks the fields native_data_bits packed")]
pub fn native_data_entry(rt: &Rt, storage: Value, bits: u64, name: Value) -> Value {
    let Some(map) = Gc::<Dict>::exact(storage) else { return Value::MISSING };
    let proof = js_runtime::DataProof::from_bits((bits >> 32) as u32);
    dict::identical_entry(map, bits as u32, name)
        .filter(|&value| proof.holds(map) && !rt.is_lazy_import(value))
        .unwrap_or(Value::MISSING)
}

/// A [`Plan::NativeData`] hit: the entry its trained index holds on this receiver.
#[inline(always)]
fn native_data_value(
    rt: &Rt, object: Value, version: u32, index: u32, name: Value, proof: js_runtime::DataProof,
) -> Option<Value> {
    if rt.type_of(object).version.get() != version { return None; }
    let map = js_runtime::native_expando_storage(rt, object)?;
    let value = dict::identical_entry(map, index, name)?;
    (proof.holds(map) && !rt.is_lazy_import(value)).then_some(value)
}

/// [`Plan::DictData`] or [`Plan::DictGetter`] for a named read of `object`, an exact dict
/// or `JsProtoDict` with a descriptor table, when it holds `name` and its descriptor layout proves what.
fn dict_described(rt: &Rt, object: Value, map: Gc<Dict>, name: Value) -> Option<Plan> {
    if js_runtime::exact_js_dict(rt, object).is_none() || dict::metadata(map).is_none()
        || object == js_runtime::state_rt(rt, &js_runtime::JS_BUILTINS_KEY)
    {
        return None;
    }
    let index = exact_entry(rt, map, name)?;
    let value = dict::identical_entry(map, index, name)?;
    if let Some(proof) = js_runtime::getter_proof(rt, map, name) {
        return Some(Plan::DictGetter { index, name, proof });
    }
    if rt.is_lazy_import(value) { return None; }
    Some(Plan::DictData { index, name, proof: js_runtime::data_proof(rt, map, name)? })
}

/// A [`Plan::AbsentShared`] hit: `undefined` while the receiver keeps the trained shared
/// layout and `Object.prototype` its guarded keys.
#[inline(always)]
fn absent_shared(rt: &Rt, object: Value, layout: u32, prototype: DictGuard) -> Option<Value> {
    let map = Gc::<Dict>::exact(object)?;
    let proto = Gc::<Dict>::exact(leaf_state(rt, &JS_OBJECT_PROTO_KEY))?;
    (dict::shared_layout_version(map) == layout && prototype.matches(proto)).then_some(Value::UNDEFINED)
}

/// A [`Plan::DictData`] hit: the entry its trained index holds on this receiver.
#[inline(always)]
fn dict_data_value(rt: &Rt, object: Value, index: u32, name: Value, proof: js_runtime::DataProof) -> Option<Value> {
    dict_data_at(rt, js_runtime::exact_js_dict(rt, object)?, index, name, proof)
}

/// [`dict_data_value`] on the receiver's storage.
#[inline(always)]
fn dict_data_at(rt: &Rt, map: Gc<Dict>, index: u32, name: Value, proof: js_runtime::DataProof) -> Option<Value> {
    // The proof makes the entry data: its word is its value.
    let value = dict::identical_word(map, index, name)?;
    (proof.holds(map) && !rt.is_lazy_import(value)).then_some(value)
}

/// [`Plan::DictData`]'s entry index and proof for a named read of `object`, packed for
/// [`dict_data_entry`]: the trace recorder's form of the plan.
pub fn dict_data_bits(rt: &Rt, object: Value, name: Value) -> Option<u64> {
    let map = js_runtime::exact_js_dict(rt, object)?;
    let Plan::DictData { index, proof, .. } = dict_described(rt, object, map, name)? else { return None };
    Some(u64::from(index) | (u64::from(proof.to_bits()) << 32))
}

/// The own data entry `bits` ([`dict_data_bits`]) locate in the exact dict `object`, or
/// `MISSING` when it no longer holds `name` there as a data property. Calls nothing: a
/// compiled read's leaf.
#[inline]
#[expect(clippy::cast_possible_truncation, reason = "unpacks the fields dict_data_bits packed")]
pub fn dict_data_entry(rt: &Rt, object: Value, bits: u64, name: Value) -> Value {
    // An exact dict answers without a call; a `JsProtoDict` takes the tail call.
    let Some(map) = Gc::<Dict>::exact(object) else { return proto_dict_data_entry(rt, object, bits, name) };
    let proof = js_runtime::DataProof::from_bits((bits >> 32) as u32);
    dict_data_at(rt, map, bits as u32, name, proof).unwrap_or(Value::MISSING)
}

/// [`dict_data_entry`] for a receiver that is no exact dict.
#[cold]
#[inline(never)]
#[expect(clippy::cast_possible_truncation, reason = "unpacks the fields dict_data_bits packed")]
fn proto_dict_data_entry(rt: &Rt, object: Value, bits: u64, name: Value) -> Value {
    let proof = js_runtime::DataProof::from_bits((bits >> 32) as u32);
    js_runtime::exact_proto_dict(rt, object)
        .and_then(|map| dict_data_at(rt, map, bits as u32, name, proof))
        .unwrap_or(Value::MISSING)
}

/// [`Plan::DictGetter`]'s entry index and proof for a named read of `object`, packed for
/// [`dict_getter_entry`]: the trace recorder's form of the plan.
pub fn dict_getter_bits(rt: &Rt, object: Value, name: Value) -> Option<u64> {
    let map = js_runtime::exact_js_dict(rt, object)?;
    let Plan::DictGetter { index, proof, .. } = dict_described(rt, object, map, name)? else { return None };
    Some(u64::from(index) | (u64::from(proof.to_bits()) << 32))
}

/// The getter of the own accessor `bits` ([`dict_getter_bits`]) locate in the exact dict
/// `object`, or `MISSING` when `name` is no longer such an accessor there. Calls nothing: a
/// compiled read's leaf.
#[inline]
#[expect(clippy::cast_possible_truncation, reason = "unpacks the fields dict_getter_bits packed")]
pub fn dict_getter_entry(rt: &Rt, object: Value, bits: u64, name: Value) -> Value {
    // An exact dict answers without a call; a `JsProtoDict` takes the tail call.
    let Some(map) = Gc::<Dict>::exact(object) else { return proto_dict_getter_entry(rt, object, bits, name) };
    let proof = js_runtime::GetterProof::from_bits((bits >> 32) as u32);
    dict_getter_at(map, bits as u32, name, proof).unwrap_or(Value::MISSING)
}

/// [`dict_getter_entry`] for a receiver that is no exact dict.
#[cold]
#[inline(never)]
#[expect(clippy::cast_possible_truncation, reason = "unpacks the fields dict_getter_bits packed")]
fn proto_dict_getter_entry(rt: &Rt, object: Value, bits: u64, name: Value) -> Value {
    let proof = js_runtime::GetterProof::from_bits((bits >> 32) as u32);
    js_runtime::exact_proto_dict(rt, object)
        .and_then(|map| dict_getter_at(map, bits as u32, name, proof))
        .unwrap_or(Value::MISSING)
}

/// A [`Plan::DictGetter`] hit: the getter of the accessor its trained index and proof find.
#[inline(always)]
fn dict_getter(rt: &Rt, object: Value, index: u32, name: Value, proof: js_runtime::GetterProof) -> Option<Value> {
    dict_getter_at(js_runtime::exact_js_dict(rt, object)?, index, name, proof)
}

/// [`dict_getter`] on the receiver's storage.
#[inline(always)]
fn dict_getter_at(map: Gc<Dict>, index: u32, name: Value, proof: js_runtime::GetterProof) -> Option<Value> {
    let word = dict::identical_word(map, index, name)?;
    proof.getter(map, || Some(word))
}

/// [`Plan::ProtoData`] or [`Plan::ProtoGetter`] for a named read of `object` that its
/// prototype answers (`js_runtime::proto_holder`), when the holder's entry and descriptor
/// layout prove what the member is.
fn proto_described(rt: &Rt, object: Value, name: Value) -> Option<Plan> {
    let holder = js_runtime::proto_holder(rt, object, name)?;
    let index = exact_entry(rt, holder, name)?;
    let value = dict::identical_entry(holder, index, name)?;
    if let Some(proof) = js_runtime::getter_proof(rt, holder, name) {
        return Some(Plan::ProtoGetter { index, name, proof });
    }
    if rt.is_lazy_import(value) { return None; }
    Some(Plan::ProtoData { index, name, proof: js_runtime::data_proof(rt, holder, name)? })
}

/// A [`Plan::ProtoData`] hit: the entry its trained index holds on the receiver's prototype.
#[inline(always)]
fn proto_data_value(rt: &Rt, object: Value, index: u32, name: Value, proof: js_runtime::DataProof) -> Option<Value> {
    let holder = js_runtime::proto_holder(rt, object, name)?;
    // The proof makes the entry data: its word is its value.
    let value = dict::identical_word(holder, index, name)?;
    (proof.holds(holder) && !rt.is_lazy_import(value)).then_some(value)
}

/// A [`Plan::ProtoGetter`] hit: the getter of the accessor its trained index and proof find
/// on the receiver's prototype.
#[inline(always)]
fn proto_getter(rt: &Rt, object: Value, index: u32, name: Value, proof: js_runtime::GetterProof) -> Option<Value> {
    let holder = js_runtime::proto_holder(rt, object, name)?;
    let word = dict::identical_word(holder, index, name)?;
    proof.getter(holder, || Some(word))
}

/// [`Plan::ProtoGetter`]'s entry index and proof for a named read of `object`, packed for
/// [`proto_getter_entry`]: the trace recorder's form of the plan.
pub fn proto_getter_bits(rt: &Rt, object: Value, name: Value) -> Option<u64> {
    let Plan::ProtoGetter { index, proof, .. } = proto_described(rt, object, name)? else { return None };
    Some(u64::from(index) | (u64::from(proof.to_bits()) << 32))
}

/// The getter of the accessor `bits` ([`proto_getter_bits`]) locate on the prototype of
/// `object`, or `MISSING` when a read of `name` no longer reaches such an accessor there.
/// Calls nothing: a compiled read's leaf.
#[inline]
#[expect(clippy::cast_possible_truncation, reason = "unpacks the fields proto_getter_bits packed")]
pub fn proto_getter_entry(rt: &Rt, object: Value, bits: u64, name: Value) -> Value {
    let proof = js_runtime::GetterProof::from_bits((bits >> 32) as u32);
    proto_getter(rt, object, bits as u32, name, proof).unwrap_or(Value::MISSING)
}

fn data_entry(rt: &mut Rt, object: Value, map: Gc<Dict>, key: Value, read: bool) -> Option<Plan> {
    if map.shape.strings() == 0 && dict::metadata(map).is_some() {
        if !read || Gc::<Dict>::exact(object).is_none() || js_runtime::is_accessor(rt, map, key) { return None; }
        return Some(Plan::Dict { guard: own_entry_guard(rt, map)?, index: exact_entry(rt, map, key)?, proto_type: 0 });
    }
    let proto_type = if object.is_dict() {
        0
    } else {
        let addr = js_runtime::type_rt(rt, &JS_PROTO_DICT_TYPE)?.as_ptr().addr();
        (map.ty().as_ptr().addr() == addr).then_some(addr)?
    };
    let (guard, index) = string_slot(rt, map, key)?;
    Some(Plan::Dict { guard, index, proto_type })
}

/// A read of a computed string key absent from an ordinary exact object: the way answers
/// `undefined` as long as the key stays absent from the guarded terminal `Object.prototype`
/// and nothing else can synthesize it. Stores keep the generic writer: its insertion is
/// already as cheap as a cached one would be.
fn absent_element(rt: &mut Rt, object: Value, map: Gc<Dict>, key: Value, read: bool) -> Option<Plan> {
    if !read || !object.is_dict() || !key.is_str() || !plain_elements(map) || string_slot(rt, map, key).is_some() {
        return None;
    }
    let proto = Gc::<Dict>::exact(js_runtime::state_rt(rt, &JS_OBJECT_PROTO_KEY))?;
    let root = absent_guard(rt, proto)?;
    root_misses(rt, map, key, root, false).then_some(Plan::AbsentElement { root })
}

/// A live certificate for raw *string* data entries. An all-string mutable table also
/// qualifies without paying to certify each fresh object or depending on its insertion order.
#[inline(always)]
fn plain_elements(map: Gc<Dict>) -> bool {
    map.shape.strings() != 0 || map.shape.plain_table()
        || (dict::has_only_exact_str_keys(&map) && map.keys_version.get() != dict::KEYS_UNCACHEABLE
            && dict::metadata(map).is_none())
}

/// The receiver inherits directly from Object.prototype, and this actual key is absent
/// there. Only then are a raw own miss and an ordinary insertion equivalent to JS lookup.
#[inline(always)]
fn root_misses(rt: &Rt, map: Gc<Dict>, key: Value, root: DictGuard, leaf: bool) -> bool {
    let Some(proto) = default_root(rt, map, root) else { return false };
    if leaf { dict::probe_first(rt, proto, key) == Some(None) } else { dict::find_fast(rt, proto, key) == Some(None) }
}

/// `Object.prototype` when `guard` still matches it and `map`, metadata-free and not the
/// global object, inherits from it by default.
#[inline(always)]
fn default_root(rt: &Rt, map: Gc<Dict>, guard: DictGuard) -> Option<Gc<Dict>> {
    if dict::metadata(map).is_some() || map.value(rt) == js_runtime::state_rt(rt, &js_runtime::JS_BUILTINS_KEY) {
        return None;
    }
    let proto = Gc::<Dict>::exact(js_runtime::state_rt(rt, &JS_OBJECT_PROTO_KEY))?;
    guard.matches(proto).then_some(proto)
}

fn js_dict_guard(rt: &mut Rt, map: Gc<Dict>) -> Option<DictGuard> {
    // Only JS treats descriptor metadata as an override of raw dictionary access. Mere
    // attributes (a builtin prototype's non-enumerable methods) override no read, and any
    // metadata change changes the keys version this guard checks.
    if !js_runtime::raw_readable(rt, map) {
        return None;
    }
    DictGuard::new(rt, map)
}

/// The guard of an own entry of a native prototype: a metadata-free dict as
/// [`js_dict_guard`] guards it. Descriptor-bearing storage (non-enumerable methods, a
/// `[[Prototype]]` override) is pinned by its keys version, which every metadata change
/// changes and a guest's accessor poisons (`dict::mark_accessor`); a hit on an intrinsic
/// accessor is declined by key (`js_runtime::is_accessor`), and an own hit never consults
/// the `[[Prototype]]`.
fn own_entry_guard(rt: &mut Rt, map: Gc<Dict>) -> Option<DictGuard> {
    if dict::metadata(map).is_none() {
        return DictGuard::new(rt, map);
    }
    if map.shape.get() != 0 {
        return None;
    }
    let version = dict::keys_version(rt, map);
    (version != 0).then_some(DictGuard::Keys(version))
}

/// The guard of a key's absence from `Object.prototype`, the end of every chain: its keys
/// version (or shape) pins every key and any `[[Prototype]]` override, refused here.
/// Accessors of other keys change nothing a miss sees.
fn absent_guard(rt: &mut Rt, map: Gc<Dict>) -> Option<DictGuard> {
    if dict::metadata(map).is_some() && !matches!(js_runtime::descriptor_table(rt, map, None), Some((_, None))) {
        return None;
    }
    own_entry_guard(rt, map)
}

fn probe_proto(rt: &mut Rt, start: ProtoStart, key: Value) -> Option<Plan> {
    let first_key = match start {
        ProtoStart::Array(_) => &JS_ARRAY_PROTO_KEY,
        ProtoStart::String => &JS_STRING_PROTO_KEY,
        ProtoStart::Object(_) => &JS_OBJECT_PROTO_KEY,
        ProtoStart::Function(_) => &js_runtime::JS_FUNCTION_PROTO_KEY,
        ProtoStart::Promise(_) => &js_runtime::JS_PROMISE_PROTO_KEY,
        ProtoStart::Builtin(kind) => kind.prototype_key(),
    };
    let first = js_runtime::state_rt(rt, first_key);
    let storage = Gc::<Dict>::exact(first)?;
    let guard = own_entry_guard(rt, storage)?;
    Gc::<Str>::exact(key)?;
    let (prior, owner) = if let Some(index) = dict::find_fast(rt, storage, key)? {
        if js_runtime::is_accessor(rt, storage, key) {
            return None;
        }
        (None, Prototype { owner: first, guard, index: u32::try_from(index).ok()? })
    } else {
        // A miss goes on along the `[[Prototype]]`: refuse an override of it. Other
        // descriptor metadata (a builtin prototype's non-enumerable methods) is pinned by the
        // prior's keys version, which every metadata change, setting the prototype included,
        // changes.
        if dict::metadata(storage).is_some()
            && !matches!(js_runtime::descriptor_table(rt, storage, None), Some((_, None)))
        {
            return None;
        }
        let object = js_runtime::state_rt(rt, &JS_OBJECT_PROTO_KEY);
        if object == first {
            return None;
        }
        let map = Gc::<Dict>::exact(object)?;
        let index = exact_entry(rt, map, key)?;
        if js_runtime::is_accessor(rt, map, key) {
            return None;
        }
        let owner = Prototype { owner: object, guard: own_entry_guard(rt, map)?, index };
        // The access to `prior` only checks its keys, never reads an entry.
        (Some(Prototype { owner: first, guard, index: 0 }), owner)
    };
    Some(Plan::Prototype { start, prior, owner })
}

#[inline(always)]
fn array_properties_lack(rt: &Rt, properties: Value, key: Value) -> bool {
    Gc::<Dict>::exact(properties).is_some_and(|map| {
        dict::metadata(map).is_none() && dict::find_fast(rt, map, key).is_some_and(|index| index.is_none())
    })
}

fn method_proto_start(rt: &mut Rt, object: Value, key: Value) -> Option<ProtoStart> {
    if (object.is_list() || object.is_str())
        && (is_length(key) || js_runtime::canonical_index(key).is_some())
    {
        // Numeric indices and length on these receivers can take precedence over the prototype.
        return None;
    }
    if let Some(function) = Gc::<Function>::exact(object)
        && function.code().has_flags(compiler::CodeFlags::JS)
    {
        // A generator or async function looks in its kind's prototype first.
        if !js_runtime::ordinary_function_kind(function) {
            return None;
        }
        let text = Gc::<Str>::exact(key)?;
        if matches!(string::narrow_units(&text), Some(b"length" | b"name" | b"prototype")) {
            // These may be virtual even when absent from the namespace.
            return None;
        }
        let guard = if let Some(storage) = attrs::existing_dict(rt, object) {
            Gc::<Dict>::exact(storage.value(rt))?;
            if dict::find_fast(rt, storage, key)?.is_some() { return None; }
            Some(js_dict_guard(rt, storage)?)
        } else {
            None
        };
        return Some(ProtoStart::Function(guard));
    }
    if let Some(kind) = BuiltinReceiver::of(object) {
        if kind == BuiltinReceiver::Generator && !js_runtime::generator_default_start(rt, object) {
            // A JS generator object inherits from its function's `prototype` first.
            return None;
        }
        if kind == BuiltinReceiver::NativeFunction
            && Gc::<Str>::exact(key).is_none_or(|s| matches!(string::narrow_units(&s), Some(b"length" | b"name")))
        {
            // Its own `length` and `name` are virtual.
            return None;
        }
        return Some(ProtoStart::Builtin(kind));
    }
    if let Some(array) = Gc::<List>::exact(object) {
        let own = match list::js_properties(array) {
            None => None,
            Some(properties) if array_properties_lack(rt, properties, key) => Some(key),
            _ => return None,
        };
        Some(ProtoStart::Array(own))
    } else if object.is_str() {
        Some(ProtoStart::String)
    } else {
        let map = Gc::<Dict>::exact(object)?;
        // Never skip an object's own override (or re-entering Python key comparison).
        if dict::find_fast(rt, map, key)?.is_none() {
            Some(ProtoStart::Object(js_dict_guard(rt, map)?))
        } else {
            None
        }
    }
}

/// The method a load plan of `obj.name` stages with `obj` as its receiver: a method
/// descriptor the type pins, or a plain class attribute that takes `this` as a JS method does
/// (a native prototype method of an open class, ADR 0200), which the slow path also calls with
/// the receiver ([`js_runtime::binds_receiver`]).
fn receiver_method(plan: LoadPlan) -> Option<(u32, Value, ShadowCheck)> {
    match plan {
        LoadPlan::Method { type_version, function, shadow } => Some((type_version, function, shadow)),
        LoadPlan::ClassValue { type_version, value, shadow } if js_runtime::binds_receiver(value) => {
            Some((type_version, value, shadow))
        }
        _ => None,
    }
}

pub(super) fn probe_attr(rt: &mut Rt, op: Op, object: Value, name: Value) -> Option<Plan> {
    if matches!(op, Op::JS_GET_PROP | Op::JS_LOAD_METHOD)
        && js_runtime::modules::is_namespace(object)
        && let Some((exports, env, index)) = js_runtime::local_export_slot(rt, object, name)
    {
        return Some(Plan::NamespaceLocal { exports, env, index });
    }
    if typed_array::is_buffer_family(object) {
        return typed_member(rt, op, object, name);
    }
    if js_runtime::array_subclass_items(rt, object).is_some() {
        return array_member(rt, op, object, name);
    }
    let native = js_runtime::native_expando_receiver(rt, object);
    if native && op == Op::JS_GET_PROP && let Some(plan) = native_data(rt, object, name) {
        return Some(plan);
    }
    if native && !js_runtime::native_expando_cacheable_key(rt, object, name) { return None; }
    if native && let Some(map) = js_runtime::native_expando_storage(rt, object) {
        return native_entry(rt, object, name, Some(map), true, op != Op::JS_SET_PROP);
    }
    // A branded iterator's inherited members come from a mutable JS prototype,
    // not the immutable type which implements its step.
    if js_runtime::has_native_iterator_prototype(rt, object) {
        if !matches!(op, Op::JS_GET_PROP | Op::JS_LOAD_METHOD) { return None; }
        let (proto, index, _) = js_runtime::collection_next_slot(rt, object, name)?;
        let keys = dict::keys_version(rt, proto);
        return (keys != 0).then(|| Plan::IteratorNext {
            class: rt.type_of(object).as_ptr().addr(), proto: proto.value(rt), keys, index,
        });
    }
    if matches!(op, Op::JS_GET_PROP | Op::JS_LOAD_METHOD)
        && let Some((map, index, _)) = js_runtime::function_own_slot(rt, object, name)
    {
        let keys = dict::keys_version(rt, map);
        if keys != 0 {
            return Some(Plan::FunctionOwn { keys, index });
        }
        let metadata_keys = js_runtime::function_metadata_keys(rt, object);
        return Some(Plan::FunctionData { index, name, metadata_keys });
    }
    if js_runtime::uses_instance_descriptors(rt, object) { return None; }
    if native && matches!(op, Op::JS_GET_PROP | Op::JS_LOAD_METHOD)
        && let Some(version) = js_runtime::bare_promise_version(rt, object)
        && let Some(plan @ Plan::Prototype { prior: None, .. }) = probe_proto(rt, ProtoStart::Promise(version), name)
    {
        return Some(plan);
    }
    if let Some(map) = Gc::<Dict>::downcast(object) {
        if op == Op::JS_GET_PROP && let Some(plan) = dict_described(rt, object, map, name) {
            return Some(plan);
        }
        if op == Op::JS_GET_PROP && let Some(plan) = proto_described(rt, object, name) {
            return Some(plan);
        }
        if object.is_dict() && dict::learn_plain_table(rt, map)
            && let Some(index) = exact_entry(rt, map, name)
        {
            return Some(Plan::PlainEntry { index, name });
        }
        if let Some(plan) = data_entry(rt, object, map, name, op != Op::JS_SET_PROP) {
            return Some(plan);
        }
        // No own descriptor table on a growable compact receiver: it is extensible
        // and uses the default Object prototype. The cached edge proves own absence;
        // guard the prototype's absence too (a later inherited setter must run).
        if op == Op::JS_SET_PROP && object.is_dict()
            && let Some(next) = dict::lookup_js_transition(rt, map, name)
        {
            let proto = Gc::<Dict>::exact(js_runtime::state_rt(rt, &JS_OBJECT_PROTO_KEY))?;
            if let Some(prototype) = absent_guard(rt, proto)
                && dict::find_fast(rt, proto, name)?.is_none()
                && object != js_runtime::state_rt(rt, &js_runtime::JS_BUILTINS_KEY)
            {
                return Some(Plan::AddDict { template: next.value(rt), prototype });
            }
        }
        if matches!(op, Op::JS_GET_PROP | Op::JS_LOAD_METHOD)
            && Gc::<Dict>::exact(object).is_some()
            && object != js_runtime::state_rt(rt, &js_runtime::JS_BUILTINS_KEY)
            && let Some(receiver) = js_dict_guard(rt, map)
            && dict::find_fast(rt, map, name)?.is_none()
        {
            let proto = Gc::<Dict>::exact(js_runtime::state_rt(rt, &JS_OBJECT_PROTO_KEY))?;
            if let Some(prototype) = absent_guard(rt, proto)
                && dict::find_fast(rt, proto, name)?.is_none()
            {
                return Some(Plan::AbsentDict {
                    receiver, prototype, plain_name: map.shape.plain_table().then_some(name),
                });
            }
        }
        if matches!(op, Op::JS_GET_PROP | Op::JS_LOAD_METHOD)
            && let layout @ 1.. = dict::shared_layout_version(map)
            && dict::find_fast(rt, map, name)?.is_none()
        {
            let proto = Gc::<Dict>::exact(js_runtime::state_rt(rt, &JS_OBJECT_PROTO_KEY))?;
            if let Some(prototype) = absent_guard(rt, proto)
                && dict::find_fast(rt, proto, name)?.is_none()
            {
                return Some(Plan::AbsentShared { layout, prototype });
            }
        }
        if op == Op::JS_LOAD_METHOD {
            let start = method_proto_start(rt, object, name)?;
            return probe_proto(rt, start, name);
        }
        return None;
    }
    if op == Op::JS_GET_PROP && name == rt.name(objects::Name::Prototype)
        && let Some(class) = Gc::<Type>::downcast(object)
        && class.version.get() != 0
        && let Some(prototype) = js_runtime::data_prototype(rt, class)
    {
        return Some(Plan::ClassPrototype { version: class.version.get(), prototype });
    }
    if op == Op::JS_GET_PROP && is_length(name) {
        if Gc::<List>::exact(object).is_some() {
            return Some(Plan::ArrayLength);
        }
        if Gc::<Str>::exact(object).is_some() {
            return Some(Plan::StringLength);
        }
    }
    if op == Op::JS_LOAD_METHOD
        && let Some(start) = method_proto_start(rt, object, name)
    {
        return probe_proto(rt, start, name);
    }
    // Other storage families (including callable JS exotics) can have a different
    // property protocol. The Instance guard deliberately excludes those here.
    if matches!(op, Op::JS_GET_PROP | Op::JS_LOAD_METHOD)
        && let Some(class) = Gc::<Type>::downcast(object)
        && let Some(member) = js_runtime::class_static(rt, object, Gc::<Str>::exact(name)?)
    {
        return Some(Plan::ClassStatic { version: class.version.get(), member });
    }
    if op == Op::JS_GET_PROP
        && let Some(class) = Gc::<Type>::downcast(object)
        && let Some(accessor) = js_runtime::class_static_accessor(rt, object, Gc::<Str>::exact(name)?)
    {
        return Some(Plan::ClassGetter { version: class.version.get(), accessor });
    }
    if op == Op::JS_LOAD_METHOD {
        // The slow path's Python tail: any method descriptor (a native one included) the
        // type's version pins, staged with the object as its receiver.
        if js_runtime::uses_python_methods(rt, object)
            && !js_runtime::async_generator_customized(rt, object)
            && let Some((version, function, shadow)) = receiver_method(attrs::probe_load(rt, object, name).ok()?)
            // The NoDict check below reads the enrolled class's actual
            // expando slot and declines metadata or a shadowing own key.
            && (!native || matches!(shadow, ShadowCheck::NoDict { .. }))
        {
            if js_runtime::is_async_generator(rt, object) {
                return Some(Plan::AsyncGeneratorMethod { version, function, shadow, name });
            }
            let address = rt.type_of(object).as_ptr().addr();
            return Some(Plan::Method { address, version, function, shadow, name });
        }
    }
    // Without an own slot, native stores must still apply JS inheritance and
    // descriptor rules. Only the exact collections' native size getter is an
    // inherited property load supported below.
    if native {
        if op == Op::JS_GET_PROP && collection_type(rt, object) && is_size(name)
            && js_runtime::uses_python_methods(rt, object)
            && let Ok(LoadPlan::NativeGetter { type_version: version, descriptor }) = attrs::probe_load(rt, object, name)
        {
            let address = rt.type_of(object).as_ptr().addr();
            return Some(Plan::NativeGetter { address, version, descriptor });
        }
        return None;
    }
    let instance = Gc::<Instance>::downcast(object)?;
    let ty = instance.ty();
    let address = ty.as_ptr().addr();
    // Once a prototype on the JS chain of its instances was reparented, only the instance's
    // own values are what its Python layout says: members of its Python bases may be off
    // that chain (the version pins the answer).
    let own_only = js_runtime::reparented(rt, ty);
    let load = |rt: &Rt, plan: LoadPlan| match plan {
        LoadPlan::InlineValue { type_version: version, index } => {
            Some(Plan::Inline { address, version, index })
        }
        LoadPlan::DictValue { type_version: version, keys_version: keys, index } => {
            namespace_plan(rt, object, name, version, keys, index)
        }
        LoadPlan::Property { type_version: version, .. } if op == Op::JS_GET_PROP => {
            let (descriptor, _) = js_runtime::ordinary_getter(rt, object, Gc::<Str>::exact(name)?)?;
            Some(Plan::Getter { version, descriptor })
        }
        LoadPlan::Method { type_version: version, function, shadow }
            if op == Op::JS_LOAD_METHOD && !own_only && Gc::<Function>::exact(function).is_some() =>
        {
            Some(Plan::Method { address, version, function, shadow, name })
        }
        _ => None,
    };
    match op {
        Op::JS_SET_PROP => match attrs::probe_store(rt, object, name) {
            Ok(StorePlan::InlineValue { type_version: version, index }) => {
                Some(Plan::Inline { address, version, index })
            }
            Ok(StorePlan::DictValue { type_version: version, keys_version: keys, index }) => {
                namespace_plan(rt, object, name, version, keys, index)
            }
            _ => None,
        },
        Op::JS_GET_PROP | Op::JS_LOAD_METHOD => {
            if AnyGen::downcast(object).is_some()
                || (op == Op::JS_LOAD_METHOD && ty.slot(objects::Slot::Call).is_some())
            {
                return None;
            }
            attrs::probe_load(rt, object, name).ok().and_then(|plan| load(rt, plan))
        }
        _ => None,
    }
}


/// The plan of a named read or method load on a typed array ([`Plan::TypedMember`]). A
/// subclass's own JS method whose instances keep their own properties in a `__dict__` is an
/// ordinary [`Plan::Method`], which the site's fast variant mirrors.
fn typed_member(rt: &mut Rt, op: Op, object: Value, name: Value) -> Option<Plan> {
    let method = match op {
        Op::JS_GET_PROP => false,
        Op::JS_LOAD_METHOD => true,
        _ => return None,
    };
    let plan = typed_array::member_plan(rt, object, name, method)?;
    let (prototype, keys, parent) = match plan.kind_prototype {
        Some((proto, parent)) => {
            let keys = dict::keys_version(rt, proto);
            if keys == 0 { return None; }
            (proto.value(rt), keys, parent)
        }
        None => (Value::NONE, 0, Value::NONE),
    };
    let version = plan.version;
    let receiver_class = rt.type_of(object);
    let layout = receiver_class.layout();
    let dict_field = if layout.has_dict() { layout.dict_field } else { NO_DICT_FIELD };
    let (function, field) = match plan.member {
        typed_array::Member::Metadata => (Value::NONE, Some(MetadataField::of(name)?)),
        typed_array::Member::Method(function) => {
            let class = rt.type_of(object);
            if prototype.is_none()
                && let Some(shadow @ ShadowCheck::NoDict { .. }) = attrs::shadow_check(class, Gc::<Str>::exact(name)?)
            {
                return Some(Plan::Method { address: class.as_ptr().addr(), version, function, shadow, name });
            }
            (function, None)
        }
    };
    Some(Plan::TypedMember { version, keys, prototype, parent, name, function, field, dict_field })
}

/// The plan of a named read or method load on an instance of a JS class extending `Array`
/// ([`Plan::ArrayMember`]): `length`, elements and own properties stay with the generic
/// path, as do accessors and members the walk past the views cannot pin.
fn array_member(rt: &mut Rt, op: Op, object: Value, name: Value) -> Option<Plan> {
    if !matches!(op, Op::JS_GET_PROP | Op::JS_LOAD_METHOD)
        || is_length(name) || js_runtime::canonical_index(name).is_some()
    {
        return None;
    }
    let items = js_runtime::array_subclass_items(rt, object)?;
    if !array_lacks_own(rt, items, name) {
        return None;
    }
    let class = rt.type_of(object);
    let (member, next) = js_runtime::view_chain_member(rt, class, name)?;
    let found = match member {
        Some(value) => ArrayFound::View(value),
        None => {
            if next != js_runtime::state_rt(rt, &JS_ARRAY_PROTO_KEY) {
                return None;
            }
            let Plan::Prototype { prior, owner, .. } = probe_proto(rt, ProtoStart::Array(None), name)? else { return None };
            ArrayFound::Chain { prior, owner }
        }
    };
    Some(Plan::ArrayMember { version: class.version.get(), name, found })
}

/// Whether the array `items` has no own property `name` besides its elements: no own
/// property storage, or a plain one (no descriptor metadata, so no `[[Prototype]]`
/// override) without it.
#[inline(always)]
fn array_lacks_own(rt: &Rt, items: Gc<List>, name: Value) -> bool {
    match list::js_properties(items) {
        None => true,
        Some(storage) => Gc::<Dict>::exact(storage)
            .is_some_and(|map| dict::metadata(map).is_none() && matches!(dict::find_fast(rt, map, name), Some(None))),
    }
}

/// The member a [`Plan::ArrayMember`] way gives `object`, or `None` when a guard fails.
#[inline(always)]
fn array_member_value(rt: &Rt, object: Value, version: u32, name: Value, found: ArrayFound) -> Option<Value> {
    // The version proves the class extends `Array`, so the receiver is its list.
    if rt.type_of(object).version.get() != version || !array_lacks_own(rt, Gc::<List>::downcast(object)?, name) {
        return None;
    }
    match found {
        ArrayFound::View(value) => Some(value),
        ArrayFound::Chain { prior, owner } => {
            if let Some(prior) = prior
                && !Gc::<Dict>::exact(prior.owner).is_some_and(|map| prior.guard.matches(map))
            {
                return None;
            }
            owner.value()
        }
    }
}

/// The single [`Plan::ArrayMember`] way of a site, for compilers, which check every fact
/// it states: the receiver's class version, no own property storage (a receiver with one
/// takes the generic path), and the member, `value` of the class views, or the value now
/// in an `Array.prototype` slot.
#[derive(Clone, Copy, Debug)]
pub struct ArrayMemberHint {
    /// The receiver class's version, which pins its prototype views.
    pub version: u32,
    /// The `Array.prototype` slot holding the member (`None`: `value` is a member of the
    /// class views).
    pub slot: Option<ArraySlot>,
    /// The member found at training: a JS function or a native method.
    pub value: Value,
    /// Whether a call of `value` takes the receiver ([`js_runtime::binds_receiver`]).
    pub binds: bool,
}

/// The `Array.prototype` entry an [`ArrayMemberHint`] reads.
#[derive(Clone, Copy, Debug)]
pub struct ArraySlot {
    /// The prototype dict's address (a realm root).
    pub holder: usize,
    /// Its keys version, which pins `slot`.
    pub keys: u32,
    /// The address of the member's value slot.
    pub slot: usize,
}

/// The site's single [`Plan::ArrayMember`] way, if that is all it holds and its member is
/// a function found in the class views or directly in `Array.prototype`.
pub fn array_member_hint(site: &AttrCache) -> Option<ArrayMemberHint> {
    let [Plan::ArrayMember { version, found, .. }] = *active_attr_cache(site)?.plans() else { return None };
    let (slot, value) = match found {
        ArrayFound::View(value) => (None, value),
        ArrayFound::Chain { prior: None, owner: Prototype { owner, guard: DictGuard::Keys(keys), index } } => {
            let map = Gc::<Dict>::exact(owner).filter(|map| map.keys_version.get() == keys)?;
            // SAFETY: the plan resolved `index` on this dict, whose keys version still matches.
            let at = unsafe { dict::value_slot(map, index) };
            // SAFETY: the matching keys version keeps the slot that entry's live value.
            let value = unsafe { at.read() };
            (Some(ArraySlot { holder: map.as_ptr().addr(), keys, slot: at.expose_provenance() }), value)
        }
        ArrayFound::Chain { .. } => return None,
    };
    if Gc::<Function>::exact(value).is_none() && descr::native_def(value).is_none() {
        return None;
    }
    Some(ArrayMemberHint { version, slot, value, binds: js_runtime::binds_receiver(value) })
}

/// [`Plan::TypedMember`]'s `dict_field` of a class without a `__dict__`.
const NO_DICT_FIELD: u16 = u16::MAX;

/// The guards of a [`Plan::TypedMember`] way on `object`.
#[inline(always)]
fn typed_member_hit(rt: &Rt, object: Value, version: u32, keys: u32, prototype: Value, parent: Value, name: Value) -> bool {
    rt.type_of(object).version.get() == version
        && js_runtime::buffers::typed_array(&object)
            .is_some_and(|array| array.flags() & js_runtime::buffers::VIEW_PROTOTYPE == 0)
        && typed_array::lacks_own(rt, object, name)
        && (prototype.is_none()
            || (Gc::<Dict>::downcast(prototype).is_some_and(|map| map.keys_version.get() == keys)
                && js_runtime::proto_dict_proto(rt, prototype) == parent))
}

pub(super) fn probe_elem(rt: &mut Rt, object: Value, key: Value, read: bool) -> Option<Plan> {
    if let Some(list) = Gc::<List>::exact(object)
        && let Some(index) = array_index(key)
        && index < list::len(list)
    {
        return Some(Plan::ArrayIndex);
    }
    if (key.is_int() || key.is_float()) && let Some(view) = typed_array::storage_view(&object) {
        let operations = Gc::<Native>::downcast(object)?.operations_address();
        return Some(Plan::TypedIndex(TypedIndex { operations, kind: view.kind() }));
    }
    if read && string_char(rt, object, key).is_some() {
        return Some(Plan::StringIndex);
    }
    if let Some(map) = Gc::<Dict>::downcast(object) {
        if read && !key.is_str() && let Some(plan) = dict_symbol(rt, object, key) {
            return Some(plan);
        }
        if read && object.is_dict() && key.is_str() && map.shape.strings() == 0 {
            dict::learn_plain_table(rt, map);
        }
        if let Some(plan) = data_entry(rt, object, map, key, read) {
            return Some(plan);
        }
        return absent_element(rt, object, map, key, read);
    }
    if js_runtime::native_expando_receiver(rt, object) {
        let map = js_runtime::native_expando_storage(rt, object);
        return native_entry(rt, object, key, map, false, read);
    }
    if let Some((version, index)) = js_runtime::inline_symbol_slot(rt, object, key) {
        return Some(Plan::Symbol { version, index });
    }
    if read { return None; }
    js_runtime::inline_symbol_add(rt, object, key).map(|(version, used, index)| Plan::AddSymbol { version, used, index, key })
}

#[inline(always)]
fn is_size(name: Value) -> bool {
    Gc::<Str>::exact(name).is_some_and(|name| string::narrow_units(&name) == Some(b"size"))
}

#[inline(always)]
fn is_length(name: Value) -> bool {
    Gc::<Str>::exact(name).is_some_and(|name| string::narrow_units(&name) == Some(b"length"))
}

#[inline(always)]
fn dict_plan(object: Value, guard: DictGuard, proto_type: usize) -> Option<Gc<Dict>> {
    let map = if proto_type == 0 {
        Gc::<Dict>::exact(object)?
    } else {
        let map = Gc::<Dict>::downcast(object)?;
        if map.ty().as_ptr().addr() != proto_type {
            return None;
        }
        map
    };
    guard.matches(map).then_some(map)
}

#[inline(always)]
fn namespace_entry(rt: &Rt, object: Value, version: u32, keys: u32, index: u32, name: Value) -> Option<(Gc<Dict>, u32)> {
    if rt.type_of(object).version.get() != version {
        return None;
    }
    let map = attrs::existing_dict(rt, object)?;
    if map.keys_version.get() == keys {
        return Some((map, index));
    }
    // A different instance has different versioned storage, not different class
    // descriptors. Resolve the slot in its own table; never reuse another dict's index.
    Gc::<Dict>::exact(map.value(rt))?;
    if map.keys_version.get() == dict::KEYS_UNCACHEABLE || dict::metadata(map).is_some() {
        return None;
    }
    Some((map, exact_entry(rt, map, name)?))
}

#[inline(always)]
fn guarded_elem_key(map: Gc<Dict>, index: u32, key: Value, leaf: bool) -> bool {
    let Some(key_str) = Gc::<Str>::exact(key) else {
        return false;
    };
    // SAFETY: caller matched a version/shape guard for this entry. The current receiver
    // keeps its key alive, so no strong reference to a dynamic operand is cached.
    let candidate = unsafe { dict::key_at(map, index) };
    candidate == key || Gc::<Str>::exact(candidate).is_some_and(|s| {
        if leaf {
            string::eq_short(s, key_str) == Some(true)
        } else {
            string::eq(s, key_str)
        }
    })
}

#[inline(always)]
fn native_plain_entry(
    rt: &Rt, object: Value, version: u32, index: u32, name: Value, leaf: bool,
) -> Option<(Gc<Dict>, u32, Value)> {
    if rt.type_of(object).version.get() != version { return None; }
    let map = js_runtime::native_expando_storage(rt, object)?;
    if !map.shape.plain_table() && (leaf || !dict::learn_plain_table(rt, map)) { return None; }
    if let Some(value) = dict::plain_entry(map, index, name) { return Some((map, index, value)); }
    if leaf { return None; }
    // Different insertion order on a certified table: locate the current entry
    // rather than spending the site's miss budget on another native object.
    let index = exact_entry(rt, map, name)?;
    Some((map, index, unsafe { dict::value_at(map, index) }))
}

#[inline(always)]
fn prop_value(rt: &Rt, plan: &Plan, object: Value, leaf: bool) -> Option<Value> {
    match *plan {
        Plan::Prototype { start: ProtoStart::Promise(version), prior: None, owner } => {
            // The version pins the exact Promise class, its native layout and prototype chain.
            // A subsequently materialized own-property table may shadow the cached entry.
            let ty = rt.type_of(object);
            if ty.version.get() != version || !instance::field(rt, object, u32::from(ty.layout().dict_field)).is_unbound() {
                return None;
            }
            owner.value()
        }
        Plan::NativePlain { version, index, name } => native_plain_entry(rt, object, version, index, name, leaf)
            .map(|(_, _, value)| value),
        Plan::NativeData { version, index, name, proof } => native_data_value(rt, object, version, index, name, proof),
        Plan::DictData { index, name, proof } => dict_data_value(rt, object, index, name, proof),
        // The own-absence probe compares strings: not for a leaf.
        Plan::ProtoData { index, name, proof } if !leaf => proto_data_value(rt, object, index, name, proof),
        Plan::NativeEntry { version, keys, index, name: Some(_) } => {
            let map = native_map(rt, object, version, keys)?;
            // SAFETY: the live map's unique version fixes the immutable site's key.
            Some(unsafe { dict::value_at(map, index) })
        }
        Plan::PlainEntry { index, name } => dict::plain_entry(Gc::<Dict>::exact(object)?, index, name),
        Plan::ClassStatic { version, member } => {
            if Gc::<Type>::downcast(object)?.version.get() != version { return None; }
            match member {
                js_runtime::ClassStatic::Value(value) => Some(value),
                js_runtime::ClassStatic::Wrapper(wrapper) => {
                    let value = instance::field(rt, wrapper, descr::WRAPPED_CALLABLE_FIELD);
                    (!value.is_unbound()).then_some(value)
                }
            }
        }
        Plan::ClassPrototype { version, prototype } if Gc::<Type>::downcast(object)?.version.get() == version => Some(prototype),
        Plan::AbsentDict { receiver, prototype, plain_name } => {
            let map = Gc::<Dict>::exact(object)?;
            if !receiver.matches(map) {
                // A different validated table can have different keys and insertion order.
                let name = plain_name.filter(|_| map.shape.plain_table())?;
                if let Some(value) = dict::lookup_fast(rt, map, name)? { return Some(value); }
            }
            let proto = Gc::<Dict>::exact(js_runtime::state_rt(rt, &JS_OBJECT_PROTO_KEY))?;
            // Training refused a `[[Prototype]]` override; any metadata change invalidates the
            // keys guard.
            (prototype.matches(proto)
                && object != js_runtime::state_rt(rt, &js_runtime::JS_BUILTINS_KEY))
                .then_some(Value::UNDEFINED)
        }
        Plan::AbsentShared { layout, prototype } => absent_shared(rt, object, layout, prototype),
        Plan::Dict { guard, index, proto_type } => {
            // SAFETY: this guard pins the live entry for the site's immutable name.
            Some(unsafe { guard.value_at(dict_plan(object, guard, proto_type)?, index) })
        }
        Plan::FunctionOwn { keys, index } => {
            let map = js_runtime::function_storage(object)?;
            // SAFETY: the unique keys version pins this storage and its entry `index`.
            (map.keys_version.get() == keys).then(|| unsafe { dict::value_at(map, index) })
        }
        Plan::FunctionData { index, name, metadata_keys } => {
            js_runtime::function_own_data(rt, object, index, name, metadata_keys)
        }
        Plan::NamespaceLocal { exports, env, index } => js_runtime::local_export(object, exports, env, index),
        Plan::IteratorNext { class, proto, keys, index }
            if rt.type_of(object).as_ptr().addr() == class && js_runtime::native_expando_storage(rt, object).is_none() => {
                let map = Gc::<Dict>::downcast(proto)?;
                // SAFETY: unchanged keys pin this own data entry; an overwrite
                // changes the returned method, even without changing the keys.
                (map.keys_version.get() == keys).then(|| unsafe { dict::value_at(map, index) })
            }
        Plan::Inline { version, index, .. } if rt.type_of(object).version.get() == version => {
            // SAFETY: type version pins the Instance storage family and shared-key index.
            unsafe { instance::inline_value_unchecked(object, index) }
        }
        Plan::Namespace { version, keys, index, name, .. } => {
            let (map, index) = namespace_entry(rt, object, version, keys, index, name)?;
            // SAFETY: the entry was just located or pinned by the same dict's keys version.
            Some(unsafe { dict::value_at(map, index) })
        }
        Plan::TypedMember { version, keys, prototype, parent, name, field: Some(field), .. } => {
            if !typed_member_hit(rt, object, version, keys, prototype, parent, name) { return None; }
            let array = js_runtime::buffers::typed_array(&object)?;
            // A resize or detach changes the result without invalidating the lookup.
            let result = match field {
                MetadataField::Length => array.length(),
                MetadataField::ByteLength => array.length() << array.kind().shift(),
                MetadataField::ByteOffset => array.byte_offset(),
            };
            Value::int(result as i64)
        }
        Plan::ArrayLength => Value::int(list::len(Gc::<List>::exact(object)?) as i64),
        Plan::StringLength => Value::int(string::utf16_len(Gc::<Str>::exact(object)?) as i64),
        Plan::ArrayMember { version, name, found } => array_member_value(rt, object, version, name, found),
        _ => None,
    }
}

/// Whether a type method `name` the type version `version` pins answers a method load on
/// `object`: its type has that version and no own property shadows it (`shadow`).
#[inline(always)]
fn method_hit(rt: &Rt, object: Value, version: u32, shadow: ShadowCheck, name: Value) -> bool {
    if rt.type_of(object).version.get() != version {
        return false;
    }
    match shadow {
        ShadowCheck::None => {}
        ShadowCheck::NoDict { field } => {
            let storage = instance::field(rt, object, field);
            if !storage.is_unbound() {
                let Some(map) = Gc::<Dict>::exact(storage) else { return false };
                if dict::metadata(map).is_some() || dict::find_fast(rt, map, name) != Some(None) {
                    return false;
                }
            }
        }
        ShadowCheck::NoDictAndUnset { field, index } => {
            if instance::inline_value(object, index).is_some() {
                return false;
            }
            let storage = instance::field(rt, object, field);
            if !storage.is_unbound() {
                let Some(map) = Gc::<Dict>::exact(storage) else { return false };
                if dict::metadata(map).is_some() || dict::find_fast(rt, map, name) != Some(None) {
                    return false;
                }
            }
        }
    }
    true
}

#[inline(always)]
fn method_value(rt: &Rt, plan: &Plan, object: Value, leaf: bool) -> Option<(Value, Value)> {
    let callable = match *plan {
        Plan::Method { version, function, shadow, name, .. } => {
            return method_hit(rt, object, version, shadow, name).then_some((function, object));
        }
        Plan::AsyncGeneratorMethod { version, function, shadow, name } => {
            // The version pins the async generator type.
            return (method_hit(rt, object, version, shadow, name) && js_runtime::async_generator_default_start(rt, object))
                .then_some((function, object));
        }
        Plan::TypedMember { version, keys, prototype, parent, name, function, field: None, .. } => {
            return typed_member_hit(rt, object, version, keys, prototype, parent, name).then_some((function, object));
        }
        Plan::Prototype { start: ProtoStart::Promise(_), .. } => prop_value(rt, plan, object, leaf)?,
        Plan::Prototype { start, prior, owner } => {
            match start {
                ProtoStart::Array(name) => {
                    let array = Gc::<List>::exact(object)?;
                    if let Some(properties) = list::js_properties(array)
                        && !name.is_some_and(|key| array_properties_lack(rt, properties, key))
                    {
                        return None;
                    }
                }
                ProtoStart::String if !object.is_str() => return None,
                ProtoStart::Object(guard) if !Gc::<Dict>::exact(object).is_some_and(|map| guard.matches(map)) => return None,
                ProtoStart::Function(guard) => {
                    let function = Gc::<Function>::exact(object)?;
                    if !function.code().has_flags(compiler::CodeFlags::JS)
                        || !js_runtime::ordinary_function_kind(function)
                    {
                        return None;
                    }
                    match (guard, attrs::existing_dict(rt, object)) {
                        (None, None) => {}
                        (Some(guard), Some(map)) if guard.matches(map) => {}
                        _ => return None,
                    }
                }
                ProtoStart::Builtin(kind) if !kind.matches(object)
                    || (kind == BuiltinReceiver::Generator
                        && (crate::generator::AnyGen::downcast(object).is_some_and(|g| g.has_js_expando())
                            || !js_runtime::generator_default_start(rt, object))) => return None,
                _ => {}
            }
            if let Some(prior) = prior
                && !Gc::<Dict>::exact(prior.owner).is_some_and(|map| prior.guard.matches(map))
            {
                return None;
            }
            // Registry-owned prototype identities do not change when JS rebinds a
            // constructor or mutates a prototype. Values themselves reload at every hit.
            owner.value()?
        }
        _ => prop_value(rt, plan, object, leaf)?,
    };
    staged_method(rt, callable, object)
}

/// The callable a method load found on `object` and the receiver its call takes: `object`
/// when the callable binds `this`, else `NO_SELF`. `None` for an exotic callable, whose
/// call the generic path stages.
#[inline(always)]
fn staged_method(rt: &Rt, callable: Value, object: Value) -> Option<(Value, Value)> {
    if js_runtime::proxy::is_proxy(rt, callable) {
        return None;
    }
    let receiver = if js_runtime::binds_receiver(callable) { object } else { Value::NO_SELF };
    Some((callable, receiver))
}

#[inline(always)]
fn active(state: SiteState, storage: *const JsCache) -> Option<*const JsCache> {
    (state.counter == SPECIALISED && !storage.is_null()).then_some(storage)
}

#[inline(always)]
fn active_attr_cache(site: &AttrCache) -> Option<&JsCache> {
    // SAFETY: only a live site buffer can be published as active, rooted by the running code.
    Some(unsafe { &*active(site.state, site.js)? })
}

/// Copies the first way of a named site beside its operands, where the fast handler
/// variants read it without the plan buffer (caches.md, "JS site fields"). At most one of
/// the two guards is nonzero:
/// - `type_version`: an inline instance value at `index` (loads and stores), or for a
///   method load the method `cached`, whose shadow field is `index` (`u32::MAX`: none);
/// - `aux_version`: an exact dict's slot at `index` (a string layout or `PLAIN_TABLE`), for
///   a method load too when `type_addr` is zero. A method load whose `type_addr` is
///   nonzero holds there the address of the method's value slot in a dict guarded by its
///   keys version, `aux_version` ([`Holder`]): `index` is the holder's kind and `cached`
///   the holder when it is a builtin prototype (traced, as `type_version` is zero).
///
/// `object` is the receiver the site just trained on: an own holder is found through it.
/// `cached` is untraced while `type_version` is nonzero (`Code::trace`): it is read only
/// after that version matched a live receiver, whose type keeps the method alive. The two
/// are therefore written and cleared together, and a cleared site holds `NONE`.
pub(super) fn mirror_first_way(site: &mut AttrCache, form: Op, object: Value) {
    let plan = active_attr_cache(site).and_then(|cache| cache.plans().first()).copied();
    let (mut version, mut guard, mut slot, mut cached) = (0, 0, 0, Value::NONE);
    let mut holder = None;
    match (form, plan) {
        (Op::JS_GET_PROP_CACHED | Op::JS_SET_PROP_CACHED, Some(Plan::Inline { version: v, index, .. })) => {
            (version, slot) = (v, index);
        }
        (Op::JS_LOAD_METHOD_CACHED, Some(Plan::Method { version: v, function, shadow, .. })) => {
            (version, slot, cached) = (v, shadow_field(shadow), function);
            // The trained receiver is an `Instance` of the plan's class that has the shadow
            // field among its own: every receiver passing the version guard has it too.
            if matches!(shadow, ShadowCheck::NoDict { field } if field != u32::from(instance::INLINE_DICT_FIELD))
                && let Some(receiver) = Gc::<Instance>::downcast(object)
                && receiver.ty().version.get() == v
                && (slot as usize) < instance::trailing_fields(receiver.ty().layout())
            {
                slot |= INSTANCE_FIELD;
            }
        }
        (Op::JS_LOAD_METHOD_CACHED, Some(Plan::AsyncGeneratorMethod { version: v, function, .. })) => {
            (version, slot, cached) = (v, ASYNC_GENERATOR_SHADOW, function);
        }
        (Op::JS_LOAD_METHOD_CACHED, Some(Plan::Dict { guard: DictGuard::Keys(keys), index, proto_type: 0 })) => {
            // Keys versions are unique: the receiver that has it is the dict trained on.
            holder = Gc::<Dict>::exact(object)
                .filter(|map| map.keys_version.get() == keys)
                .map(|map| (Holder::Own, map, Value::NONE, keys, index));
        }
        (
            Op::JS_LOAD_METHOD_CACHED,
            Some(Plan::Prototype {
                start: start @ (ProtoStart::Array(None) | ProtoStart::String),
                prior: None,
                owner: Prototype { owner, guard: DictGuard::Keys(keys), index },
            }),
        ) => {
            let kind = if start == ProtoStart::Array(None) { Holder::Array } else { Holder::String };
            holder = Gc::<Dict>::exact(owner)
                .filter(|map| map.keys_version.get() == keys)
                .map(|map| (kind, map, owner, keys, index));
        }
        (
            Op::JS_LOAD_METHOD_CACHED,
            Some(Plan::Prototype {
                start: ProtoStart::Builtin(BuiltinReceiver::Generator),
                prior: None,
                owner: Prototype { owner, guard: DictGuard::Keys(keys), index },
            }),
        ) => {
            holder = Gc::<Dict>::exact(owner)
                .filter(|map| map.keys_version.get() == keys)
                .map(|map| (Holder::Generator, map, owner, keys, index));
        }
        (Op::JS_GET_PROP_CACHED | Op::JS_LOAD_METHOD_CACHED, Some(Plan::PlainEntry { index, .. })) => {
            (guard, slot) = (u32::from(dict::DictShape::PLAIN_TABLE), index);
        }
        (
            Op::JS_GET_PROP_CACHED | Op::JS_LOAD_METHOD_CACHED,
            Some(Plan::Dict { guard: DictGuard::StringSlots(shape) | DictGuard::Shape(shape), index, proto_type: 0 }),
        )
        | (
            Op::JS_SET_PROP_CACHED,
            Some(Plan::Dict { guard: DictGuard::StringSlots(shape), index, proto_type: 0 }),
        ) => (guard, slot) = (u32::from(shape), index),
        _ => {}
    }
    // An unguarded method would be traced, a guarded `NONE` read: keep them paired.
    if version == 0 {
        cached = Value::NONE;
    }
    let mut value_slot = 0;
    if let Some((kind, map, prototype, keys, index)) = holder {
        // SAFETY: the plan resolved `index` on this dict, whose keys version still matches.
        value_slot = unsafe { dict::value_slot(map, index) }.expose_provenance();
        (guard, slot, cached) = (keys, kind as u32, prototype);
    }
    site.type_version = version;
    site.aux_version = guard;
    site.index = slot;
    site.cached = cached;
    if form == Op::JS_LOAD_METHOD_CACHED {
        site.type_addr = value_slot;
    }
}

/// A `JS_LOAD_METHOD_CACHED` site whose mirrored first way reads a native method from
/// `Array.prototype` or `String.prototype` ([`mirror_first_way`]), as the baseline tier
/// inlines it: a hit needs the receiver kind, the prototype's keys version, and a native
/// method of the same type and definition in the slot, whose definition decides the
/// receiver.
#[derive(Clone, Copy, Debug)]
pub struct PrototypeMethod {
    /// Whether the receiver is an exact array without own properties; else a string.
    pub array: bool,
    /// The prototype dict's address (a realm root).
    pub holder: usize,
    /// The prototype's keys version, which pins `slot`.
    pub keys: u32,
    /// The address of the method's value slot in the prototype.
    pub slot: usize,
    /// The address of the type of the native method in the slot now.
    pub method_type: usize,
    /// The address of that method's definition.
    pub def: usize,
    /// Whether that definition takes the receiver ([`objects::MethodDef::js_receiver`]).
    pub binds: bool,
}

/// The [`PrototypeMethod`] a site's mirror holds now, if any; for compilers, which guard
/// every fact it states.
pub fn prototype_method_hint(site: &AttrCache) -> Option<PrototypeMethod> {
    if site.type_version != 0 || site.aux_version == 0 || site.type_addr == 0 || site.state.counter != SPECIALISED {
        return None;
    }
    let array = match site.index {
        index if index == Holder::Array as u32 => true,
        index if index == Holder::String as u32 => false,
        _ => return None,
    };
    let map = Gc::<Dict>::exact(site.cached)?;
    if map.keys_version.get() != site.aux_version {
        return None;
    }
    // SAFETY: the holder's keys version still matches, which keeps the mirrored slot that
    // entry's live value (`dict::value_slot`).
    let method = unsafe { core::ptr::with_exposed_provenance::<Value>(site.type_addr).read() };
    if !method.is_obj() {
        return None;
    }
    let def = descr::native_def(method)?;
    Some(PrototypeMethod {
        array,
        holder: map.as_ptr().addr(),
        keys: site.aux_version,
        slot: site.type_addr,
        method_type: Gc::<descr::NativeFunction>::downcast(method)?.ty().as_ptr().addr(),
        def: core::ptr::from_ref(def).addr(),
        binds: def.js_receiver,
    })
}

/// Where a mirrored method load finds the dict holding the method; the site's `index`.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
enum Holder {
    /// The receiver itself, an exact dict (`Math.floor`).
    Own = 0,
    /// `Array.prototype`, for an exact array without own properties.
    Array = 1,
    /// `String.prototype`, for a string.
    String = 2,
    /// `Generator.prototype`, for a generator-family object without JS own properties.
    Generator = 3,
}

/// The method of a mirrored holder way ([`mirror_first_way`]) on `object`: the dict the
/// site's kind names must still have the mirrored keys version, which pins the value slot.
#[inline(always)]
fn holder_method(rt: &Rt, site: &AttrCache, object: Value, keys: u32) -> Option<Value> {
    const OWN: u32 = Holder::Own as u32;
    const ARRAY: u32 = Holder::Array as u32;
    const GENERATOR: u32 = Holder::Generator as u32;
    let map = match site.index {
        OWN => Gc::<Dict>::exact(object)?,
        GENERATOR => {
            // No own properties or `[[Prototype]]` override, and the function's `prototype`
            // still the untouched default: the lookup starts at `Generator.prototype`.
            if AnyGen::downcast(object)?.has_js_expando() || !js_runtime::generator_default_start(rt, object) {
                return None;
            }
            Gc::<Dict>::exact(site.cached)?
        }
        ARRAY => {
            // An array's own properties or `[[Prototype]]` override precede the prototype.
            if Gc::<List>::exact(object)?.header().aux() & list::JS_PROPERTIES != 0 {
                return None;
            }
            Gc::<Dict>::exact(site.cached)?
        }
        _ => {
            if !object.is_str() {
                return None;
            }
            Gc::<Dict>::exact(site.cached)?
        }
    };
    // SAFETY: a matching keys version keeps the mirrored slot that entry's live value
    // (`dict::value_slot`).
    (map.keys_version.get() == keys).then(|| unsafe { core::ptr::with_exposed_provenance::<Value>(site.type_addr).read() })
}

/// `AttrCache::index` of a mirrored method whose receivers have no `__dict__` to shadow it.
const NO_SHADOW_FIELD: u32 = u32::MAX;

/// `AttrCache::index` of a mirrored [`Plan::AsyncGeneratorMethod`]: the hit requires the
/// JS async generator object to start its lookups at the untouched default
/// (`js_runtime::async_generator_default_start`, which also requires no own table).
const ASYNC_GENERATOR_SHADOW: u32 = u32::MAX - 1;

/// Flag on a mirrored method's shadow field ([`mirror_first_way`]): receivers of the
/// mirrored type version are `Instance`s holding that field, so a hit reads it with no
/// family or bounds test. Field indices are 16 bits wide.
const INSTANCE_FIELD: u32 = 1 << 31;

/// Whether nothing shadows a method whose shadow field is `field`, on a receiver that
/// passed the type-version guard `field` was recorded with.
#[inline(always)]
fn unshadowed(rt: &Rt, object: Value, field: u32) -> bool {
    if field == NO_SHADOW_FIELD {
        return true;
    }
    if field == ASYNC_GENERATOR_SHADOW {
        return js_runtime::async_generator_default_start(rt, object);
    }
    if field & INSTANCE_FIELD != 0 {
        // SAFETY: the flag is set only beside the type version of an `Instance` class with
        // more than `field` fields, which the caller's guard matched on this receiver.
        return unsafe { instance::field_unchecked(object, field & !INSTANCE_FIELD) }.is_unbound();
    }
    match ShadowCheck::decode(field) {
        ShadowCheck::None => true,
        ShadowCheck::NoDict { field } => instance::field(rt, object, field).is_unbound(),
        ShadowCheck::NoDictAndUnset { field, index } => {
            instance::inline_value(object, index).is_none()
                && instance::field(rt, object, field).is_unbound()
        }
    }
}

/// The field a method hit requires unset, as a mirrored method's `AttrCache::index`.
#[inline(always)]
const fn shadow_field(shadow: ShadowCheck) -> u32 {
    shadow.encode()
}

/// `ItemCache::aux` of a JS element load or store whose only way is [`Plan::ArrayIndex`].
const ELEM_ARRAY: u32 = 1;
/// `ItemCache::aux` of a JS element load whose only way is [`Plan::StringIndex`].
const ELEM_STRING: u32 = 2;
/// `ItemCache::aux` of a JS element load or store whose only way is a [`Plan::Dict`]
/// guarded by a string layout.
const ELEM_DICT: u32 = 3;
/// `ItemCache::aux` of a number-indexed typed-array site.
const ELEM_TYPED: u32 = 4;

/// Records in `ItemCache::aux` whether a JS element load's or store's only way is an array
/// or string index or a dict entry, which the fast variant then serves without scanning the
/// plans (a store finds any interned name of the guarded dict by identity).
pub(super) fn set_element_shortcut(site: &mut ItemCache) {
    let plans = active(site.state, site.js).map(|ptr| {
        // SAFETY: attached action buffer of the active item site.
        unsafe { &*ptr }.plans()
    });
    site.aux = match plans {
        Some([Plan::ArrayIndex]) => ELEM_ARRAY,
        Some([Plan::TypedIndex(_)]) => ELEM_TYPED,
        Some([Plan::StringIndex]) => ELEM_STRING,
        Some([Plan::Dict { guard: DictGuard::Shape(_) | DictGuard::StringSlots(_), .. }]) => ELEM_DICT,
        _ => 0,
    };
}

#[inline(always)]
fn load_shortcut(site: &AttrCache, object: Value) -> Option<Value> {
    let map = Gc::<Dict>::exact(object)?;
    let guard = site.aux_version;
    if guard == u32::from(dict::DictShape::PLAIN_TABLE) {
        return dict::plain_entry(map, site.index, site.name);
    }
    if guard != 0 && guard == u32::from(map.shape.strings()) {
        // SAFETY: the site's string layout fixes the live inline offset.
        return Some(unsafe { dict::inline_value_at(map, site.index) });
    }
    None
}

/// The first way of an active site, for the fast variants: no slice, so no panic branch.
#[inline(always)]
fn first_plan(site: &AttrCache) -> Option<&Plan> {
    let cache = active_attr_cache(site)?;
    (cache.len() != 0).then_some(&cache.plans[0])
}

/// The way a site that sees several classes holds for a receiver whose type version is
/// `current`, when its first way (the mirrored one) is for another class: a scan of at most
/// `POLY_WAYS` plans, without a slice.
#[inline(always)]
fn class_way<T>(site: &AttrCache, current: u32, way: impl Fn(&Plan) -> Option<(u32, T)>) -> Option<T> {
    let cache = active_attr_cache(site)?;
    cache.plans.iter().take(cache.len()).find_map(|plan| {
        way(plan).and_then(|(version, found)| (version == current).then_some(found))
    })
}

/// [`class_way`] for an inline instance value: its index.
#[inline(always)]
fn inline_way(site: &AttrCache, current: u32) -> Option<u32> {
    class_way(site, current, |plan| match *plan {
        Plan::Inline { version, index, .. } => Some((version, index)),
        _ => None,
    })
}

/// [`js_runtime::state_rt`] for a leaf: that function carries no inline attribute, so a
/// leaf that called it would depend on the optimizer to stay a leaf.
#[inline(always)]
fn leaf_state(rt: &Rt, key: &'static StateKey) -> Value {
    // SAFETY: every runtime a handler receives is the `rt` of a live `VmThread`.
    unsafe { crate::VmThread::from_rt_ref(rt) }.state(key)
}

/// A property load for the fast handler variant (D8): the mirrored first way, then the
/// other ways that need neither a call nor a panic branch, so the handler keeps no frame.
/// `None` leaves every other way, and every miss, to the generic variant
/// ([`get_prop_hit`]), which counts a miss only after trying all ways.
#[inline(always)]
pub(super) fn get_prop_leaf(rt: &Rt, site: &AttrCache, object: Value) -> Option<Value> {
    let version = site.type_version;
    if version != 0 {
        let current = rt.type_of(object).version.get();
        let index = if current == version { site.index } else { inline_way(site, current)? };
        // SAFETY: the version is one an inline-values plan recorded: an Instance.
        return unsafe { instance::inline_value_unchecked(object, index) };
    }
    if site.state.counter != SPECIALISED { return None; }
    if site.aux_version != 0 && let Some(value) = load_shortcut(site, object) { return Some(value); }
    let cache = active_attr_cache(site)?;
    if cache.len() != 0 && let Some(map) = Gc::<Dict>::exact(object)
        && let layout @ 1.. = dict::plain_layout(map)
    {
        // An untrained layout and a certified absence go to the generic variant, which
        // fills the prediction once without spending a site miss.
        return dict::plain_entry(map, cache.predicted(layout)??, site.name);
    }
    if site.aux_version != 0 { return None; } // The mirrored first way already missed.
    match *first_plan(site)? {
        Plan::ArrayLength => Value::int(list::len(Gc::<List>::exact(object)?) as i64),
        Plan::StringLength => {
            let text = Gc::<Str>::exact(object)?;
            // Without astral code points the UTF-16 length is the code point count.
            string::ucs4_units(&text).is_none().then(|| Value::int(string::len(text) as i64))?
        }
        Plan::AbsentDict { receiver, prototype, .. } => {
            let map = Gc::<Dict>::exact(object)?;
            let proto = Gc::<Dict>::exact(leaf_state(rt, &JS_OBJECT_PROTO_KEY))?;
            (receiver.matches(map) && prototype.matches(proto)
                && object != leaf_state(rt, &js_runtime::JS_BUILTINS_KEY))
                .then_some(Value::UNDEFINED)
        }
        Plan::AbsentShared { layout, prototype } => absent_shared(rt, object, layout, prototype),
        Plan::ClassStatic { version, member: js_runtime::ClassStatic::Value(value) } => {
            (Gc::<Type>::downcast(object)?.version.get() == version).then_some(value)
        }
        Plan::ClassPrototype { version, prototype } => {
            (Gc::<Type>::downcast(object)?.version.get() == version).then_some(prototype)
        }
        Plan::DictData { index, name, proof } => dict_data_value(rt, object, index, name, proof),
        // The only native getter a site caches: an exact `Map` or `Set`'s `size`, a count.
        Plan::NativeGetter { version, .. } => {
            if rt.type_of(object).version.get() != version
                || js_runtime::native_expando_storage(rt, object).is_some()
            {
                return None;
            }
            js_runtime::collection_size(rt, object)
        }
        Plan::Dict { guard, index, proto_type } => {
            let map = dict_plan(object, guard, proto_type)?;
            // SAFETY: this guard pins the live entry for the site's immutable name: a
            // keys version its slot, a shape its inline offset.
            Some(unsafe {
                match guard {
                    DictGuard::Keys(_) => dict::value_slot(map, index).read(),
                    DictGuard::Shape(_) | DictGuard::StringSlots(_) => dict::inline_value_at(map, index),
                }
            })
        }
        _ => None,
    }
}

/// A method load for the fast handler variant: the mirrored type method while nothing
/// shadows it, else the first way, even on a polymorphic site. Other ways are checked by the
/// generic handler, without counting a false miss. Unlike the load and store variants this
/// one is not a leaf: prototype and native-receiver ways call out, and they stay here so
/// that the handler can stage the call that follows (dispatch.md).
#[inline(always)]
pub(super) fn load_method_mono(rt: &Rt, site: &AttrCache, object: Value) -> Option<(Value, Value)> {
    let version = site.type_version;
    if version != 0 {
        let current = rt.type_of(object).version.get();
        let way = if current == version {
            Some((site.cached, site.index))
        } else {
            class_way(site, current, |plan| match *plan {
                Plan::Method { version, function, shadow, .. } => {
                    Some((version, (function, shadow_field(shadow))))
                }
                Plan::AsyncGeneratorMethod { version, function, .. } => {
                    Some((version, (function, ASYNC_GENERATOR_SHADOW)))
                }
                _ => None,
            })
        };
        if let Some((function, field)) = way && unshadowed(rt, object, field) {
            return Some((function, object));
        }
    }
    let guard = site.aux_version;
    if guard != 0 {
        // The mirrored first way; the generic variant tries the others.
        if site.state.counter != SPECIALISED {
            return None;
        }
        let callable = if site.type_addr != 0 {
            holder_method(rt, site, object, guard)?
        } else {
            load_shortcut(site, object)?
        };
        return staged_method(rt, callable, object);
    }
    method_value(rt, first_plan(site)?, object, true)
}

/// A property store for the fast handler variant (D8): the mirrored first way when the
/// barrier would do nothing. `false` leaves every other way to the generic variant
/// ([`set_prop_hit`]); nothing is stored then.
#[inline(always)]
pub(super) fn set_prop_leaf(rt: &Rt, site: &AttrCache, object: Value, value: Value) -> bool {
    let version = site.type_version;
    if version != 0 {
        let current = rt.type_of(object).version.get();
        let index = if current == version {
            site.index
        } else {
            let Some(index) = inline_way(site, current) else { return false };
            index
        };
        if let Some(owner) = objects::object_of(object) && watched_store(owner, value) {
            return false;
        }
        // SAFETY: the version is one an inline-values plan recorded (an Instance), and the
        // barrier would do nothing.
        return unsafe { instance::set_inline_value_unwatched(object, index, value) };
    }
    let guard = site.aux_version;
    if guard != 0 {
        if site.state.counter != SPECIALISED {
            return false;
        }
        let Some(map) = Gc::<Dict>::exact(object) else { return false };
        // SAFETY: the site's string layout fixes the live entry of this mutable exact dict.
        return guard == u32::from(map.shape.strings())
            && unsafe { indexed_store(rt, map, site.index, value, true) };
    }
    match first_plan(site) {
        Some(&Plan::PlainEntry { index, name }) => Gc::<Dict>::exact(object).is_some_and(|map| {
            dict::plain_entry(map, index, name).is_some()
                // SAFETY: certified data-only string property at this live index.
                && unsafe { indexed_store(rt, map, index, value, true) }
        }),
        Some(&Plan::Dict { guard, index, proto_type }) => dict_plan(object, guard, proto_type)
            // SAFETY: the plan guard pins the live entry on this mutable dict.
            .is_some_and(|map| unsafe { indexed_store(rt, map, index, value, true) }),
        _ => false,
    }
}

/// Whether the site's live cache holds more than one plan: a side trace starting at the read
/// calls the cache instead of recording one receiver's layout (`jit::record::js`).
#[inline]
pub fn get_prop_polymorphic(site: &AttrCache) -> bool {
    active_attr_cache(site).is_some_and(|cache| cache.plans().len() > 1)
}

/// Reads a live property through a guarded site action; `None` leaves all effects to the caller.
#[inline(always)]
pub fn get_prop_hit(rt: &Rt, site: &AttrCache, object: Value) -> Option<Value> {
    if site.aux_version != 0 && site.state.counter == SPECIALISED
        && let Some(value) = load_shortcut(site, object)
    {
        return Some(value);
    }
    active(site.state, site.js)?;
    let cache = site.js;
    // The code owns this buffer under the interpreter lock. Release shared
    // borrows before updating the hint; learning runs neither JS nor GC.
    if let Some(map) = Gc::<Dict>::exact(object)
        && unsafe { (*cache).plans() }.iter().any(|p| matches!(p, Plan::PlainEntry { .. } | Plan::AbsentDict { plain_name: Some(_), .. }))
        && dict::learn_plain_table(rt, map) && let layout @ 1.. = dict::plain_layout(map)
    {
        let index = if let Some(index) = unsafe { (*cache).predicted(layout) } {
            index
        } else {
            let index = exact_entry(rt, map, site.name);
            unsafe { (*cache).predict(layout, index) };
            index
        };
        return unsafe { (*cache).predicted_value(rt, map, index) };
    }
    for plan in unsafe { (*cache).plans() } {
        if let Plan::PlainEntry { index, name } = *plan {
            if let Some(map) = Gc::<Dict>::exact(object) && dict::learn_plain_table(rt, map) {
                if let Some(value) = dict::plain_entry(map, index, name) { return Some(value); }
                // Different insertion order: use the current table rather than spending
                // the site's miss budget on irrelevant differences in key order.
                if let Some(value) = dict::lookup_fast(rt, map, name)? { return Some(value); }
            }
            continue;
        }
        if matches!(plan, Plan::AbsentDict { plain_name: Some(_), .. })
            && let Some(map) = Gc::<Dict>::exact(object) && !map.shape.plain_table()
        {
            dict::learn_plain_table(rt, map);
        }
        if let Some(value) = prop_value(rt, plan, object, false) {
            return Some(value);
        }
    }
    None
}

/// The version-pinned JS property and its current exact-arity getter. Reinitializing a
/// Python `property` can replace its function without changing the receiver class version.
#[inline]
pub fn getter_hit(rt: &Rt, site: &AttrCache, object: Value) -> Option<(Value, Gc<Function>)> {
    let current = rt.type_of(object).version.get();
    for &plan in active_attr_cache(site)?.plans() {
        if let Plan::Getter { version, descriptor } = plan && current == version {
            return Some((descriptor, js_runtime::getter_function(descriptor)?));
        }
    }
    None
}

/// The JS getter a [`Plan::DictGetter`] or [`Plan::ProtoGetter`] way finds for a read of
/// `object` that the interpreter runs as a frame above the read
/// (`js_runtime::frame_getter`), with `object` as its `this`.
pub(super) fn dict_getter_hit(rt: &Rt, site: &AttrCache, object: Value) -> Option<Gc<Function>> {
    for &plan in active_attr_cache(site)?.plans() {
        let getter = match plan {
            Plan::DictGetter { index, name, proof } => dict_getter(rt, object, index, name, proof),
            Plan::ProtoGetter { index, name, proof } => proto_getter(rt, object, index, name, proof),
            _ => None,
        };
        if let Some(getter) = getter {
            return js_runtime::frame_getter(getter);
        }
    }
    None
}

/// The getter (`undefined` without one) of a constructor's version-matched own accessor,
/// for the interpreter. Calling it is not a leaf operation.
pub(super) fn class_getter_hit(site: &AttrCache, object: Value) -> Option<Value> {
    let current = Gc::<Type>::downcast(object)?.version.get();
    for &plan in active_attr_cache(site)?.plans() {
        if let Plan::ClassGetter { version, accessor } = plan && current == version {
            return Some(js_runtime::accessor_getter(accessor));
        }
    }
    None
}

/// A version-matched getter for the interpreter. Calling it is not a leaf operation.
pub(super) fn native_getter_hit(rt: &Rt, site: &AttrCache, object: Value) -> Option<Value> {
    for &plan in active_attr_cache(site)?.plans() {
        if let Plan::NativeGetter { version, descriptor, .. } = plan
            && rt.type_of(object).version.get() == version
            && js_runtime::native_expando_storage(rt, object).is_none()
        {
            return Some(descriptor);
        }
    }
    None
}

/// [`load_method_hit`] for the baseline tier's helper, which runs once per load: the
/// interpreter fast variant's ways first ([`load_method_mono`]: the mirrored method or
/// holder slot, else the first way), then every way.
#[inline(always)]
pub fn load_method_tiered(rt: &Rt, site: &AttrCache, object: Value) -> Option<(Value, Value)> {
    load_method_mono(rt, site, object).or_else(|| load_method_hit(rt, site, object))
}

/// Loads an ordinary named property and stages its live receiver convention.
pub fn load_named_method(rt: &mut Rt, object: Value, name: Value) -> Option<(Value, Value)> {
    let callable = js_runtime::named_property(rt, object, name)?;
    staged_method(rt, callable, object)
}

/// Loads the current callable and its receiver through a guarded method plan.
#[inline(always)]
pub fn load_method_hit(rt: &Rt, site: &AttrCache, object: Value) -> Option<(Value, Value)> {
    for plan in active_attr_cache(site)?.plans() {
        if let Some(method) = method_value(rt, plan, object, false) {
            return Some(method);
        }
    }
    None
}

/// A guarded property store (with all required GC barriers); a miss has no effects.
#[inline(always)]
pub fn set_prop_hit(rt: &Rt, site: &AttrCache, object: Value, value: Value) -> bool {
    let Some(cache) = active_attr_cache(site) else { return false };
    for plan in cache.plans() {
        if let Plan::PlainEntry { name, index } = *plan {
            if let Some(map) = Gc::<Dict>::exact(object) && dict::learn_plain_table(rt, map) {
                let index = if dict::plain_entry(map, index, name).is_some() {
                    Some(index)
                } else {
                    exact_entry(rt, map, name)
                };
                if let Some(index) = index {
                    // SAFETY: a current own data entry on a mutable exact dict.
                    return unsafe { indexed_store(rt, map, index, value, false) };
                }
            }
            continue;
        }
        if store_prop(rt, plan, object, value) {
            return true;
        }
    }
    false
}

#[inline(always)]
fn store_prop(rt: &Rt, plan: &Plan, object: Value, value: Value) -> bool {
    match *plan {
        Plan::NativePlain { version, index, name } => native_plain_entry(rt, object, version, index, name, false)
            // SAFETY: a matching plain-table certificate excludes string descriptors.
            .is_some_and(|(map, index, _)| unsafe { indexed_store(rt, map, index, value, false) }),
        Plan::NativeEntry { version, keys, index, name: Some(_) } => native_map(rt, object, version, keys)
            // SAFETY: the unique keys version pins this site's writable own entry.
            .is_some_and(|map| unsafe { indexed_store(rt, map, index, value, false) }),
        Plan::AddDict { template, prototype } => {
            let Some(map) = Gc::<Dict>::exact(object) else { return false };
            let Some(proto) = Gc::<Dict>::exact(js_runtime::state_rt(rt, &JS_OBJECT_PROTO_KEY)) else { return false };
            if !prototype.matches(proto) || object == js_runtime::state_rt(rt, &js_runtime::JS_BUILTINS_KEY) {
                return false;
            }
            let template = Gc::downcast(template).expect("sealed add-property template");
            dict::apply_transition(rt, map, template, value)
        }
        Plan::PlainEntry { index, name } => Gc::<Dict>::exact(object).is_some_and(|map| {
            dict::plain_entry(map, index, name).is_some() &&
                // SAFETY: certified data-only string property at this live index.
                unsafe { indexed_store(rt, map, index, value, false) }
        }),
        Plan::Dict { guard, index, proto_type } => dict_plan(object, guard, proto_type)
            // SAFETY: the plan guard pins the live entry on this mutable dict.
            .is_some_and(|map| unsafe { indexed_store(rt, map, index, value, false) }),
        Plan::Namespace { version, keys, index, name, .. } => namespace_entry(rt, object, version, keys, index, name)
            // SAFETY: a live entry of this mutable, unwatched map; no intervening calls.
            .is_some_and(|(map, index)| unsafe { indexed_store(rt, map, index, value, false) }),
        Plan::Inline { version, index, .. } if rt.type_of(object).version.get() == version => {
            // SAFETY: type version pins the Instance storage family and shared-key index.
            unsafe { instance::set_inline_value_unchecked(rt, object, index, value) }
        }
        _ => false,
    }
}

#[inline(always)]
fn array_index(key: Value) -> Option<usize> {
    key.is_int().then(|| usize::try_from(key.as_int()).ok()).flatten()
}

/// `text[index]` without allocating: the shared one-character string at a code unit of a
/// string without astral code points (whose UTF-16 offsets are its code point indices).
/// `None` for a wider character, an index past the end and any other operand.
#[inline(always)]
fn string_char(rt: &Rt, object: Value, key: Value) -> Option<Value> {
    let text = Gc::<Str>::exact(object)?;
    if string::ucs4_units(&text).is_some() {
        return None;
    }
    string::char_at(rt, text, array_index(key)?)
}

/// `key in object` for an exact dict with no property metadata (so no accessor and the
/// default `[[Prototype]]`, `Object.prototype`) and a string key, without running
/// anything. An own key is found by identity first ([`dict::get_identical`]); otherwise
/// the key is looked up in the dict and then in `Object.prototype`, whose `[[Prototype]]` is
/// `null` (out of line in the `leaf` form: the lookups call nothing that allocates or runs
/// code). `None` leaves the operator to `has_property`.
#[inline(always)]
pub(super) fn has_property(rt: &Rt, key: Value, object: Value, leaf: bool) -> Option<bool> {
    // An array's own element: a present index of an exact list (the generic walk answers
    // holes and indices past the end, which a prototype may hold).
    if let Some(items) = Gc::<List>::exact(object) {
        let index = usize::try_from(key.is_int().then(|| key.as_int())?).ok()?;
        return (index < list::len(items) && (!list::has_holes(items) || list::has_own_index(items, index)))
            .then_some(true);
    }
    let map = Gc::<Dict>::exact(object)?;
    if !key.is_str() || dict::metadata(map).is_some() {
        return None;
    }
    if dict::get_identical(map, key, 0).is_some() {
        return Some(true);
    }
    // The global object can also have names not loaded yet (`lazy_globals::pending`).
    if object == js_runtime::state_rt(rt, &js_runtime::JS_BUILTINS_KEY) {
        return None;
    }
    if leaf { has_property_leaf(rt, map, key) } else { has_property_lookup(rt, map, key) }
}

/// [`has_property_lookup`] for a fast variant, out of line.
#[inline(never)]
fn has_property_leaf(rt: &Rt, map: Gc<Dict>, key: Value) -> Option<bool> {
    has_property_lookup(rt, map, key)
}

/// The lookups of [`has_property`] after its identity probe missed: the own string key
/// (a literal's key filter proves most absent keys without probing), then
/// `Object.prototype`'s, whose answer the interpreter's name cache keeps under its keys
/// version ([`super::access::cached_name`]).
#[inline(always)]
fn has_property_lookup(rt: &Rt, map: Gc<Dict>, key: Value) -> Option<bool> {
    let text = Gc::<Str>::exact(key)?;
    if !dict::shape_excludes(map, text) && dict::find_fast(rt, map, key)?.is_some() {
        return Some(true);
    }
    let proto = Gc::<Dict>::exact(js_runtime::state_rt(rt, &JS_OBJECT_PROTO_KEY))?;
    // SAFETY: every runtime handed to the JS operators is the `rt` of a live `VmThread`.
    if let Some(index) = super::access::cached_name(unsafe { crate::VmThread::from_rt_ref(rt) }, proto, key) {
        return Some(index != super::access::ABSENT);
    }
    let found = dict::find_fast(rt, proto, key)?;
    super::access::remember_name(rt, proto, key, found);
    Some(found.is_some())
}

/// `key in object` for the baseline tier's `in` leaf, once its inline identity scan of a
/// literal's keys missed: [`has_property`]'s generic form, where a literal's key filter
/// ([`dict::shape_excludes`]) proves an own key absent without a probe. `None` leaves the
/// operator to the generic step.
pub fn has_property_hit(rt: &Rt, key: Value, object: Value) -> Option<bool> {
    let map = Gc::<Dict>::exact(object)?;
    let text = Gc::<Str>::exact(key)?;
    // The global object can also have names not loaded yet (`lazy_globals::pending`).
    if dict::metadata(map).is_some() || object == js_runtime::state_rt(rt, &js_runtime::JS_BUILTINS_KEY) {
        return None;
    }
    if !dict::shape_excludes(map, text) && dict::find_fast(rt, map, key)?.is_some() {
        return Some(true);
    }
    let proto = Gc::<Dict>::exact(js_runtime::state_rt(rt, &JS_OBJECT_PROTO_KEY))?;
    Some(dict::find_fast(rt, proto, key)?.is_some())
}

/// Arrays with a hole may inherit a value from a prototype rather than the raw list slot.
#[inline(always)]
pub(super) fn array_load(list: Gc<List>, index: usize) -> Option<Value> {
    if list::has_holes(list) && !list::has_own_index(list, index) {
        return None;
    }
    list::item_at(list, index)
}

#[inline(always)]
fn native_map(rt: &Rt, object: Value, version: u32, keys: u32) -> Option<Gc<Dict>> {
    if rt.type_of(object).version.get() != version { return None; }
    let map = js_runtime::native_expando_storage(rt, object)?;
    (map.keys_version.get() == keys).then_some(map)
}

/// Training accepted only a primitive symbol or an exact string. No dynamic key
/// lives in the plan: the live map keeps its candidate rooted.
#[inline(always)]
fn native_key_matches(map: Gc<Dict>, index: u32, key: Value, leaf: bool) -> bool {
    // SAFETY: native_map matched the unique keys version for index.
    let candidate = unsafe { dict::key_at(map, index) };
    candidate == key || guarded_elem_key(map, index, key, leaf)
}

#[inline(always)]
fn symbol_matches(object: Value, key: Value, version: u32, index: u32) -> bool {
    Gc::<Instance>::downcast(object).is_some_and(|o| o.ty().version.get() == version)
        && instance::inline_value(object, index) == Some(key)
}

/// A computed native-property plan can see a different Map on every iteration.
/// Its unique keys version is the cheapest proof. A different dictionary may
/// reuse the predicted position only after validating its own layout and key;
/// no receiver or dynamically learned positive key is retained.
#[inline(always)]
fn native_element(
    rt: &Rt, object: Value, key: Value, version: u32, keys: u32, index: u32, leaf: bool,
) -> Option<(Gc<Dict>, Value)> {
    if rt.type_of(object).version.get() != version { return None; }
    let map = js_runtime::native_expando_storage(rt, object)?;
    if map.keys_version.get() == keys {
        if !native_key_matches(map, index, key, leaf) { return None; }
        // SAFETY: matching version pins this live, writable data entry.
        return Some((map, unsafe { dict::value_at(map, index) }));
    }
    if !(map.shape.plain_table() || (!leaf && dict::learn_plain_table(rt, map)))
        || dict::metadata(map).is_some() || !js_runtime::native_expando_cacheable_key(rt, object, key)
    {
        return None;
    }
    if key.is_str() {
        return dict::plain_entry(map, index, key).map(|value| (map, value));
    }
    let mut cursor = index as usize;
    let (candidate, value) = dict::next_item(map, &mut cursor)?;
    (cursor == index as usize + 1 && candidate == key).then_some((map, value))
}

/// Reads an existing array element or a guarded dictionary entry; a miss runs canonical JS.
#[inline(always)]
pub fn get_elem_hit(rt: &Rt, site: &ItemCache, object: Value, key: Value) -> Option<Value> {
    get_elem(rt, site, object, key, false)
}

#[inline(always)]
pub(super) fn get_elem(rt: &Rt, site: &ItemCache, object: Value, key: Value, leaf: bool) -> Option<Value> {
    if site.aux == ELEM_ARRAY && site.state.counter == SPECIALISED {
        return array_load(Gc::<List>::exact(object)?, array_index(key)?);
    }
    if site.aux == ELEM_TYPED && site.state.counter == SPECIALISED {
        if let Some(&Plan::TypedIndex(hint)) = first_item_plan(site)
            && let Some(value) = typed_array::hinted_get(object, key, hint.operations, hint.kind)
        {
            return Some(value);
        }
        return typed_array::indexed_get(&object, key);
    }
    if site.aux == ELEM_STRING && site.state.counter == SPECIALISED {
        return string_char(rt, object, key);
    }
    if site.aux == ELEM_DICT
        && site.state.counter == SPECIALISED
        && let Some(&Plan::Dict { guard, index, proto_type }) = first_item_plan(site)
    {
        // The fast variant only finds the key by identity: it calls nothing.
        if !leaf {
            return dict_elem(guard, index, proto_type, object, key, false);
        }
        let map = dict_plan(object, guard, proto_type)?;
        if !key.is_str() {
            return None;
        }
        return dict::get_identical(map, key, index);
    }
    // The shortcuts above stay call-free; a fast variant scans the PIC out of line, so that
    // the calls some ways make give those paths alone a frame.
    if leaf { elem_ways_leaf(rt, site, object, key) } else { elem_ways(rt, site, object, key, false) }
}

/// [`elem_ways`] for a fast variant, out of line.
#[inline(never)]
fn elem_ways_leaf(rt: &Rt, site: &ItemCache, object: Value, key: Value) -> Option<Value> {
    elem_ways(rt, site, object, key, true)
}

/// The value of the first of an active item site's ways that serves `object[key]`.
#[inline(always)]
fn elem_ways(rt: &Rt, site: &ItemCache, object: Value, key: Value, leaf: bool) -> Option<Value> {
    // SAFETY: only a live site buffer can be published as active, rooted by the running code.
    let cache = unsafe { &*active(site.state, site.js)? };
    cache.plans().iter().find_map(|&plan| match plan {
        Plan::ArrayIndex => array_load(Gc::<List>::exact(object)?, array_index(key)?),
        Plan::TypedIndex(_) => typed_array::indexed_get(&object, key),
        Plan::StringIndex => string_char(rt, object, key),
        Plan::NativeEntry { version, keys, index, name: None } => {
            native_element(rt, object, key, version, keys, index, leaf).map(|(_, value)| value)
        }
        Plan::NativeSymbolMiss { version, own, root, key: expected } if key == expected
            && rt.type_of(object).version.get() == version =>
        {
            match js_runtime::native_expando_storage(rt, object) {
                None if own == 0 => {}
                Some(map) if own != 0 && map.keys_version.get() == own => {}
                // Most private-symbol probes initialize an empty object on the
                // first miss. Accept its first live entry immediately after the
                // insertion, without waiting for quickening's miss countdown.
                Some(map) if own == 0 && dict::metadata(map).is_none()
                    && (map.shape.plain_table() || (!leaf && dict::learn_plain_table(rt, map))) =>
                {
                    return dict::next_item(map, &mut 0).and_then(|(stored, value)| (stored == key).then_some(value));
                }
                _ => return None,
            }
            root.matches(Gc::<Dict>::exact(js_runtime::state_rt(rt, &JS_OBJECT_PROTO_KEY))?)
                .then_some(Value::UNDEFINED)
        }
        Plan::Symbol { version, index } if symbol_matches(object, key, version, index) => {
            instance::inline_value(object, index + 1)
        }
        Plan::DictSymbol { key: expected, root } if key == expected => {
            match js_runtime::plain_symbol_own(rt, object, key, !leaf)? {
                Some(value) => Some(value),
                None => root.matches(Gc::<Dict>::exact(js_runtime::state_rt(rt, &JS_OBJECT_PROTO_KEY))?)
                    .then_some(Value::UNDEFINED),
            }
        }
        Plan::Dict { guard, index, proto_type } => dict_elem(guard, index, proto_type, object, key, leaf),
        Plan::AbsentElement { root } => {
            let map = Gc::<Dict>::exact(object)?;
            if !key.is_str() || !plain_elements(map) {
                return None;
            }
            let found = if leaf { dict::probe_first_str(rt, map, key) } else { dict::lookup_fast(rt, map, key) }?;
            found.or_else(|| root_misses(rt, map, key, root, leaf).then_some(Value::UNDEFINED))
        }
        _ => None,
    })
}

/// The first way of an active item site, without a slice.
#[inline(always)]
fn first_item_plan(site: &ItemCache) -> Option<&Plan> {
    // SAFETY: only a live site buffer can be published as active, rooted by the running code.
    let cache = unsafe { &*active(site.state, site.js)? };
    (cache.len() != 0).then_some(&cache.plans[0])
}

/// A [`Plan::Dict`] element load: the entry of a computed key on a dict its guard matches.
/// The `leaf` form calls nothing: a name it finds neither by identity nor at the trained
/// entry is left to the generic variant's string lookup.
#[inline(always)]
fn dict_elem(guard: DictGuard, index: u32, proto_type: usize, object: Value, key: Value, leaf: bool) -> Option<Value> {
    let map = dict_plan(object, guard, proto_type)?;
    // On a literal's complete string projection or a certified plain table every string
    // key is a data property: a different name at a computed site is a lookup, not a miss
    // that should disable the site.
    let named = map.shape.strings() != 0 || map.shape.plain_table();
    // A computed site sees several names of one object (`o[keys[i]]`): find an interned
    // one by identity before comparing strings, which the leaf form leaves to the generic
    // variant.
    if named && key.is_str() {
        if let Some(value) = dict::get_identical(map, key, index) {
            return Some(value);
        }
        if leaf {
            return None;
        }
    }
    // SAFETY: the guard pins the entry and the current key compares equal to its key.
    if guarded_elem_key(map, index, key, leaf) {
        return Some(unsafe { guard.value_at(map, index) });
    }
    (named && !leaf).then(|| dict::get_str(map, Gc::<Str>::exact(key)?)).flatten()
}

/// A guarded element store (with all required GC barriers); a miss has no effects.
#[inline(always)]
pub fn set_elem_hit(rt: &Rt, site: &ItemCache, object: Value, key: Value, value: Value) -> bool {
    set_elem(rt, site, object, key, value, false)
}

#[inline(always)]
pub(crate) fn set_elem(rt: &Rt, site: &ItemCache, object: Value, key: Value, value: Value, leaf: bool) -> bool {
    if site.state.counter == SPECIALISED {
        // A store's [`set_element_shortcut`]: the only way an array index, or a dict entry
        // whose guarded table also serves the site's other interned names.
        if site.aux == ELEM_ARRAY {
            return list_store(rt, object, key, value, leaf);
        }
        if site.aux == ELEM_TYPED {
            if let Some(&Plan::TypedIndex(hint)) = first_item_plan(site)
                && typed_array::hinted_set(object, key, value, hint.operations, hint.kind)
            {
                return true;
            }
            return typed_array::indexed_set(&object, key, value);
        }
        if site.aux == ELEM_DICT
            && key.is_str()
            && let Some(&Plan::Dict { guard, index, proto_type }) = first_item_plan(site)
            && let Some(map) = dict_plan(object, guard, proto_type)
            && let Some(found) = dict::identical_index(map, key, index)
        {
            // SAFETY: the plan's shape guard pins the table: every entry of it is a writable
            // data property, as the trained one is, and `found` holds this very key.
            return unsafe { indexed_store(rt, map, found, value, leaf) };
        }
    }
    if leaf { set_elem_ways_leaf(rt, site, object, key, value) } else { set_elem_ways(rt, site, object, key, value, false) }
}

/// [`set_elem_ways`] for a fast variant, out of line.
#[inline(never)]
fn set_elem_ways_leaf(rt: &Rt, site: &ItemCache, object: Value, key: Value, value: Value) -> bool {
    set_elem_ways(rt, site, object, key, value, true)
}

/// Stores through the first of an active item site's ways that serves `object[key] = value`.
#[inline(always)]
fn set_elem_ways(rt: &Rt, site: &ItemCache, object: Value, key: Value, value: Value, leaf: bool) -> bool {
    let Some(cache) = active(site.state, site.js) else { return false };
    // SAFETY: the active site still belongs to its live code.
    unsafe { &*cache }.plans().iter().any(|&plan| match plan {
        Plan::ArrayIndex => list_store(rt, object, key, value, leaf),
        Plan::TypedIndex(_) => typed_array::indexed_set(&object, key, value),
        Plan::NativeEntry { version, keys, index, name: None } => native_element(rt, object, key, version, keys, index, leaf)
            // SAFETY: a version or certificate plus live key check proves the writable own entry.
            .is_some_and(|(map, _)| unsafe { indexed_store(rt, map, index, value, leaf) }),
        Plan::Symbol { version, index } if symbol_matches(object, key, version, index) => {
            // The matching live key guarantees the next slot is its initialized value.
            if leaf && objects::object_of(object).is_some_and(|owner| watched_store(owner, value)) {
                return false;
            }
            instance::set_inline_value(rt, object, index + 1, value)
        }
        Plan::AddSymbol { version, used, index, key: expected } if key == expected
            && Gc::<Instance>::downcast(object).is_some_and(|o| o.ty().version.get() == version) =>
        {
            if leaf && objects::object_of(object).is_some_and(|owner| watched_store(owner, value)) {
                return false;
            }
            attrs::append_inline_symbol(rt, object, used, index, key, value)
        }
        Plan::Dict { guard, index, proto_type } => dict_plan(object, guard, proto_type).is_some_and(|map| {
            // SAFETY: the plan guard pins the live entry on this mutable dict.
            guarded_elem_key(map, index, key, leaf) && unsafe { indexed_store(rt, map, index, value, leaf) }
        }),
        _ => false,
    })
}

#[inline(always)]
pub(crate) fn list_store(rt: &Rt, object: Value, key: Value, value: Value, leaf: bool) -> bool {
    let Some(list) = Gc::<List>::exact(object) else { return false };
    if list::is_js_locked(list) {
        return false;
    }
    let Some(index) = array_index(key) else { return false };
    if index >= list::len(list) {
        return false;
    }
    if leaf {
        if watched_store(list.header_ptr(), value) || list::has_holes(list) {
            return false;
        }
        // SAFETY: index was bounds checked and no barrier work can be required.
        unsafe { list::set_item_unwatched(list, index, value) };
    } else {
        // SAFETY: index was bounds checked, with no re-entry since.
        unsafe { list::set_item_unchecked(rt, list, index, value) };
    }
    true
}

/// A site's number of available guard ways, for adaptive disassembly.
pub(crate) fn ways(storage: *const JsCache) -> usize {
    // SAFETY: called with a site field from the live code being listed.
    unsafe { storage.as_ref() }.map_or(0, JsCache::len)
}


#[cfg(test)]
mod tests {
    use super::*;
    use js_runtime::napi_api::{call, construct, delete, get, set};
    use objects::{BuiltinType, MethodDef, NativeFn, intern, tuple, typeops};

    static GETTER: MethodDef =
        MethodDef::method("get cache_test", NativeFn::NoArgs(|_, _| Ok(Value::TRUE)));

    #[test]
    fn class_wrapper_cache_invalidates_on_static_store_and_delete() {
        let mut interpreter = crate::Interpreter::new(crate::VmConfig {
            native_stack_bytes: 1 << 20,
            ..crate::VmConfig::default()
        }).unwrap();
        let vm = interpreter.main_context_mut();
        js_runtime::install_language(vm).unwrap();
        let rt = &mut vm.rt;
        abi::rooted(rt, 8, |rt, roots| {
            let key = intern::intern_static(rt, "method").unwrap();
            roots.set(0, key);
            let text = Gc::<Str>::exact(key).unwrap();
            let ns = dict::new(rt).unwrap();
            roots.set(1, ns);
            let removed = intern::intern_static(rt, "removed").unwrap();
            roots.set(5, removed);
            let statics = dict::new(rt).unwrap();
            roots.set(6, statics);
            let wrapper_ty = rt.ty(BuiltinType::StaticMethod);
            let wrapper = instance::new(rt, wrapper_ty).unwrap();
            roots.set(2, wrapper);
            let original = descr::new_native_function(rt, &GETTER, Value::NONE).unwrap();
            instance::set_field(rt, wrapper, descr::WRAPPED_CALLABLE_FIELD, original);
            dict::setitem(rt, Gc::exact(statics).unwrap(), key, wrapper).unwrap();
            dict::setitem(rt, Gc::exact(statics).unwrap(), removed, wrapper).unwrap();
            let bases = tuple::from_slice(rt, &[]).unwrap();
            roots.set(3, bases);
            let meta = rt.ty(BuiltinType::Type);
            let class = typeops::new_class(rt, meta, text, Gc::downcast(bases).unwrap(),
                Gc::exact(ns).unwrap(), &[], Value::NONE).unwrap();
            roots.set(4, class);
            let ty = Gc::<Type>::downcast(class).unwrap();
            assert_eq!(js_runtime::class_static(rt, class, text), None);
            js_runtime::mark_class(rt, ty, statics).unwrap();
            assert!(ty.js_prototype.get().is_obj());
            assert_eq!(js_runtime::class_static(rt, class, text), Some(js_runtime::ClassStatic::Wrapper(wrapper)));
            let plan = probe_attr(rt, Op::JS_LOAD_METHOD, class, key).unwrap();
            assert_eq!(method_value(rt, &plan, class, false), Some((original, Value::NO_SELF)));

            let version = ty.version.get();
            let replacement = descr::new_native_function(rt, &GETTER, Value::NONE).unwrap();
            roots.set(7, replacement);
            set(rt, class, key, replacement).unwrap();
            assert_ne!(ty.version.get(), version);
            assert_eq!(method_value(rt, &plan, class, false), None);
            let new_plan = probe_attr(rt, Op::JS_LOAD_METHOD, class, key).unwrap();
            assert_eq!(method_value(rt, &new_plan, class, false), Some((replacement, Value::NO_SELF)));
            assert_eq!(get(rt, class, key).unwrap(), replacement);

            let version = ty.version.get();
            let plan = probe_attr(rt, Op::JS_LOAD_METHOD, class, removed).unwrap();
            assert_eq!(method_value(rt, &plan, class, false), Some((original, Value::NO_SELF)));
            assert!(delete(rt, class, removed).unwrap());
            assert_ne!(ty.version.get(), version);
            assert_eq!(method_value(rt, &plan, class, false), None);
            assert_eq!(probe_attr(rt, Op::JS_LOAD_METHOD, class, removed), None);
            assert_eq!(get(rt, class, removed).unwrap(), Value::UNDEFINED);
        });
    }

    #[test]
    fn absent_dict_cache_invalidates_on_prototype_changes() {
        let mut interpreter = crate::Interpreter::new(crate::VmConfig {
            native_stack_bytes: 1 << 20,
            ..crate::VmConfig::default()
        }).unwrap();
        let vm = interpreter.main_context_mut();
        js_runtime::install_language(vm).unwrap();
        let rt = &mut vm.rt;
        abi::rooted(rt, 12, |rt, roots| {
            let key = intern::intern_static(rt, "cache_test").unwrap();
            roots.set(0, key);
            let receiver = dict::new(rt).unwrap();
            roots.set(1, receiver);
            let default = js_runtime::state_rt(rt, &JS_OBJECT_PROTO_KEY);
            assert!(dict::metadata(Gc::exact(default).unwrap()).is_some());
            let template = dict::literal_template(rt, core::iter::empty()).unwrap();
            roots.set(9, template);
            let fresh = |rt: &mut Rt| dict::from_literal_template(rt, Gc::downcast(template).unwrap(), &[]).unwrap();
            let sample = fresh(rt);
            roots.set(10, sample);
            set(rt, sample, key, Value::FALSE).unwrap();
            let row = fresh(rt);
            roots.set(10, row);
            let add = probe_attr(rt, Op::JS_SET_PROP, row, key).unwrap();
            assert!(matches!(add, Plan::AddDict { .. }));
            assert!(store_prop(rt, &add, row, Value::TRUE));
            assert!(!store_prop(rt, &add, row, Value::FALSE));
            assert_eq!(get(rt, row, key).unwrap(), Value::TRUE);
            let late = fresh(rt);
            roots.set(11, late);
            let absent = probe_attr(rt, Op::JS_GET_PROP, receiver, key).unwrap();
            assert!(matches!(absent, Plan::AbsentDict { .. }));
            assert_eq!(prop_value(rt, &absent, receiver, false), Some(Value::UNDEFINED));

            let ctor_key = intern::intern_static(rt, "Object").unwrap();
            let builtins = js_runtime::state_rt(rt, &js_runtime::JS_BUILTINS_KEY);
            let ctor = get(rt, builtins, ctor_key).unwrap();
            roots.set(2, ctor);
            let set_proto_key = intern::intern_static(rt, "setPrototypeOf").unwrap();
            let set_proto = get(rt, ctor, set_proto_key).unwrap();
            roots.set(3, set_proto);
            let other_proto = dict::new(rt).unwrap();
            roots.set(4, other_proto);
            set(rt, other_proto, key, Value::FALSE).unwrap();

            assert!(call(rt, set_proto, ctor, &[default, other_proto]).is_err());
            rt.clear_exception();
            assert_eq!(prop_value(rt, &absent, receiver, false), Some(Value::UNDEFINED));
            call(rt, set_proto, ctor, &[receiver, other_proto]).unwrap();
            assert_eq!(prop_value(rt, &absent, receiver, false), None);
            assert_eq!(get(rt, receiver, key).unwrap(), Value::FALSE);

            let receiver = dict::new(rt).unwrap();
            roots.set(5, receiver);
            let absent = probe_attr(rt, Op::JS_GET_PROP, receiver, key).unwrap();
            assert!(matches!(absent, Plan::AbsentDict { .. }));
            assert_eq!(prop_value(rt, &absent, receiver, false), Some(Value::UNDEFINED));
            let descriptor = dict::new(rt).unwrap();
            roots.set(6, descriptor);
            let getter = descr::new_native_function(rt, &GETTER, Value::NONE).unwrap();
            roots.set(7, getter);
            let get_key = intern::intern_static(rt, "get").unwrap();
            set(rt, descriptor, get_key, getter).unwrap();
            let define_key = intern::intern_static(rt, "defineProperty").unwrap();
            let define = get(rt, ctor, define_key).unwrap();
            roots.set(8, define);
            call(rt, define, ctor, &[default, key, descriptor]).unwrap();
            assert!(!store_prop(rt, &add, late, Value::FALSE));
            assert_eq!(prop_value(rt, &absent, receiver, false), None);
            assert_eq!(get(rt, receiver, key).unwrap(), Value::TRUE);
        });
    }

    #[test]
    fn builtin_static_plans_cover_data_wrappers_and_class_receivers() {
        let mut interpreter = crate::Interpreter::new(crate::VmConfig {
            native_stack_bytes: 1 << 20,
            ..crate::VmConfig::default()
        }).unwrap();
        let vm = interpreter.main_context_mut();
        js_runtime::install_language(vm).unwrap();
        let rt = &mut vm.rt;
        let builtins = js_runtime::state_rt(rt, &js_runtime::JS_BUILTINS_KEY);
        for (ctor, member, takes_this) in [
            ("Number", "parseFloat", false),
            ("Number", "MAX_VALUE", false),
            ("String", "fromCharCode", false),
            ("Array", "from", true),
        ] {
            let name = intern::intern_static(rt, ctor).unwrap();
            let class = get(rt, builtins, name).unwrap();
            let key = intern::intern_static(rt, member).unwrap();
            let expected = get(rt, class, key).unwrap();
            let load = probe_attr(rt, Op::JS_GET_PROP, class, key).unwrap();
            assert_eq!(prop_value(rt, &load, class, false), Some(expected), "{ctor}.{member}");
            let method = probe_attr(rt, Op::JS_LOAD_METHOD, class, key).unwrap();
            let this = if takes_this { class } else { Value::NO_SELF };
            assert_eq!(method_value(rt, &method, class, false), Some((expected, this)), "{ctor}.{member}");
        }
    }

    #[test]
    fn native_symbol_cache_tracks_first_insert_identity_and_integrity() {
        let mut interpreter = crate::Interpreter::new(crate::VmConfig {
            native_stack_bytes: 1 << 20,
            ..crate::VmConfig::default()
        }).unwrap();
        let vm = interpreter.main_context_mut();
        js_runtime::install_language(vm).unwrap();
        let rt = &mut vm.rt;
        abi::rooted(rt, 4, |rt, roots| {
            let ctor = js_runtime::type_rt(rt, &js_runtime::JS_MAP_TYPE).unwrap().value(rt);
            let map = construct(rt, ctor, &[]).unwrap();
            roots.set(0, map);
            let globals = js_runtime::state_rt(rt, &js_runtime::JS_BUILTINS_KEY);
            let name = intern::intern_static(rt, "Symbol").unwrap();
            let symbol = get(rt, globals, name).unwrap();
            let key = call(rt, symbol, Value::UNDEFINED, &[]).unwrap();
            roots.set(1, key);
            let other = call(rt, symbol, Value::UNDEFINED, &[]).unwrap();
            roots.set(2, other);
            let fresh = construct(rt, ctor, &[]).unwrap();
            roots.set(3, fresh);

            let mut cache = JsCache::new();
            let site = ItemCache {
                state: SiteState { counter: SPECIALISED, misses: 0, respecs: 1 },
                aux: 0, dict: None, js: &raw mut cache,
            };
            cache.insert(probe_elem(rt, map, key, true).expect("cache pristine Map symbol absence"));
            assert_eq!(get_elem_hit(rt, &site, map, key), Some(Value::UNDEFINED));
            assert_eq!(get_elem_hit(rt, &site, map, other), None);
            assert!(js_runtime::native_expando_storage(rt, map).is_none());

            set(rt, map, key, Value::FALSE).unwrap();
            assert_eq!(get_elem_hit(rt, &site, map, key), Some(Value::FALSE));
            let store = probe_elem(rt, map, key, false).unwrap();
            cache.insert(store);
            assert!(!set_elem_hit(rt, &site, map, other, Value::TRUE));
            assert!(set_elem_hit(rt, &site, map, key, Value::TRUE));
            assert_eq!(get(rt, map, key).unwrap(), Value::TRUE);

            let root = js_runtime::state_rt(rt, &JS_OBJECT_PROTO_KEY);
            set(rt, root, key, Value::FALSE).unwrap();
            assert_eq!(get_elem_hit(rt, &site, fresh, key), None);
            assert_eq!(get(rt, fresh, key).unwrap(), Value::FALSE);

            let name = intern::intern_static(rt, "Object").unwrap();
            let object = get(rt, globals, name).unwrap();
            let name = intern::intern_static(rt, "freeze").unwrap();
            let freeze = get(rt, object, name).unwrap();
            call(rt, freeze, object, &[map]).unwrap();
            assert!(!set_elem_hit(rt, &site, map, key, Value::FALSE));
            assert_eq!(get(rt, map, key).unwrap(), Value::TRUE);
        });
    }

    #[test]
    fn native_getter_plan_reads_live_collection_size() {
        let mut interpreter = crate::Interpreter::new(crate::VmConfig {
            native_stack_bytes: 1 << 20,
            ..crate::VmConfig::default()
        }).unwrap();
        let vm = interpreter.main_context_mut();
        js_runtime::install_language(vm).unwrap();
        let rt = &mut vm.rt;
        abi::rooted(rt, 2, |rt, roots| {
            let ctor = js_runtime::type_rt(rt, &js_runtime::JS_MAP_TYPE).unwrap().value(rt);
            let map = construct(rt, ctor, &[]).unwrap();
            roots.set(0, map);
            let size = intern::intern_static(rt, "size").unwrap();
            roots.set(1, size);
            let plan = probe_attr(rt, Op::JS_GET_PROP, map, size).unwrap();
            let Plan::NativeGetter { version, descriptor, .. } = plan else {
                panic!("expected native getter, got {plan:?}");
            };
            assert_eq!(rt.type_of(map).version.get(), version);
            assert_eq!(prop_value(rt, &plan, map, false), None);
            assert_eq!(descr::getset_get(rt, descriptor, map).unwrap(), Value::int(0).unwrap());
            let put_key = intern::intern_static(rt, "set").unwrap();
            let put = get(rt, map, put_key).unwrap();
            call(rt, put, map, &[Value::TRUE, Value::FALSE]).unwrap();
            assert_eq!(descr::getset_get(rt, descriptor, map).unwrap(), Value::int(1).unwrap());
        });
    }
}

/// A monomorphic JS site backed by the same versioned instance storage as a
/// Python attribute. The caller must check the live version, inline bounds or
/// method shadow, and the write barrier. No interpreter cache pointer is baked.
pub fn instance_hint(site: &AttrCache) -> Option<LoadPlan> {
    match *active_attr_cache(site)?.plans() {
        [Plan::Inline { version, index, .. }] => Some(LoadPlan::InlineValue { type_version: version, index }),
        // Any callable the type pins, a native method descriptor of `Map.prototype.get`
        // included: a hit stages it with the receiver, as `method_value` does.
        [Plan::Method { version, function, shadow, .. }] =>
            Some(LoadPlan::Method { type_version: version, function, shadow }),
        _ => None,
    }
}

/// The guards and result of a monomorphic typed-array named site ([`Plan::TypedMember`],
/// `typed_array::member_plan`), for compilers, which check every fact it states.
#[derive(Clone, Copy, Debug)]
pub struct TypedMemberHint {
    /// The receiver class's version.
    pub version: u32,
    /// The kind prototype's keys version (meaningless when `prototype` is `NONE`).
    pub keys: u32,
    /// The kind prototype dict, `NONE` when the member precedes it.
    pub prototype: Value,
    /// The kind prototype's `[[Prototype]]` (`%TypedArray%.prototype`).
    pub parent: Value,
    /// The method of a load, `NONE` for a metadata read.
    pub function: Value,
    /// The metadata a read returns, `None` for a method load.
    pub field: Option<MetadataField>,
    /// The receiver class's `__dict__` field, where its own properties live; `None` when
    /// they are the payload's expandos (`typed_array::lacks_own`).
    pub dict_field: Option<u32>,
}

/// The site's single active [`Plan::TypedMember`] way, if that is all it holds.
pub fn typed_member_hint(site: &AttrCache) -> Option<TypedMemberHint> {
    match *active_attr_cache(site)?.plans() {
        [Plan::TypedMember { version, keys, prototype, parent, function, field, dict_field, .. }] => {
            let dict_field = (dict_field != NO_DICT_FIELD).then_some(u32::from(dict_field));
            Some(TypedMemberHint { version, keys, prototype, parent, function, field, dict_field })
        }
        _ => None,
    }
}

/// Whether a warmed `.length` load's first way is an array's (`true`) or a string's.
///
/// For the baseline tier's inline length, which guards the receiver's tag and declines a
/// string whose UTF-16 length differs from its code-point count.
pub fn length_hint(site: &AttrCache) -> Option<bool> {
    match *active_attr_cache(site)?.plans().first()? {
        Plan::ArrayLength => Some(true),
        Plan::StringLength => Some(false),
        _ => None,
    }
}

/// Has this named site found the property at another physical index? Consult both the
/// PIC and the layouts it learned on misses without installing another PIC way. This
/// is recording feedback, not a layout guard; an untrained site is not polymorphic yet.
pub fn varying_plain_entry(site: &AttrCache, index: u32) -> bool {
    let Some(cache) = active_attr_cache(site) else { return false };
    cache.plans().iter().any(|plan| matches!(plan, Plan::PlainEntry { index: other, .. } if *other != index))
        || cache.named.iter().any(|&slot| {
            let other = slot as u8;
            slot != 0 && other != u8::MAX && u32::from(other) != index
        })
}

/// An immutable string layout and inline offset for a warmed named-access template.
/// The generated guard must check an exact Dict and its live string shape before use.
pub fn string_slot_hint(site: &AttrCache) -> Option<(u16, u32)> {
    match *active_attr_cache(site)?.plans().first()? {
        Plan::Dict { guard: DictGuard::Shape(shape) | DictGuard::StringSlots(shape), index, proto_type: 0 } => Some((shape, index)),
        _ => None,
    }
}

/// Whether a JS element load's only way is a string index ([`ELEM_STRING`]): the baseline
/// tier then compiles `string[index]` inline. A hint, not a guard.
pub const fn string_index_hint(site: &ItemCache) -> bool {
    site.aux == ELEM_STRING
}

/// The entry of a JS element site whose first way is an own string-keyed entry of an exact
/// dict with a literal's layout: the baseline tier then compiles an identity scan of the
/// literal's keys ([`dict::get_identical`]) starting at that entry. A hint, not a guard.
pub fn literal_elem_hint(site: &ItemCache) -> Option<u32> {
    match *first_item_plan(site)? {
        Plan::Dict { guard: DictGuard::Shape(_) | DictGuard::StringSlots(_), index, proto_type: 0 } => Some(index),
        _ => None,
    }
}

/// Layout to try at a trained typed-array site. No transient data pointer or extent is cached.
pub fn typed_index_hint(site: &ItemCache) -> Option<TypedIndex> {
    match *first_item_plan(site)? {
        Plan::TypedIndex(hint) => Some(hint),
        _ => None,
    }
}

/// A hot item template should try the exact dense-list path, never assume its bounds or
/// absence of holes. The hint is an optimization; it is not a runtime guard.
pub fn dense_array_hint(site: &ItemCache) -> bool {
    active(site.state, site.js).is_some_and(|cache| unsafe { matches!((*cache).plans().first(), Some(Plan::ArrayIndex)) })
}
