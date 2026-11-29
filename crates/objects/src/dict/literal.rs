//! Static object literals: one immutable key/index table, one value word per property.

use core::cell::{Cell, OnceCell, RefCell};
use core::mem;
use core::ptr;

use abi::Value;
use fast_hash::FastMap;

use super::{
    Dict, FrozenDict, KEYS_UNCACHEABLE, MODE_COLLISIONS, MODE_INLINE, MODE_TEMPLATE, allocate_table,
    frozen, index_width, new_with_type, reserve_strings, setitem,
};
use crate::string::{self, Str};
use crate::{BuiltinType, Exc, Gc, PyResult, Rt, Type, intern, tuple};

/// Bound the retained spelling data as well as the number of IDs. These are optimization
/// hints: a layout that doesn't fit still gets a fully functional template and dictionary.
const MAX_SHAPE_WORDS: usize = 1 << 20;
/// Largest compact static literal; wider objects retain ordinary dictionary storage.
pub use abi::MAX_INLINE_DICT_VALUES as MAX_INLINE_VALUES;
// A predicted growable empty display or JS constructor reserves words, not a hash table.
// Full literals and receivers past the limit materialize on the next structural write.
const DYNAMIC_CAPACITY: usize = 8;
// The 64-bit JIT uses one subtype field offset for both new_dynamic_with_type and
// new_with_type, including after a compact receiver materializes its keys.
#[cfg(target_pointer_width = "64")]
const _: () = assert!(Dict::INLINE_VALUES_OFFSET + DYNAMIC_CAPACITY * size_of::<Value>() == Dict::ORDINARY_SIZE);
const MAX_TRANSITIONS: usize = 512;
const GROWABLE: u8 = 1;
const INTERNED_KEYS: u8 = 2;
const JS_ORDER_CHECKED: u8 = 4;
const JS_ORDERED: u8 = 8;

/// Per-interpreter hints for computed property names across compact objects with the
/// same ordered keys. `index == u16::MAX` is a proven miss on that shape.
#[derive(Clone, Copy, Default)]
struct ShapeSlot {
    name: usize,
    epoch: u64,
    shape: u16,
    index: u16,
}

/// A store site's last added key and the template that addition led to.
type Addition = (Value, Gc<FrozenDict>);

struct NamedProjection {
    name: Box<[u32]>,
    filled: usize,
    indices: Box<[Cell<u8>]>,
}

#[derive(Default)]
pub struct ShapeIds {
    ids: FastMap<Box<[u32]>, u16>,
    words: usize,
    scratch: Vec<u32>,
    slots: OnceCell<Box<[Cell<ShapeSlot>]>>,
    pub(super) plain: RefCell<super::plain::Layouts>,
    named: RefCell<FastMap<i64, NamedProjection>>,
    /// Each destination template roots its exact interned add-key, so the address in the
    /// map key cannot be recycled. Unlike spelling IDs, these GC roots are bounded tightly.
    transitions: FastMap<(u16, usize), Gc<FrozenDict>>,
    // Per-store-site shortcut for a repeated literal suffix. Both the added name
    // and the template are permanently rooted by `transitions`; PC aliasing is
    // harmless because key identity and the full source shape are guarded.
    additions: [Cell<Option<Addition>>; 32],
    empty: Option<Gc<FrozenDict>>,
    /// Exact, immutable VM symbol type. Its keys compare by identity, never to a
    /// string. Keeping this here lets Python and foreign raw dict stores share the
    /// same insertion policy without teaching the object crate the VM's JS payload.
    pub(super) symbol_type: Option<Gc<Type>>,
}

impl ShapeIds {
    pub(crate) fn report(&self, roots: &mut gc::Roots<'_>) {
        self.plain.borrow().report(roots);
        if let Some(ty) = self.symbol_type {
            roots.object(ty.as_ptr());
        }
        if let Some(template) = self.empty {
            roots.object(template.as_ptr());
        }
        for template in self.transitions.values() {
            roots.object(template.as_ptr());
        }
    }

