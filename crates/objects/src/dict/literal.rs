//! Static object literals: one immutable key/index table, one value word per property.

use core::mem;
use core::ptr;
use std::collections::HashMap;

use abi::Value;

use super::{
    Dict, FrozenDict, KEYS_UNCACHEABLE, MODE_COLLISIONS, MODE_INLINE, MODE_TEMPLATE, allocate_table,
    frozen, index_width, new_with_type, reserve_strings, setitem,
};
use crate::string::{self, Str};
use crate::{BuiltinType, Exc, Gc, PyResult, Rt, Type, intern};

/// Bound the retained spelling data as well as the number of IDs. These are optimization
/// hints: a layout that doesn't fit still gets a fully functional template and dictionary.
const MAX_SHAPE_WORDS: usize = 1 << 20;
/// Largest compact static literal; wider objects retain ordinary dictionary storage.
pub const MAX_INLINE_VALUES: usize = 255;
// An empty JS literal or constructor receiver reserves these words (not a hash table).
// Full literals and receivers past the limit materialize on the next structural write.
const DYNAMIC_CAPACITY: usize = 8;
const MAX_TRANSITIONS: usize = 512;

#[derive(Default)]
pub(crate) struct ShapeIds {
    ids: HashMap<Box<[u32]>, u16>,
    words: usize,
    scratch: Vec<u32>,
    /// Each destination template roots its exact interned add-key, so the address in the
    /// map key cannot be recycled. Unlike spelling IDs, these GC roots are bounded tightly.
    transitions: HashMap<(u16, usize), Gc<FrozenDict>>,
    empty: Option<Gc<FrozenDict>>,
}

impl ShapeIds {
    pub(crate) fn report(&self, roots: &mut gc::Roots<'_>) {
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
        let count = table.used.get();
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
        if self.words + words > MAX_SHAPE_WORDS || self.ids.try_reserve(1).is_err() {
            return 0;
        }
        self.words += words;
        self.ids.insert(mem::take(key).into_boxed_slice(), id);
        id
    }
}

/// Builds an exact frozen template from already rooted, ordered, distinct string keys.
/// Its values are `None`; its string entries are dense, starting at zero. Only its shape ID
/// (not its keys version) is shared with other literals of the same layout.
pub fn literal_template(
    rt: &mut Rt,
    names: impl ExactSizeIterator<Item = Value>,
) -> PyResult<Value> {
    let ty = rt.ty(BuiltinType::FrozenDict);
    let template = frozen::allocate(rt, ty)?;
    let table = FrozenDict::table(template);
    reserve_strings(rt, table, names.len())?;
    for (i, name) in names.enumerate() {
        let Some(text) = Gc::<Str>::exact(name) else {
            return Err(rt.raise(Exc::SystemError, "non-string object literal key"));
        };
        let name = if string::is_interned(text) {
            name
        } else {
            intern::intern(rt, text)?
        };
        setitem(rt, table, name, Value::NONE)?;
        if table.used.get() == i {
            return Err(rt.raise(Exc::SystemError, "duplicate object literal key"));
        }
    }
    let shape = rt.shared.get_mut().literal_shapes.intern(table);
    if shape != 0 {
        template.literal_shape.set(shape);
        table.mode.set(table.mode.get() | MODE_TEMPLATE);
        if table.used.get() == 0 {
            rt.shared.get_mut().literal_shapes.empty.get_or_insert(template);
        }
    }
    Ok(template.value(rt))
}

