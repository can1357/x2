//! Static object literals: one immutable key/index table, one value word per property.

use core::cell::{Cell, OnceCell, RefCell};
use core::mem;
use core::ptr;

use abi::Value;
use fast_hash::FastMap;

use super::{
    Dict, FrozenDict, KEYS_UNCACHEABLE, MODE_BUFFERED_VALUES, MODE_COLLISIONS, MODE_INLINE, MODE_TEMPLATE, allocate_table,
    frozen, index_width, new_with_type, reserve_strings, setitem,
};
use crate::string::{self, Str};
use crate::{BuiltinType, Exc, Gc, PyResult, Rt, Type, intern, tuple};

/// Bound the retained spelling data as well as the number of IDs. These are optimization
/// hints: a layout that doesn't fit still gets a fully functional template and dictionary.
const MAX_SHAPE_WORDS: usize = 1 << 20;
const MAX_SPELLINGS: usize = 1 << 15;
/// Largest compact static literal; wider objects retain ordinary dictionary storage.
pub use abi::MAX_INLINE_DICT_VALUES as MAX_INLINE_VALUES;
// Empty displays and JS constructors reserve a small value tail. Longer JS
// records can outgrow it without changing the underlying object allocation.
const DYNAMIC_CAPACITY: usize = 8;
/// Bounded dynamic JS layouts. Static literals can be wider, but a receiver
/// with continually changing names must not retain a template for every edit.
pub const MAX_JS_SHAPE_KEYS: usize = 48;
const MAX_JS_TEMPLATES: usize = 1024;
// The 64-bit JIT uses one subtype field offset for both new_dynamic_with_type and
// new_with_type, including after a compact receiver materializes its keys.
#[cfg(target_pointer_width = "64")]
const _: () = assert!(Dict::INLINE_VALUES_OFFSET + DYNAMIC_CAPACITY * size_of::<Value>() == Dict::ORDINARY_SIZE);
const MAX_PY_TRANSITIONS: usize = 512;
const MAX_JS_TRANSITIONS: usize = 12 * 1024;
const GROWABLE: u8 = 1;
const INTERNED_KEYS: u8 = 2;
const JS_ORDER_CHECKED: u8 = 4;
const JS_ORDERED: u8 = 8;
/// An accessor form [`define_accessor`] made: a receiver keeps its value words inline or in
/// a buffer. One [`share_accessors`] made has inline receivers only.
const BUFFERED_RECEIVERS: u8 = 16;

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

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum SpreadSource {
    Shape(u16),
    Version(u32),
}

type SpreadKey = (u16, SpreadSource);

struct SpreadPlan {
    /// Shared by `js_templates`, which keeps its keys rooted for the runtime.
    template: Gc<FrozenDict>,
    /// `(source physical entry, target ordinal)`, in source order.
    slots: Box<[(u8, u8)]>,
}

/// One bit per entry of a compact literal ([`MAX_INLINE_VALUES`] at most).
type AccessorSlots = [u64; 4];
const _: () = assert!(MAX_INLINE_VALUES < 256);
const MAX_ACCESSOR_TEMPLATES: usize = 1024;
/// Accessor entries one literal may share through its template.
pub const MAX_SHARED_ACCESSORS: usize = 16;

/// An edge of the defined-accessor transition table: the source layout (its template's
/// address), the interned key (its address) and the accessor's attribute bits.
type AccessorEdge = (usize, usize, u8);
/// Bounds the layouts `Object.defineProperty` accessors may add; past it an object gets a
/// table of its own.
const MAX_ACCESSOR_EDGES: usize = 1024;

/// Where an [`AccessorEdge`] leads: the accessor form `twin` holding the key at entry
/// `slot` (the source's own form when the key was that accessor already). Roots `source`
/// and `key`, so neither address in the edge can be recycled.
#[derive(Clone, Copy)]
struct AccessorStep {
    source: Gc<FrozenDict>,
    key: Value,
    twin: Gc<FrozenDict>,
    slot: u8,
}

struct NamedProjection {
    name: Box<[u32]>,
    filled: usize,
    indices: Box<[Cell<u8>]>,
}

/// The part of [`ShapeIds`] a heap image holds ([`ShapeIds::image_contents`]).
pub(crate) struct ShapeImage {
    /// Each ordered layout of spelling IDs and its shape ID.
    pub(crate) ids: Vec<(Box<[u32]>, u16)>,
    /// Each spelling (code points) and its ID.
    pub(crate) spellings: Vec<(Box<[u32]>, u32)>,
    /// The words the spellings and layouts retain.
    pub(crate) words: usize,
    /// Add transitions: (source shape, address of the interned added key) to template.
    pub(crate) transitions: Vec<((u16, usize), Gc<FrozenDict>)>,
    /// Delete transitions: (source shape, deleted entry) to template.
    pub(crate) deletions: Vec<((u16, u8), Gc<FrozenDict>)>,
    /// The empty-literal template.
    pub(crate) empty: Option<Gc<FrozenDict>>,
    /// The JS symbol type.
    pub(crate) symbol_type: Option<Gc<Type>>,
}