    /// Intern the *ordered*, length-prefixed spellings. Do not key on GC
    /// addresses (interned names can die) or hashes alone (two names can collide).
    fn intern(&mut self, table: Gc<Dict>) -> u16 {
        let count = table.used();
        if count > MAX_INLINE_VALUES {
            return 0;
        }
        let names = (0..count).map(|i| {
            Gc::<Str>::exact(table.entry_unhashed(i).key).expect("dense string literal template")
        });
        let Some(words) = names.clone().try_fold(count, |n, key| {
            n.checked_add(string::len(key)).filter(|&n| n <= MAX_SHAPE_WORDS)
        }) else {
            return 0;
        };
        let key = &mut self.scratch;
        key.clear();
        if key.try_reserve_exact(words).is_err() {
            return 0;
        }
        for name in names {
            // Even the whole layout fits in MAX_SHAPE_WORDS.
            key.push(string::len(name) as u32);
            key.extend(string::code_points(name));
        }
        if let Some(&id) = self.ids.get(key.as_slice()) {
            return id;
        }
        let Ok(id) = u16::try_from(self.ids.len() + 1) else {
            return 0;
        };
        if id >= super::DictShape::SYMBOL_SUFFIX || self.words + words > MAX_SHAPE_WORDS
            || self.ids.try_reserve(1).is_err()
        {
            return 0;
        }
        self.words += words;
        self.ids.insert(mem::take(key).into_boxed_slice(), id);
        id
    }
}

/// Entry of an exact string on a nonzero compact shape. The shape fixes positions
/// and misses, not values. The epoch guards the unrooted query address against reuse.
#[inline]
pub(super) fn shape_index(rt: &Rt, dict: Gc<Dict>, shape: u16, key: Gc<Str>) -> Option<usize> {
    let name = key.as_ptr().addr();
    let epoch = rt.heap().collection_count();
    let slots = rt.shared.get().literal_shapes.slots.get_or_init(|| {
        vec![Cell::new(ShapeSlot::default()); 2048].into_boxed_slice()
    });
    // Keep nearby shape IDs distinct for a single frequently accessed name.
    let slot = &slots[((name >> 4) ^ usize::from(shape).wrapping_mul(0x9e37)) & (slots.len() - 1)];
    let cached = slot.get();
    if cached.name == name && cached.shape == shape && cached.epoch == epoch {
        return (cached.index != u16::MAX).then_some(usize::from(cached.index));
    }
    string::hash(rt, key);
    let index = super::str_entry(dict, key);
    slot.set(ShapeSlot { name, epoch, shape, index: index.map_or(u16::MAX, |i| i as u16) });
    index
}

/// Runtime-owned string ordinals for complete compact shape IDs and their
/// symbol-suffix projections. An ID between one and the returned limit
/// inclusively has a fixed entry index (255 means absent). The pointer remains
/// stable; a later call can publish slots only beyond this limit.
pub fn compact_named_indices(rt: &Rt, name: Gc<Str>) -> Option<(*const u8, u16)> {
    let shapes = &rt.shared.get().literal_shapes;
    let mut projections = shapes.named.borrow_mut();
    let hash = string::hash(rt, name);
    if !projections.contains_key(&hash) {
        // Restrict both the compilation work and the storage used by these hints.
        if projections.len() == 32 || string::len(name) > 128 { return None; }
        projections.try_reserve(1).ok()?;
    }
    let p = projections.entry(hash).or_insert_with(|| NamedProjection {
        name: string::code_points(name).collect(),
        filled: 0,
        indices: vec![Cell::new(u8::MAX); usize::from(super::DictShape::SYMBOL_SUFFIX)].into_boxed_slice(),
    });
    if !p.name.iter().copied().eq(string::code_points(name)) { return None; }
    if p.filled < shapes.ids.len() {
        for (layout, &id) in shapes.ids.iter().filter(|&(_, &id)| usize::from(id) > p.filled) {
            let mut names = layout.as_ref();
            let mut index = 0;
            while let Some((&len, rest)) = names.split_first() {
                let (spelling, tail) = rest.split_at(len as usize);
                if spelling == p.name.as_ref() {
                    p.indices[usize::from(id)].set(index);
                    break;
                }
                names = tail;
                index += 1;
            }
        }
        p.filled = shapes.ids.len();
    }
    Some((p.indices.as_ptr().cast(), p.filled as u16))
}

/// Whether the current compact shape proves `key` absent without probing the table.
pub fn shape_excludes(dict: Gc<Dict>, key: Gc<Str>) -> bool {
    if dict.shape.get() == 0 { return false }
    let Some(hash) = string::cached_hash(key) else { return false };
    let owner = Gc::<FrozenDict>::downcast(dict.literal_owner()).expect("sealed literal template");
    owner.key_filter.get() & key_bit(hash) == 0
}

const fn key_bit(hash: i64) -> u16 {
    1u16.wrapping_shl(hash as u32)
}