/// Initializers for an exact compact literal. The owner must be rooted while the plan is
/// used: `indices` is a borrowed pointer into its frozen buffer, not a collector root.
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
    /// Shared hash table's bucket count.
    pub slots: usize,
    /// Shared, read-only compact bucket indices. Never write through this pointer.
    pub indices: *mut u8,
    /// Mode initializer (inline with the template's collision flag).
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
    let count = table.used.get();
    let capacity = if count == 0 { DYNAMIC_CAPACITY } else { count };
    Some(LiteralPlan {
        bytes: Dict::INLINE_VALUES_OFFSET + capacity * size_of::<Value>(),
        count,
        capacity,
        template: Value::heap(abi::Kind::Obj, template.as_ptr()),
        slots: table.slots.get(),
        indices: table.indices.get(),
        mode: MODE_INLINE | (table.mode.get() & MODE_COLLISIONS),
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
    let entries = unsafe {
        (*dict.header_ptr().as_ptr()).set_aux(plan.capacity as u32);
        let owner = dict.as_ptr().add(1).cast::<Value>();
        owner.write(plan.template);
        let entries = owner.add(1);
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
        entries
    };
    dict.entries.set(entries);
    dict.indices.set(plan.indices);
    dict.slots.set(plan.slots);
    dict.used.set(plan.count);
    dict.entries_len.set(plan.count);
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
/// normal mutation path; the leaf transition neither invokes callbacks nor allocates.
#[inline]
fn can_transition(dict: Gc<Dict>) -> bool {
    dict.shape.get() != 0
        && dict.mode.get() & (MODE_INLINE | super::MODE_JIT | super::MODE_WATCHED) == MODE_INLINE
        && dict.used.get() < dict.header().aux() as usize
}

/// Cached target of adding this exact interned key. A hit proves absence on the old
/// shape, including when another literal allocation has the same ordered key spellings.
pub fn lookup_js_transition(rt: &Rt, dict: Gc<Dict>, key: Value) -> Option<Gc<FrozenDict>> {
    if !can_transition(dict) || !key.is_str() {
        return None;
    }
    let key = intern::existing(rt, Gc::<Str>::exact(key)?)?;
    rt.shared.get().literal_shapes.transitions.get(&(dict.shape.get(), key.addr())).copied()
}

/// Installs a cached target shape and appends a value without a probe, allocation or
/// callback. On a mismatch (including a full, watched, lazy or materialized receiver)
/// nothing is written. This is also the runtime guard for compiled JS add-property stores.
pub fn apply_js_transition(rt: &Rt, dict: Gc<Dict>, template: Gc<FrozenDict>, value: Value) -> bool {
    if !can_transition(dict)
        || template.transition_from.get() != dict.shape.get()
        || rt.is_lazy_import(value)
    {
        return false;
    }
    let target = FrozenDict::table(template);
    let index = dict.used.get();
    let count = index + 1;
    if target.used.get() != count || template.literal_shape.get() == 0 {
        return false;
    }
    // SAFETY: the guard proves this object has inline storage and an unused value word.
    // Both writes precede the new count; the GIL and absence of safepoints make this
    // publication indivisible. A full barrier covers BOTH the new owner and the value.
    unsafe {
        dict.as_ptr().add(1).cast::<Value>().write(template.value(rt));
        dict.entries.get().add(index).write(value);
    }
    dict.indices.set(target.indices.get());
    dict.slots.set(target.slots.get());
    dict.mode.set(MODE_INLINE | (target.mode.get() & MODE_COLLISIONS));
    dict.used.set(count);
    dict.entries_len.set(count);
    dict.changed(rt);
    dict.shape.set(template.literal_shape.get());
    rt.barrier(dict);
    true
}

/// JS own-property assignment, after prototype/accessor semantics have selected an
/// ordinary mapping write. Only JS callers learn bounded add-property transitions;
/// arbitrary Python writes continue to use the normal mutating dict API.
pub fn set_js_property(rt: &mut Rt, dict: Gc<Dict>, key: Value, value: Value) -> PyResult<()> {
    if rt.is_lazy_import(value) {
        setitem(rt, dict, key, value)?;
        dict.set_keys_version(rt, KEYS_UNCACHEABLE);
        return Ok(());
    }
    if !can_transition(dict) || !key.is_str() {
        return setitem(rt, dict, key, value);
    }
    if let Some(next) = lookup_js_transition(rt, dict, key)
        && apply_js_transition(rt, dict, next, value)
    {
        return Ok(());
    }
    let text = Gc::<Str>::exact(key).expect("exact string tag");
    if let Some(index) = super::str_entry(dict, text) {
        super::set_entry_value(rt, dict, index, value);
        return Ok(());
    }
    let count = dict.used.get();
    if count >= DYNAMIC_CAPACITY
        || rt.shared.get().literal_shapes.transitions.len() >= MAX_TRANSITIONS
    {
        return setitem(rt, dict, key, value);
    }
    let from = dict.shape.get();
    // Counts are small by construction. The stack window roots the names while building
    // the template; no hash-table borrow is retained across any GC allocation.
    let mut names = [Value::NONE; DYNAMIC_CAPACITY];
    for (i, name) in names[..count].iter_mut().enumerate() {
        *name = dict.entry_unhashed(i).key;
    }
    names[count] = key;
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
            && apply_js_transition(rt, dict, next, value)
        {
            return Ok(());
        }
    }
    setitem(rt, dict, key, value)
}

/// Instantiates already rooted values in an exact mutable dict with independent storage. Check
/// the format even for a `FrozenDict`: a Python-created one may have general keys, holes
/// from a table clone, or a different arity. A dense exact-string table works without an
/// assigned shape (including when the runtime's ID budget is exhausted).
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
        || source.entries_len.get() != count
        || source.used.get() != count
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
        let slots = source.slots.get();
        let width = index_width(slots);
        let (entries, indices) = allocate_table(rt, slots, 2, width)?;
        let collisions = source.mode.get() & MODE_COLLISIONS;
        let flags = if collisions == 0 { 0 } else { slots };
        // SAFETY: both tables have `slots` buckets of this width. When collisions are
        // tracked, the preceding flag bytes are initialized too and copied with them.
        unsafe {
            ptr::copy_nonoverlapping(
                source.indices.get().sub(flags),
                indices.as_ptr().sub(flags),
                flags + slots * width,
            );
        }
        let mut lazy = false;
        let keys = source.entries.get();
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
        dict.indices.set(indices.as_ptr());
        dict.entries.set(entries.as_ptr());
        dict.slots.set(slots);
        dict.mode.set(collisions);
        dict.entries_len.set(count);
        dict.used.set(count);
        dict.usable.set(source.usable.get());
        if lazy {
            dict.keys_version.set(KEYS_UNCACHEABLE);
        }
        // Installing a new buffer requires a full-owner barrier, not a per-entry barrier.
        rt.barrier(dict);
    }
    Ok(dict.value(rt))
}