#[derive(Default)]
pub struct ShapeIds {
    ids: FastMap<Box<[u32]>, u16>,
    spellings: FastMap<Box<[u32]>, u32>,
    words: usize,
    scratch: Vec<u32>,
    spelling: Vec<u32>,
    slots: OnceCell<Box<[Cell<ShapeSlot>]>>,
    pub(super) plain: RefCell<super::plain::Layouts>,
    named: RefCell<FastMap<i64, NamedProjection>>,
    /// Each destination template roots its exact interned add-key, so the address in the
    /// map key cannot be recycled. Unlike spelling IDs, these GC roots are bounded tightly.
    transitions: FastMap<(u16, usize), Gc<FrozenDict>>,
    deletions: FastMap<(u16, u8), Gc<FrozenDict>>,
    js_templates: FastMap<u64, Gc<FrozenDict>>,
    /// One interned template per layout, by [`layout_fingerprint`]: a layout seen before
    /// is recognised by one lookup and a key comparison, without spelling it out or
    /// allocating. Bounded by the shape IDs; a colliding layout takes the full path.
    exemplars: FastMap<u64, Gc<FrozenDict>>,
    spreads: FastMap<SpreadKey, SpreadPlan>,
    /// The accessor form of a literal template ([`share_accessors`]), by the template's
    /// address and the set of its entries that are accessors. Each entry roots the
    /// template too, so the address in the key cannot be recycled.
    accessors: FastMap<(usize, AccessorSlots), (Gc<FrozenDict>, Gc<FrozenDict>)>,
    /// What defining an accessor makes of a layout ([`define_accessor`]), as a transition
    /// table: every object built the same way lands on one accessor form.
    accessor_edges: FastMap<AccessorEdge, AccessorStep>,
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
    /// What a heap image (ADR 0213) keeps of the table: the shape IDs and spellings (keyed by
    /// text, so they hold in any process), the Python add and delete transitions, the
    /// empty-literal template and the symbol type; `None` while plain layouts, JS templates,
    /// spreads or accessor tables exist (keyed by this runtime's hashes or addresses). The
    /// per-site, per-name and fingerprint caches are dropped: they rebuild on use.
    pub(crate) fn image_contents(&self) -> Option<ShapeImage> {
        let Self {
            ids,
            spellings,
            words,
            scratch: _,
            spelling: _,
            slots: _,
            plain,
            named: _,
            transitions,
            deletions,
            js_templates,
            exemplars: _,
            spreads,
            accessors,
            accessor_edges,
            additions: _,
            empty,
            symbol_type,
        } = self;
        if !plain.borrow().is_empty()
            || !js_templates.is_empty()
            || !spreads.is_empty()
            || !accessors.is_empty()
            || !accessor_edges.is_empty()
        {
            return None;
        }
        let mut ids: Vec<(Box<[u32]>, u16)> =
            ids.iter().map(|(layout, &id)| (layout.clone(), id)).collect();
        ids.sort_unstable_by_key(|&(_, id)| id);
        let mut spellings: Vec<(Box<[u32]>, u32)> =
            spellings.iter().map(|(text, &id)| (text.clone(), id)).collect();
        spellings.sort_unstable_by_key(|&(_, id)| id);
        let mut transitions: Vec<((u16, usize), Gc<FrozenDict>)> =
            transitions.iter().map(|(&edge, &template)| (edge, template)).collect();
        transitions.sort_unstable_by_key(|&(edge, _)| edge);
        let mut deletions: Vec<((u16, u8), Gc<FrozenDict>)> =
            deletions.iter().map(|(&edge, &template)| (edge, template)).collect();
        deletions.sort_unstable_by_key(|&(edge, _)| edge);
        Some(ShapeImage {
            ids,
            spellings,
            words: *words,
            transitions,
            deletions,
            empty: *empty,
            symbol_type: *symbol_type,
        })
    }

    /// Fills a fresh table with what [`Self::image_contents`] kept, moved to the restored heap.
    pub(crate) fn image_restore(&mut self, image: ShapeImage) {
        let ShapeImage {
            ids,
            spellings,
            words,
            transitions,
            deletions,
            empty,
            symbol_type,
        } = image;
        self.ids = ids.into_iter().collect();
        self.spellings = spellings.into_iter().collect();
        self.words = words;
        self.transitions = transitions.into_iter().collect();
        self.deletions = deletions.into_iter().collect();
        self.empty = empty;
        self.symbol_type = symbol_type;
    }

    pub(crate) fn report(&self, roots: &mut gc::Roots<'_>) {
        self.plain.borrow().report(roots);
        if let Some(ty) = self.symbol_type {
            roots.object(ty.as_ptr());
        }
        if let Some(template) = self.empty {
            roots.object(template.as_ptr());
        }
        for template in self.transitions.values().chain(self.deletions.values()).chain(self.js_templates.values())
            .chain(self.exemplars.values())
        {
            roots.object(template.as_ptr());
        }
        for (plain, accessors) in self.accessors.values() {
            roots.object(plain.as_ptr());
            roots.object(accessors.as_ptr());
        }
        for step in self.accessor_edges.values() {
            roots.object(step.source.as_ptr());
            roots.value(step.key);
            roots.object(step.twin.as_ptr());
        }
    }

    /// The shape ID of `table`'s layout when an exemplar with the same keys exists
    /// ([`Self::exemplars`]); `fingerprint` is the layout's [`layout_fingerprint`].
    fn known(&self, fingerprint: u64, table: Gc<Dict>) -> Option<u16> {
        let exemplar = *self.exemplars.get(&fingerprint)?;
        let known = FrozenDict::table(exemplar);
        let count = table.used();
        let same = known.used() == count
            && (0..count).all(|i| {
                let (key, other) = (table.entry_unhashed(i).key, known.entry_unhashed(i).key);
                key == other
                    || string::eq(
                        Gc::<Str>::exact(key).expect("dense string literal template"),
                        Gc::<Str>::exact(other).expect("dense string literal template"),
                    )
            });
        same.then(|| exemplar.literal_shape.get())
    }

    /// Makes `template` the exemplar of its layout unless one exists.
    fn remember(&mut self, fingerprint: u64, template: Gc<FrozenDict>) {
        if self.exemplars.try_reserve(1).is_ok() {
            self.exemplars.entry(fingerprint).or_insert(template);
        }
    }

    /// Intern the *ordered*, length-prefixed spellings. Do not key on GC
    /// addresses (interned names can die) or hashes alone (two names can collide).
    fn intern(&mut self, table: Gc<Dict>) -> u16 {
        let count = table.used();
        if count > MAX_INLINE_VALUES {
            return 0;
        }
        self.scratch.clear();
        if self.scratch.try_reserve_exact(count).is_err() {
            return 0;
        }
        for i in 0..count {
            let name = Gc::<Str>::exact(table.entry_unhashed(i).key).expect("dense string literal template");
            let Some(spelling) = self.intern_spelling(name) else { return 0; };
            self.scratch.push(spelling);
        }
        if let Some(&id) = self.ids.get(self.scratch.as_slice()) {
            return id;
        }
        let Ok(id) = u16::try_from(self.ids.len() + 1) else {
            return 0;
        };
        if id >= super::DictShape::EXTERNAL_VALUES || self.words + count > MAX_SHAPE_WORDS
            || self.ids.try_reserve(1).is_err()
        {
            return 0;
        }
        self.words += count;
        self.ids.insert(mem::take(&mut self.scratch).into_boxed_slice(), id);
        id
    }