/// Builds an exact frozen template from already rooted, ordered, distinct string keys.
///
/// Its values are `None`; its string entries are dense, starting at zero. Only its shape ID
/// (not its keys version) is shared with other literals of the same layout.
pub fn literal_template(
    rt: &mut Rt,
    names: impl ExactSizeIterator<Item = Value>,
) -> PyResult<Value> {
    try_literal_template(rt, names)?.ok_or_else(|| rt.raise(Exc::SystemError, "invalid object literal keys"))
}

/// As [`literal_template`], but returns `None` for duplicate or non-string keys.
/// A parser can then perform ordinary last-value-wins insertion.
pub fn try_literal_template(rt: &mut Rt, names: impl ExactSizeIterator<Item = Value>) -> PyResult<Option<Value>> {
    make_template(rt, names.map(|key| (key, Value::NONE)))
}

/// `metadata` is never copied to an instance. Compiled displays keep the original K
/// indices there so `code.replace` and marshal can recover them without identity searches.
fn make_template(
    rt: &mut Rt,
    fields: impl ExactSizeIterator<Item = (Value, Value)>,
) -> PyResult<Option<Value>> {
    let ty = rt.ty(BuiltinType::FrozenDict);
    let template = frozen::allocate(rt, ty)?;
    let table = FrozenDict::table(template);
    reserve_strings(rt, table, fields.len())?;
    let mut filter = 0;
    let mut interned = true;
    for (i, (key, metadata)) in fields.enumerate() {
        let Some(text) = Gc::<Str>::exact(key) else { return Ok(None) };
        setitem(rt, table, key, metadata)?;
        filter |= key_bit(string::hash(rt, text));
        interned &= string::is_interned(text);
        if table.used() == i {
            return Ok(None);
        }
    }
    let shape = rt.shared.get_mut().literal_shapes.intern(table);
    if shape != 0 {
        template.literal_shape.set(shape);
        template.key_filter.set(filter);
        if interned { template.literal_flags.set(INTERNED_KEYS); }
        table.mode.set(table.mode.get() | MODE_TEMPLATE);
        if table.used() == 0 {
            rt.shared.get_mut().literal_shapes.empty.get_or_insert(template);
        }
    }
    Ok(Some(template.value(rt)))
}

/// Materializes a private constant-pool descriptor from the actual, rooted key constants,
/// never interning a Python literal.
///
/// A replacement may contain arbitrary Python objects: do not hash them until the display
/// executes, after evaluating *all* its values.
pub fn literal_descriptor(
    rt: &mut Rt,
    fields: impl ExactSizeIterator<Item = (u32, Value)> + Clone,
) -> PyResult<Value> {
    let indexed = fields.map(|(i, key)| (key, Value::int(i64::from(i)).expect("K index")));
    if !rt.heap().alloc_observed()
        && let Some(template) = make_template(rt, indexed.clone())?
    {
        return Ok(template);
    }
    let fallback = tuple::new_uninitialized(rt, 2 * indexed.len())?;
    for (i, (key, index)) in indexed.enumerate() {
        // SAFETY: private tuple, every element initialized before publication; no safepoint.
        unsafe {
            tuple::set_initial_item(rt, fallback, i * 2, key);
            tuple::set_initial_item(rt, fallback, i * 2 + 1, index);
        }
    }
    Ok(fallback.value(rt))
}

/// The immutable constant indices in a private display descriptor, in insertion order.
///
/// A modified key can compare equal to another or be non-serializable; an identity
/// search for its old K index is thus not sufficient for repeated replacements.
pub fn literal_indices(descriptor: Value) -> Option<Vec<u32>> {
    let index = |v: Value| v.is_int().then(|| u32::try_from(v.as_int()).ok()).flatten();
    if let Some(table) = super::frozen_storage(descriptor) {
        return (0..table.used()).map(|i| index(table.entry_unhashed(i).value)).collect();
    }
    let fallback = Gc::<tuple::Tuple>::exact(descriptor)?;
    let (pairs, tail) = tuple::as_slice(&fallback).as_chunks::<2>();
    if !tail.is_empty() { return None }
    pairs.iter().map(|pair| index(pair[1])).collect()
}