    // Each spelling is retained once even when it occurs in thousands of ordered
    // layouts (for example, every prefix of a dynamically constructed record).
    fn intern_spelling(&mut self, name: Gc<Str>) -> Option<u32> {
        let len = string::len(name);
        if len > MAX_SHAPE_WORDS { return None; }
        let key = &mut self.spelling;
        key.clear();
        key.try_reserve_exact(len).ok()?;
        key.extend(string::code_points(name));
        if let Some(&id) = self.spellings.get(key.as_slice()) { return Some(id); }
        if self.spellings.len() == MAX_SPELLINGS || self.words + len + 1 > MAX_SHAPE_WORDS { return None; }
        self.spellings.try_reserve(1).ok()?;
        let id = self.spellings.len() as u32;
        self.spellings.insert(mem::take(key).into_boxed_slice(), id);
        self.words += len + 1;
        Some(id)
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
        indices: vec![Cell::new(u8::MAX); usize::from(super::DictShape::EXTERNAL_VALUES)].into_boxed_slice(),
    });
    if !p.name.iter().copied().eq(string::code_points(name)) { return None; }
    if p.filled < shapes.ids.len() {
        if let Some(spelling) = shapes.spellings.get(p.name.as_ref()) {
            for (layout, &id) in shapes.ids.iter().filter(|&(_, &id)| usize::from(id) > p.filled) {
                if let Some(index) = layout.iter().position(|name| name == spelling) {
                    p.indices[usize::from(id)].set(index as u8);
                }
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

/// The key filter of a sealed literal template (`make_template`), under the runtime's hash
/// key: a heap image recomputes it after a restore (ADR 0213).
pub(super) fn template_filter(rt: &Rt, table: Gc<Dict>) -> u16 {
    (0..table.used())
        .filter_map(|index| Gc::<Str>::exact(table.entry_unhashed(index).key))
        .fold(0, |filter, text| filter | key_bit(string::hash(rt, text)))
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

/// A shared template for a bounded ordered list of JS own string keys. Declines
/// on duplicates, other key types and exhausted admission budgets.
pub fn shared_js_template(
    rt: &mut Rt, names: impl ExactSizeIterator<Item = Value> + Clone,
) -> PyResult<Option<Gc<FrozenDict>>> {
    let count = names.len();
    if count > MAX_JS_SHAPE_KEYS || rt.heap().alloc_observed() { return Ok(None); }
    let Some(hash) = names.clone().try_fold(count as u64, |hash, name| {
        let text = Gc::<Str>::exact(name).filter(|&text| string::len(text) <= 128)?;
        Some(hash.rotate_left(11) ^ string::hash(rt, text) as u64)
    }) else { return Ok(None); };
    let templates = &rt.shared.get().literal_shapes.js_templates;
    if let Some(&owner) = templates.get(&hash) {
        let table = FrozenDict::table(owner);
        return Ok((count == table.used() && names.enumerate().all(|(i, name)| {
            let known = table.entry_unhashed(i).key;
            known == name || string::eq(Gc::exact(known).unwrap(), Gc::exact(name).unwrap())
        })).then_some(owner));
    }
    if templates.len() == MAX_JS_TEMPLATES
        || rt.shared.get_mut().literal_shapes.js_templates.try_reserve(1).is_err()
    {
        return Ok(None);
    }
    let Some(owner) = try_literal_template(rt, names)?.and_then(Gc::<FrozenDict>::downcast)
        .filter(|owner| owner.literal_shape.get() != 0)
    else { return Ok(None); };
    rt.shared.get_mut().literal_shapes.js_templates.insert(hash, owner);
    Ok(Some(owner))
}

/// Folds a template's key count (`hash` `None`, first) and then each key's string hash, in
/// order, into the key of [`ShapeIds::exemplars`].
const fn layout_fingerprint(state: u64, hash: Option<i64>) -> u64 {
    match hash {
        None => state,
        Some(hash) => (state.rotate_left(7) ^ hash as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15),
    }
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
    let mut fingerprint = layout_fingerprint(fields.len() as u64, None);
    for (i, (key, metadata)) in fields.enumerate() {
        let Some(text) = Gc::<Str>::exact(key) else { return Ok(None) };
        setitem(rt, table, key, metadata)?;
        let hash = string::hash(rt, text);
        filter |= key_bit(hash);
        fingerprint = layout_fingerprint(fingerprint, Some(hash));
        interned &= string::is_interned(text);
        if table.used() == i {
            return Ok(None);
        }
    }
    let shapes = &mut rt.shared.get_mut().literal_shapes;
    let shape = match shapes.known(fingerprint, table) {
        Some(shape) => shape,
        None => {
            let shape = shapes.intern(table);
            if shape != 0 {
                shapes.remember(fingerprint, template);
            }
            shape
        }
    };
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
#[inline]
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
#[inline]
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

/// [`try_from_literal_template`] of a two-entry template without spare capacity (a
/// `{ value, done }` iterator result): the size is a constant, so its size class and the
/// clearing fold at compile time.
#[inline(always)]
pub fn try_literal_pair(rt: &mut Rt, template: Gc<FrozenDict>, values: [Value; 2]) -> Option<Value> {
    const BYTES: usize = Dict::INLINE_VALUES_OFFSET + 2 * size_of::<Value>();
    let plan = prepared_literal_plan(template)?;
    if plan.count != 2 || plan.bytes != BYTES {
        return None;
    }
    let ty = rt.ty(BuiltinType::Dict);
    let header = rt.heap_mut().try_alloc_granted(abi::ObjKind::Dict, ty.as_ptr().cast(), BYTES)?;
    // SAFETY: a successful grant is a fresh zeroed exact Dict of the planned size.
    let dict = unsafe { Gc::<Dict>::from_header(header) };
    // SAFETY: two readable values; no safepoint or GC.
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

/// Makes the entries `slots` of the fresh compact literal `dict` accessor properties with
/// the attributes `info` (an immediate the descriptor readers decode), without giving the
/// object a table of its own: its owner becomes the accessor form of its template, which
/// has the same keys, no shape id (so no layout guard of a data literal accepts it) and one
/// descriptor table that every such receiver reads ([`super::metadata_shared`]). The value
/// word of an accessor entry stays what the caller put there.
///
/// `false`, changing nothing, unless `dict` is an exact, unshared inline literal of a
/// prepared template and the bounded tables have room.
///
/// # Errors
/// Allocation errors while a template's accessor form is first made.
pub fn share_accessors(rt: &mut Rt, dict: Gc<Dict>, slots: &[usize], info: Value) -> PyResult<bool> {
    if dict.mode.get() != MODE_INLINE
        || dict.shape.get() == 0
        || dict.shape.external()
        || dict.ty() != rt.ty(BuiltinType::Dict)
        || slots.is_empty()
        || slots.len() > MAX_SHARED_ACCESSORS
        || rt.heap().alloc_observed()
    {
        return Ok(false);
    }
    let Some(plain) = Gc::<FrozenDict>::downcast(dict.literal_owner()) else { return Ok(false) };
    let source = FrozenDict::table(plain);
    let count = source.used();
    if plain.literal_shape.get() != dict.shape.get() || dict.used() != count {
        return Ok(false);
    }
    let mut mask = AccessorSlots::default();
    for &slot in slots {
        if slot >= count || mask[slot / 64] & (1 << (slot % 64)) != 0 {
            return Ok(false);
        }
        mask[slot / 64] |= 1 << (slot % 64);
    }
    if mask[1..] != [0; 3] {
        // The form's bit set covers its first 64 entries (`accessor_entry`).
        return Ok(false);
    }
    let key = (plain.as_ptr().addr(), mask);
    let known = rt.shared.get().literal_shapes.accessors.get(&key).map(|&(_, twin)| twin);
    let twin = if let Some(twin) = known {
        twin
    } else {
        let shapes = &mut rt.shared.get_mut().literal_shapes;
        if shapes.accessors.len() >= MAX_ACCESSOR_TEMPLATES || shapes.accessors.try_reserve(1).is_err() {
            return Ok(false);
        }
        let names = slots.iter().map(move |&slot| source.entry_unhashed(slot).key);
        let Some(layout) = shared_js_template(rt, names)? else { return Ok(false) };
        let made = abi::rooted(rt, 2, |rt, roots| {
            let values = [info; MAX_SHARED_ACCESSORS];
            let described = from_literal_template(rt, layout, &values[..slots.len()])?;
            roots.set(0, described);
            let ty = rt.ty(BuiltinType::FrozenDict);
            let twin = frozen::allocate(rt, ty)?;
            roots.set(1, twin.value(rt));
            let table = FrozenDict::table(twin);
            reserve_strings(rt, table, count)?;
            for index in 0..count {
                let entry = source.entry_unhashed(index);
                setitem(rt, table, entry.key, entry.value)?;
            }
            if table.used() != count {
                return Ok(None);
            }
            twin.key_filter.set(plain.key_filter.get());
            twin.literal_flags.set(plain.literal_flags.get() & INTERNED_KEYS);
            twin.accessor_entries.set(mask[0]);
            table.embedded().metadata.set(Gc::<Dict>::exact(roots[0]));
            // Names every receiver's layout (`super::shared_layout_version`).
            table.keys_version.set(rt.new_type_version());
            table.mode.set(table.mode.get() | MODE_TEMPLATE);
            rt.barrier(table);
            Ok(Some(twin))
        })?;
        let Some(twin) = made else { return Ok(false) };
        rt.shared.get_mut().literal_shapes.accessors.insert(key, (plain, twin));
        twin
    };
    // The key words, their indices and the count are the same on both templates.
    // SAFETY: an inline dict's owner word; the new owner is a rooted template.
    unsafe { dict.tail().cast::<Value>().write(twin.value(rt)) };
    // No shape id and no keys version: a guard on either admits only receivers whose
    // entries are plain data where it expects them, in inline words (a shape) or a private
    // table (a version). This receiver is neither, and is found by its mode and owner.
    dict.shape.set(0);
    dict.keys_version.set(KEYS_UNCACHEABLE);
    dict.mode.set(MODE_INLINE | super::MODE_METADATA);
    rt.barrier(dict);
    Ok(true)
}

/// The number of transitions [`define_accessor`] has learned.
#[cfg(test)]
pub(super) fn accessor_edge_count(rt: &Rt) -> usize {
    rt.shared.get().literal_shapes.accessor_edges.len()
}

/// Whether [`define_accessor`] may take `dict`: an exact compact object with nothing about
/// it but its inline or buffered value words and, at most, the descriptors of its template's
/// accessor form (no watcher, no compiled dependency, no lazy-import value).
#[inline]
pub fn takes_defined_accessor(rt: &Rt, dict: Gc<Dict>) -> bool {
    let mode = dict.mode.get();
    mode & !(MODE_BUFFERED_VALUES | super::MODE_METADATA) == MODE_INLINE
        && (mode & super::MODE_METADATA != 0 || dict.shape.get() != 0)
        && dict.ty() == rt.ty(BuiltinType::Dict)
        && !rt.heap().alloc_observed()
}

/// Makes the string `key` of the compact object `dict` an accessor property with the
/// attributes `info` (an immediate the descriptor readers decode) whose value word is
/// `word`, adding the key at the end when `dict` lacks it, without giving the object a
/// table of its own: its owner becomes the accessor form the transition table holds for
/// its layout, `key` and `info` ([`ShapeIds::accessor_edges`]), which every object defined
/// the same way shares, as the receivers of [`share_accessors`] share theirs. An object
/// without a spare inline word moves its values to a buffer; whichever storage it has, its
/// mode byte tells.
///
/// `false`, changing nothing, unless [`takes_defined_accessor`] holds and the bounded
/// tables have room. The caller keeps `dict`, `key` and `word` rooted.
///
/// # Errors
/// Allocation errors, before anything changed.
pub fn define_accessor(rt: &mut Rt, dict: Gc<Dict>, key: Value, info: Value, word: Value) -> PyResult<bool> {
    if !takes_defined_accessor(rt, dict) || rt.is_lazy_import(word) {
        return Ok(false);
    }
    let (Some(text), Some(source)) = (Gc::<Str>::exact(key), Gc::<FrozenDict>::downcast(dict.literal_owner())) else {
        return Ok(false);
    };
    if dict.shape.get() != 0 && source.literal_shape.get() != shape_id(dict) {
        return Ok(false);
    }
    let known = intern::existing(rt, text).and_then(|key| {
        let edge = (source.as_ptr().addr(), key.addr(), info.as_int() as u8);
        rt.shared.get().literal_shapes.accessor_edges.get(&edge).copied()
    });
    let step = match known {
        Some(step) => step,
        None => match learn_accessor(rt, source, text, info)? {
            Some(step) => step,
            None => return Ok(false),
        },
    };
    let count = dict.used();
    let slot = usize::from(step.slot);
    if slot < count || count < dict.compact_capacity() {
        // SAFETY: a live entry's word, or the spare word the capacity check found.
        unsafe { dict.string_values().add(slot).write(word) };
        if slot == count && dict.external_values() {
            advance_epoch(dict, 1);
        }
    } else {
        // As a data key added to a full literal does (`try_growable_insert`): the site's
        // next literals reserve spare inline words, so their accessor needs no buffer.
        if dict.shape.get() != 0 && count == dict.header().aux() as usize && count < DYNAMIC_CAPACITY {
            source.literal_flags.set(source.literal_flags.get() | GROWABLE);
        }
        let values = buffer_values(rt, count + 1, dict.mutations().wrapping_add(1))?;
        // SAFETY: no callbacks during the buffer allocation. The source has `count` live
        // words and the new buffer has at least one further word.
        unsafe {
            ptr::copy_nonoverlapping(dict.string_values(), values, count);
            values.add(count).write(word);
        }
        install_values(dict, values);
    }
    // SAFETY: an inline dict's owner word; the new owner is a rooted template whose
    // entries the value words just written cover.
    unsafe { dict.tail().cast::<Value>().write(step.twin.value(rt)) };
    // As in `share_accessors`: neither a shape id nor a keys version names this receiver.
    dict.shape.set(0);
    dict.keys_version.set(KEYS_UNCACHEABLE);
    dict.mode.set(dict.mode.get() | super::MODE_METADATA);
    rt.barrier(dict);
    Ok(true)
}

/// The [`AccessorStep`] of defining `text` with the attributes `info` on the layout
/// `source`, made and entered in the transition table. `None` when a bounded table is full
/// or the layout would outgrow a compact object.
#[cold]
fn learn_accessor(rt: &mut Rt, source: Gc<FrozenDict>, text: Gc<Str>, info: Value) -> PyResult<Option<AccessorStep>> {
    let edges = &mut rt.shared.get_mut().literal_shapes.accessor_edges;
    if edges.len() >= MAX_ACCESSOR_EDGES || edges.try_reserve(1).is_err() {
        return Ok(None);
    }
    let key = intern::intern(rt, text)?;
    // The intern table holds `key` weakly until the edge roots it.
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, key);
        let name = Gc::<Str>::exact(key).expect("interned string");
        let keys = FrozenDict::table(source);
        let count = keys.used();
        let found = super::str_entry(keys, name);
        if found.is_none() && count >= MAX_JS_SHAPE_KEYS {
            return Ok(None);
        }
        let slot = found.unwrap_or(count);
        let described = found
            .and_then(|_| keys.embedded().metadata.get())
            .and_then(|described| super::lookup_fast(rt, described, key).flatten());
        // Defining an accessor again with the attributes it has keeps the layout. With
        // other attributes the object takes a table of its own: a form per change of one
        // key's attributes would make a program toggling them fill the table for good.
        if described.is_some_and(|former| former != info) {
            return Ok(None);
        }
        let twin = if described.is_some() {
            source
        } else {
            let Some(twin) = accessor_twin(rt, source, key, slot, info)? else { return Ok(None) };
            twin
        };
        let step = AccessorStep { source, key, twin, slot: slot as u8 };
        let edge = (source.as_ptr().addr(), key.addr(), info.as_int() as u8);
        rt.shared.get_mut().literal_shapes.accessor_edges.insert(edge, step);
        Ok(Some(step))
    })
}

/// The accessor form of the layout `source` in which entry `slot` (one past its entries
/// for a key it lacks) is the interned `key`, an accessor with the attributes `info`: the
/// source's keys and descriptors with that one added or redescribed. `None` when a bounded
/// table is full.
fn accessor_twin(
    rt: &mut Rt, source: Gc<FrozenDict>, key: Value, slot: usize, info: Value,
) -> PyResult<Option<Gc<FrozenDict>>> {
    let keys = FrozenDict::table(source);
    let count = keys.used();
    let name = Gc::<Str>::exact(key).expect("interned string");
    let mut names = [Value::NONE; MAX_JS_SHAPE_KEYS];
    let mut infos = [Value::NONE; MAX_JS_SHAPE_KEYS];
    let mut described = 0;
    let mut redescribed = false;
    if let Some(former) = keys.embedded().metadata.get() {
        if former.used() >= MAX_JS_SHAPE_KEYS {
            return Ok(None);
        }
        for index in 0..former.used() {
            let entry = former.entry_unhashed(index);
            let same = entry.key == key
                || string::eq(Gc::<Str>::exact(entry.key).expect("described string key"), name);
            redescribed |= same;
            names[described] = entry.key;
            infos[described] = if same { info } else { entry.value };
            described += 1;
        }
    }
    if !redescribed {
        names[described] = key;
        infos[described] = info;
        described += 1;
    }
    let total = count.max(slot + 1);
    abi::rooted(rt, 2, |rt, roots| {
        // A template of its own, so the layouts spreads share keep their budget; receivers
        // with the same described keys still agree on its shape id, which proves their
        // descriptors to the read caches.
        let Some(layout) = try_literal_template(rt, names[..described].iter().copied())? else { return Ok(None) };
        roots.set(0, layout);
        let layout = Gc::<FrozenDict>::downcast(layout).expect("frozen literal");
        if layout.literal_shape.get() == 0 {
            return Ok(None);
        }
        let descriptors = from_literal_template(rt, layout, &infos[..described])?;
        roots.set(0, descriptors);
        let ty = rt.ty(BuiltinType::FrozenDict);
        let twin = frozen::allocate(rt, ty)?;
        roots.set(1, twin.value(rt));
        let table = FrozenDict::table(twin);
        reserve_strings(rt, table, total)?;
        for index in 0..count {
            let entry = keys.entry_unhashed(index);
            setitem(rt, table, if index == slot { key } else { entry.key }, entry.value)?;
        }
        if slot == count {
            setitem(rt, table, key, Value::NONE)?;
        }
        if table.used() != total {
            return Ok(None);
        }
        twin.key_filter.set(source.key_filter.get() | key_bit(string::hash(rt, name)));
        twin.literal_flags.set(source.literal_flags.get() & INTERNED_KEYS | BUFFERED_RECEIVERS);
        // At most `MAX_JS_SHAPE_KEYS` entries: every accessor has its bit.
        twin.accessor_entries.set(source.accessor_entries.get() | 1 << slot);
        table.embedded().metadata.set(Gc::<Dict>::exact(roots[0]));
        // Names every receiver's layout (`super::shared_layout_version`).
        table.keys_version.set(rt.new_type_version());
        table.mode.set(table.mode.get() | MODE_TEMPLATE);
        rt.barrier(table);
        Ok(Some(twin))
    })
}

/// Whether entry `index` of the accessor form `owner` is an accessor: every key its
/// descriptors name is one, and each is among the first 64 entries ([`share_accessors`]
/// declines a later one), so the form's bit set answers without a probe or a call.
#[inline(always)]
pub(super) const fn accessor_entry(owner: &Dict, index: usize) -> bool {
    // SAFETY: an accessor form is a `FrozenDict`, which starts with its `Dict`.
    let form = unsafe { &*ptr::from_ref(owner).cast::<FrozenDict>() };
    index < 64 && form.accessor_entries.get() >> index & 1 != 0
}

/// The private descriptors of `dict`, a receiver sharing its accessor form's: the form's
/// layout, each accessor described by the tuple `(attributes, getter, setter)` the
/// JavaScript runtime keeps in a table of an object's own (`undefined` for an absent
/// half), its halves taken from the receiver's value word.
pub(super) fn private_descriptors(rt: &mut Rt, dict: Gc<Dict>) -> PyResult<Value> {
    let shared = dict.attached_metadata().expect("shared descriptor table");
    let layout = Gc::<FrozenDict>::downcast(shared.literal_owner()).expect("descriptor literal owner");
    let count = shared.used();
    abi::rooted(rt, count, |rt, roots| {
        for index in 0..count {
            let entry = shared.entry_unhashed(index);
            let name = Gc::<Str>::exact(entry.key).expect("described string key");
            let at = super::str_entry(dict, name).expect("a described key of the layout");
            debug_assert!(accessor_entry(dict.key_table(), at), "a described entry without its bit");
            // SAFETY: a live entry of the receiver.
            let word = unsafe { dict.string_values().add(at).read() };
            let (getter, setter) = match Gc::<tuple::Tuple>::exact(word) {
                Some(pair) if tuple::len(pair) == 2 => (tuple::item(pair, 0), tuple::item(pair, 1)),
                _ => (word, Value::UNDEFINED),
            };
            let described = tuple::from_slice(rt, &[entry.value, getter, setter])?;
            roots.set(index, described);
        }
        // SAFETY: the rooted slots are stable and hold `count` initialized values.
        unsafe { from_literal_window(rt, layout, roots.as_ptr(), count) }
    })
}

/// Whether every receiver of the accessor form `owner` keeps its value words inline.
pub(super) fn inline_receivers(owner: Gc<FrozenDict>) -> bool {
    owner.literal_flags.get() & BUFFERED_RECEIVERS == 0
}

/// Inline receivers with a spare word. A watched/lazy or JIT-dependent dict takes the
/// normal mutation path, as does every receiver carrying [`super::MODE_METADATA`]:
/// attaching descriptors materializes the literal, which clears the shape this leaf
/// requires. The leaf transition neither invokes callbacks nor allocates.
#[inline]
fn mutable_shape(dict: Gc<Dict>) -> bool {
    dict.shape.get() != 0
        && dict.mode.get()
            & (MODE_INLINE | super::MODE_JIT | super::MODE_WATCHED | super::MODE_METADATA)
            == MODE_INLINE
}

#[inline]
fn can_transition(dict: Gc<Dict>) -> bool {
    mutable_shape(dict) && dict.used() < dict.compact_capacity()
}

fn shape_id(dict: Gc<Dict>) -> u16 {
    dict.shape.get() & !super::DictShape::EXTERNAL_VALUES
}

fn buffer_values(rt: &mut Rt, count: usize, mutations: u64) -> PyResult<*mut Value> {
    use super::CompactValues;
    let capacity = count.next_power_of_two().clamp(DYNAMIC_CAPACITY, MAX_JS_SHAPE_KEYS);
    let space = rt.heap_buffer::<Value>(capacity + size_of::<CompactValues>() / size_of::<Value>())?;
    // SAFETY: the aligned buffer has room for the header and `capacity` value words.
    unsafe {
        space.cast::<CompactValues>().as_ptr().write(CompactValues { capacity, mutations });
        Ok(space.cast::<CompactValues>().as_ptr().add(1).cast())
    }
}

fn publish(rt: &Rt, dict: Gc<Dict>, template: Gc<FrozenDict>, external: bool) {
    // SAFETY: caller has initialized the complete live value prefix.
    unsafe { dict.tail().cast::<Value>().write(template.value(rt)) };
    dict.keys_version.set(super::KEYS_UNVERSIONED);
    dict.shape.set(template.literal_shape.get()
        | if external { super::DictShape::EXTERNAL_VALUES } else { 0 });
    rt.barrier(dict);
}

/// Publishes the first external buffer, or replaces a full one. The caller
/// initializes all live values in `values` before publishing it.
fn install_values(dict: Gc<Dict>, values: *mut Value) {
    // SAFETY: every compact allocation reserves at least one word after its owner.
    unsafe { dict.inline_values().cast::<*mut Value>().write(values) };
    dict.mode.set(MODE_INLINE | MODE_BUFFERED_VALUES);
}

fn advance_epoch(dict: Gc<Dict>, delta: u64) {
    // SAFETY: the buffer is owned exclusively by this dict and is live.
    unsafe {
        let epoch = &mut (*dict.compact_buffer()).mutations;
        *epoch = epoch.wrapping_add(delta);
    }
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
    rt.shared.get().literal_shapes.transitions.get(&(shape_id(dict), key.addr())).copied()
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
        || template.transition_from.get() != shape_id(dict)
        || rt.is_lazy_import(value)
    {
        return false;
    }
    if !matching_prefix(dict, template) { return false; }
    let index = dict.used();
    let external = dict.external_values();
    // SAFETY: the capacity check guarantees an uninitialized word at `index`.
    unsafe { dict.string_values().add(index).write(value) };
    if external { advance_epoch(dict, 1); }
    publish(rt, dict, template, external);
    true
}

fn matching_prefix(dict: Gc<Dict>, template: Gc<FrozenDict>) -> bool {
    let target = FrozenDict::table(template);
    let index = dict.used();
    if target.used() != index + 1 || template.literal_shape.get() == 0 { return false; }
    let source = Gc::<FrozenDict>::downcast(dict.literal_owner()).expect("inline literal owner");
    // If both use canonical keys, equal spellings imply identical objects. Python
    // literals with noninterned keys still compare every original prefix identity.
    source.literal_flags.get() & template.literal_flags.get() & INTERNED_KEYS != 0
        || (0..index).all(|i| dict.key_table().entry_unhashed(i).key == target.entry_unhashed(i).key)
}

fn grow_transition(
    rt: &mut Rt, dict: Gc<Dict>, template: Gc<FrozenDict>, value: Value,
) -> PyResult<bool> {
    if rt.heap().alloc_observed() || dict.used() >= MAX_JS_SHAPE_KEYS
        || !mutable_shape(dict) || shape_id(dict) != template.transition_from.get()
        || !matching_prefix(dict, template)
    { return Ok(false); }
    let count = dict.used();
    let values = buffer_values(rt, count + 1, dict.mutations().wrapping_add(1))?;
    // SAFETY: no callbacks during buffer allocation. The source has `count`
    // live words and the new buffer has at least one further word.
    unsafe {
        ptr::copy_nonoverlapping(dict.string_values(), values, count);
        values.add(count).write(value);
    }
    install_values(dict, values);
    publish(rt, dict, template, true);
    Ok(true)
}

/// Copies an already validated raw spread source in JS enumeration order.
///
/// Neither object may contain values requiring callbacks. The target must still
/// be compact, without watchers, descriptors or compiled key dependencies.
pub fn seed_literal_spread(rt: &mut Rt, target: Gc<Dict>, source: Gc<Dict>) -> PyResult<bool> {
    if !mutable_shape(target) { return Ok(false); }
    let count = source.used();
    if count == 0 { return Ok(true); }
    if target.used() != 0 || source.shape.get() == 0 {
        return merge_spread(rt, target, source);
    }
    if count > MAX_JS_SHAPE_KEYS {
        super::methods::merge_dict(rt, target, source)?;
        return Ok(true);
    }
    let template = Gc::<FrozenDict>::downcast(source.literal_owner()).expect("compact source");
    let grow = count > target.compact_capacity();
    // Reuse the immutable keys of the source; only value words are copied.
    let values = if grow {
        buffer_values(rt, count, target.mutations().wrapping_add(count as u64))?
    } else { target.string_values() };
    // SAFETY: different receivers and no callbacks; `values` has room for all keys.
    unsafe { ptr::copy_nonoverlapping(source.string_values(), values, count) };
    if grow { install_values(target, values); }
    else if target.external_values() { advance_epoch(target, count as u64); }
    publish(rt, target, template, target.external_values());
    Ok(true)
}

fn merge_spread(rt: &mut Rt, target: Gc<Dict>, source: Gc<Dict>) -> PyResult<bool> {
    let former = target.used();
    let added = source.used();
    if added <= 4 || former + added > MAX_JS_SHAPE_KEYS || source.entries_len() > 128 || target == source {
        return Ok(false);
    }
    let proof = if source.shape.get() != 0 {
        SpreadSource::Shape(shape_id(source))
    } else {
        let version = super::keys_version(rt, source);
        if version == 0 { return Ok(false); }
        SpreadSource::Version(version)
    };
    let key = (shape_id(target), proof);
    if !rt.shared.get().literal_shapes.spreads.contains_key(&key) {
        let plans = &mut rt.shared.get_mut().literal_shapes.spreads;
        if plans.len() == MAX_JS_TEMPLATES || plans.try_reserve(1).is_err() { return Ok(false); }
        let mut names = [Value::NONE; MAX_JS_SHAPE_KEYS];
        for (i, name) in names[..former].iter_mut().enumerate() {
            *name = target.key_table().entry_unhashed(i).key;
        }
        let mut slots = Vec::new();
        if slots.try_reserve_exact(added).is_err() { return Ok(false); }
        let mut count = former;
        for i in 0..source.entries_len() {
            let name = source.key_table().entry_unhashed(i).key;
            if name.is_missing() { continue; }
            let to = super::find_fast(rt, target, name).expect("raw string spread").unwrap_or_else(|| {
                names[count] = name;
                count += 1;
                count - 1
            });
            slots.push((i as u8, to as u8));
        }
        let Some(template) = shared_js_template(rt, names[..count].iter().copied())? else { return Ok(false); };
        rt.shared.get_mut().literal_shapes.spreads.insert(key, SpreadPlan { template, slots: slots.into_boxed_slice() });
    }

    let template = rt.shared.get().literal_shapes.spreads[&key].template;
    let count = FrozenDict::table(template).used();
    let grow = count > target.compact_capacity();
    let values = if grow {
        buffer_values(rt, count, target.mutations().wrapping_add((count - former) as u64))?
    } else {
        target.string_values()
    };
    // SAFETY: there are no guest callbacks, `values` is private to target or fresh,
    // and the live template positions (and exact materialized source version) are fixed.
    unsafe {
        if grow { ptr::copy_nonoverlapping(target.string_values(), values, former); }
        for &(from, to) in &*rt.shared.get().literal_shapes.spreads[&key].slots {
            values.add(usize::from(to)).write(source.value_ptr(usize::from(from)).read());
        }
    }
    if grow { install_values(target, values); }
    else if target.external_values() { advance_epoch(target, (count - former) as u64); }
    if former == count { rt.barrier(target); }
    else { publish(rt, target, template, target.external_values()); }
    Ok(true)
}

/// Copies the selected exact strings of an already validated spread/rest source
/// in source order. An empty compact target gets a shared key template; large
/// results and exhausted shape budgets use a suitably sized private table.
pub fn seed_spread_entries(
    rt: &mut Rt, target: Gc<Dict>, source: Gc<Dict>, kept: usize, keep: impl Fn(Value) -> bool,
) -> PyResult<bool> {
    if target == source || target.used() != 0 { return Ok(false); }
    if target.mode.get() == MODE_INLINE {
        if target.shape.get() == 0 { return Ok(false); }
        if kept <= MAX_JS_SHAPE_KEYS {
            let mut indices = [0; MAX_JS_SHAPE_KEYS];
            let mut count = 0;
            for i in 0..source.entries_len() {
                let key = source.key_table().entry_unhashed(i).key;
                if !key.is_missing() && keep(key) {
                    indices[count] = i;
                    count += 1;
                }
            }
            if count == 0 { return Ok(true); }
            let indices = &indices[..count];
            if let Some(template) = shared_js_template(rt, indices.iter().map(|&i| source.key_table().entry_unhashed(i).key))? {
                let external = count > target.compact_capacity();
                let values = if external { buffer_values(rt, count, count as u64)? } else { target.inline_values() };
                // SAFETY: both dicts remain rooted, and no callbacks may run during
                // the template or buffer allocation. Only the live slots selected above are copied.
                unsafe {
                    for (i, &entry) in indices.iter().enumerate() {
                        values.add(i).write(source.value_ptr(entry).read());
                    }
                }
                if external { install_values(target, values); }
                publish(rt, target, template, external);
                return Ok(true);
            }
        }
        if kept <= target.compact_capacity() { return Ok(false); }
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
    if !(if JS { mutable_shape(dict) } else { can_transition(dict) })
        || rt.is_lazy_import(value) || (!JS && !string::is_interned(text))
    {
        return Ok(false);
    }
    let key = text.value(rt);
    let canonical = if JS { intern::existing(rt, text) } else { Some(key) };
    let cached = canonical.and_then(|key| cached_edge(rt, dict, key));
    if let Some(next) = cached {
        let added = if can_transition(dict) { apply_transition(rt, dict, next, value) }
            else { JS && grow_transition(rt, dict, next, value)? };
        if JS && added && string::is_interned(text) { add_site(rt).set(Some((key, next))); }
        return Ok(added);
    }
    let count = dict.used();
    let limit = if JS { MAX_JS_TRANSITIONS } else { MAX_PY_TRANSITIONS };
    let width = if JS { MAX_JS_SHAPE_KEYS } else { DYNAMIC_CAPACITY };
    if rt.heap().alloc_observed() || count >= width
        || rt.shared.get().literal_shapes.transitions.len() >= limit
    {
        return Ok(false);
    }
    let from = shape_id(dict);
    // The receiver roots all prefix keys; the added key becomes part of the
    // frozen template. Only a cold edge scans the prefix spelling.
    let added = match canonical { Some(key) => key, None => intern::intern(rt, text)? };
    let keys = Gc::<FrozenDict>::downcast(dict.literal_owner()).expect("compact source");
    let table = FrozenDict::table(keys);
    let result = literal_template(rt, (0..count + 1).map(|i| {
        if i == count { added } else { table.entry_unhashed(i).key }
    }))?;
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
        } else if edges.len() < limit && edges.try_reserve(1).is_ok() {
            template.transition_from.set(from);
            edges.insert(edge, template);
            Some(template)
        } else {
            None
        };
        if let Some(next) = next {
            let changed = if can_transition(dict) { apply_transition(rt, dict, next, value) }
                else { JS && grow_transition(rt, dict, next, value)? };
            if changed {
                if JS { add_site(rt).set(Some((canonical, next))); }
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// A deletion transition builds the remaining ordered keys once. Only the values
/// after the gap move; re-adding that key consequently appends it.
pub(super) fn try_delete(rt: &mut Rt, dict: Gc<Dict>, key: Value) -> PyResult<bool> {
    if !mutable_shape(dict) || dict.used() > MAX_JS_SHAPE_KEYS || rt.heap().alloc_observed() {
        return Ok(false);
    }
    let Some(text) = Gc::<Str>::exact(key) else { return Ok(false); };
    let shape = shape_id(dict);
    let Some(index) = shape_index(rt, dict, shape, text) else { return Ok(false); };
    let count = dict.used();
    let edge = (shape, index as u8);
    let source = Gc::<FrozenDict>::downcast(dict.literal_owner()).expect("compact source");
    let table = FrozenDict::table(source);
    let remaining = (0..count - 1).map(|i| table.entry_unhashed(i + usize::from(i >= index)).key);
    let known = rt.shared.get().literal_shapes.deletions.get(&edge).copied();
    let next = if let Some(next) = known {
        let target = FrozenDict::table(next);
        if source.literal_flags.get() & next.literal_flags.get() & INTERNED_KEYS == 0
            && !remaining.enumerate().all(|(i, key)| key == target.entry_unhashed(i).key)
        {
            return Ok(false);
        }
        next
    } else {
        let deletes = &mut rt.shared.get_mut().literal_shapes.deletions;
        if deletes.len() == MAX_JS_TEMPLATES || deletes.try_reserve(1).is_err() { return Ok(false); }
        let next = Gc::<FrozenDict>::downcast(literal_template(rt, remaining)?).expect("compact template");
        if next.literal_shape.get() == 0 { return Ok(false); }
        rt.shared.get_mut().literal_shapes.deletions.insert(edge, next);
        next
    };
    let trailing = count - index - 1;
    if dict.external_values() {
        let values = dict.string_values();
        // SAFETY: the source and destination are overlapping ranges of live slots.
        unsafe { values.add(index + 1).copy_to(values.add(index), trailing) };
        advance_epoch(dict, 1);
    } else {
        // An inline receiver's epoch was just its count. A deletion can repeat
        // a count, so give it an independent epoch before allowing further edits.
        let next_values = buffer_values(rt, count - 1, dict.mutations().wrapping_add(1))?;
        let values = dict.inline_values();
        // SAFETY: the disjoint new allocation fits the dense array after deletion.
        unsafe {
            ptr::copy_nonoverlapping(values, next_values, index);
            ptr::copy_nonoverlapping(values.add(index + 1), next_values.add(index), trailing);
        }
        install_values(dict, next_values);
    }
    publish(rt, dict, next, true);
    Ok(true)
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