/// Instantiates a compiled display. Only a replacement or an allocation observer takes
/// the tuple recipe, with ordinary Python insertion (including hash/eq and exceptions).
///
/// # Safety
/// As [`from_literal_window`]; the descriptor and values stay rooted throughout.
pub unsafe fn from_literal_descriptor_window(
    rt: &mut Rt,
    descriptor: Value,
    values: *const Value,
    count: usize,
) -> PyResult<Value> {
    if let Some(template) = Gc::<FrozenDict>::downcast(descriptor) {
        // SAFETY: same window contract.
        return unsafe { from_literal_window(rt, template, values, count) };
    }
    let Some(keys) = Gc::<tuple::Tuple>::exact(descriptor)
        .filter(|&keys| count.checked_mul(2) == Some(tuple::len(keys)))
    else {
        return Err(rt.raise(Exc::SystemError, "invalid dictionary literal descriptor"));
    };
    // Hash/equality may run arbitrary Python. Snapshot *before* the first allocation
    // or callback, including when hand-built bytecode uses named locals as the window.
    abi::try_rooted(rt, count + 1, |rt, roots| {
        // SAFETY: the window is verified and the borrow ends before allocating.
        roots.copy_from_slice(1, unsafe { core::slice::from_raw_parts(values, count) });
        let result = super::new(rt)?;
        roots.set(0, result);
        let dict = Gc::<Dict>::exact(result).expect("exact dict");
        for i in 0..count {
            setitem(rt, dict, tuple::item(keys, i * 2), roots[i + 1])?;
        }
        Ok(result)
    })
    .map_err(|_| rt.raise(Exc::MemoryError, crate::ErrArg::Empty))?
}

/// Initializers for an exact compact literal. The owner must be rooted while the plan is
/// used; its embedded table owns all key/index metadata, including the live count.
#[derive(Clone, Copy, Debug)]
pub struct LiteralPlan {
    /// Object content bytes, starting at its GC header.
    pub bytes: usize,
    /// Initial arity and live entry count.
    pub count: usize,
    /// Permanently allocated inline slots (`GcHeader::aux`). Only `count` are traced.
    pub capacity: usize,
    /// Frozen owner, stored at [`Dict::LITERAL_OWNER_OFFSET`].
    pub template: Value,
    /// Mode initializer for an inline receiver. Collision flags live only on the owner.
    pub mode: u8,
    /// Nonzero runtime-local shape; valid only without watchers or lazy imports.
    pub shape: u16,
}

/// Obtains the immutable allocation recipe for a compiler-prepared literal. A user-created
/// frozendict, an oversized literal or an exhausted shape budget has no recipe.
pub fn prepared_literal_plan(template: Gc<FrozenDict>) -> Option<LiteralPlan> {
    let shape = template.literal_shape.get();
    if shape == 0 {
        return None;
    }
    let table = FrozenDict::table(template);
    let count = table.used();
    let capacity = if count == 0 || template.literal_flags.get() & GROWABLE != 0 { DYNAMIC_CAPACITY } else { count };
    Some(LiteralPlan {
        bytes: Dict::INLINE_VALUES_OFFSET + capacity * size_of::<Value>(),
        count,
        capacity,
        template: Value::heap(abi::Kind::Obj, template.as_ptr()),
        mode: MODE_INLINE,
        shape,
    })
}

/// Allocates the initialized object used by the JIT slow path. Every property is `None`;
/// the caller must keep the template rooted and use barriered stores for subsequent values.
pub fn blank_literal(rt: &mut Rt, template: Gc<FrozenDict>) -> PyResult<Value> {
    let plan = prepared_literal_plan(template)
        .ok_or_else(|| rt.raise(Exc::SystemError, "invalid compact literal template"))?;
    let ty = rt.ty(BuiltinType::Dict);
    let dict = rt.alloc::<Dict>(ty, plan.bytes)?;
    // SAFETY: fresh, zeroed object of the planned size; null requests None placeholders.
    unsafe { init_inline(rt, dict, plan, ptr::null()) };
    Ok(dict.value(rt))
}

/// Initializes fresh zeroed storage of exactly `plan.bytes` content bytes. Reads `values`
/// only here, after the last allocation: either a rooted window of `count` values, or null
/// to initialize each live slot to None. Reserved but unused capacity is never scanned.
unsafe fn init_inline(rt: &Rt, dict: Gc<Dict>, plan: LiteralPlan, values: *const Value) {
    let mut lazy = false;
    // SAFETY: caller supplies valid fresh storage and a readable window or null; no
    // allocation or safepoint until all metadata, owner and live values are published.
    unsafe {
        (*dict.header_ptr().as_ptr()).set_aux(plan.capacity as u32);
        dict.tail().cast::<Value>().write(plan.template);
        let entries = dict.inline_values();
        if values.is_null() {
            for i in 0..plan.count {
                entries.add(i).write(Value::NONE);
            }
        } else {
            for i in 0..plan.count {
                let value = values.add(i).read();
                entries.add(i).write(value);
                lazy |= rt.is_lazy_import(value);
            }
        }
    }
    if lazy {
        dict.keys_version.set(KEYS_UNCACHEABLE);
    } else {
        dict.shape.set(plan.shape);
    }
    dict.mode.set(plan.mode);
    rt.barrier(dict);
}

/// Interpreter leaf path. A miss consumes no grant and runs no callback or collection.
pub fn try_from_literal_template(
    rt: &mut Rt,
    template: Gc<FrozenDict>,
    values: &[Value],
) -> Option<Value> {
    let plan = prepared_literal_plan(template)?;
    if values.len() != plan.count {
        return None;
    }
    let ty = rt.ty(BuiltinType::Dict);
    let header = rt.heap_mut().try_alloc_granted(abi::ObjKind::Dict, ty.as_ptr().cast(), plan.bytes)?;
    // SAFETY: a successful grant is a fresh zeroed exact Dict of the planned size.
    let dict = unsafe { Gc::<Dict>::from_header(header) };
    // SAFETY: values is a readable slice of the required length; no safepoint or GC.
    unsafe { init_inline(rt, dict, plan, values.as_ptr()) };
    Some(dict.value(rt))
}

/// Allocates a JS constructor receiver with spare inline slots preceding its normal
/// subtype fields. Python dict allocation never takes this path.
pub fn new_dynamic_with_type(rt: &mut Rt, ty: Gc<Type>) -> PyResult<Gc<Dict>> {
    let template = if let Some(empty) = rt.shared.get().literal_shapes.empty {
        empty
    } else {
        Gc::downcast(literal_template(rt, core::iter::empty())?).expect("frozen literal")
    };
    let Some(plan) = prepared_literal_plan(template) else {
        return new_with_type(rt, ty);
    };
    let dict = rt.alloc::<Dict>(ty, plan.bytes)?;
    // SAFETY: freshly allocated with zeroed planned content and separate type fields.
    unsafe { init_inline(rt, dict, plan, ptr::null()) };
    Ok(dict)
}

/// Inline receivers with a spare word. A watched/lazy or JIT-dependent dict takes the
/// normal mutation path, as does every receiver carrying [`super::MODE_METADATA`]:
/// attaching descriptors materializes the literal, which clears the shape this leaf
/// requires. The leaf transition neither invokes callbacks nor allocates.
#[inline]
pub(super) fn can_transition(dict: Gc<Dict>) -> bool {
    dict.shape.get() != 0
        && dict.mode.get()
            & (MODE_INLINE | super::MODE_JIT | super::MODE_WATCHED | super::MODE_METADATA)
            == MODE_INLINE
        && dict.used() < dict.header().aux() as usize
}

/// Cached target of adding this exact interned key. A hit proves absence on the old
/// shape, including when another literal allocation has the same ordered key spellings.
pub fn lookup_js_transition(rt: &Rt, dict: Gc<Dict>, key: Value) -> Option<Gc<FrozenDict>> {
    if !can_transition(dict) || !key.is_str() {
        return None;
    }
    let key = intern::existing(rt, Gc::<Str>::exact(key)?)?;
    cached_edge(rt, dict, key)
}

/// Looks up a transition for the *identical* added key, without canonicalizing a
/// Python key by spelling. A cached template roots its added key.
pub fn lookup_transition(rt: &Rt, dict: Gc<Dict>, key: Value) -> Option<Gc<FrozenDict>> {
    if !can_transition(dict) || !key.is_str() { return None }
    cached_edge(rt, dict, key)
}

#[inline]
fn cached_edge(rt: &Rt, dict: Gc<Dict>, key: Value) -> Option<Gc<FrozenDict>> {
    rt.shared.get().literal_shapes.transitions.get(&(dict.shape.get(), key.addr())).copied()
}

#[inline]
fn add_site(rt: &Rt) -> &Cell<Option<(Value, Gc<FrozenDict>)>> {
    let sites = &rt.shared.get().literal_shapes.additions;
    &sites[(rt.th.pc.addr() >> 2) & (sites.len() - 1)]
}

/// An immutable snapshot of the complete compact layout's keys in JS enumeration
/// order, if insertion order is already that order.
///
/// Only the first visit to a template classifies index spellings. The snapshot outlives
/// receiver mutations when rooted by a callback-capable enumerator.
pub fn ordered_literal_keys(dict: Gc<Dict>) -> Option<Gc<Dict>> {
    if dict.shape.get() == 0 || !dict.inline() { return None; }
    let owner = Gc::<FrozenDict>::downcast(dict.literal_owner()).expect("inline literal owner");
    let table = FrozenDict::table(owner);
    let mut flags = owner.literal_flags.get();
    if flags & JS_ORDER_CHECKED == 0 {
        let mut previous = None;
        let mut named = false;
        let ordered = (0..table.used()).all(|i| match string::js_array_index(Gc::<Str>::exact(table.entry_unhashed(i).key).expect("sealed key")) {
            Some(n) if !named && previous.is_none_or(|p| p < n) => { previous = Some(n); true }
            Some(_) => false,
            None => { named = true; true }
        });
        flags |= JS_ORDER_CHECKED | if ordered { JS_ORDERED } else { 0 };
        owner.literal_flags.set(flags);
    }
    (flags & JS_ORDERED != 0).then_some(table)
}

/// Installs a cached target shape and appends a value without a probe, allocation or
/// callback.
///
/// On a mismatch (including a full, watched, lazy or materialized receiver) nothing is
/// written. Compiled stores use exactly the same structural guards.
pub fn apply_transition(rt: &Rt, dict: Gc<Dict>, template: Gc<FrozenDict>, value: Value) -> bool {
    if !can_transition(dict)
        || template.transition_from.get() != dict.shape.get()
        || rt.is_lazy_import(value)
    {
        return false;
    }
    let target = FrozenDict::table(template);
    let index = dict.used();
    let count = index + 1;
    // Shapes describe *spellings*. Swapping owners must retain every pre-existing
    // key object as well. The bounded prefix has at most DYNAMIC_CAPACITY - 1 keys.
    if target.used() != count || template.literal_shape.get() == 0 { return false; }
    let source = Gc::<FrozenDict>::downcast(dict.literal_owner()).expect("inline literal owner");
    // If both use canonical keys, equal spellings imply identical objects. Python
    // literals with noninterned keys still compare every original prefix identity.
    if source.literal_flags.get() & template.literal_flags.get() & INTERNED_KEYS == 0
        && (0..index).any(|i| dict.entry_unhashed(i).key != target.entry_unhashed(i).key)
    {
        return false;
    }
    // SAFETY: the guard proves this object has inline storage and an unused value word.
    // Both writes precede the new count; the GIL and absence of safepoints make this
    // publication indivisible. A full barrier covers BOTH the new owner and the value.
    unsafe {
        dict.tail().cast::<Value>().write(template.value(rt));
        dict.inline_values().add(index).write(value);
    }
    // The immutable owner carries the new count and collision state. No watcher, lazy
    // import or JIT dependency survives can_transition; a new key still drops the version.
    dict.keys_version.set(super::KEYS_UNVERSIONED);
    dict.shape.set(template.literal_shape.get());
    rt.barrier(dict);
    true
}

/// Seed the first spread of a literal from an already validated source in JS
/// enumeration order.
///
/// The target must still be the fresh empty shape, without watchers, descriptors or
/// compiled key dependencies. No source callbacks run.
pub fn seed_literal_spread(rt: &mut Rt, target: Gc<Dict>, source: Gc<Dict>) -> PyResult<bool> {
    if target.mode.get() != MODE_INLINE || target.shape.get() == 0 || target.used() != 0 {
        return Ok(false);
    }
    let count = source.used();
    if count == 0 { return Ok(true); }
    if count <= target.header().aux() as usize {
        if !source.inline() || source.shape.get() == 0 { return Ok(false); }
        // SAFETY: the source has `count` initialized live values, the disjoint
        // destination has that many reserved words, and no allocation can run.
        unsafe {
            ptr::copy_nonoverlapping(source.inline_values(), target.inline_values(), count);
            target.tail().cast::<Value>().write(source.literal_owner());
        }
        target.keys_version.set(super::KEYS_UNVERSIONED);
        target.shape.set(source.shape.get());
        rt.barrier(target);
    } else {
        // Known not to fit the inline tail. Clone a dense table or reserve its
        // final size and copy live entries, instead of learning doomed edges and
        // successively rehashing each extra property.
        super::methods::merge_dict(rt, target, source)?;
    }
    Ok(true)
}

/// Seed the empty `target` of a spread or rest copy with the entries of an already
/// validated `source` that `keep` accepts, in source order, when they do not fit the
/// target's inline literal tail.
///
/// Such a source has descriptors that hide some keys, or no literal layout to share; this
/// is [`seed_literal_spread`]'s sized-table route, minus the skipped keys. `keep` accepts
/// only exact strings; `kept` bounds how many it accepts and is exact when `target` is an
/// inline literal. Declines before any change when the target is not empty or the kept
/// entries fit an inline literal (whose layout the per-key transitions keep).
pub fn seed_spread_entries(
    rt: &mut Rt, target: Gc<Dict>, source: Gc<Dict>, kept: usize, keep: impl Fn(Value) -> bool,
) -> PyResult<bool> {
    if target == source || target.used() != 0
        || (target.mode.get() == MODE_INLINE && (target.shape.get() == 0 || kept <= target.header().aux() as usize))
    {
        return Ok(false);
    }
    super::methods::copy_kept(rt, target, source, kept, keep)?;
    Ok(true)
}

/// JS own-property assignment after resolving prototypes/accessors. JS may canonicalize
/// a newly added property name; Python never interns or substitutes a key.
pub fn set_js_property(rt: &mut Rt, dict: Gc<Dict>, key: Value, value: Value) -> PyResult<()> {
    if let Some((name, template)) = add_site(rt).get()
        && name == key && apply_transition(rt, dict, template, value)
    {
        return Ok(());
    }
    let result = super::setitem_mode::<true>(rt, dict, key, value);
    if result.is_ok() && rt.is_lazy_import(value) {
        dict.set_keys_version(rt, KEYS_UNCACHEABLE);
    }
    result
}

/// Registers the immutable JS primitive Symbol type. Only this exact type's keys may
/// extend a string layout without changing its string equality or absence proofs.
pub const fn register_js_symbol_type(rt: &mut Rt, ty: Gc<Type>) {
    rt.shared.get_mut().literal_shapes.symbol_type = Some(ty);
}

/// Tries a shape transition for an absent string. On decline the caller probes again:
/// an allocation while learning an edge can invalidate the original miss.
pub(super) fn try_growable_insert<const JS: bool>(
    rt: &mut Rt, dict: Gc<Dict>, text: Gc<Str>, value: Value,
) -> PyResult<bool> {
    // Train the allocation site, not every literal with these spellings. An already
    // compiled allocation can keep its smaller capacity; transitions guard the receiver.
    if JS && dict.inline() && dict.used() == dict.header().aux() as usize && dict.used() < DYNAMIC_CAPACITY {
        let owner = Gc::<FrozenDict>::downcast(dict.literal_owner()).expect("inline literal owner");
        owner.literal_flags.set(owner.literal_flags.get() | GROWABLE);
    }
    if !can_transition(dict) || rt.is_lazy_import(value) || (!JS && !string::is_interned(text)) {
        return Ok(false);
    }
    let key = text.value(rt);
    let cached = if JS { lookup_js_transition(rt, dict, key) } else { lookup_transition(rt, dict, key) };
    if let Some(next) = cached {
        let added = apply_transition(rt, dict, next, value);
        if JS && added && string::is_interned(text) { add_site(rt).set(Some((key, next))); }
        return Ok(added);
    }
    let count = dict.used();
    if rt.heap().alloc_observed() || count >= DYNAMIC_CAPACITY
        || rt.shared.get().literal_shapes.transitions.len() >= MAX_TRANSITIONS
    {
        return Ok(false);
    }
    let from = dict.shape.get();
    // Counts are small by construction. The stack window roots the names while building
    // the template; no hash-table borrow is retained across any GC allocation.
    let mut names = [Value::NONE; DYNAMIC_CAPACITY];
    for (i, name) in names[..count].iter_mut().enumerate() {
        *name = dict.entry_unhashed(i).key;
    }
    // Transition edges use an interned address. Python only reaches here with an
    // already-interned key; JS may canonicalize its newly added property name.
    names[count] = if !JS || string::is_interned(text) { key } else { intern::intern(rt, text)? };
    let result = literal_template(rt, names[..=count].iter().copied())?;
    let template = Gc::<FrozenDict>::downcast(result).expect("frozen literal");
    if template.literal_shape.get() != 0 {
        let edges = &mut rt.shared.get_mut().literal_shapes.transitions;
        // An observer could have run during allocation. Respect an intervening insertion
        // (or exhaustion of the edge budget) and recheck the source shape before writing.
        // The template roots its own canonical key, not necessarily the computed string
        // passed by the caller (that temporary spelling need not stay alive).
        let canonical = FrozenDict::table(template).entry_unhashed(count).key;
        let edge = (from, canonical.addr());
        let next = if let Some(&existing) = edges.get(&edge) {
            Some(existing)
        } else if edges.len() < MAX_TRANSITIONS && edges.try_reserve(1).is_ok() {
            template.transition_from.set(from);
            edges.insert(edge, template);
            Some(template)
        } else {
            None
        };
        if let Some(next) = next
            && apply_transition(rt, dict, next, value)
        {
            if JS { add_site(rt).set(Some((canonical, next))); }
            return Ok(true);
        }
    }
    Ok(false)
}

/// Instantiates already rooted values in an exact mutable dict with independent storage.
///
/// Check the format even for a `FrozenDict`: a Python-created one may have general keys,
/// holes from a table clone, or a different arity. A dense exact-string table works without
/// an assigned shape (including when the runtime's ID budget is exhausted).
pub fn from_literal_template(
    rt: &mut Rt,
    template: Gc<FrozenDict>,
    values: &[Value],
) -> PyResult<Value> {
    // SAFETY: a rooted, stable Rust slice; the window implementation reads only its len.
    unsafe { from_literal_window(rt, template, values.as_ptr(), values.len()) }
}

/// Instantiates a literal directly from a VM register window without leaving a Rust
/// slice live across an allocation/observer that may borrow the frame.
///
/// # Safety
/// `values` is stable and readable for `count` initialized, rooted `Value`s throughout
/// this call, including across GC. `template` belongs to `rt`.
pub unsafe fn from_literal_window(
    rt: &mut Rt,
    template: Gc<FrozenDict>,
    values: *const Value,
    count: usize,
) -> PyResult<Value> {
    let source = FrozenDict::table(template);
    if template.ty() != rt.ty(BuiltinType::FrozenDict)
        || source.general()
        || source.entries_len() != count
        || source.used() != count
    {
        return Err(rt.raise(Exc::SystemError, "invalid object literal template"));
    }
    if let Some(plan) = prepared_literal_plan(template) {
        let ty = rt.ty(BuiltinType::Dict);
        let dict = rt.alloc::<Dict>(ty, plan.bytes)?;
        // SAFETY: the constructor checked count, the caller guarantees the window after GC.
        unsafe { init_inline(rt, dict, plan, values) };
        return Ok(dict.value(rt));
    }
    let ty = rt.ty(BuiltinType::Dict);
    let dict = new_with_type(rt, ty)?;
    if count != 0 {
        let slots = source.slots();
        let width = index_width(slots);
        let (entries, indices) = allocate_table(rt, dict, slots, 2, width)?;
        let collisions = source.mode.get() & MODE_COLLISIONS;
        let flags = if collisions == 0 { 0 } else { slots };
        // SAFETY: both tables have `slots` buckets of this width. When collisions are
        // tracked, the preceding flag bytes are initialized too and copied with them.
        unsafe {
            ptr::copy_nonoverlapping(
                source.indices().sub(flags),
                indices.as_ptr().sub(flags),
                flags + slots * width,
            );
        }
        let mut lazy = false;
        let keys = source.entries();
        for i in 0..count {
            // SAFETY: caller's rooted window, read after the final buffer allocation.
            let value = unsafe { values.add(i).read() };
            // SAFETY: checked above that the source holds `count` dense two-word entries.
            // The destination has identical capacity; no allocation until fully published.
            unsafe {
                let pair = entries.as_ptr().add(i * 2);
                pair.write(keys.add(i * 2).read());
                pair.add(1).write(value);
            }
            lazy |= rt.is_lazy_import(value);
        }
        dict.writable().indices.set(indices.as_ptr());
        dict.writable().entries.set(entries.as_ptr());
        dict.writable().slots.set(slots);
        dict.mode.set(collisions);
        dict.writable().entries_len.set(count);
        dict.writable().used.set(count);
        dict.writable().usable.set(source.usable());
        if lazy {
            dict.keys_version.set(KEYS_UNCACHEABLE);
        }
        // Installing a new buffer requires a full-owner barrier, not a per-entry barrier.
        rt.barrier(dict);
    }
    Ok(dict.value(rt))
}
