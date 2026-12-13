//! Compact insertion-ordered dictionaries, live views, and read-only mapping proxies.

use core::cell::Cell;
use core::hint::cold_path;
use core::ptr::{NonNull, null_mut};

use abi::{GcHeader, ObjKind, Value};
use gc::Tracer;

use crate::attribute;
use crate::compare;
use crate::error::{ErrArg, Exc, PyResult, Raised};
use crate::float;
use crate::hashing;
use crate::int;
use crate::intern;
use crate::repr::repr as object_repr;
use crate::string::{self, Str};
use crate::{
    BuiltinType, Gc, HeapObject, InstanceLayout, Name, Rt, Slot, Type, ValueCell, call, tuple,
};

mod frozen;
mod index;
mod literal;
mod plain;
mod methods;
mod proxy;
mod views;

#[cfg(test)]
mod cache_tests;

pub use frozen::{FrozenDict, frozen_from_dict, frozen_storage, storage};
pub(crate) use frozen::image_rehash as frozen_image_rehash;
use index::width as index_width;
pub(crate) use literal::{ShapeIds, ShapeImage};
pub use plain::{NAMED_ABSENT, layout as plain_layout, named_indices};
pub use literal::{
    LiteralPlan, MAX_INLINE_VALUES, MAX_JS_SHAPE_KEYS, apply_transition, blank_literal, compact_named_indices, from_literal_template,
    from_literal_descriptor_window, from_literal_window, literal_descriptor, literal_indices,
    literal_template, try_literal_template, lookup_js_transition, lookup_transition, new_dynamic_with_type,
    ordered_literal_keys, prepared_literal_plan, register_js_symbol_type, seed_literal_spread, seed_spread_entries,
    set_js_property, shape_excludes, share_accessors, shared_js_template, try_from_literal_template, try_literal_pair,
    MAX_SHARED_ACCESSORS, define_accessor, takes_defined_accessor,
};
pub use views::new_view;

/// The dict storage of a receiver whose active slot is the original dict implementation.
#[inline]
pub fn base_slot(rt: &Rt, value: Value, slot: Slot) -> Option<Gc<Dict>> {
    let mapping = Gc::<Dict>::downcast(value)?;
    let base = rt.ty(BuiltinType::Dict).slot(slot)?;
    (mapping.ty().slot(slot) == Some(base)).then_some(mapping)
}

const EMPTY: usize = usize::MAX;
const DUMMY: usize = usize::MAX - 1;

#[derive(Clone, Copy)]
enum EntryKind {
    Strings,
    General,
}

#[derive(Clone, Copy)]
struct Entry {
    hash: i64,
    key: Value,
    value: Value,
}

const HOLE: Entry = Entry {
    hash: 0,
    key: Value::MISSING,
    value: Value::MISSING,
};

const fn entry_capacity(slots: usize) -> usize {
    slots / 3 * 2 + (slots % 3) * 2 / 3
}

/// A complete literal layout, or the string-key projection of one with a symbol suffix.
#[repr(transparent)]
pub struct DictShape(Cell<u16>);

impl DictShape {
    /// High bit of the physical shape word: the detached table also contains
    /// symbol entries. Only its string slots still use the compact values.
    pub const SYMBOL_SUFFIX: u16 = 1 << 15;
    /// The string slots live in an owned buffer, not in the object's tail.
    pub const EXTERNAL_VALUES: u16 = 1 << 14;

    /// A materialized exact dict checked for ordinary named JS access. Unlike an
    /// inline shape this says nothing about the position or presence of any key.
    pub const PLAIN_TABLE: u16 = Self::SYMBOL_SUFFIX;

    /// True when the physical shape word is exactly the plain-table marker, i.e. a
    /// materialized exact dict with ordinary JS string property lookup.
    #[inline(always)]
    pub const fn plain_table(&self) -> bool {
        self.0.get() == Self::PLAIN_TABLE
    }

    /// Foreign metadata may have changed without editing this dict's own keys.
    pub fn forget_plain_table(&self) {
        if self.plain_table() {
            self.set(0);
        }
    }

    /// Complete immutable key layout and storage kind; zero for symbol suffixes or tables.
    #[inline(always)]
    pub const fn get(&self) -> u16 {
        let bits = self.0.get();
        if bits < Self::SYMBOL_SUFFIX { bits } else { 0 }
    }

    /// Layout and value storage of the exact strings, independent of a JS symbol suffix.
    #[inline(always)]
    pub const fn strings(&self) -> u16 {
        self.0.get() & !Self::SYMBOL_SUFFIX
    }

    #[inline(always)]
    const fn projected(&self) -> bool {
        self.0.get() > Self::SYMBOL_SUFFIX
    }

    #[inline(always)]
    const fn external(&self) -> bool {
        self.0.get() & Self::EXTERNAL_VALUES != 0
    }

    #[inline(always)]
    fn set(&self, value: u16) {
        self.0.set(value);
    }
}

/// An ordered mapping with compact bucket indices and either string or general entries.
#[repr(C)]
pub struct Dict {
    header: GcHeader,
    /// Layout, collision and dependency flags; see the `MODE_*` constants.
    mode: Cell<u8>,
    /// C API watch mask while `MODE_WATCHED`, otherwise a shared named-layout id
    /// *only* while shape == `PLAIN_TABLE`. Neither use overlaps the other's guard.
    watchers: Cell<u8>,
    /// A nonzero literal shape identifies the ordered string keys and their entry indices
    /// within this runtime, NOT the dict or its storage. Zero is never a cache hit.
    pub shape: DictShape,
    /// The keys version caches guard on: unique within this runtime among dicts and types,
    /// assigned by [`keys_version`] when a cache asks after a key or storage change. Readers
    /// that only compare a recorded nonzero version may load it directly; 0 (changed since,
    /// or never asked) and `u32::MAX` (uncacheable) never match one.
    pub keys_version: Cell<u32>,
}

// Only this common prefix is present in every Dict. At offset size_of::<Dict>() an
// ordinary allocation embeds Table; a compact allocation has a descriptor word followed
// by its own value slots (or a pointer to them). FrozenDict always embeds Table too.
#[repr(C)]
#[derive(Default)]
struct Table {
    used: Cell<usize>,
    entries_len: Cell<usize>,
    first: Cell<usize>,
    usable: Cell<usize>,
    slots: Cell<usize>,
    indices: Cell<*mut u8>,
    entries: Cell<*mut Value>,
    mutations: Cell<u64>,
    /// Optional foreign object metadata, traced independently of the Python entries.
    metadata: Cell<Option<Gc<Dict>>>,
}

// The pointer in a growable compact dict points at the values, immediately after this
// header. The buffer root is the header, not the interior pointer.
#[repr(C)]
#[derive(Clone, Copy)]
struct CompactValues {
    capacity: usize,
    mutations: u64,
}

// SAFETY: C layout, header first, zero cells are valid; the storage buffer and all live
// entries are traced.
unsafe impl HeapObject for Dict {
    const KIND: ObjKind = ObjKind::Dict;

    fn trace(&self, tracer: &mut Tracer) {
        if self.external_values() {
            tracer.buffer(self.compact_buffer());
        }
        if self.inline() {
            // The template owns all key words, flags, count and indices.
            tracer.shared_owner(self.literal_owner());
            let count = self.key_table().embedded().used.get();
            // SAFETY: the owner's live prefix is initialized before publishing the
            // layout. The spare capacity is never visited.
            let values = unsafe { core::slice::from_raw_parts(self.string_values(), count) };
            tracer.values(&values[tracer.item_range(count)]);
            return;
        }
        // One heap buffer holds the entries, dependency bytes and buckets (`rebuild`).
        let Some(table) = self.private_table() else { return };
        if self.has_embedded_table() {
            tracer.buffer(table.entries.get());
        } else {
            // Detached metadata is the beginning of the combined buffer; `entries`
            // points inside it and is not itself a buffer root.
            tracer.buffer(core::ptr::from_ref(table).cast_mut());
        }
        if let Some(metadata) = table.metadata.get() {
            tracer.object(metadata.as_ptr());
        }
        if !self.general() {
            let range = tracer.item_range(table.entries_len.get());
            if !range.is_empty() {
                // String-only entries contain exactly two Values (no hash word).
                // A deleted entry has MISSING in both words. Keep their original
                // key/value order for census and incremental card scans.
                let start = table.entries.get().wrapping_add(2 * range.start);
                // SAFETY: each of these initialized entries belongs to this table.
                tracer.values(unsafe { core::slice::from_raw_parts(start, 2 * range.len()) });
            }
            return;
        }
        let range = tracer.item_range(table.entries_len.get());
        if range.len() < 2 * gc::SKIP_BLOCK {
            // A small table (an instance's attributes) takes the plain loop.
            for index in range {
                let entry = self.entry_unhashed(index);
                if !entry.key.is_missing() {
                    tracer.value(entry.key);
                    tracer.value(entry.value);
                }
            }
            return;
        }
        // SAFETY: general entries are three initialized words each (hash, key, value), and
        // the visited range lies within the table's initialized entries.
        let entries = unsafe {
            core::slice::from_raw_parts(
                table.entries.get().cast::<[Value; 3]>().add(range.start),
                range.len(),
            )
        };
        let mut index = range.start;
        // A block whose keys and values are all immediates (an int-keyed table of numbers,
        // deleted entries) reports nothing: tested whole first. A projected entry's key is a
        // str, so its block takes the exact path, which reads the projected value.
        for block in entries.chunks(gc::SKIP_BLOCK) {
            // A block starting with a heap key or value is reported without the test, so
            // tables of objects pay one comparison per block for the skip.
            if block[0][1].is_heap() || block[0][2].is_heap() || gc::any_heap_in::<3, 1>(block) {
                for index in index..index + block.len() {
                    let entry = self.entry_unhashed(index);
                    if !entry.key.is_missing() {
                        tracer.value(entry.key);
                        tracer.value(entry.value);
                    }
                }
            }
            index += block.len();
        }
    }

    fn size(&self) -> usize {
        // `aux` is the original inline capacity, even after clear/materialization.
        match self.header.aux() {
            0 => Self::ORDINARY_SIZE,
            n => Self::INLINE_VALUES_OFFSET + n as usize * size_of::<Value>(),
        }
    }
}

/// [`Dict::keys_version`] of a dict whose keys changed since a cache last asked: the next
/// [`keys_version`] call assigns a fresh version. Never a cache hit.
const KEYS_UNVERSIONED: u32 = 0;
/// [`Dict::keys_version`] of a dict no cache may guard: watched, or holding a lazy-import
/// value stored since its last key change. Never a cache hit ([`Rt::new_type_version`]
/// never issues it).
pub const KEYS_UNCACHEABLE: u32 = u32::MAX;

/// The keys version a cache records for `dict`, assigned now when the keys changed since
/// the last call.
///
/// 0 when `dict` must not be cached (watched, a lazy-import value stored, or
/// the version counter exhausted).
///
/// Equal nonzero versions mean the same dict with the same keys at the same entry
/// positions. Versions come from the type-version counter only when a cache asks, so a
/// program that changes many dicts without caching them never exhausts it.
pub fn keys_version(rt: &mut Rt, dict: Gc<Dict>) -> u32 {
    match dict.keys_version.get() {
        KEYS_UNCACHEABLE => {
            cold_path();
            0
        }
        KEYS_UNVERSIONED => {
            cold_path();
            let version = rt.new_type_version();
            dict.keys_version.set(version);
            version
        }
        version => version,
    }
}

/// The epoch of `dict`'s keys and storage, which iterators compare: it moves with every key
/// inserted or removed and every rebuild, never back, and draws no version (unlike
/// [`keys_version`]), so a native loop may take one from each fresh object it is handed.
/// Equal epochs read from one dict mean it holds the same keys.
pub fn keys_epoch(dict: Gc<Dict>) -> u64 {
    dict.mutations()
}

/// A record of `dict`'s keys for [`keys_unchanged`]: whether a loop over its items that ran
/// Python code (an update from it) saw its keys change.
#[derive(Clone, Copy, Debug)]
pub struct KeysSnapshot {
    version: u32,
    len: usize,
}

/// Records `dict`'s keys now; see [`KeysSnapshot`].
pub fn keys_snapshot(rt: &mut Rt, dict: Gc<Dict>) -> KeysSnapshot {
    KeysSnapshot {
        version: keys_version(rt, dict),
        len: len(dict),
    }
}

/// Whether `dict`'s keys are as `snapshot` recorded them: the same keys version, or for a
/// dict without one (watched, or the counter exhausted) the same size, as CPython checks.
pub fn keys_unchanged(dict: Gc<Dict>, snapshot: KeysSnapshot) -> bool {
    if snapshot.version == 0 {
        len(dict) == snapshot.len
    } else {
        dict.keys_version.get() == snapshot.version
    }
}

/// Makes every cache recorded for `dict`'s keys miss (a dict becoming an instance's
/// `__dict__`): a fresh version is assigned when a cache next asks.
pub fn invalidate_keys_version(rt: &Rt, dict: Gc<Dict>) {
    if dict.keys_version.get() != KEYS_UNCACHEABLE {
        dict.set_keys_version(rt, KEYS_UNVERSIONED);
    }
}

/// [`invalidate_keys_version`] for a change of what is recorded about `dict`'s keys alone
/// (JavaScript descriptor metadata: a key's attributes, the prototype, extensibility), which
/// moves no entry and changes no value: compiled loads of its entries stay valid
/// ([`crate::JitDepChange::EntriesKept`]). An accessor is no such change (its entry's value
/// is not the property's): it goes through [`invalidate_keys_version`] first.
pub fn invalidate_keys_metadata(rt: &Rt, dict: Gc<Dict>) {
    if dict.keys_version.get() == KEYS_UNCACHEABLE {
        return;
    }
    if dict.keeps_entries_for_jit() {
        dict.report_entries_kept(rt, |dict| dict.set_keys_version(rt, KEYS_UNVERSIONED));
    } else {
        dict.set_keys_version(rt, KEYS_UNVERSIONED);
    }
}

/// [`Dict::mode`] bit: entries carry their hash (any key that is not an exact `str`).
pub const MODE_GENERAL: u8 = 1;
/// [`Dict::mode`] bit: the dict has watcher bits, so every mutation reports to the hook.
pub const MODE_WATCHED: u8 = 2;
/// [`Dict::mode`] bit: compiled code depends on this dict's keys version
/// ([`watch_keys_for_jit`]); the next change of the version reports to the JIT.
pub const MODE_JIT: u8 = 4;
/// [`Dict::mode`] bit: an insertion probed past another bucket; flags are initialized.
pub const MODE_COLLISIONS: u8 = 8;
/// A complete compact dict's values are in an owned buffer. Shares the collision
/// bit, since only the frozen key template can have collisions in this mode.
pub const MODE_BUFFERED_VALUES: u8 = MODE_COLLISIONS;
/// The allocation uses inline value words.
///
/// Alone this means a shared frozen template; together with `MODE_DETACHED` only the string
/// prefix is inline. The latter combination also routes structural writes through the slow
/// path without taxing ordinary inserts.
pub const MODE_INLINE: u8 = 16;
/// The embedded dictionary of a sealed literal template.
pub const MODE_TEMPLATE: u8 = 32;
/// This receiver was allocated compact and no longer has a shared key owner. Its
/// descriptor points to private table metadata, or is null after allocation-free clear.
pub const MODE_DETACHED: u8 = 64;
/// JavaScript property operations consult auxiliary descriptor or prototype state in the
/// private table ([`metadata`]); such a receiver never takes a raw read cache.
pub const MODE_METADATA: u8 = 128;

/// Traced auxiliary JavaScript property state, absent on ordinary dictionaries.
#[inline]
pub fn metadata(dict: Gc<Dict>) -> Option<Gc<Dict>> {
    dict.attached_metadata()
}

/// Attaches property state, materializing the receiver's table when it still shares a
/// frozen template's. Existing shape and entry guards can no longer use this receiver.
///
/// `metadata` may stay a literal sharing its keys: a removal from `dict` edits the attached
/// table where it cannot fail ([`forget_metadata_key`]), which for shared keys empties the
/// literal or leaves `None` for the key.
///
/// # Errors
/// Allocation errors while materializing the receiver's entries.
pub fn set_metadata(rt: &mut Rt, dict: Gc<Dict>, metadata: Gc<Dict>) -> PyResult<()> {
    debug_assert!(dict.attached_metadata().is_none());
    if dict.inline() {
        // Inline receivers own only their value words; keys, flags and buckets belong to
        // the shared template, which must never carry one receiver's metadata. Its index
        // is copied as it stands rather than hashed again.
        clone_table(rt, dict, dict)?;
    } else if dict.private_table().is_none() {
        // An allocation-free clear dropped the table, and with it the metadata's home;
        // install an empty private table rather than leaving a null descriptor.
        rebuild(rt, dict, 0, EntryKind::Strings)?;
    }
    dict.writable().metadata.set(Some(metadata));
    dict.mode.set(dict.mode.get() | MODE_METADATA);
    invalidate_keys_metadata(rt, dict);
    rt.barrier(dict);
    Ok(())
}

/// Whether `dict`'s descriptor table is its literal template's, shared with every receiver
/// of the template: an accessor literal, or an object given its accessors by
/// [`define_accessor`], that nothing has changed otherwise. Such a table is read-only; a
/// writer takes [`own_metadata`] first.
#[inline]
pub fn metadata_shared(dict: Gc<Dict>) -> bool {
    dict.shares_metadata()
}

/// The version naming the complete layout of an accessor literal that still shares its
/// template's descriptors ([`metadata_shared`]): the keys, their entry positions and which
/// of them are accessors, the same for every receiver of the template. 0 for any other
/// dict, or when the version counter ran out.
///
/// A cache may key what it learned about a *name* on one such receiver by this version and
/// apply it to another, reading the value where that receiver keeps it
/// ([`shared_layout_value`]). It is
/// not the receiver's keys version: that stays uncacheable, because an inline receiver
/// without a shape id has no private table, and every path that pairs a keys version with
/// loads from `Table` (compiled code above all) would read its owner word as one.
#[inline]
pub fn shared_layout_version(dict: Gc<Dict>) -> u32 {
    // One test of the mode: the name cache asks on every read of an uncacheable dict.
    const SHARED: u8 = MODE_METADATA | MODE_INLINE;
    if dict.mode.get() & (SHARED | MODE_DETACHED) != SHARED {
        return 0;
    }
    // SAFETY: an inline dict's owner is its traced template, which starts with its `Dict`.
    unsafe { (*dict.literal_owner().as_ptr::<Dict>()).keys_version.get() }
}

/// The value word of entry `index` of a receiver sharing its template's layout, inline or
/// in the receiver's buffer.
///
/// # Safety
/// [`shared_layout_version`] of `dict` is nonzero and `index` is an entry of the layout it
/// names.
#[inline(always)]
pub unsafe fn shared_layout_value(dict: Gc<Dict>, index: u32) -> Value {
    // SAFETY: the layout gives every entry one initialized word; a buffered receiver's
    // first inline word is its buffer.
    unsafe {
        let values = if dict.mode.get() & MODE_BUFFERED_VALUES != 0 {
            dict.inline_values().cast::<*mut Value>().read()
        } else {
            dict.inline_values()
        };
        values.add(index as usize).read()
    }
}

/// The owner of a receiver that still shares its template's descriptors and has nothing
/// else about it (no watcher, no compiled dependency): the accessor form of its template.
/// A receiver whose mode byte is [`SHARED_ACCESSOR_MODE`], with or without
/// [`MODE_BUFFERED_VALUES`], and whose owner word is this value has the template's keys at
/// the template's entry numbers, one value word each (inline, or in its buffer with that
/// bit), and the accessors the template's descriptors name. No word is a lazy import: a
/// store of one gives the receiver its own table first (`replace_value`).
#[inline]
pub fn shared_layout_owner(dict: Gc<Dict>) -> Option<Value> {
    (dict.mode.get() & !MODE_BUFFERED_VALUES == SHARED_ACCESSOR_MODE).then(|| dict.literal_owner())
}

/// Whether every receiver of the shared layout `owner` ([`shared_layout_owner`]) keeps its
/// value words inline (mode byte [`SHARED_ACCESSOR_MODE`] exactly): an accessor literal's
/// layout, as against one `Object.defineProperty` led to.
#[inline]
pub fn shared_layout_inline(owner: Value) -> bool {
    Gc::<FrozenDict>::downcast(owner).is_some_and(literal::inline_receivers)
}

/// The mode byte of a receiver sharing its template's descriptors ([`shared_layout_owner`])
/// whose value words are inline; one with a buffer has [`MODE_BUFFERED_VALUES`] as well.
pub const SHARED_ACCESSOR_MODE: u8 = MODE_INLINE | MODE_METADATA;

/// Gives a receiver sharing its template's descriptor table ([`metadata_shared`]) a table
/// of its own entries and a private copy of the descriptors, which keep their layout.
///
/// # Errors
/// Allocation errors, before anything changed.
pub fn own_metadata(rt: &mut Rt, dict: Gc<Dict>) -> PyResult<()> {
    if dict.shares_metadata() {
        clone_table(rt, dict, dict)?;
    }
    Ok(())
}

/// The descriptor table for a JS symbol data property, if the receiver still has a
/// projected string shape.
///
/// Re-version the complete keys/descriptor layout, but keep the shape: no string read,
/// write, or prototype lookup is intercepted by this edit.
pub fn symbol_data_metadata(rt: &mut Rt, dict: Gc<Dict>) -> PyResult<Option<Gc<Dict>>> {
    if !dict.shape.projected() {
        return Ok(None);
    }
    let data = if let Some(data) = dict.attached_metadata() {
        data
    } else {
        let data = Gc::<Dict>::exact(new(rt)?).expect("new exact dict");
        // Allocation observers may have mutated the receiver.
        if !dict.shape.projected() {
            return Ok(None);
        }
        if let Some(existing) = dict.attached_metadata() {
            existing
        } else {
            dict.writable().metadata.set(Some(data));
            dict.mode.set(dict.mode.get() | MODE_METADATA);
            rt.barrier(dict);
            data
        }
    };
    dict.keys_version.set(KEYS_UNVERSIONED);
    if dict.mode.get() & MODE_JIT != 0 {
        dict.report_to_jit(rt);
    }
    Ok(Some(data))
}

/// Whether raw reads might bypass a JavaScript getter on this mapping.
///
/// Conservative: a metadata-bearing receiver is uncacheable after any storage change, and an
/// uncacheable mapping may run getter code, so it never takes a raw read cache. A builtin
/// prototype's intrinsic accessor (`Object.prototype.__proto__`) is not counted: caches over
/// prototypes decline it by key (`vm::js_runtime::is_accessor`).
#[inline]
pub fn has_accessors(dict: Gc<Dict>) -> bool {
    dict.mode.get() & MODE_METADATA != 0 && dict.keys_version.get() == KEYS_UNCACHEABLE
}

/// Marks a JavaScript namespace uncacheable after installing its first accessor.
pub fn mark_accessor(rt: &Rt, dict: Gc<Dict>) {
    if !has_accessors(dict) {
        dict.set_keys_version(rt, KEYS_UNCACHEABLE);
    }
}

/// Marks `dict` so that the next change of its keys version reports to the JIT once.
///
/// A key added or removed, a rebuild or clear, watchers set, a lazy-import value stored, or
/// a new instance namespace role clears the mark and calls [`Rt::jit_dep_changed`] once. Overwriting existing values
/// does not report.
pub fn watch_keys_for_jit(dict: Gc<Dict>) {
    dict.mode.set(dict.mode.get() | MODE_JIT);
}

impl Dict {
    /// Object content size for an ordinary dict (before any subtype fields).
    pub const ORDINARY_SIZE: usize = size_of::<Self>() + size_of::<Table>();
    /// Byte offset of the number of live entries (`usize`) on an embedded table only.
    pub const USED_OFFSET: usize = size_of::<Self>() + core::mem::offset_of!(Table, used);
    /// Byte offset of the end of initialized entries on an embedded table only.
    pub const ENTRIES_LEN_OFFSET: usize = size_of::<Self>() + core::mem::offset_of!(Table, entries_len);
    /// Byte offset of the traced frozen owner (`Value`), present only with inline storage.
    pub const LITERAL_OWNER_OFFSET: usize = size_of::<Self>();
    /// Byte offset of a detached dict's table pointer ([`MODE_DETACHED`] without
    /// [`MODE_INLINE`]): the start of its private table buffer, or null after a clear.
    pub const DETACHED_TABLE_OFFSET: usize = size_of::<Self>();
    /// Bytes from a detached dict's table pointer to its first entry: the table's metadata
    /// leads the buffer its entries live in ([`detached_value_word`]). A whole number of
    /// `Value` words.
    pub const DETACHED_ENTRIES_OFFSET: usize = size_of::<Table>();
    /// Byte offset of the first inline property value.
    pub const INLINE_VALUES_OFFSET: usize = Self::LITERAL_OWNER_OFFSET + size_of::<Value>();
    /// Byte offset of the owned values pointer on an external string shape.
    pub const EXTERNAL_VALUES_OFFSET: usize = Self::INLINE_VALUES_OFFSET;
    /// Byte offset of the bucket count on an embedded table only.
    pub const SLOTS_OFFSET: usize = size_of::<Self>() + core::mem::offset_of!(Table, slots);
    /// Byte offset of the index table pointer on an embedded table only.
    pub const INDICES_OFFSET: usize = size_of::<Self>() + core::mem::offset_of!(Table, indices);
    /// Byte offset of the entries pointer on an embedded table only.
    pub const ENTRIES_OFFSET: usize = size_of::<Self>() + core::mem::offset_of!(Table, entries);
    /// Byte offset of the mode byte (all representations).
    pub const MODE_OFFSET: usize = core::mem::offset_of!(Self, mode);
    /// Named-layout hint byte. Only meaningful under `shape == PLAIN_TABLE`.
    pub const PLAIN_LAYOUT_OFFSET: usize = core::mem::offset_of!(Self, watchers);
    /// Byte offset of the runtime-local literal shape (all representations).
    pub const SHAPE_OFFSET: usize = core::mem::offset_of!(Self, shape);
    /// Byte offset of the mutation counter on an embedded table only.
    pub const MUTATIONS_OFFSET: usize = size_of::<Self>() + core::mem::offset_of!(Table, mutations);

    /// Whether compiled code may read ordinary table fields relative to this object.
    #[inline(always)]
    pub const fn has_embedded_table(&self) -> bool {
        self.mode.get() & (MODE_INLINE | MODE_DETACHED) == 0
    }

    #[inline(always)]
    const fn tail(&self) -> *mut u8 {
        core::ptr::from_ref(self).wrapping_add(1).cast_mut().cast()
    }

    #[inline(always)]
    const fn inline_values(&self) -> *mut Value {
        self.tail().cast::<Value>().wrapping_add(1)
    }

    /// A projected dict needs its collision bit for its private index, so only
    /// its shape identifies the values buffer.
    #[inline(always)]
    const fn external_values(&self) -> bool {
        if self.inline() { self.mode.get() & MODE_BUFFERED_VALUES != 0 }
        else { self.shape.projected() && self.shape.external() }
    }

    #[inline(always)]
    fn string_values(&self) -> *mut Value {
        if self.external_values() {
            // SAFETY: publishing an external layout initializes this pointer first.
            unsafe { self.inline_values().cast::<*mut Value>().read() }
        } else {
            self.inline_values()
        }
    }

    fn compact_buffer(&self) -> *mut CompactValues {
        debug_assert!(self.external_values());
        self.string_values().cast::<CompactValues>().wrapping_sub(1)
    }

    fn compact_capacity(&self) -> usize {
        if self.external_values() {
            // SAFETY: the preceding buffer header is initialized with its allocation.
            unsafe { (*self.compact_buffer()).capacity }
        } else {
            self.header.aux() as usize
        }
    }

    #[inline(always)]
    const fn embedded(&self) -> &Table {
        debug_assert!(self.has_embedded_table());
        // SAFETY: both ordinary and frozen allocations reserve a Table after this prefix.
        unsafe { &*self.tail().cast::<Table>() }
    }

    /// Private regular table (possibly absent on a cleared compact allocation).
    #[inline(always)]
    const fn private_table(&self) -> Option<&Table> {
        if self.has_embedded_table() { Some(self.embedded()) } else { self.detached_table() }
    }

    #[inline(always)]
    const fn detached_table(&self) -> Option<&Table> {
        debug_assert!(self.mode.get() & MODE_DETACHED != 0 && !self.inline());
        // SAFETY: a detached descriptor is null or the start of our private buffer.
        unsafe { self.tail().cast::<*mut Table>().read().as_ref() }
    }

    #[inline(always)]
    const fn writable(&self) -> &Table {
        self.private_table().expect("installed writable dict table")
    }

    /// Auxiliary JavaScript property state ([`metadata`]) attached at the receiver's own
    /// private table. An inline receiver shares its template's table and with it the
    /// immutable descriptor table of an accessor literal ([`Self::shares_metadata`]).
    #[inline(always)]
    fn attached_metadata(&self) -> Option<Gc<Self>> {
        let mode = self.mode.get();
        if mode & MODE_METADATA == 0 {
            return None;
        }
        // This runs on every described read. Each storage kind names its table, so a
        // materialized literal (the usual home of descriptors) loads its own as directly
        // as before templates shared any.
        let table = if mode & MODE_DETACHED != 0 {
            self.detached_table()
        } else if mode & MODE_INLINE != 0 {
            // SAFETY: an inline dict's owner is its traced template, a `FrozenDict`
            // starting with its `Dict` and embedded table.
            Some(unsafe { &*self.literal_owner().as_ptr::<Self>() }.embedded())
        } else {
            Some(self.embedded())
        };
        table.and_then(|table| table.metadata.get())
    }

    /// Whether the descriptor table belongs to the literal template (`literal::share_accessors`,
    /// `literal::define_accessor`) rather than to this receiver: it describes every receiver
    /// of the template and is never written. A receiver gets its own copy with its own table
    /// ([`own_metadata`]).
    #[inline(always)]
    const fn shares_metadata(&self) -> bool {
        // One compare: every entry read asks.
        self.mode.get() & (MODE_METADATA | MODE_INLINE | MODE_DETACHED) == MODE_METADATA | MODE_INLINE
    }

    /// Whether the value word of entry `index` holds an accessor's halves rather than a
    /// value: an accessor entry of a receiver sharing its template's descriptors. Every
    /// reader of entries shows `undefined` for it, as a table of the object's own holds;
    /// the JavaScript runtime reads the word itself ([`slot_word`]).
    #[inline(always)]
    fn holds_halves(&self, index: usize) -> bool {
        self.shares_metadata() && literal::accessor_entry(self.key_table(), index)
    }

    /// Whether the leaf stores ([`store_first`], [`store_first_unwatched`]) leave this dict
    /// to the full store: watched or frozen, or a receiver sharing its template's
    /// descriptors, which a store over an accessor entry or of a lazy import first gives a
    /// table of its own ([`replace_value`]). Asked only of a dict with one of those mode
    /// bits, so an ordinary one pays the single test it always did.
    #[cold]
    #[inline(never)]
    fn leaf_store_declined(&self) -> bool {
        self.mode.get() & (MODE_WATCHED | MODE_TEMPLATE) != 0 || self.shares_metadata()
    }

    /// Metadata for lookup and iteration, independent of who owns the value words.
    #[inline(always)]
    const fn key_metadata(&self) -> Option<&Table> {
        if self.has_embedded_table() {
            Some(self.embedded())
        } else if self.inline() {
            Some(self.key_table().embedded())
        } else {
            self.detached_table()
        }
    }

    #[inline(always)]
    fn used(&self) -> usize {
        self.key_metadata().map_or(0, |t| t.used.get())
    }

    #[inline(always)]
    fn entries_len(&self) -> usize {
        self.key_metadata().map_or(0, |t| t.entries_len.get())
    }

    #[inline(always)]
    fn first(&self) -> usize {
        self.key_metadata().map_or(0, |t| t.first.get())
    }

    #[inline(always)]
    fn usable(&self) -> usize {
        // Shared keys never grant credits to append into the receiver's private buffer.
        if self.inline() { 0 } else { self.private_table().map_or(0, |t| t.usable.get()) }
    }

    #[inline(always)]
    fn slots(&self) -> usize {
        self.key_metadata().map_or(0, |t| t.slots.get())
    }

    #[inline(always)]
    fn indices(&self) -> *mut u8 {
        self.key_metadata().map_or(null_mut(), |t| t.indices.get())
    }

    #[inline(always)]
    fn entries(&self) -> *mut Value {
        if self.inline() {
            self.string_values()
        } else {
            self.private_table().map_or(null_mut(), |t| t.entries.get())
        }
    }

    fn mutations(&self) -> u64 {
        if self.inline() {
            if self.external_values() {
                // SAFETY: live owned buffer with an initialized epoch.
                unsafe { (*self.compact_buffer()).mutations }
            } else {
                // Inline keys only grow, one at a time.
                self.used() as u64
            }
        } else if let Some(table) = self.private_table() {
            table.mutations.get()
        } else {
            // SAFETY: a cleared compact allocation keeps its epoch in the first unused
            // value word. Even empty-origin literals reserve at least one word.
            unsafe { self.inline_values().cast::<u64>().read() }
        }
    }

    /// Whether entries carry hashes (a general table rather than a string-key table).
    #[inline(always)]
    const fn general(&self) -> bool {
        self.mode.get() & MODE_GENERAL != 0
    }

    #[inline(always)]
    const fn inline(&self) -> bool {
        self.mode.get() & (MODE_INLINE | MODE_DETACHED) == MODE_INLINE
    }

    fn mark_symbol_suffix(&self, shape: u16) {
        debug_assert_eq!(self.mode.get() & (MODE_GENERAL | MODE_DETACHED), MODE_GENERAL | MODE_DETACHED);
        self.mode.set(self.mode.get() | MODE_INLINE);
        self.shape.set(shape | DictShape::SYMBOL_SUFFIX);
    }

    #[inline]
    const fn literal_owner(&self) -> Value {
        debug_assert!(self.inline());
        // SAFETY: an inline dict always has an initialized owner immediately after `Dict`.
        unsafe { self.tail().cast::<Value>().read() }
    }

    #[inline(always)]
    const fn key_table(&self) -> &Self {
        if self.inline() {
            // SAFETY: the traced, immutable FrozenDict starts with its embedded Dict.
            unsafe { &*self.literal_owner().as_ptr::<Self>() }
        } else {
            self
        }
    }

    /// Installs a fully initialized table; all source reads must precede this call.
    /// `entries` in a compact allocation has space for this metadata immediately before
    /// it, so detaching costs just the table-buffer allocation, not a second allocation.
    #[inline]
    fn install_table(&self, table: Table, general: bool, collisions: u8) {
        let embedded = self.has_embedded_table();
        let destination = if embedded {
            self.tail().cast::<Table>()
        } else {
            table.entries.get().cast::<Table>().wrapping_sub(1)
        };
        // Callers build the replacement from scratch: auxiliary JavaScript metadata is
        // owned here and must outlive a rebuild of the entries it describes.
        table.metadata.set(self.attached_metadata());
        // SAFETY: `allocate_table` selects this layout from the immutable physical
        // allocation class. The source may have been this table; its fields have all
        // been copied to `table` before overwriting. Only Cell-backed metadata changes.
        unsafe {
            destination.write(table);
            if !embedded {
                self.tail().cast::<*mut Table>().write(destination);
            }
        }
        self.reset_layout(general);
        let detached = if embedded { 0 } else { MODE_DETACHED };
        self.mode.set(self.mode.get() | detached | collisions);
    }

    /// Publishes the key layout of a fresh table with no tracked collisions.
    #[inline(always)]
    fn reset_layout(&self, general: bool) {
        let mode = self.mode.get() & !(MODE_GENERAL | MODE_COLLISIONS | MODE_INLINE);
        self.mode.set(mode | u8::from(general));
    }

    #[inline(always)]
    const fn entry_words(&self) -> usize {
        if self.inline() {
            1
        } else if self.general() {
            3
        } else {
            2
        }
    }

    /// A tagged literal still owns its original inline string values. The general
    /// table owns the entire key order/probe index and the symbol values, so all
    /// mapping operations retain Python's ordinary hash/equality and iteration rules.
    #[inline(always)]
    fn value_ptr(&self, index: usize) -> *mut Value {
        let words = self.entry_words();
        // SAFETY: caller supplies an initialized entry. Only a projected general
        // table inspects the penultimate (key) word; its strings form the dense prefix.
        unsafe {
            let slot = self.entries().add(index * words + words - 1);
            if self.shape.projected() && slot.sub(1).read().is_str() {
                self.string_values().add(index)
            } else {
                slot
            }
        }
    }

    /// Make a tagged receiver an ordinary detached dictionary before a structural
    /// edit or a guard invalidation. No allocation, callbacks, or new GC edges:
    /// each value stays at the same logical index under the same owner and barrier.
    fn spill_string_prefix(&self) {
        if self.shape.projected() {
            self.copy_string_prefix(self.entries());
            self.mode.set(self.mode.get() & !MODE_INLINE);
            self.shape.set(0);
        }
    }

    fn copy_string_prefix(&self, destination: *mut Value) {
        debug_assert!(self.shape.projected() && self.general() && !self.has_embedded_table());
        for i in 0..self.entries_len() {
            // SAFETY: mixed tables have general triples; only string prefix entries
            // have an initialized inline value. Destination has the same dense prefix.
            unsafe {
                if !self.entries().add(3 * i + 1).read().is_str() {
                    break;
                }
                destination.add(3 * i + 2).write(self.string_values().add(i).read());
            }
        }
    }

    #[inline]
    fn entry_unhashed(&self, index: usize) -> Entry {
        if self.inline() {
            // SAFETY: the immutable template has dense two-word string entries; our own
            // trailing value array has one initialized word at each of the same indices.
            return unsafe {
                Entry {
                    hash: 0,
                    key: self.key_table().embedded().entries.get().add(index * 2).read(),
                    value: if self.mode.get() & MODE_METADATA != 0 && literal::accessor_entry(self.key_table(), index) {
                        Value::UNDEFINED
                    } else {
                        self.string_values().add(index).read()
                    },
                }
            };
        }
        // SAFETY: callers pass an initialized entry index, and copy before any callback.
        unsafe {
            let p = self.entries().add(index * self.entry_words());
            if self.general() {
                Entry {
                    hash: p.cast::<i64>().read(),
                    key: p.add(1).read(),
                    value: if self.shape.projected() && p.add(1).read().is_str() {
                        self.string_values().add(index).read()
                    } else {
                        p.add(2).read()
                    },
                }
            } else {
                Entry {
                    hash: 0,
                    key: p.read(),
                    value: p.add(1).read(),
                }
            }
        }
    }

    fn write_entry(&self, index: usize, entry: Entry) {
        debug_assert!(!self.inline() && self.mode.get() & MODE_TEMPLATE == 0);
        // SAFETY: callers supply a reserved entry and publish any new edges before a safepoint.
        unsafe {
            let p = self.entries().add(index * self.entry_words());
            if self.general() {
                p.cast::<i64>().write(entry.hash);
                p.add(1).write(entry.key);
                p.add(2).write(entry.value);
            } else {
                p.write(entry.key);
                p.add(1).write(entry.value);
            }
        }
    }

    fn entry(&self, rt: &Rt, index: usize) -> Entry {
        let mut entry = self.entry_unhashed(index);
        entry.hash = self.entry_hash(rt, entry);
        entry
    }

    #[inline]
    fn entry_hash(&self, rt: &Rt, entry: Entry) -> i64 {
        if self.general() || entry.key.is_missing() {
            entry.hash
        } else {
            string::hash(
                rt,
                Gc::<Str>::downcast(entry.key).expect("string-only table"),
            )
        }
    }

    #[inline]
    fn bucket(&self, slot: usize) -> usize {
        let table = self.key_metadata().expect("nonempty dict key table");
        // SAFETY: probes supply slots within this initialized index allocation.
        unsafe { index::load(table.indices.get(), slot, index_width(table.slots.get())) }
    }

    #[inline]
    const fn probe_flags(&self) -> *mut u8 {
        let table = self.writable();
        table.indices.get().wrapping_sub(table.slots.get())
    }

    /// Initializes the flag area lazily, at the first displacement since rebuild.
    fn ensure_probe_flags(&self) -> *mut u8 {
        let flags = self.probe_flags();
        let mode = self.mode.get();
        if mode & MODE_COLLISIONS == 0 {
            // SAFETY: the installed table reserves one flag byte per slot.
            unsafe { flags.write_bytes(EMPTY as u8, self.slots()) };
            self.mode.set(mode | MODE_COLLISIONS);
        }
        flags
    }

    /// Records the prefix to a displaced vacancy, not the remainder of the lookup.
    #[cold]
    #[inline(never)]
    fn mark_insert_path(&self, mut probe: Probe, slot: usize) {
        let flags = self.ensure_probe_flags();
        while probe.slot != slot {
            // SAFETY: `probe.slot` belongs to the initialized flag area.
            unsafe { index::mark_probed(flags, probe.slot) };
            probe.advance();
        }
    }

    /// Finds and marks a vacancy when absence is known and the table has no dummies.
    fn free_bucket(&self, hash: i64) -> usize {
        let mut probe = Probe::new(hash, self.slots());
        if self.bucket(probe.slot) == EMPTY {
            return probe.slot;
        }
        let flags = self.ensure_probe_flags();
        loop {
            // SAFETY: `probe.slot` belongs to the initialized flag area.
            unsafe { index::mark_probed(flags, probe.slot) };
            probe.advance();
            if self.bucket(probe.slot) == EMPTY {
                return probe.slot;
            }
        }
    }

    const fn set_bucket(&self, slot: usize, entry: usize) {
        let table = self.writable();
        // SAFETY: probes supply slots within this exclusively owned index allocation.
        unsafe { index::store(table.indices.get(), slot, index_width(table.slots.get()), entry) };
    }

    /// Records a key or storage change: the keys version is dropped (a fresh one is assigned
    /// when a cache next asks, [`keys_version`]); a watched dict stays uncacheable, since
    /// every store must reach the watcher hook (a select, not a branch).
    fn changed(&self, rt: &Rt) {
        let epoch = &self.writable().mutations;
        epoch.set(epoch.get().wrapping_add(1));
        self.invalidate_layout(rt);
    }

    /// [`Dict::changed`] for an entry appended at the end of the table, where nothing else
    /// moved: every earlier entry keeps its index, its key and its value. A compiled load of
    /// an entry that was there survives the append (a lazily resolved global installed into
    /// a program's warm globals): see [`Dict::report_entries_kept`].
    fn appended(&self, rt: &Rt) {
        if self.keeps_entries_for_jit() {
            self.report_entries_kept(rt, |dict| dict.changed(rt));
        } else {
            self.changed(rt);
        }
    }

    /// Whether a change that moves no entry reports [`crate::JitDepChange::EntriesKept`]: the
    /// JIT marked the dict ([`watch_keys_for_jit`]) and its values live in its own table. A
    /// compact or projected layout, whose values live elsewhere, reports an ordinary change.
    /// (A rebuild before such a change reported it and cleared the mark already.)
    fn keeps_entries_for_jit(&self) -> bool {
        self.mode.get() & MODE_JIT != 0 && self.has_embedded_table() && !self.shape.projected()
    }

    /// Makes `change` (which moves no entry) with the JIT mark lifted, then reports it as
    /// [`crate::JitDepChange::EntriesKept`] and keeps the dict marked.
    fn report_entries_kept(&self, rt: &Rt, change: impl FnOnce(&Self)) {
        self.mode.set(self.mode.get() & !MODE_JIT);
        change(self);
        self.mode.set(self.mode.get() | MODE_JIT);
        rt.jit_dep_entries_kept(core::ptr::NonNull::from(&self.header));
    }

    fn invalidate_layout(&self, rt: &Rt) {
        self.shape.set(0);
        let mode = self.mode.get();
        // Accessors keep a namespace uncacheable. Data-only metadata does not disable
        // raw global loads: their values still live in ordinary dictionary entries.
        let uncacheable = mode & MODE_WATCHED != 0
            || (mode & MODE_METADATA != 0 && self.keys_version.get() == KEYS_UNCACHEABLE);
        self.keys_version.set(if uncacheable {
            KEYS_UNCACHEABLE
        } else {
            KEYS_UNVERSIONED
        });
        if mode & MODE_JIT != 0 {
            self.report_to_jit(rt);
        }
    }

    /// Sets the keys version outside [`Dict::changed`], reporting the change to the JIT when
    /// the dict is marked ([`watch_keys_for_jit`]).
    #[inline]
    fn set_keys_version(&self, rt: &Rt, version: u32) {
        self.spill_string_prefix();
        self.shape.set(0);
        self.keys_version.set(version);
        if self.mode.get() & MODE_JIT != 0 {
            self.report_to_jit(rt);
        }
    }

    /// Clears the JIT mark and tells the JIT this dict's keys changed (once per mark).
    #[cold]
    #[inline(never)]
    fn report_to_jit(&self, rt: &Rt) {
        self.mode.set(self.mode.get() & !MODE_JIT);
        rt.jit_dep_changed(core::ptr::NonNull::from(&self.header));
    }
}

/// Publishes an absent entry at the end of the current layout. Remember the entry
/// index, not the hash bucket, since the visitor walks the ordered entries. Inlined: every
/// new key goes through it, and a call costs `insert_absent` its leaf shape.
#[inline(always)]
fn append_entry(rt: &Rt, dict: Gc<Dict>, slot: usize, entry: Entry) {
    let table = dict.writable();
    let index = table.entries_len.get();
    let end = index + 1;
    dict.write_entry(index, entry);
    dict.set_bucket(slot, index);
    table.entries_len.set(end);
    table.used.set(table.used.get() + 1);
    table.usable.set(table.usable.get() - 1);
    if entry.key.is_heap() || entry.value.is_heap() {
        barrier_at(rt, dict, index);
    }
    dict.appended(rt);
}

/// One buffer: entries, probe-dependency flags, then compact indices. Returns pointers to
/// the first entry and first index; the owner must publish the buffer behind the barrier.
fn allocate_table(
    rt: &mut Rt,
    owner: Gc<Dict>,
    slots: usize,
    words: usize,
    width: usize,
) -> PyResult<(NonNull<Value>, NonNull<u8>)> {
    // Also bounds arithmetic for an untrusted capacity hint. Even a general entry is at
    // most three words, and both a flag and the widest index fit in nine bytes per slot.
    if slots > isize::MAX as usize / (3 * size_of::<Value>() + 9) {
        return Err(rt.raise(Exc::MemoryError, ErrArg::Empty));
    }
    let entry_bytes = entry_capacity(slots) * words * size_of::<Value>();
    let metadata = if owner.has_embedded_table() { 0 } else { size_of::<Table>() };
    let storage = rt.heap_buffer::<u8>(metadata + entry_bytes + index::storage_bytes(slots, width))?;
    // SAFETY: optional aligned metadata, entries, flags and buckets fit this buffer.
    unsafe {
        let entries = storage.add(metadata);
        Ok((entries.cast(), entries.add(entry_bytes + slots)))
    }
}

/// Resizes the private table buffer of `owner` (dense, not inline) for `slots` buckets of
/// `width` bytes and entries of `words` words, keeping its metadata and live entries in
/// front: returns the entries and buckets, as [`allocate_table`] does. The flags and
/// buckets are uninitialized; the old table stays readable until it is replaced.
fn grow_table(
    rt: &mut Rt,
    owner: Gc<Dict>,
    slots: usize,
    words: usize,
    width: usize,
) -> PyResult<(NonNull<Value>, NonNull<u8>)> {
    // Bounds the arithmetic as in `allocate_table`.
    if slots > isize::MAX as usize / (3 * size_of::<Value>() + 9) {
        return Err(rt.raise(Exc::MemoryError, ErrArg::Empty));
    }
    let entry_bytes = entry_capacity(slots) * words * size_of::<Value>();
    let metadata = if owner.has_embedded_table() { 0 } else { size_of::<Table>() };
    // The buffer starts with the detached metadata, if any, then the entries (the layout
    // `allocate_table` chose from the same physical class).
    let start = owner.entries().cast::<u8>().wrapping_sub(metadata);
    let keep = metadata + owner.used() * words * size_of::<Value>();
    // SAFETY: `start` is the heap buffer the dict reports from its trace, holding the
    // metadata and `used` initialized entries; the dict keeps it alive across the resize.
    let storage = unsafe {
        rt.resize_heap_buffer::<u8>(
            NonNull::new_unchecked(start),
            keep,
            metadata + entry_bytes + index::storage_bytes(slots, width),
        )?
    };
    // SAFETY: optional aligned metadata, entries, flags and buckets fit this buffer.
    unsafe {
        let entries = storage.add(metadata);
        Ok((entries.cast(), entries.add(entry_bytes + slots)))
    }
}

/// Clones the index, flags and ordered entries into one ordinary private buffer. The
/// target is either empty (copy/update) or the inline source itself (materialization).
/// Preserve all bucket and entry positions so a previously resolved deletion remains valid.
fn clone_table(rt: &mut Rt, target: Gc<Dict>, source: Gc<Dict>) -> PyResult<()> {
    if target.mode.get() & MODE_TEMPLATE != 0 {
        return Err(rt.raise(Exc::TypeError, "cannot modify a frozendict"));
    }
    if target.shares_metadata() {
        // Materializing an accessor literal: the template's descriptor table describes its
        // other receivers too, so this one leaves with a copy it may edit, in which each
        // accessor's halves move from its value word to its descriptor: a table of an
        // object's own holds `undefined` for an accessor, as every raw reader expects.
        debug_assert!(core::ptr::eq(target.as_ptr(), source.as_ptr()));
        let copy = literal::private_descriptors(rt, target)?;
        return abi::rooted(rt, 1, |rt, roots| {
            roots.set(0, copy);
            clone_entries(rt, target, target)?;
            target.writable().metadata.set(Gc::<Dict>::exact(roots[0]));
            rt.barrier(target);
            Ok(())
        });
    }
    clone_entries(rt, target, source)
}

/// The body of [`clone_table`]; attached metadata is carried over as it is.
fn clone_entries(rt: &mut Rt, target: Gc<Dict>, source: Gc<Dict>) -> PyResult<()> {
    let slots = source.slots();
    let count = source.entries_len();
    let keys = source.key_table();
    let words = keys.entry_words();
    let width = index_width(slots);
    let (entries, indices) = allocate_table(rt, target, slots, words, width)?;
    let collisions = keys.mode.get() & MODE_COLLISIONS;
    let flags = if collisions == 0 { 0 } else { slots };
    // SAFETY: allocate_table reserves storage for the same bucket count and entry
    // layout as the source key table. Flags are copied only when initialized. All reads
    // precede publication, even when source == target; the new buffer is disjoint.
    unsafe {
        core::ptr::copy_nonoverlapping(
            source.indices().sub(flags),
            indices.as_ptr().sub(flags),
            flags + slots * width,
        );
        if source.inline() {
            let shared = source.shares_metadata();
            for i in 0..count {
                let pair = entries.as_ptr().add(i * 2);
                pair.write(keys.entries().add(i * 2).read());
                let word = source.entries().add(i).read();
                pair.add(1).write(if shared && literal::accessor_entry(keys, i) { Value::UNDEFINED } else { word });
            }
        } else {
            core::ptr::copy_nonoverlapping(source.entries(), entries.as_ptr(), count * words);
            if source.shape.projected() {
                source.copy_string_prefix(entries.as_ptr());
            }
        }
    }
    target.install_table(Table {
        first: source.first().into(),
        entries_len: count.into(),
        used: source.used().into(),
        usable: keys.usable().into(),
        entries: entries.as_ptr().into(),
        indices: indices.as_ptr().into(),
        slots: slots.into(),
        mutations: target.mutations().into(),
        // `install_table` carries the receiver's attached metadata across the rebuild.
        ..Table::default()
    }, keys.general(), collisions);
    rt.barrier(target);
    target.changed(rt);
    Ok(())
}

/// Rebuilds the index of `dict`'s own key table, and the stored hashes of a general table,
/// under the runtime's hash key: the table of a heap image restored in another process
/// (ADR 0213) holds the capturing process's hashes. Entry order, the keys version and the
/// shape are kept; deleted entries leave no tombstones in the new index. An inline receiver
/// shares its template's index and is left alone.
///
/// # Errors
/// The exception of a key's `__hash__` (an image holds only keys hashed natively).
pub(crate) fn image_rehash(rt: &mut Rt, dict: Gc<Dict>) -> PyResult<()> {
    if dict.inline() {
        return Ok(());
    }
    let Some(table) = dict.key_metadata() else {
        return Ok(());
    };
    let slots = table.slots.get();
    if slots == 0 {
        return Ok(());
    }
    let (first, end) = (table.first.get(), table.entries_len.get());
    let indices = table.indices.get();
    let view = TableView::of(&dict);
    if view.general {
        for index in first..end {
            let key = view.key(index);
            if key.is_missing() {
                continue;
            }
            let hash = hashing::hash(rt, key)?;
            // SAFETY: a general entry starts with its hash word; `index` is initialised.
            unsafe {
                view.entries
                    .add(index * view.words)
                    .cast::<i64>()
                    .cast_mut()
                    .write(hash);
            }
        }
    }
    // SAFETY: the index holds `slots` buckets of `view.width` bytes after `slots` flag bytes.
    unsafe { indices.write_bytes(0xff, slots * view.width) };
    dict.mode.set(dict.mode.get() & !MODE_COLLISIONS);
    let flags = indices.wrapping_sub(slots);
    let mut collisions = false;
    for index in first..end {
        let key = view.key(index);
        if key.is_missing() {
            continue;
        }
        let mut probe = Probe::new(view.stored_hash(rt, index, key), slots);
        while view.bucket(probe.slot) != EMPTY {
            if !collisions {
                // SAFETY: the flag bytes precede the index.
                unsafe { flags.write_bytes(EMPTY as u8, slots) };
                collisions = true;
            }
            // SAFETY: the probe stays below `slots`, inside the flag bytes.
            unsafe { index::mark_probed(flags, probe.slot) };
            probe.advance();
        }
        // SAFETY: the probe found an empty bucket of this exclusively owned index.
        unsafe { index::store(indices, probe.slot, view.width, index) };
    }
    if collisions {
        dict.mode.set(dict.mode.get() | MODE_COLLISIONS);
    }
    Ok(())
}

fn rebuild(rt: &mut Rt, dict: Gc<Dict>, slots: usize, kind: EntryKind) -> PyResult<()> {
    rebuild_ordered(rt, dict, slots, kind, None)
}

/// [`rebuild`], optionally moving the entry at index `moved.0` to the end (`moved.1`) or
/// the front of the compacted entries.
fn rebuild_ordered(
    rt: &mut Rt,
    dict: Gc<Dict>,
    slots: usize,
    kind: EntryKind,
    moved: Option<(usize, bool)>,
) -> PyResult<()> {
    if dict.mode.get() & MODE_TEMPLATE != 0 {
        return Err(rt.raise(Exc::TypeError, "cannot modify a frozendict"));
    }
    // An accessor literal first takes its own entries and descriptors.
    own_metadata(rt, dict)?;
    if dict.shape.projected() {
        // A buffer allocation can fail. Invalidate cached slot addresses before
        // spilling, even if no replacement table will end up being installed.
        dict.set_keys_version(rt, KEYS_UNVERSIONED);
    }
    let general = matches!(kind, EntryKind::General);
    let width = index_width(slots);
    let cap = entry_capacity(slots);
    // A front move that ran out of headroom opens a gap proportional to the live
    // population. Split spare space with appends so alternating ends amortize too.
    let first = if matches!(moved, Some((_, false))) {
        (cap - dict.used()) / 2
    } else {
        0
    };
    let words = if general { 3 } else { 2 };
    // Compacting a table of the same size and layout reuses its buffer: holes left by
    // deletions, popitem and move_to_end are squeezed out by a forward copy (each live
    // entry moves to a lower or equal index), so steady churn on a fixed-size dict (an
    // LRU) never allocates, which for a large-object buffer would map and unmap memory.
    // A front move opens a gap before the live entries and needs a fresh buffer.
    let in_place = !dict.inline()
        && !matches!(moved, Some((_, false)))
        && slots == dict.slots()
        && general == dict.general()
        && !dict.entries().is_null();
    // Dense growth (every entry live, none skipped: a dict filled without deletions)
    // resizes the buffer instead, keeping the entries where they are. A large buffer grows
    // in place within the address space it reserved: no entry is copied and no old buffer
    // is left for a major collection to find. Otherwise the live prefix moves to a buffer
    // that reserves room for the next growths, and the old one goes with the next minor.
    let grown = !in_place
        && !dict.inline()
        && moved.is_none()
        && general == dict.general()
        && slots > dict.slots()
        && dict.slots() >= GROW_IN_PLACE_SLOTS
        && !dict.entries().is_null()
        && dict.first() == 0
        && dict.entries_len() == dict.used();
    let (entries, indices) = if grown {
        grow_table(rt, dict, slots, words, width)?
    } else if in_place {
        // SAFETY: the published buffer is non-null and has room for `cap` entries of
        // `words` words followed by the dependency flags and the index.
        unsafe {
            (
                core::ptr::NonNull::new_unchecked(dict.entries()),
                core::ptr::NonNull::new_unchecked(dict.indices()),
            )
        }
    } else {
        allocate_table(rt, dict, slots, words, width)?
    };
    let old_len = dict.entries_len();
    let head = dict.first();
    let used = dict.used();
    // Every live entry keeps its index (its words may move to a new buffer): no hole is
    // squeezed out, none skipped in front, none moved, and the entry layout stays.
    let keeps_indices = !dict.inline()
        && moved.is_none()
        && general == dict.general()
        && head == 0
        && first == 0
        && old_len == used;
    let live = if grown {
        used
    } else if !dict.inline()
        && moved.is_none()
        && general == dict.general()
        && old_len.checked_sub(head) == Some(used)
    {
        // Dense growth and FIFO churn both leave a contiguous live range. Compact a
        // skipped prefix with memmove, or copy the range once into a new allocation.
        if used != 0 && (!in_place || head != 0) {
            // SAFETY: no entry before `head` is live, hence every one of these `used`
            // entries is initialized and live. Both buffers fit `used * words`.
            unsafe {
                let source = dict.entries().add(head * words);
                if in_place {
                    core::ptr::copy(source, entries.as_ptr(), used * words);
                } else {
                    core::ptr::copy_nonoverlapping(source, entries.as_ptr(), used * words);
                }
            }
        }
        used
    } else if in_place {
        copy_live_entries(rt, dict, entries.as_ptr(), general, moved)
    } else {
        // SAFETY: `first` whole entries precede the live entries in this allocation.
        // Initialize all their words, including the unused hash in a general table.
        let start = unsafe {
            for i in 0..first * words {
                entries.as_ptr().add(i).write(Value::MISSING);
            }
            entries.as_ptr().add(first * words)
        };
        copy_live_entries(rt, dict, start, general, moved)
    };
    // Buffer allocation cannot invoke Python, and nothing allocated since. The entries are
    // copied (an in-place copy reads every entry before overwriting it), so the index table
    // can be cleared now: every byte becomes the EMPTY representation.
    // SAFETY: `indices` holds `slots * width` bucket bytes.
    unsafe { indices.as_ptr().write_bytes(0xff, slots * width) };
    dict.install_table(Table {
        indices: indices.as_ptr().into(),
        entries: entries.as_ptr().into(),
        slots: slots.into(),
        first: first.into(),
        entries_len: (first + live).into(),
        used: live.into(),
        usable: (cap - first - live).into(),
        mutations: dict.mutations().into(),
        // `install_table` carries the receiver's attached metadata across the rebuild.
        ..Table::default()
    }, general, 0);
    rt.barrier(dict);
    let table = TableView::of(&dict);
    let indices = indices.as_ptr();
    // SAFETY: the buckets are all EMPTY, preceded by the flag bytes, and the supplied
    // range holds the live entries (`first + live <= cap < slots`).
    let collisions = unsafe {
        match width {
            1 => index::fill::<u8>(rt, table, indices, slots, first..first + live),
            2 => index::fill::<u16>(rt, table, indices, slots, first..first + live),
            4 => index::fill::<u32>(rt, table, indices, slots, first..first + live),
            _ => index::fill::<u64>(rt, table, indices, slots, first..first + live),
        }
    };
    if collisions {
        dict.mode.set(dict.mode.get() | MODE_COLLISIONS);
    }
    // A replaced buffer is no longer reported, so the collector reclaims it. A growth that
    // kept every index (a dict filled without deletions) leaves compiled loads of its
    // entries valid, which read the buffer through the dict.
    if keeps_indices && dict.keeps_entries_for_jit() {
        dict.report_entries_kept(rt, |dict| dict.changed(rt));
    } else {
        dict.changed(rt);
    }
    Ok(())
}

/// Copies the live entries of `dict` into the fresh storage `entries` (laid out for
/// `general`), dropping deleted ones and moving the entry `moved.0` to the end (`moved.1`)
/// or the front; returns how many it copied.
fn copy_live_entries(
    rt: &Rt,
    dict: Gc<Dict>,
    entries: *mut Value,
    general: bool,
    moved: Option<(usize, bool)>,
) -> usize {
    let words = if general { 3 } else { 2 };
    // The copy order, without allocating: the moved entry first or last, the rest in place.
    // An entry moved last is read before the copy, which may overwrite it when `entries`
    // is the dict's own storage.
    let (skip, first, last) = match moved {
        Some((index, true)) => (Some(index), None, Some(dict.entry(rt, index))),
        Some((index, false)) => (Some(index), Some(index), None),
        None => (None, None, None),
    };
    let order = first
        .into_iter()
        .chain((dict.first()..dict.entries_len()).filter(move |&index| Some(index) != skip));
    let write = |live: usize, entry: Entry| {
        // SAFETY: `live` is below the capacity of `entries` (it holds every live entry).
        // In the dict's own storage, `live` never exceeds the index being read, and the
        // values stay rooted by the table (or the stack, for the saved moved entry).
        unsafe {
            let p = entries.add(live * words);
            if general {
                p.cast::<i64>().write(entry.hash);
                p.add(1).write(entry.key);
                p.add(2).write(entry.value);
            } else {
                p.write(entry.key);
                p.add(1).write(entry.value);
            }
        }
    };
    let mut live = 0;
    for index in order {
        let entry = dict.entry(rt, index);
        if entry.key.is_missing() {
            continue;
        }
        write(live, entry);
        live += 1;
    }
    if let Some(entry) = last {
        write(live, entry);
        live += 1;
    }
    live
}

struct Probe {
    slot: usize,
    perturb: u64,
    mask: usize,
}

impl Probe {
    #[inline]
    const fn new(hash: i64, slots: usize) -> Self {
        Self {
            slot: hash as usize & (slots - 1),
            perturb: hash as u64,
            mask: slots - 1,
        }
    }

    #[inline]
    const fn advance(&mut self) {
        self.perturb >>= 5;
        self.slot = self
            .slot
            .wrapping_mul(5)
            .wrapping_add(self.perturb as usize)
            .wrapping_add(1)
            & self.mask;
    }
}

#[derive(Clone, Copy)]
enum Location {
    Found { slot: usize, entry: usize },
    Vacant(usize),
    /// Known absent with no reusable bucket (unallocated or shared immutable keys).
    Empty,
}

fn locate(rt: &mut Rt, dict: Gc<Dict>, key: Value, hash: i64) -> PyResult<Location> {
    'restart: loop {
        if dict.slots() == 0 {
            return Ok(Location::Empty);
        }
        let epoch = dict.mutations();
        let mut probe = Probe::new(hash, dict.slots());
        let mut vacancy = None;
        loop {
            let slot = probe.slot;
            let index = dict.bucket(slot);
            match index {
                EMPTY => return Ok(Location::Vacant(vacancy.unwrap_or(slot))),
                DUMMY => {
                    vacancy.get_or_insert(slot);
                }
                _ => {
                    // Identity first: the stored hash of a string-only table is the key's
                    // cached hash, read only when identity fails.
                    let entry = dict.entry_unhashed(index);
                    if entry.key == key {
                        return Ok(Location::Found { slot, entry: index });
                    }
                    if dict.entry_hash(rt, entry) == hash {
                        let equal = if is_fast_key(key)
                            && let Some(equal) = fast_key_eq(entry.key, key)
                        {
                            equal
                        } else {
                            let equal = compare::eq(rt, entry.key, key)?;
                            // Equality may have rebuilt the table or overwritten this value.
                            if dict.mutations() != epoch || entry_value(dict, index) != entry.value {
                                continue 'restart;
                            }
                            equal
                        };
                        if equal {
                            return Ok(Location::Found { slot, entry: index });
                        }
                    }
                }
            }
            probe.advance();
        }
    }
}

/// Hashes a mapping key or set element, adding CPython 3.14's contextual unhashable hint.
#[inline]
pub(crate) fn container_hash(rt: &mut Rt, key: Value, context: &'static str) -> PyResult<i64> {
    if let Some(hash) = fast_key_hash(rt, key) {
        return Ok(hash);
    }
    keyed_hash(rt, key, context)
}

/// [`container_hash`] for keys that need the hash protocol.
#[cold]
fn keyed_hash(rt: &mut Rt, key: Value, context: &'static str) -> PyResult<i64> {
    match hashing::hash(rt, key) {
        Ok(hash) => Ok(hash),
        Err(error) => Err(container_hash_error(rt, key, context, error)),
    }
}

/// CPython 3.14's `dict_unhashable_type` (and the set equivalent): an exact `TypeError`
/// from hashing a key becomes `cannot use 'X' as a <context> (<str of the error>)`; any
/// other exception passes through.
#[cold]
fn container_hash_error(rt: &mut Rt, key: Value, context: &'static str, error: Raised) -> Raised {
    if rt.exception_class() != Some(rt.ty(BuiltinType::TypeError)) {
        return error;
    }
    let detail = match rt.pending_arg() {
        ErrArg::Static(text) => Some((*text).to_owned()),
        ErrArg::Text(text) => Some(text.to_string()),
        _ => None,
    };
    let detail = if let Some(detail) = detail {
        detail
    } else {
        let exception = rt.take_exception();
        match object_str(rt, exception) {
            Ok(text) => text,
            Err(raised) => return raised,
        }
    };
    let message = format!(
        "cannot use '{}' as a {context} ({detail})",
        rt.type_name(key)
    );
    rt.raise(Exc::TypeError, message)
}

/// `str(value)` as Rust text.
fn object_str(rt: &mut Rt, value: Value) -> PyResult<String> {
    let text = crate::repr::to_str(rt, value)?;
    Ok(Gc::<Str>::downcast(text).map_or_else(String::new, |text| text.to_string()))
}

/// Registers dictionary storage, iterators, views, and mappingproxy methods.
pub fn init(rt: &mut Rt) -> PyResult<()> {
    rt.register_kind::<Dict>();
    rt.register_kind::<DictIter>();
    for items in [
        BuiltinType::DictItemIterator,
        BuiltinType::DictReverseItemIterator,
    ] {
        rt.ty(items).iternext_into.set(Some(items_next_into));
    }
    rt.set_builtin_layout(
        BuiltinType::Dict,
        InstanceLayout {
            basic_size: Dict::ORDINARY_SIZE as u32,
            ..InstanceLayout::family(ObjKind::Dict)
        },
    );
    rt.set_builtin_methods(BuiltinType::Dict, methods::METHODS);
    rt.register_kind::<FrozenDict>();
    rt.set_builtin_layout(
        BuiltinType::FrozenDict,
        InstanceLayout {
            basic_size: size_of::<FrozenDict>() as u32,
            ..InstanceLayout::family(ObjKind::FrozenDict)
        },
    );
    rt.set_builtin_methods(BuiltinType::FrozenDict, methods::FROZEN_METHODS);
    for id in [
        BuiltinType::DictKeyIterator,
        BuiltinType::DictValueIterator,
        BuiltinType::DictItemIterator,
        BuiltinType::DictReverseKeyIterator,
        BuiltinType::DictReverseValueIterator,
        BuiltinType::DictReverseItemIterator,
    ] {
        rt.set_builtin_layout(
            id,
            InstanceLayout {
                basic_size: size_of::<DictIter>() as u32,
                ..InstanceLayout::family(ObjKind::DictIter)
            },
        );
        rt.set_builtin_methods(id, methods::ITER_METHODS);
    }
    views::init(rt);
    proxy::init(rt);
    Ok(())
}

/// Allocates an empty dict of the given dict subtype, including its declared instance fields.
pub fn new_with_type(rt: &mut Rt, ty: Gc<Type>) -> PyResult<Gc<Dict>> {
    let dict = rt.alloc::<Dict>(ty, Dict::ORDINARY_SIZE)?;
    dict.keys_version.set(KEYS_UNVERSIONED);
    Ok(dict)
}

/// Creates an empty exact dictionary without invoking Python.
pub fn new(rt: &mut Rt) -> PyResult<Value> {
    let dict = {
        let mapping_arg_0 = rt.ty(BuiltinType::Dict);
        new_with_type(rt, mapping_arg_0)
    }?;
    Ok(dict.value(rt))
}

/// Creates an empty exact dictionary whose table already holds `count` string keys, so
/// filling it never rebuilds (a decoder that knows the member count up front).
pub fn with_capacity(rt: &mut Rt, count: usize) -> PyResult<Gc<Dict>> {
    let ty = rt.ty(BuiltinType::Dict);
    let dict = new_with_type(rt, ty)?;
    reserve_strings(rt, dict, count)?;
    Ok(dict)
}

fn reserve_strings(rt: &mut Rt, dict: Gc<Dict>, count: usize) -> PyResult<()> {
    if count != 0 {
        let mut slots = 8_usize;
        while entry_capacity(slots) < count {
            slots = slots
                .checked_mul(2)
                .ok_or_else(|| rt.raise(Exc::MemoryError, ErrArg::Empty))?;
        }
        rebuild(rt, dict, slots, EntryKind::Strings)?;
    }
    Ok(())
}

/// Number of active entries.
#[inline]
pub fn len(dict: Gc<Dict>) -> usize {
    dict.used()
}

fn next_entry(dict: Gc<Dict>, cursor: &mut usize) -> Option<Entry> {
    while *cursor < dict.entries_len() {
        let entry = dict.entry_unhashed(*cursor);
        *cursor += 1;
        if !entry.key.is_missing() {
            return Some(entry);
        }
    }
    None
}

/// The cursor just past the last entry, for reverse iteration with [`prev_item`].
pub fn entries_end(dict: Gc<Dict>) -> usize {
    dict.entries_len()
}

/// Returns the live entry before `cursor` (decrementing it first), skipping deleted ones,
/// without hashing, callbacks, or allocation; the mirror of [`next_item`].
pub fn prev_item(dict: Gc<Dict>, cursor: &mut usize) -> Option<(Value, Value)> {
    while *cursor > 0 {
        *cursor -= 1;
        if *cursor < dict.entries_len() {
            let entry = dict.entry_unhashed(*cursor);
            if !entry.key.is_missing() {
                return Some((entry.key, entry.value));
            }
        }
    }
    None
}

/// Returns the live index at an endpoint. Remember a skipped prefix: insertion only
/// appends, moving to the front explicitly lowers `first`, and rebuilding resets it.
fn end_index(dict: Gc<Dict>, last: bool) -> Option<usize> {
    table_end(dict.key_metadata()?, dict.general(), last, !dict.inline())
}

/// [`end_index`] in the key table, of general or string entries. Only a private table
/// (`own`) records the skipped prefix.
#[inline(always)]
fn table_end(table: &Table, general: bool, last: bool, own: bool) -> Option<usize> {
    if table.used.get() == 0 {
        return None;
    }
    // Skip holes by key only. Neither the values nor the probe buckets determine order.
    let words = if general { 3 } else { 2 };
    let entries = table.entries.get();
    // SAFETY: entries below `entries_len` are initialized; the key is the penultimate word.
    let live = |&i: &usize| !unsafe { entries.add(i * words + words - 2).read() }.is_missing();
    let mut range = table.first.get()..table.entries_len.get();
    if last {
        range.rfind(live)
    } else {
        let first = range.find(live)?;
        if own {
            table.first.set(first);
        }
        Some(first)
    }
}

/// Moves `key`'s entry to the requested end, returning false when absent.
pub fn move_to_end(rt: &mut Rt, dict: Gc<Dict>, key: Value, last: bool) -> PyResult<bool> {
    let hash = container_hash(rt, key, key_context(dict))?;
    Ok(move_known_hash(rt, dict, key, hash, last)?.is_some())
}

/// `OrderedDict.move_to_end`: bypass even `__hash__` when the endpoint is identical;
/// distinguish a real move from an equal key already at that end for iterator validity.
pub fn move_ordered_key(rt: &mut Rt, dict: Gc<Dict>, key: Value, last: bool) -> PyResult<bool> {
    let end = end_index(dict, last).ok_or_else(|| rt.raise(Exc::KeyError, key))?;
    if dict.entry_unhashed(end).key == key {
        return Ok(false);
    }
    let hash = hashing::hash(rt, key)?;
    move_known_hash(rt, dict, key, hash, last)?.ok_or_else(|| rt.raise(Exc::KeyError, key))
}

/// Like [`move_ordered_key`], but declines a miss or a probe that would call Python.
pub fn move_ordered_key_fast(
    rt: &mut Rt,
    dict: Gc<Dict>,
    key: Value,
    last: bool,
) -> Option<PyResult<bool>> {
    let end = end_index(dict, last)?;
    if dict.entry_unhashed(end).key == key {
        return Some(Ok(false));
    }
    let hash = fast_key_hash(rt, key)?;
    let Location::Found { slot, entry } = locate_fast(rt, dict, key, hash)? else {
        return None;
    };
    Some(move_entry(rt, dict, slot, entry, last, end))
}

fn move_known_hash(
    rt: &mut Rt,
    dict: Gc<Dict>,
    key: Value,
    hash: i64,
    last: bool,
) -> PyResult<Option<bool>> {
    let Location::Found { slot, entry } = locate(rt, dict, key, hash)? else {
        return Ok(None);
    };
    // Hashing or comparing the key could have changed the endpoint.
    let end = end_index(dict, last).expect("located a live entry");
    move_entry(rt, dict, slot, entry, last, end).map(Some)
}

fn move_entry(
    rt: &mut Rt,
    dict: Gc<Dict>,
    slot: usize,
    entry: usize,
    last: bool,
    end: usize,
) -> PyResult<bool> {
    if end == entry {
        return Ok(false);
    }
    let mode = dict.mode.get();
    if mode & MODE_TEMPLATE != 0 {
        return Err(rt.raise(Exc::TypeError, "cannot reorder a frozendict"));
    }
    if mode & MODE_INLINE == 0
        && let Some(table) = dict.private_table()
        && let Some(destination) = reserve_end(table, last)
    {
        // An ordinary private table: move the entry words directly.
        let words = if mode & MODE_GENERAL != 0 { 3 } else { 2 };
        // SAFETY: `entry` is live and `destination` an unused entry of this table; the key
        // and value are the last two words of each.
        let (key, value) = unsafe {
            let from = table.entries.get().add(entry * words);
            let to = table.entries.get().add(destination * words);
            core::ptr::copy_nonoverlapping(from, to, words);
            if words == 3 {
                from.cast::<i64>().write(HOLE.hash);
            }
            let key = from.add(words - 2);
            let moved = (key.read(), key.add(1).read());
            key.write(HOLE.key);
            key.add(1).write(HOLE.value);
            moved
        };
        // SAFETY: the probe that found `entry` supplied a slot of this index allocation.
        unsafe { index::store(table.indices.get(), slot, index_width(table.slots.get()), destination) };
        if key.is_heap() || value.is_heap() {
            barrier_at(rt, dict, destination);
        }
        dict.changed(rt);
        return Ok(true);
    }
    if dict.shape.projected() {
        dict.set_keys_version(rt, KEYS_UNVERSIONED);
    }

    // Repoint the *same* hash bucket at an unused entry beyond the live range. Neither
    // the lookup table's load nor the key/value/hash changes; all mapping APIs still
    // see the order by walking the entries. No watcher delete/add events for a move.
    let destination = if last {
        if dict.usable() != 0 {
            let end = dict.entries_len();
            dict.writable().entries_len.set(end + 1);
            dict.writable().usable.set(dict.usable() - 1);
            Some(end)
        } else {
            None
        }
    } else {
        let front = dict.first().checked_sub(1);
        if let Some(front) = front {
            dict.writable().first.set(front);
        }
        front
    };
    if let Some(destination) = destination {
        let old = dict.entry_unhashed(entry);
        dict.write_entry(destination, old);
        dict.write_entry(entry, HOLE);
        dict.set_bucket(slot, destination);
        if old.key.is_heap() || old.value.is_heap() {
            barrier_at(rt, dict, destination);
        }
        dict.changed(rt);
    } else {
        let kind = if dict.general() {
            EntryKind::General
        } else {
            EntryKind::Strings
        };
        let slots = growth_slots(rt, dict.used())?;
        rebuild_ordered(rt, dict, slots, kind, Some((entry, last)))?;
    }
    Ok(true)
}

/// Claims the unused entry past the requested end of a private table's order: an append
/// credit at the back, or the hole before `first` at the front. `None` when none is left.
#[inline(always)]
fn reserve_end(table: &Table, last: bool) -> Option<usize> {
    if last {
        let usable = table.usable.get();
        if usable == 0 {
            return None;
        }
        let end = table.entries_len.get();
        table.entries_len.set(end + 1);
        table.usable.set(usable - 1);
        Some(end)
    } else {
        let front = table.first.get().checked_sub(1)?;
        table.first.set(front);
        Some(front)
    }
}

/// `OrderedDict.popitem`'s endpoint pair. Use its stored hash (never call `__hash__`
/// again), but preserve the key comparisons in a collided probe and their exceptions.
pub fn pop_ordered_end(
    rt: &mut Rt,
    dict: Gc<Dict>,
    last: bool,
) -> PyResult<Option<(Value, Value)>> {
    let Some(index) = end_index(dict, last) else {
        return Ok(None);
    };
    let endpoint = dict.entry(rt, index);
    let first_slot = Probe::new(endpoint.hash, dict.slots()).slot;
    let (entry, slot, truncate) = if dict.bucket(first_slot) == index {
        // The endpoint is the first probe: no equality callbacks precede the match.
        (index, first_slot, last)
    } else {
        let epoch = dict.mutations();
        let Location::Found { entry, slot } = locate(rt, dict, endpoint.key, endpoint.hash)? else {
            return Err(rt.raise(Exc::KeyError, endpoint.key));
        };
        // If equality ran Python, a new key could now follow the formerly last key.
        (
            entry,
            slot,
            last && index == entry && epoch == dict.mutations(),
        )
    };
    prepare_removal(rt, dict)?;
    let removed = remove_ordered_entry(rt, dict, slot, entry, truncate);
    Ok(Some((endpoint.key, removed.value)))
}

/// Removes an `OrderedDict` endpoint only when the probe and deletion cannot call Python.
pub fn pop_ordered_end_fast(rt: &mut Rt, dict: Gc<Dict>, last: bool) -> Option<(Value, Value)> {
    let mode = dict.mode.get();
    if mode & (MODE_WATCHED | MODE_INLINE | MODE_TEMPLATE) != 0 {
        return None;
    }
    // Neither inline nor a template: the private table holds the keys and their order.
    let table = dict.private_table()?;
    let general = mode & MODE_GENERAL != 0;
    let index = table_end(table, general, last, true)?;
    // SAFETY: `index` is a live entry: its key is the penultimate word, after the stored
    // hash of a general entry.
    let (key, hash) = unsafe {
        let start = table.entries.get().add(index * if general { 3 } else { 2 });
        if general {
            (start.add(1).read(), start.cast::<i64>().read())
        } else {
            let key = start.read();
            (key, string::hash(rt, Gc::<Str>::downcast(key).expect("string-only table")))
        }
    };
    let slots = table.slots.get();
    let first = Probe::new(hash, slots).slot;
    // SAFETY: the first probe slot lies within this table's index allocation.
    let slot = if unsafe { index::load(table.indices.get(), first, index_width(slots)) } == index {
        first
    } else {
        if !is_fast_key(key) {
            return None;
        }
        let Location::Found { slot, entry } = locate_fast(rt, dict, key, hash)? else {
            return None;
        };
        if entry != index {
            return None;
        }
        slot
    };
    let removed = remove_ordered_entry(rt, dict, slot, index, last);
    Some((removed.key, removed.value))
}

fn remove_ordered_entry(
    rt: &mut Rt,
    dict: Gc<Dict>,
    slot: usize,
    entry: usize,
    truncate: bool,
) -> Entry {
    let removed = remove_at(rt, dict, slot, entry);
    if truncate {
        dict.writable().entries_len.set(entry);
    } else if dict.first() == entry {
        // A FIFO pop already knows the entire prefix up to this entry is now holes.
        dict.writable().first.set(entry + 1);
    }
    removed
}

/// Whether the dictionary uses the exact-string key layout.
pub const fn has_only_exact_str_keys(dict: &Dict) -> bool {
    !dict.general()
}

/// The immutable key owner of an inline literal, still valid after the dict changes.
pub fn inline_key_owner(dict: Gc<Dict>) -> Option<Value> {
    dict.inline().then(|| dict.literal_owner())
}

/// The value words of a complete compact dict, in its owner's key order ([`inline_key_owner`]);
/// `None` for every other representation. `JSON.stringify` pairs them with the keys it
/// rendered once per owner.
///
/// # Safety
/// Nothing may change `dict` while the slice is in use.
#[inline]
pub unsafe fn inline_values<'a>(dict: Gc<Dict>) -> Option<&'a [Value]> {
    // SAFETY: an inline receiver has one initialized value word for each of its owner's
    // dense entries; the caller keeps `dict` unchanged for the borrow.
    dict.inline().then(|| unsafe { core::slice::from_raw_parts(dict.string_values(), dict.entries_len()) })
}

/// Returns the next live entry at `cursor`, without hashing, callbacks, or allocation.
pub fn next_item(dict: Gc<Dict>, cursor: &mut usize) -> Option<(Value, Value)> {
    next_entry(dict, cursor).map(|entry| (entry.key, entry.value))
}

/// Returns a live key and its cached hash without running Python.
pub(crate) fn next_key_hash(rt: &Rt, dict: Gc<Dict>, cursor: &mut usize) -> Option<(Value, i64)> {
    next_entry(dict, cursor).map(|entry| (entry.key, dict.entry_hash(rt, entry)))
}

/// The table of a dict or frozendict whose items may be read directly: exact, or a
/// subclass keeping the base type's `__iter__`.
fn direct_source(rt: &Rt, source: Value) -> Option<Gc<Dict>> {
    let dict = storage(source)?;
    let base = if frozen::is_frozen(dict) {
        BuiltinType::FrozenDict
    } else {
        BuiltinType::Dict
    };
    (source.is_dict() || dict.ty().slot(Slot::Iter) == rt.ty(base).slot(Slot::Iter)).then_some(dict)
}

/// Implements mapping-only dictionary unpacking (`{**source}`).
///
/// An `AttributeError` becomes
/// `TypeError: 'T' object is not a mapping`, without chaining, only when `source` has no
/// `keys` attribute (CPython 3.15's `DICT_UPDATE`); otherwise it propagates.
pub fn update_mapping(rt: &mut Rt, target: Gc<Dict>, source: Value) -> PyResult<()> {
    let result = if let Some(dict) = direct_source(rt, source) {
        methods::merge_dict(rt, target, dict)
    } else {
        let name = rt.name(Name::Keys);
        match attribute::getattr(rt, source, name) {
            Ok(keys) => methods::merge_keys(rt, target, source, keys),
            Err(error) => Err(error),
        }
    };
    match result {
        Err(error) if rt.pending_matches(Exc::AttributeError) => {
            let exception = rt.take_exception();
            let name = rt.name(Name::Keys);
            match attribute::getattr_opt(rt, source, name) {
                Ok(None) => Err(rt.raise(
                    Exc::TypeError,
                    format_args!("'{}' object is not a mapping", rt.type_name(source)),
                )),
                Ok(Some(_)) => Err(rt.raise_value(exception)),
                Err(_) => Err(error),
            }
        }
        other => other,
    }
}

/// A change a dict watcher is told about (CPython's `PyDict_WatchEvent`).
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DictEvent {
    /// A new key: `(key, value)`.
    Added,
    /// An existing key's value replaced by a different one: `(key, new value)`.
    Modified,
    /// A key removed: `(key, Value::UNBOUND)`.
    Deleted,
    /// An empty dict filled by cloning another dict's table: `(source dict, UNBOUND)`.
    Cloned,
    /// Every key removed: `(UNBOUND, UNBOUND)`.
    Cleared,
    /// The dict died: `(UNBOUND, UNBOUND)`.
    Deallocated,
}

/// The dict-watcher dispatcher (`event, dict, key, new value`).
///
/// Installed by the C API with [`Rt::set_dict_watch_hook`]; called before the change, only
/// for dicts with watcher bits. It never leaves an exception pending.
pub type DictWatchHook = fn(&mut Rt, DictEvent, Gc<Dict>, Value, Value);

impl Rt {
    /// Installs the dict-watcher dispatcher.
    pub const fn set_dict_watch_hook(&mut self, hook: DictWatchHook) {
        self.shared.get_mut().dict_watch_hook = Some(hook);
    }
}

/// The watcher bits of `dict` (`PyDict_Watch`).
pub fn watchers(dict: Gc<Dict>) -> u8 {
    if dict.mode.get() & MODE_WATCHED != 0 { dict.watchers.get() } else { 0 }
}

/// Sets the watcher bits of `dict`. A watched dict is uncacheable (every store reaches the
/// hook) and registered for finalization, so its death yields [`DictEvent::Deallocated`].
pub fn set_watchers(rt: &mut Rt, dict: Gc<Dict>, bits: u8) {
    let was = watchers(dict);
    if bits == 0 && was == 0 { return; }
    dict.watchers.set(bits);
    let mode = dict.mode.get() & !MODE_WATCHED;
    dict.mode
        .set(if bits == 0 { mode } else { mode | MODE_WATCHED });
    if bits != 0 {
        dict.set_keys_version(rt, KEYS_UNCACHEABLE);
        if was == 0 {
            let value = dict.value(rt);
            rt.register_finalizer(value);
        }
    } else if was != 0 && mode & MODE_METADATA == 0 {
        dict.set_keys_version(rt, KEYS_UNVERSIONED);
    }
}

/// Tells the watcher hook about `event` on `dict` when the dict is watched.
#[inline(always)]
pub(crate) fn notify(rt: &mut Rt, dict: Gc<Dict>, event: DictEvent, key: Value, value: Value) {
    if dict.mode.get() & MODE_WATCHED != 0 {
        notify_watchers(rt, dict, event, key, value);
    }
}

/// The out-of-line part of [`notify`]: calls the installed hook.
#[cold]
#[inline(never)]
fn notify_watchers(rt: &mut Rt, dict: Gc<Dict>, event: DictEvent, key: Value, value: Value) {
    if let Some(hook) = rt.shared.get().dict_watch_hook {
        hook(rt, event, dict, key, value);
    }
}

/// How unhashable-key errors name `dict`'s keys: `frozendict key` for a frozen table
/// (lookups and its construction), else `dict key`.
fn key_context(dict: Gc<Dict>) -> &'static str {
    if frozen::is_frozen(dict) {
        "frozendict key"
    } else {
        "dict key"
    }
}

/// Looks up a key, preserving misses as an internal non-exception result.
pub fn lookup(rt: &mut Rt, dict: Gc<Dict>, key: Value) -> PyResult<Option<Value>> {
    // Exact numeric and string keys can probe without the re-entrant general loop.
    if let Some(found) = lookup_fast(rt, dict, key) {
        return Ok(found);
    }
    let hash = container_hash(rt, key, key_context(dict))?;
    lookup_known_hash(rt, dict, key, hash)
}

/// Looks up a key whose Python hash was already computed by the caller.
pub fn lookup_known_hash(
    rt: &mut Rt,
    dict: Gc<Dict>,
    key: Value,
    hash: i64,
) -> PyResult<Option<Value>> {
    Ok(match locate(rt, dict, key, hash)? {
        Location::Found { entry, .. } => Some(dict.entry_unhashed(entry).value),
        _ => None,
    })
}

fn str_entry(dict: Gc<Dict>, key: Gc<Str>) -> Option<usize> {
    if dict.slots() == 0 {
        return None;
    }
    if let Some(hash) = string::cached_hash(key) {
        return str_entry_hashed(dict, key, hash);
    }
    for index in 0..dict.entries_len() {
        let entry = dict.entry_unhashed(index);
        if let Some(candidate) = Gc::<Str>::downcast(entry.key)
            && (candidate == key || string::eq(candidate, key))
        {
            return Some(index);
        }
    }
    None
}

/// The cached-hash half of `str_entry`. Read only keys, even for inline literals.
#[inline]
fn str_entry_hashed(dict: Gc<Dict>, key: Gc<Str>, hash: i64) -> Option<usize> {
    match locate_str(dict, key, hash) {
        Location::Found { entry, .. } => Some(entry),
        _ => None,
    }
}

/// Dispatches a probe body on the compact index unit width for `slots`, hoisting width
/// selection and sentinel decoding out of the probe loop.
macro_rules! with_index_unit {
    ($slots:expr, |$U:ident| $body:expr) => {{
        let slots = $slots;
        if slots <= 256 {
            type $U = u8;
            $body
        } else if slots <= 65_536 {
            type $U = u16;
            $body
        } else if slots as u64 <= 1_u64 << 32 {
            type $U = u32;
            $body
        } else {
            type $U = u64;
            $body
        }
    }};
}

/// Probe a string without general hash/equality dispatch. The entry and the
/// first reusable bucket both come from this walk. In lookup-only callers the
/// vacant bucket is dead. In a mixed table this is only a spelling lookup;
/// mapping stores must still honor arbitrary stored keys' equality there.
#[inline(always)]
fn locate_str(dict: Gc<Dict>, key: Gc<Str>, hash: i64) -> Location {
    let slots = dict.slots();
    if slots == 0 {
        return Location::Empty;
    }
    let table = dict.key_metadata().expect("nonempty dict key table");
    let indices = table.indices.get();
    let entries = table.entries.get();
    if !dict.general() {
        with_index_unit!(slots, |U| locate_str_unit::<U, false>(indices, entries, slots, key, hash))
    } else {
        with_index_unit!(slots, |U| locate_str_unit::<U, true>(indices, entries, slots, key, hash))
    }
}

#[inline(always)]
fn locate_str_unit<U: index::Unit, const GENERAL: bool>(
    indices: *const u8,
    entries: *const Value,
    slots: usize,
    key: Gc<Str>,
    hash: i64,
) -> Location {
    let mut probe = Probe::new(hash, slots);
    let mut vacancy = None;
    loop {
        // SAFETY: probes supply slots within this table's index allocation.
        let raw = unsafe { index::load_unit::<U>(indices, probe.slot) };
        if raw < U::DUMMY {
            let index = raw.to_usize();
            // SAFETY: `index` names an initialized live entry of this table.
            let stored = unsafe {
                if GENERAL {
                    entries.add(index * 3 + 1).read()
                } else {
                    entries.add(index * 2).read()
                }
            };
            let candidate = if GENERAL {
                Gc::<Str>::downcast(stored)
            } else {
                Gc::<Str>::exact(stored)
            };
            if let Some(candidate) = candidate
                && (candidate == key
                    || (string::cached_hash(candidate).is_none_or(|cached| cached == hash)
                        && eq_distinct_str(candidate, key)))
            {
                return Location::Found { slot: probe.slot, entry: index };
            }
        } else if raw == U::EMPTY {
            return Location::Vacant(vacancy.unwrap_or(probe.slot));
        } else {
            vacancy.get_or_insert(probe.slot);
        }
        probe.advance();
    }
}

#[inline]
fn entry_value(dict: Gc<Dict>, index: usize) -> Value {
    if dict.inline() {
        // Only a receiver with shared keys can share descriptors, and `value_ptr` branches
        // on it already: a dict with a table of its own pays nothing for the test, and an
        // inline one trades it for the projection test it cannot need. No call: the
        // readers of entries stay leaves.
        // SAFETY: as below; an inline receiver has one value word for each entry.
        let value = unsafe { dict.string_values().add(index).read() };
        if dict.mode.get() & MODE_METADATA != 0 && literal::accessor_entry(dict.key_table(), index) {
            return Value::UNDEFINED;
        }
        return value;
    }
    // SAFETY: callers supply a live entry index obtained from a validated lookup/cache.
    unsafe { dict.value_ptr(index).read() }
}

/// The value word of entry `index` as it is stored: for an accessor entry of a receiver
/// sharing its template's descriptors ([`metadata_shared`]) the accessor's halves, which
/// [`value_at`] and every other reader of entries replace with `undefined`.
///
/// # Safety
/// As [`value_at`].
#[inline(always)]
pub unsafe fn slot_word(dict: Gc<Dict>, index: u32) -> Value {
    // SAFETY: the caller's.
    unsafe { dict.value_ptr(index as usize).read() }
}

/// Records a new heap edge at a dict's physical entry index, including compiled stores.
#[inline(always)]
pub fn barrier_at(rt: &Rt, dict: Gc<Dict>, index: usize) {
    rt.barrier_cached(dict, dict.entries_len(), index..index + 1);
}

#[inline]
fn set_entry_value(rt: &Rt, dict: Gc<Dict>, index: usize, value: Value) {
    if crate::runtime::is_lazy_import(value) {
        debug_assert!(!dict.shares_metadata(), "a shared layout's receiver holds no lazy import");
        // A lazy-import object stored over an existing entry must not be read through a
        // cache guarded by the keys version (CPython's module dict watcher): the dict
        // becomes uncacheable until its next key change.
        dict.set_keys_version(rt, KEYS_UNCACHEABLE);
    }
    let slot = dict.value_ptr(index);
    // SAFETY: this initialized value slot belongs to the live entry.
    if unsafe { slot.read() } != value {
        // SAFETY: the owner exclusively owns the slot; no references into its buffer escape.
        unsafe { slot.write(value) };
        if value.is_heap() {
            barrier_at(rt, dict, index);
        }
    }
}

/// Certify that this materialized exact dict contains only string and identity-symbol
/// keys, and that foreign metadata, if present, applies only to symbols.
///
/// Exact JS named reads and overwrites then need no descriptor or arbitrary Python
/// comparison.
pub fn learn_plain_table(rt: &Rt, dict: Gc<Dict>) -> bool {
    if dict.shape.plain_table() { return true; }
    if dict.shape.strings() != 0 || dict.ty() != rt.ty(BuiltinType::Dict)
        || dict.keys_version.get() == KEYS_UNCACHEABLE
        || dict.mode.get() & (MODE_INLINE | MODE_TEMPLATE | MODE_WATCHED) != 0
    {
        return false;
    }
    let symbol_ty = rt.shared.get().literal_shapes.symbol_type;
    let is_symbol = |key: Value| key.is_obj() && Some(rt.type_of(key)) == symbol_ty;
    // Bound the cost of learning on a cold or adversarial object.
    if dict.entries_len() > 128 { return false; }
    if let Some(meta) = dict.attached_metadata() {
        if meta.entries_len() > 16 { return false; }
        for i in 0..meta.entries_len() {
            let info = meta.entry_unhashed(i);
            if info.key != Value::MISSING && (!is_symbol(info.key) || !info.value.is_int()) {
                return false;
            }
        }
    }
    let count = dict.entries_len();
    let mut names = [core::mem::MaybeUninit::uninit(); 128];
    let mut fingerprint = count as u64;
    for (i, slot) in names[..count].iter_mut().enumerate() {
        let entry = dict.entry_unhashed(i);
        if rt.is_lazy_import(entry.value) { return false; }
        let (key, hash) = if let Some(text) = Gc::<Str>::exact(entry.key) {
            (entry.key, string::hash(rt, text) as u64)
        } else if entry.key == Value::MISSING || is_symbol(entry.key) {
            (Value::MISSING, 0)
        } else {
            return false;
        };
        slot.write(key);
        fingerprint = (fingerprint.rotate_left(7) ^ hash).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
    // SAFETY: the entire prefix was written by the loop, and is borrowed only
    // while interning. `intern` neither allocates GC objects nor runs guest code.
    let names = unsafe { core::slice::from_raw_parts(names.as_ptr().cast(), count) };
    let id = rt.shared.get().literal_shapes.plain.borrow_mut().intern(fingerprint, names);
    dict.watchers.set(id);
    dict.shape.set(DictShape::PLAIN_TABLE);
    true
}

/// Validate a predicted entry on the current receiver, not a previous object's
/// layout. No probe-chain equality can be observable on a certified plain table.
#[inline(always)]
pub fn plain_entry(dict: Gc<Dict>, index: u32, name: Value) -> Option<Value> {
    if !dict.shape.plain_table() || !name.is_str() { return None; }
    let table = dict.private_table()?;
    if index as usize >= table.entries_len.get() { return None; }
    let words = 2 + usize::from(dict.general());
    // SAFETY: a materialized table with a checked index: key and value are the
    // last two words of both entry formats, including a deleted entry's hole.
    let pair = unsafe { table.entries.get().add((index as usize + 1) * words - 2) };
    // SAFETY: `pair` is the entry's key word, inside the table (above).
    let key = unsafe { pair.read() };
    if key != name && string::eq_short(Gc::<Str>::exact(key)?, Gc::<Str>::exact(name)?) != Some(true) {
        return None;
    }
    // SAFETY: the entry's value word directly follows its key word.
    Some(unsafe { pair.add(1).read() })
}

/// The most entries [`get_identical`] scans.
pub const IDENTITY_SCAN: usize = 8;

/// The value of the entry whose key is `key` itself in a literal's dict or a certified
/// plain table: entry `hint` first, then, in a dict of at most [`IDENTITY_SCAN`] entries,
/// every entry.
///
/// No hash and no comparison, so `None` says only that no key is that very object (an equal
/// key in another object is not looked for); interned names and the keys `Object.keys` hands
/// out hit. Any other dict gives `None`. Never calls anything.
#[inline(always)]
pub fn get_identical(dict: Gc<Dict>, key: Value, hint: u32) -> Option<Value> {
    let inline = dict.inline();
    // The first key word and the words per entry: a literal's keys are the template's
    // dense two-word entries and its values ours; a materialized table's key and value
    // are the last two words of either entry format.
    let (keys, words, count) = if inline {
        let table = dict.key_table().embedded();
        (table.entries.get(), 2, table.entries_len.get())
    } else if dict.shape.plain_table() {
        let table = dict.private_table()?;
        let words = 2 + usize::from(dict.general());
        (table.entries.get().wrapping_add(words - 2), words, table.entries_len.get())
    } else {
        return None;
    };
    // SAFETY: callers pass `index < count`, an initialized entry of the table read above.
    let key_at = |index: usize| unsafe { keys.add(index * words).read() };
    // SAFETY: as for `key_at`; an inline receiver holds that entry's value word at the
    // same index.
    let value_at = |index: usize| unsafe {
        if inline { dict.string_values().add(index).read() } else { keys.add(index * words + 1).read() }
    };
    let hint = hint as usize;
    if hint < count && key_at(hint) == key {
        return Some(value_at(hint));
    }
    if count > IDENTITY_SCAN {
        return None;
    }
    for index in 0..count {
        if key_at(index) == key {
            return Some(value_at(index));
        }
    }
    None
}

/// [`get_identical`]'s entry index instead of its value.
///
/// The entry whose key is `key` itself on a literal's inline storage or a plain table,
/// `hint` first, then (at most [`IDENTITY_SCAN`] entries) every entry. The index addresses
/// the entry as a shape or keys guard's cached index does ([`set_value_at`]). The
/// interpreter's computed-key store (`o[k] = v`, `vm::ops::js_cache`) finds another interned
/// name of its guarded dict here. Never calls anything.
#[inline(always)]
pub fn identical_index(dict: Gc<Dict>, key: Value, hint: u32) -> Option<u32> {
    let (keys, words, count) = if dict.inline() {
        let table = dict.key_table().embedded();
        (table.entries.get(), 2, table.entries_len.get())
    } else if dict.shape.plain_table() {
        let table = dict.private_table()?;
        let words = 2 + usize::from(dict.general());
        (table.entries.get().wrapping_add(words - 2), words, table.entries_len.get())
    } else {
        return None;
    };
    // SAFETY: callers pass `index < count`, an initialized entry of the table read above.
    let key_at = |index: usize| unsafe { keys.add(index * words).read() };
    let hint = hint as usize;
    if hint < count && key_at(hint) == key {
        return Some(hint as u32);
    }
    if count > IDENTITY_SCAN {
        return None;
    }
    (0..count).find(|&index| key_at(index) == key).map(|index| index as u32)
}

/// Probes an exact string without Python calls or allocation.
pub fn get_str(dict: Gc<Dict>, key: Gc<Str>) -> Option<Value> {
    str_entry(dict, key).map(|index| entry_value(dict, index))
}

/// Finds a string-key entry without Python or allocation; oversized indices cannot be cached.
pub fn str_entry_index(dict: Gc<Dict>, key: Gc<Str>) -> Option<u32> {
    str_entry(dict, key).and_then(|index| u32::try_from(index).ok())
}

/// The address of entry `index`'s value in the entries buffer of `dict`'s embedded table,
/// which no change but a key or storage change (both reset [`Dict::keys_version`]) moves:
/// for machine code reading a value [`str_entry_index`] found under that version. `None`
/// for other storage.
pub fn embedded_value_slot(dict: Gc<Dict>, index: u32) -> Option<*const Value> {
    (dict.has_embedded_table() && !dict.shape.projected() && (index as usize) < dict.entries_len())
        .then(|| dict.value_ptr(index as usize).cast_const())
}

/// The live entry index, word offset of its value in `entries`, and current value.
pub fn str_entry_slot(rt: &Rt, dict: Gc<Dict>, key: Gc<Str>) -> Option<(u32, usize, Value)> {
    // A general table can contain a Python object with the same hash before the string.
    // Never cache a result that would bypass that object's equivalence test.
    let index = find_fast(rt, dict, key.value(rt))??;
    let entry = dict.entry_unhashed(index);
    Gc::<Str>::exact(entry.key)?;
    let word = if dict.shape.projected() { index } else { (index + 1) * dict.entry_words() - 1 };
    Some((u32::try_from(index).ok()?, word, entry.value))
}

/// Loads the live value at a guarded string-key entry index.
///
/// # Safety
/// `index` came from [`str_entry_index`] on this dict with a still-matching nonzero keys
/// version, or on a dict in this runtime whose then-nonzero shape matches `dict.shape`
/// now. The latter guard proves the same key occupies the same entry, not the same buffer.
/// A fresh index from [`find_fast`] on the same unchanged table is also valid.
/// A nonzero, matching [`plain_layout`] pins the positions of *string* keys
/// across materialized receivers, not their values or buffer addresses.
#[inline]
pub unsafe fn value_at(dict: Gc<Dict>, index: u32) -> Value {
    entry_value(dict, index as usize)
}

/// Reads a property directly from a string-shape-guarded receiver.
///
/// # Safety
/// `dict.shape.strings()` matches a nonzero string shape on which `index` was resolved
/// for a live exact string. Both a complete template and its projection fix the ordinal
/// and identify where the values are stored.
#[inline(always)]
pub unsafe fn inline_value_at(dict: Gc<Dict>, index: u32) -> Value {
    // SAFETY: the shape guard proves the slot exists and is initialized.
    unsafe {
        let values = if dict.shape.external() {
            dict.inline_values().cast::<*mut Value>().read()
        } else {
            dict.inline_values()
        };
        values.add(index as usize).read()
    }
}

/// The address of a live entry's value slot, for a cache that reads it after its version
/// guard.
///
/// It stays valid, and keeps meaning that entry, while `dict.keys_version` is
/// unchanged: the entry storage moves or is freed only in `rebuild` and `clear`, which both
/// assign a new version (an empty dict has no entries to point at).
///
/// # Safety
/// The same conditions as [`value_at`]; the pointer is only read, never written (stores go
/// through [`set_value_at`] for the barrier). A shape guard never allows reusing a pointer
/// obtained from a different dictionary.
#[inline(always)]
pub unsafe fn value_slot(dict: Gc<Dict>, index: u32) -> *const Value {
    dict.value_ptr(index as usize)
}

/// A live entry of a dict's own embedded table, found by its value slot
/// ([`table_entry_at`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct TableEntry {
    /// The table's entry buffer ([`Dict::ENTRIES_OFFSET`]) now.
    pub entries: *const Value,
    /// Whether entries carry hashes ([`MODE_GENERAL`]), which fixes the entry layout.
    pub general: bool,
    /// The entry's index, below the table's `entries_len` ([`Dict::ENTRIES_LEN_OFFSET`])
    /// while it is live.
    pub index: usize,
    /// The word of the entry's key from `entries`, the one before its value.
    pub key_word: usize,
    /// The key.
    pub key: Value,
}

/// The entry of `dict`'s embedded table whose value is at `slot`, or `None` when `dict`
/// keeps its values elsewhere (compact or detached storage) or `slot` is no live entry's
/// value. While the dict keeps an embedded table of the same entry layout and the index is
/// below `entries_len`, the entry holds the same key exactly when it was not removed or
/// moved (keys are unique, a removal writes a hole over the key, and a growth that keeps
/// every index copies the entries to the same places).
pub fn table_entry_at(dict: Gc<Dict>, slot: *const Value) -> Option<TableEntry> {
    if !dict.has_embedded_table() {
        return None;
    }
    let key_word = live_value_word(&dict, slot)? - 1;
    let entries = dict.entries();
    Some(TableEntry {
        entries,
        general: dict.general(),
        index: key_word / dict.entry_words(),
        key_word,
        // SAFETY: the word before a live entry's value is its initialized key.
        key: unsafe { entries.add(key_word).read() },
    })
}

/// The word of `slot` from the private entries of `dict` (not inline), when `slot` is the
/// value of one of its live entries.
fn live_value_word(dict: &Dict, slot: *const Value) -> Option<usize> {
    let entries = dict.entries();
    let words = dict.entry_words();
    let word = (slot as usize)
        .checked_sub(entries as usize)
        .filter(|bytes| bytes.is_multiple_of(size_of::<Value>()))?
        / size_of::<Value>();
    let index = word / words;
    if word % words != words - 1 || index < dict.first() || index >= dict.entries_len() {
        return None;
    }
    // SAFETY: `index` is below `entries_len`, so its words are initialized entry words.
    let key = unsafe { entries.add(word - 1).read() };
    (key != HOLE.key).then_some(word)
}

// Compiled code addresses a detached table's entries as `Value` words from its pointer.
const _: () = assert!(Dict::DETACHED_ENTRIES_OFFSET.is_multiple_of(size_of::<Value>()));

/// The word, from `dict`'s detached table pointer ([`Dict::DETACHED_TABLE_OFFSET`]), of
/// `slot`: the value of a live entry of that table, whose entries start
/// [`Dict::DETACHED_ENTRIES_OFFSET`] bytes past the pointer. For machine code that loads
/// the value through that pointer under the dict's keys version: every key or storage
/// change resets the version, and a rebuild, a growth or a clear also replaces or drops
/// the buffer, so the pointer is read from the dict at each load. `None` for every other
/// storage (an embedded table, a compact or projected dict, whose string values live
/// outside the table, a cleared dict) and for a slot that is no live entry's value.
pub fn detached_value_word(dict: Gc<Dict>, slot: *const Value) -> Option<usize> {
    if dict.mode.get() & (MODE_INLINE | MODE_DETACHED) != MODE_DETACHED {
        return None;
    }
    let table = dict.detached_table()?;
    let entries = core::ptr::from_ref(table).addr() + Dict::DETACHED_ENTRIES_OFFSET;
    if table.entries.get().addr() != entries {
        return None;
    }
    Some(Dict::DETACHED_ENTRIES_OFFSET / size_of::<Value>() + live_value_word(&dict, slot)?)
}

/// Replaces a version-guarded entry value with a barrier, preserving its key version.
///
/// # Safety
/// The same live-entry and matching nonzero-version conditions as `value_at` must hold,
/// and `dict` must be a mutable dictionary (not the embedded table of a frozendict).
#[inline]
pub unsafe fn set_value_at(rt: &Rt, dict: Gc<Dict>, index: u32, value: Value) {
    set_entry_value(rt, dict, index as usize, value);
}

/// Gets the key at an entry whose nonzero keys version or shape is still guarded.
///
/// # Safety
/// The same live-entry and version conditions as [`value_at`] must hold.
#[inline(always)]
pub unsafe fn key_at(dict: Gc<Dict>, index: u32) -> Value {
    dict.entry_unhashed(index as usize).key
}

/// The key and value of entry `index` of `dict`, in any representation; `None` for an index
/// past the entries or a hole. Never hashes, compares strings or calls anything.
#[inline]
pub fn entry_pair(dict: Gc<Dict>, index: u32) -> Option<(Value, Value)> {
    let index = index as usize;
    if index >= dict.entries_len() {
        return None;
    }
    let entry = dict.entry_unhashed(index);
    (!entry.key.is_missing()).then_some((entry.key, entry.value))
}

/// The value of entry `index` of `dict` when that entry's key is `name` itself.
///
/// Any representation; `None` for an index past the entries, a hole or another key. Never
/// hashes, compares strings or calls anything. A JS read cache proving an own entry's
/// presence at its trained index on every hit (the interned site name is the key) uses it
/// on receivers whose keys version belongs to one object.
#[inline]
pub fn identical_entry(dict: Gc<Dict>, index: u32, name: Value) -> Option<Value> {
    let index = index as usize;
    if index >= dict.entries_len() {
        return None;
    }
    let entry = dict.entry_unhashed(index);
    (entry.key == name).then_some(entry.value)
}

/// [`identical_entry`] giving the value word as it is stored ([`slot_word`]): for a caller
/// that knows from the dict's descriptors what the entry is.
#[inline]
pub fn identical_word(dict: Gc<Dict>, index: u32, name: Value) -> Option<Value> {
    let at = index as usize;
    if at >= dict.entries_len() {
        return None;
    }
    if !dict.inline() {
        // Only a receiver with shared keys shows another value than its word.
        let entry = dict.entry_unhashed(at);
        return (entry.key == name).then_some(entry.value);
    }
    // SAFETY: an initialized dense entry of the template, and the receiver's word for it.
    unsafe {
        let key = dict.key_table().embedded().entries.get().add(at * 2).read();
        (key == name).then(|| dict.string_values().add(at).read())
    }
}

/// Replaces a guarded entry without a GC write barrier or lazy-import invalidation.
///
/// # Safety
/// The conditions of [`set_value_at`] must hold. `value` is not a lazy import, and this
/// indexed store needs no barrier (the caller has tested [`Rt::needs_indexed_barrier`]).
#[inline(always)]
pub unsafe fn set_value_at_unwatched(dict: Gc<Dict>, index: u32, value: Value) {
    // SAFETY: the guard in the caller identifies the live value slot, with exclusive writes.
    unsafe { value_slot(dict, index).cast_mut().write(value) };
}

/// The hash of a builtin number, exact string or JS symbol, without Python slot dispatch.
///
/// A JS symbol hashes and compares by identity (`object.__hash__`, `object.__eq__`), so a
/// probe for one runs no Python either: [`fast_key_eq`] declines only a candidate object of
/// another type that happens to carry the same hash.
#[inline]
pub(crate) fn fast_key_hash(rt: &Rt, key: Value) -> Option<i64> {
    if key.is_int_or_bool() {
        Some(hashing::reserve(key.as_int()))
    } else if key.is_float() {
        Some(float::hash(key.as_f64()))
    } else if key.is_bigint() {
        Some(int::hash(key))
    } else if let Some(text) = Gc::<Str>::exact(key) {
        Some(string::hash(rt, text))
    } else {
        (key.is_obj() && rt.shared.get().literal_shapes.symbol_type == Some(rt.type_of(key)))
            .then(|| hashing::identity(key))
    }
}

/// Whether [`fast_key_hash`] hashes `key` without consulting Python.
#[inline(always)]
pub(crate) const fn is_fast_key(key: Value) -> bool {
    key.is_int_or_bool() || key.is_float() || key.is_str() || key.is_bigint()
}

/// Compares two distinct exact strings whose hashes already matched (or where the
/// candidate's hash is uncached), avoiding `string::eq`'s redundant identity and hash checks.
#[inline(always)]
fn eq_distinct_str(candidate: Gc<Str>, key: Gc<Str>) -> bool {
    if let Some(b) = key.narrow() {
        return candidate.narrow().is_some_and(|a| {
            // SAFETY: both slices are readable for their length.
            a.len() == b.len() && unsafe { crate::layout::equal_bytes(a.as_ptr(), b.as_ptr(), a.len()) }
        });
    }
    string::eq(candidate, key)
}

/// Native equality against an [`is_fast_key`] key whose hash already matched, or `None` if
/// the full protocol is needed.
#[inline]
pub(crate) fn fast_key_eq(candidate: Value, key: Value) -> Option<bool> {
    if candidate.is_int_or_bool() {
        if key.is_int_or_bool() {
            return Some(candidate.int_eq(key));
        }
        return Some(key.is_float() && candidate.as_int() as f64 == key.as_f64());
    }
    if candidate.is_float() {
        if key.is_float() {
            return Some(candidate.as_f64() == key.as_f64());
        }
        // The float may exactly represent a heap integer. Never decide that case
        // by converting the integer to f64: that would round near-misses to hits.
        if key.is_bigint() {
            return None;
        }
        return Some(key.is_int_or_bool() && candidate.as_f64() == key.as_int() as f64);
    }
    if let Some(candidate) = Gc::<Str>::exact(candidate) {
        return Some(Gc::<Str>::exact(key).is_some_and(|key| eq_distinct_str(candidate, key)));
    }
    if candidate.is_bigint() {
        if key.is_bigint() {
            return Some(int::exact_bigint_eq(candidate, key));
        }
        // Canonical heap ints are outside the immediate range, but can equal a float.
        return (!key.is_float()).then_some(false);
    }
    None
}

/// [`fast_key_eq`] in a probe loop, out of line: a probe calls it only for a stored hash
/// equal to the key's but a different key word, and inlined its per-key setup would be
/// hoisted ahead of every probe.
#[cold]
#[inline(never)]
fn probe_key_eq(candidate: Value, key: Value) -> Option<bool> {
    fast_key_eq(candidate, key)
}

/// Probes builtin numbers, exact strings or JS symbols without allocation or Python callbacks.
///
/// `None` is a guard miss (unsupported key or required user equality); `Some(None)` is a
/// genuine miss. No pointers into the backing table survive this call.
#[inline]
pub fn lookup_fast(rt: &Rt, dict: Gc<Dict>, key: Value) -> Option<Option<Value>> {
    Some(find_fast(rt, dict, key)?.map(|index| entry_value(dict, index)))
}

/// Looks up an exact string using the live shared string layout, with no
/// dictionary-specific guard. `Some(None)` certifies the key's absence;
/// outer `None` means the receiver has no shared layout.
#[inline]
pub fn shared_string_index(rt: &Rt, dict: Gc<Dict>, key: Gc<Str>) -> Option<Option<usize>> {
    let bits = dict.shape.0.get();
    if bits == 0 {
        return None;
    }
    let shape = if bits == DictShape::PLAIN_TABLE {
        let layout = dict.watchers.get();
        if layout == 0 {
            return None;
        }
        DictShape::PLAIN_TABLE | u16::from(layout)
    } else {
        bits & !DictShape::SYMBOL_SUFFIX
    };
    Some(literal::shape_index(rt, dict, shape, key))
}

/// [`lookup_fast`]'s probe: the entry index of `key`, valid until the table changes.
///
/// The entry's value is word `index * words + words - 1` of `dict.entries`, `words` 3 in a
/// general table, 1 for inline values, else 2. `Some(None)` when absent, `None` when deciding
/// needs Python.
#[inline]
pub fn find_fast(rt: &Rt, dict: Gc<Dict>, key: Value) -> Option<Option<usize>> {
    if let Some(text) = Gc::<Str>::exact(key) {
        if let Some(index) = shared_string_index(rt, dict, text) {
            return Some(index);
        }
        if !dict.general() {
            // Exact str keys only: no collision in this probe can invoke guest equality.
            return Some(str_entry_hashed(dict, text, string::hash(rt, text)));
        }
    }
    // An immediate int needs no call for its hash.
    let hash = if key.is_int_or_bool() { hashing::reserve(key.as_int()) } else { fast_key_hash(rt, key)? };
    let slots = dict.slots();
    if slots == 0 {
        return Some(None);
    }
    let table = dict.key_metadata().expect("nonempty dict key table");
    let indices = table.indices.get();
    let entries = table.entries.get();
    if dict.general() {
        with_index_unit!(slots, |U| find_fast_unit::<U, true>(rt, indices, entries, slots, key, hash))
    } else {
        with_index_unit!(slots, |U| find_fast_unit::<U, false>(rt, indices, entries, slots, key, hash))
    }
}

#[inline(always)]
fn find_fast_unit<U: index::Unit, const GENERAL: bool>(
    rt: &Rt,
    indices: *const u8,
    entries: *const Value,
    slots: usize,
    key: Value,
    hash: i64,
) -> Option<Option<usize>> {
    let mut probe = Probe::new(hash, slots);
    loop {
        // SAFETY: probes supply slots within this table's index allocation.
        let raw = unsafe { index::load_unit::<U>(indices, probe.slot) };
        if raw < U::DUMMY {
            let index = raw.to_usize();
            // SAFETY: `index` names an initialized live entry of this table.
            let (stored_hash, stored) = unsafe {
                if GENERAL {
                    let entry = entries.add(index * 3);
                    (entry.cast::<i64>().read(), entry.add(1).read())
                } else {
                    let stored = entries.add(index * 2).read();
                    (0, stored)
                }
            };
            if stored == key {
                return Some(Some(index));
            }
            let cand_hash = if GENERAL {
                stored_hash
            } else {
                string::hash(rt, Gc::<Str>::downcast(stored).expect("string-only table"))
            };
            if cand_hash == hash && probe_key_eq(stored, key)? {
                return Some(Some(index));
            }
        } else if raw == U::EMPTY {
            return Some(None);
        }
        probe.advance();
    }
}

/// An ordinary private table of hashed entries, for the int-key stores of [`set_fast`] and
/// [`increment_counter`]: only `MODE_GENERAL` (and `MODE_COLLISIONS`) set, so no watcher,
/// JIT mark, sealed template, JS metadata, inline or detached storage, and no literal shape.
/// For such a table a new key is a bucket store and an append, and [`Dict::changed`] is the
/// mutation count plus the unversioned keys. Its layout is read once.
#[derive(Clone, Copy)]
struct PlainTable<'a> {
    table: &'a Table,
    indices: *mut u8,
    slots: usize,
    entries: *mut Value,
}

impl<'a> PlainTable<'a> {
    /// `dict`'s table, when it is plain and allocated.
    #[inline(always)]
    fn of(dict: &'a Dict) -> Option<Self> {
        if dict.mode.get() & !MODE_COLLISIONS != MODE_GENERAL || dict.shape.0.get() != 0 {
            return None;
        }
        let table = dict.embedded();
        let slots = table.slots.get();
        (slots != 0).then(|| Self {
            table,
            indices: table.indices.get(),
            slots,
            entries: table.entries.get(),
        })
    }

    /// The live entry of `key` (`Ok`), or the bucket an insertion takes (`Err`), as
    /// [`locate_fast`] finds them; `None` when a probed key needs the general equality.
    #[inline(always)]
    fn find(self, key: Value, hash: i64) -> Option<Result<usize, usize>> {
        with_index_unit!(self.slots, |U| self.find_unit::<U>(key, hash))
    }

    #[inline(always)]
    fn find_unit<U: index::Unit>(self, key: Value, hash: i64) -> Option<Result<usize, usize>> {
        let mut probe = Probe::new(hash, self.slots);
        let mut vacancy = None;
        loop {
            // SAFETY: probes supply slots within this table's index allocation.
            let raw = unsafe { index::load_unit::<U>(self.indices, probe.slot) };
            if raw < U::DUMMY {
                let index = raw.to_usize();
                // SAFETY: a live general entry is its hash, key and value words.
                let (stored_hash, stored) = unsafe {
                    let entry = self.entries.add(index * 3);
                    (entry.cast::<i64>().read(), entry.add(1).read())
                };
                if stored == key || (stored_hash == hash && probe_key_eq(stored, key)?) {
                    return Some(Ok(index));
                }
            } else if raw == U::EMPTY {
                return Some(Err(vacancy.unwrap_or(probe.slot)));
            } else {
                vacancy.get_or_insert(probe.slot);
            }
            probe.advance();
        }
    }

    /// The value word of live entry `index`.
    #[inline(always)]
    const fn value(self, index: usize) -> *mut Value {
        self.entries.wrapping_add(index * 3 + 2)
    }

    /// Appends `key: value` at the vacant bucket `slot`, as [`insert_absent`] does; `false`,
    /// with nothing changed, when the table has no room left (the caller grows it).
    #[inline(always)]
    fn append(self, rt: &Rt, dict: Gc<Dict>, slot: usize, entry: Entry) -> bool {
        let table = self.table;
        let usable = table.usable.get();
        if usable == 0 {
            return false;
        }
        let probe = Probe::new(entry.hash, self.slots);
        if probe.slot != slot {
            dict.mark_insert_path(probe, slot);
        }
        let index = table.entries_len.get();
        // SAFETY: an appended entry and `slot` lie within this exclusively owned table.
        unsafe {
            let words = self.entries.add(index * 3);
            words.cast::<i64>().write(entry.hash);
            words.add(1).write(entry.key);
            words.add(2).write(entry.value);
            index::store_for_slots(self.indices, self.slots, slot, index);
        }
        table.entries_len.set(index + 1);
        table.used.set(table.used.get() + 1);
        table.usable.set(usable - 1);
        if entry.key.is_heap() || entry.value.is_heap() {
            barrier_at(rt, dict, index);
        }
        // `Dict::changed` of a plain table: no watcher, metadata or JIT mark to report to.
        table.mutations.set(table.mutations.get().wrapping_add(1));
        dict.keys_version.set(KEYS_UNVERSIONED);
        true
    }
}

/// An ordinary private table of exact-string entries, for the string-key stores of
/// [`store_string`], [`increment_counter`] and [`insert_counter_one`]: no `MODE_GENERAL`,
/// watcher, JIT mark, sealed template, JS metadata, inline or detached storage, and no
/// literal shape. Every live entry is two words (`[key, value]`) whose key is an exact `Str`.
#[derive(Clone, Copy)]
struct PlainStrTable<'a> {
    table: &'a Table,
    indices: *mut u8,
    slots: usize,
    entries: *mut Value,
}

impl<'a> PlainStrTable<'a> {
    /// `dict`'s table, when it is a plain allocated string-only table.
    #[inline(always)]
    fn of(dict: &'a Dict) -> Option<Self> {
        if dict.mode.get() & !MODE_COLLISIONS != 0 || dict.shape.0.get() != 0 {
            return None;
        }
        let table = dict.embedded();
        let slots = table.slots.get();
        (slots != 0).then(|| Self {
            table,
            indices: table.indices.get(),
            slots,
            entries: table.entries.get(),
        })
    }

    /// The live entry of `text` (`Ok`), or the bucket an insertion takes (`Err`).
    #[inline(always)]
    fn find(self, key: Value, text: Gc<Str>, hash: i64) -> Result<usize, usize> {
        with_index_unit!(self.slots, |U| self.find_unit::<U>(key, text, hash))
    }

    #[inline(always)]
    fn find_unit<U: index::Unit>(self, key: Value, text: Gc<Str>, hash: i64) -> Result<usize, usize> {
        let mut probe = Probe::new(hash, self.slots);
        let mut vacancy = None;
        loop {
            // SAFETY: probes supply slots within this table's index allocation.
            let raw = unsafe { index::load_unit::<U>(self.indices, probe.slot) };
            if raw < U::DUMMY {
                let index = raw.to_usize();
                // SAFETY: a live string-only entry is its key and value words.
                let stored = unsafe { self.entries.add(index * 2).read() };
                if stored == key {
                    return Ok(index);
                }
                if let Some(candidate) = Gc::<Str>::exact(stored)
                    && string::cached_hash(candidate).is_none_or(|cached| cached == hash)
                    && eq_distinct_str(candidate, text)
                {
                    return Ok(index);
                }
            } else if raw == U::EMPTY {
                return Err(vacancy.unwrap_or(probe.slot));
            } else {
                vacancy.get_or_insert(probe.slot);
            }
            probe.advance();
        }
    }

    /// The value word of live entry `index`.
    #[inline(always)]
    const fn value(self, index: usize) -> *mut Value {
        self.entries.wrapping_add(index * 2 + 1)
    }

    /// Appends `key: value` at the vacant bucket `slot`, returning `false` when full.
    #[inline(always)]
    fn append(self, rt: &Rt, dict: Gc<Dict>, slot: usize, key: Value, value: Value, hash: i64) -> bool {
        let table = self.table;
        let usable = table.usable.get();
        if usable == 0 {
            return false;
        }
        let probe = Probe::new(hash, self.slots);
        if probe.slot != slot {
            dict.mark_insert_path(probe, slot);
        }
        let index = table.entries_len.get();
        // SAFETY: an appended entry and `slot` lie within this exclusively owned table.
        unsafe {
            let words = self.entries.add(index * 2);
            words.write(key);
            words.add(1).write(value);
            index::store_for_slots(self.indices, self.slots, slot, index);
        }
        table.entries_len.set(index + 1);
        table.used.set(table.used.get() + 1);
        table.usable.set(usable - 1);
        // `key` is always a heap `Str`, so the appended entry always adds a heap edge.
        barrier_at(rt, dict, index);
        // `Dict::changed` of a plain table: no watcher, metadata or JIT mark to report to.
        table.mutations.set(table.mutations.get().wrapping_add(1));
        dict.keys_version.set(KEYS_UNVERSIONED);
        true
    }
}

/// The table fields a native probe loop reads, hoisted out of the loop: nothing changes
/// the table while a probe that runs no Python is in progress.
#[derive(Clone, Copy)]
struct TableView {
    indices: *const u8,
    width: usize,
    entries: *const Value,
    words: usize,
    general: bool,
}

impl TableView {
    /// The view of `dict`'s current table; `dict.slots` must be nonzero.
    #[inline(always)]
    const fn of(dict: &Dict) -> Self {
        let table = dict.key_metadata().expect("nonempty dict key table");
        let general = dict.general();
        Self {
            indices: table.indices.get(),
            width: index_width(table.slots.get()),
            entries: table.entries.get(),
            words: if general { 3 } else { 2 },
            general,
        }
    }

    /// The entry index in bucket `slot` (or `EMPTY`/`DUMMY`).
    #[inline(always)]
    fn bucket(self, slot: usize) -> usize {
        // SAFETY: probes supply slots within the table the view was taken from.
        unsafe { index::load(self.indices, slot, self.width) }
    }

    /// The key of live entry `index`.
    #[inline(always)]
    const fn key(self, index: usize) -> Value {
        // SAFETY: `index` names an initialised entry of the viewed table; the key is the
        // second-to-last word of an entry.
        unsafe { self.entries.add(index * self.words + self.words - 2).read() }
    }

    /// The hash of live entry `index` (whose key is `key`): stored in a general table, the
    /// key's cached hash in a string table.
    #[inline(always)]
    fn stored_hash(self, rt: &Rt, index: usize, key: Value) -> i64 {
        if self.general {
            // SAFETY: a general entry starts with its hash word.
            unsafe { self.entries.add(index * self.words).cast::<i64>().read() }
        } else {
            string::hash(rt, Gc::<Str>::downcast(key).expect("string-only table"))
        }
    }
}

/// The probe hash of an immediate int or an exact `str` whose hash is cached, for the
/// [`probe_first`] family; `None` for anything else.
#[inline(always)]
pub(crate) fn first_probe_hash(key: Value) -> Option<i64> {
    if key.is_int_or_bool() {
        return Some(hashing::reserve(key.as_int()));
    }
    string::cached_hash(Gc::<Str>::exact(key)?)
}

/// `stored` is the key `key` when both are identical or equal immediate ints (bools
/// included).
#[inline(always)]
fn first_probe_match(stored: Value, key: Value) -> bool {
    stored == key || (stored.is_int_or_bool() && key.is_int_or_bool() && stored.int_eq(key))
}

/// The entry of `key` decided by the first slot of its probe sequence alone:
/// `Some(Some(index))` when that slot holds `key` identically, as an equal immediate int or
/// (with `STRINGS`) as an equal string of at most 16 payload bytes, `Some(None)` when it is
/// empty (the key is absent), `None` otherwise (a collision, a deleted slot, another string,
/// other key kinds: the general path decides). The string compare costs registers: handlers
/// that inline many other paths (the compare branches) use the identity probe.
///
/// One slot and no comparison loop, so the interpreter's fast handlers that inline it keep
/// their few registers (a probe loop made `GET_ITEM_DICT` spill on every hit).
#[inline(always)]
#[expect(
    clippy::option_option,
    reason = "three outcomes: found, proven absent, undecided"
)]
fn first_entry<const STRINGS: bool>(dict: Gc<Dict>, key: Value) -> Option<Option<usize>> {
    let hash = first_probe_hash(key)?;
    let slots = dict.slots();
    if slots == 0 {
        return Some(None);
    }
    let index = dict.bucket(hash as usize & (slots - 1));
    if index == EMPTY {
        return Some(None);
    }
    if index == DUMMY {
        return None;
    }
    let stored = dict.entry_unhashed(index).key;
    if first_probe_match(stored, key) {
        return Some(Some(index));
    }
    if !STRINGS {
        return None;
    }
    // An equal string that is another object (a key built at run time): its cached hash
    // first, then a short inline compare.
    let equal = Gc::<Str>::exact(stored).is_some_and(|stored| {
        string::cached_hash(stored) == Some(hash)
            && Gc::<Str>::exact(key).is_some_and(|key| string::eq_short(stored, key) == Some(true))
    });
    equal.then_some(Some(index))
}

/// `dict[key]` decided by the first slot of the probe sequence alone, for interpreter leaf
/// paths (no call, no allocation, no panic branch).
///
/// `key` must be an immediate int or an exact `str` with a cached hash. `Some(Some(value))`
/// when the first slot holds the key ([`first_entry`]), `Some(None)` when it is empty (the
/// key is absent), `None` otherwise (collision, deleted slot, other key kinds): take the
/// general path ([`lookup_fast`]).
#[inline(always)]
pub fn probe_first(_rt: &Rt, dict: Gc<Dict>, key: Value) -> Option<Option<Value>> {
    Some(first_entry::<false>(dict, key)?.map(|index| entry_value(dict, index)))
}

/// [`probe_first`] that also matches an equal string of at most 16 payload bytes in the first
/// slot (a key built at run time), for the subscript handlers.
#[inline(always)]
pub fn probe_first_str(_rt: &Rt, dict: Gc<Dict>, key: Value) -> Option<Option<Value>> {
    Some(first_entry::<true>(dict, key)?.map(|index| entry_value(dict, index)))
}

/// The mode, slot count and outcome of a compiled identity probe (`None` value at EMPTY).
///
/// Supports immediate ints except `-1`, boxed signed 64-bit ints except `i64::MIN`,
/// and exact strings with a cached hash.
/// Dummies and different hashes cannot match; equal hashes on non-identical keys require
/// Python equality, so the trace does not specialise in that case.
pub fn identity_probe_layout(dict: Gc<Dict>, key: Value) -> Option<(u8, usize, Option<Value>)> {
    if !dict.has_embedded_table() { return None; }
    physical_probe_layout(dict, key)
}

/// An entry probe on a certified detached JS dictionary. The recorder must
/// load table members through the guarded live descriptor, not the compact
/// object's inline tail.
pub fn detached_named_probe_layout(dict: Gc<Dict>, key: Value) -> Option<(u8, usize, Option<Value>)> {
    if !dict.shape.plain_table() || dict.mode.get() & MODE_DETACHED == 0 || !key.is_str() {
        return None;
    }
    dict.detached_table()?;
    physical_probe_layout(dict, key)
}

/// [`identity_probe_layout`] of a JS symbol `key`, which hashes and compares by identity
/// ([`fast_key_hash`]), with that hash: a trace probes a constant symbol (guarded identical)
/// with this hash as a constant.
pub fn symbol_probe_layout(rt: &Rt, dict: Gc<Dict>, key: Value) -> Option<(u8, usize, Option<Value>, i64)> {
    if !dict.has_embedded_table()
        || !key.is_obj()
        || rt.shared.get().literal_shapes.symbol_type != Some(rt.type_of(key))
    {
        return None;
    }
    let hash = hashing::identity(key);
    let (mode, slots, found) = probe_layout_hashed(dict, key, hash)?;
    Some((mode, slots, found, hash))
}

fn physical_probe_layout(dict: Gc<Dict>, key: Value) -> Option<(u8, usize, Option<Value>)> {
    let hash = if key.is_bigint() && int::to_i64(key)? != i64::MIN {
        int::hash(key)
    } else if key.is_str() || key.is_int() && key.as_int() != -1 {
        first_probe_hash(key)?
    } else {
        return None;
    };
    probe_layout_hashed(dict, key, hash)
}

/// [`physical_probe_layout`] of `key` whose hash is `hash`.
fn probe_layout_hashed(dict: Gc<Dict>, key: Value, hash: i64) -> Option<(u8, usize, Option<Value>)> {
    let slots = dict.slots();
    if slots == 0 {
        return None;
    }

    let mut probe = Probe::new(hash, slots);
    loop {
        let index = dict.bucket(probe.slot);
        if index == EMPTY {
            return Some((dict.mode.get(), slots, None));
        }
        if index != DUMMY {
            let entry = dict.entry_unhashed(index);
            if entry.key == key {
                return Some((dict.mode.get(), slots, Some(entry.value)));
            }
            let candidate_hash = if dict.general() {
                entry.hash
            } else {
                string::cached_hash(Gc::<Str>::exact(entry.key)?)?
            };
            if candidate_hash == hash {
                return None;
            }
        }
        probe.advance();
    }
}

/// `dict[key] = value` for a key already present that [`probe_first`] finds, behind the
/// barrier; `false`, with nothing changed, otherwise (no insertion, no resize).
#[inline(always)]
pub fn store_first(rt: &Rt, dict: Gc<Dict>, key: Value, value: Value) -> bool {
    if dict.mode.get() & (MODE_WATCHED | MODE_TEMPLATE | MODE_METADATA) != 0 && dict.leaf_store_declined() {
        return false;
    }
    let Some(Some(index)) = first_entry::<true>(dict, key) else {
        return false;
    };
    set_entry_value(rt, dict, index, value);
    true
}

/// [`store_first`] without the write barrier, for interpreter leaf paths that have just
/// tested that it would do nothing.
///
/// # Safety
/// `value` is not a heap pointer, or `gc::Heap::needs_barrier` returned false for
/// `dict`'s header with no allocation, collection or safepoint since (gc.md (b),
/// "Barrier tests in fast handlers").
#[inline(always)]
pub unsafe fn store_first_unwatched(dict: Gc<Dict>, key: Value, value: Value) -> bool {
    if dict.mode.get() & (MODE_WATCHED | MODE_TEMPLATE | MODE_METADATA) != 0 && dict.leaf_store_declined() {
        return false;
    }
    let lazy = crate::runtime::is_lazy_import(value);
    if lazy && (dict.mode.get() & MODE_JIT != 0 || dict.shape.projected()) {
        // The keys version change must reach the JIT, which needs the runtime.
        return false;
    }
    let Some(Some(index)) = first_entry::<true>(dict, key) else {
        return false;
    };
    let slot = dict.value_ptr(index);
    // SAFETY: as above; no references into the entry buffer escape.
    if unsafe { slot.read() } != value {
        if lazy {
            cold_path();
            // As in `set_entry_value`: caches guarded by the keys version must not see it.
            dict.shape.set(0);
            dict.keys_version.set(KEYS_UNCACHEABLE);
        }
        // SAFETY: as above; the caller's barrier test makes the barrier a no-op.
        unsafe { slot.write(value) };
    }
    true
}

/// Implements subscription, including a subclass's `__missing__` hook.
pub fn getitem(rt: &mut Rt, dict: Gc<Dict>, key: Value) -> PyResult<Value> {
    if let Some(value) = lookup(rt, dict, key)? {
        return Ok(value);
    }
    missing(rt, dict, key)
}

/// A subscript of `dict` that found no `key`: a subclass's `__missing__(key)`, else
/// `KeyError(key)`.
pub fn missing(rt: &mut Rt, dict: Gc<Dict>, key: Value) -> PyResult<Value> {
    if dict.ty() != rt.ty(BuiltinType::Dict)
        && let Some(method) = dict.ty().slot(Slot::Missing)
    {
        let this = dict.value(rt);
        return call::call_method_value(rt, method, this, &[key], Value::NONE);
    }
    Err(rt.raise(Exc::KeyError, key))
}

/// `dict.setdefault(key, default)`: the value `key` holds, else `default`, inserted.
pub fn setdefault(rt: &mut Rt, dict: Gc<Dict>, key: Value, default: Value) -> PyResult<Value> {
    let hash = container_hash(rt, key, "dict key")?;
    let location = locate_hashed(rt, dict, key, hash)?;
    setdefault_at(rt, dict, key, default, hash, location)
}

/// `dict[key] = value` when the key needs no Python to hash or to compare with the keys it
/// meets while probing.
///
/// Returns `None`, with nothing changed, when `key` is not a builtin number or an exact
/// string, or when a probed key needs the general equality; `Some` carries the store's
/// result otherwise (an insertion may grow the table and fail with `MemoryError`). Keeps
/// the original equal key and insertion position, as [`setitem`] does.
pub fn set_fast(rt: &mut Rt, dict: Gc<Dict>, key: Value, value: Value) -> Option<PyResult<()>> {
    set_fast_mode::<false>(rt, dict, key, value)
}

/// A trace has proved the JS receiver/prototype assignment protocol, but not the
/// current key's identity.
///
/// Preserve JS canonicalization for fresh string names; decline user comparison and
/// lazy-import invalidation before any mutation.
pub fn set_js_fast(rt: &mut Rt, dict: Gc<Dict>, key: Value, value: Value) -> Option<PyResult<()>> {
    if rt.is_lazy_import(value) { return None; }
    set_fast_mode::<true>(rt, dict, key, value)
}

fn set_fast_mode<const JS: bool>(rt: &mut Rt, dict: Gc<Dict>, key: Value, value: Value) -> Option<PyResult<()>> {
    // An immediate int skips the string store's frame and the general key hash.
    let hash = if key.is_int_or_bool() {
        let hash = hashing::reserve(key.as_int());
        if let Some(stored) = store_plain(rt, dict, Entry { hash, key, value }) {
            return stored;
        }
        hash
    } else {
        if let Some(result) = store_string::<JS>(rt, dict, key, value) {
            return Some(result);
        }
        fast_key_hash(rt, key)?
    };
    let location = locate_fast(rt, dict, key, hash)?;
    Some(store_at(rt, dict, key, value, hash, location))
}

fn store_string<const JS: bool>(
    rt: &mut Rt, dict: Gc<Dict>, key: Value, value: Value,
) -> Option<PyResult<()>> {
    let text = Gc::<Str>::exact(key)?;
    if let Some(plain) = PlainStrTable::of(&dict) {
        let hash = string::hash(rt, text);
        return Some(match plain.find(key, text, hash) {
            Ok(index) => {
                if !JS && crate::runtime::is_lazy_import(value) {
                    set_entry_value(rt, dict, index, value);
                } else {
                    let slot = plain.value(index);
                    // SAFETY: this initialized value slot belongs to the live entry.
                    if unsafe { slot.read() } != value {
                        // SAFETY: exclusively owned slot; no buffer reference escapes.
                        unsafe { slot.write(value) };
                        if value.is_heap() {
                            barrier_at(rt, dict, index);
                        }
                    }
                }
                Ok(())
            }
            Err(slot) if plain.append(rt, dict, slot, key, value, hash) => Ok(()),
            Err(slot) => insert_absent_slow(rt, dict, key, value, hash, false, Location::Vacant(slot)),
        });
    }
    let shape = dict.shape.strings();
    if shape != 0 {
        if let Some(index) = literal::shape_index(rt, dict, shape, text) {
            // Only mutable, unwatched receivers have a shape; retain the normal write barrier
            // and lazy-import invalidation without looking up the entry a second time.
            set_entry_value(rt, dict, index, value);
            return Some(Ok(()));
        }
        match literal::try_growable_insert::<JS>(rt, dict, text, value) {
            Ok(true) => return Some(Ok(())),
            Err(error) => return Some(Err(error)),
            Ok(false) => {}
        }
        if dict.inline() && dict.shape.strings() == shape {
            // Even if learning the transition allocated, the still-live shape
            // proves absence. Shared keys have no append credits: only the
            // rebuilt private table needs a vacancy, not the old template.
            let hash = string::hash(rt, text);
            return Some(insert_absent(rt, dict, key, value, hash, Location::Empty));
        }
    }
    if dict.general() { return None; }
    let hash = string::hash(rt, text);
    let location = locate_str(dict, text, hash);
    Some(store_at(rt, dict, key, value, hash, location))
}

/// Inserts `default` only when absent, with the same no-callback probe as [`set_fast`].
///
/// `None` means the key needs the general protocol; nothing changed.
pub fn setdefault_fast(
    rt: &mut Rt,
    dict: Gc<Dict>,
    key: Value,
    default: Value,
) -> Option<PyResult<Value>> {
    let hash = fast_key_hash(rt, key)?;
    let location = locate_fast(rt, dict, key, hash)?;
    Some(setdefault_at(rt, dict, key, default, hash, location))
}

#[inline]
fn setdefault_at(
    rt: &mut Rt,
    dict: Gc<Dict>,
    key: Value,
    default: Value,
    hash: i64,
    location: Location,
) -> PyResult<Value> {
    if let Location::Found { entry, .. } = location {
        return Ok(dict.entry_unhashed(entry).value);
    }
    insert_absent(rt, dict, key, default, hash, location)?;
    Ok(default)
}

/// One step of a counter, `dict[key] += 1` where a missing key counts as zero, without
/// Python: an existing immediate-int value plus one, or one for an absent key, stored; the
/// new count. Compiled code runs it for `defaultdict(int)` and `Counter` subscription and for
/// `dict[key] = dict.get(key, 0) + 1`, hit or miss alike.
///
/// `None` with nothing changed for a key that needs Python to hash or compare, a value that
/// is not an immediate int or whose successor is not, or a dict whose changes report to a
/// watcher, a sealed literal template, or a literal shape.
pub fn increment_counter(rt: &mut Rt, dict: Gc<Dict>, key: Value) -> Option<PyResult<Value>> {
    let mode = dict.mode.get();
    if dict.shape.0.get() == 0 {
        if key.is_int_or_bool() && mode & !MODE_COLLISIONS == MODE_GENERAL {
            return increment_counter_int(rt, dict, key);
        }
        if let Some(text) = Gc::<Str>::exact(key) && mode & !MODE_COLLISIONS == 0 {
            return increment_counter_str(rt, dict, key, text);
        }
    }
    increment_counter_slow(rt, dict, key)
}

/// Fast counter step for an immediate int/bool key on a plain general table: kept separate
/// from the string and slow paths so hot hits shrink-wrap with no callee-saved register spills.
#[inline(never)]
fn increment_counter_int(rt: &mut Rt, dict: Gc<Dict>, key: Value) -> Option<PyResult<Value>> {
    let table = dict.embedded();
    let slots = table.slots.get();
    if slots == 0 {
        return increment_counter_slow(rt, dict, key);
    }
    let plain = PlainTable {
        table,
        indices: table.indices.get(),
        slots,
        entries: table.entries.get(),
    };
    let hash = hashing::reserve(key.as_int());
    match plain.find(key, hash)? {
        Ok(index) => {
            let at = plain.value(index);
            // SAFETY: the value word of a live entry of this private table.
            let count = unsafe { at.read() };
            if !count.is_int() {
                return None;
            }
            let next = Value::int(count.as_int() + 1)?;
            // SAFETY: as above; an immediate needs no barrier.
            unsafe { at.write(next) };
            Some(Ok(next))
        }
        Err(slot) => Some(increment_counter_int_miss(rt, dict, slot, hash, key)),
    }
}

/// Fast counter step for an exact `Str` key on a plain string-only table.
#[inline(never)]
fn increment_counter_str(
    rt: &mut Rt,
    dict: Gc<Dict>,
    key: Value,
    text: Gc<Str>,
) -> Option<PyResult<Value>> {
    let table = dict.embedded();
    let slots = table.slots.get();
    if slots == 0 {
        return increment_counter_slow(rt, dict, key);
    }
    let plain = PlainStrTable {
        table,
        indices: table.indices.get(),
        slots,
        entries: table.entries.get(),
    };
    let hash = string::hash(rt, text);
    match plain.find(key, text, hash) {
        Ok(index) => {
            let at = plain.value(index);
            // SAFETY: the value word of a live entry of this private table.
            let count = unsafe { at.read() };
            if !count.is_int() {
                return None;
            }
            let next = Value::int(count.as_int() + 1)?;
            // SAFETY: as above; an immediate needs no barrier.
            unsafe { at.write(next) };
            Some(Ok(next))
        }
        Err(slot) => Some(increment_counter_str_miss(rt, dict, slot, hash, key)),
    }
}

#[cold]
#[inline(never)]
fn increment_counter_int_miss(
    rt: &mut Rt,
    dict: Gc<Dict>,
    slot: usize,
    hash: i64,
    key: Value,
) -> PyResult<Value> {
    let one = Value::int(1).expect("one fits");
    let table = dict.embedded();
    let plain = PlainTable {
        table,
        indices: table.indices.get(),
        slots: table.slots.get(),
        entries: table.entries.get(),
    };
    if plain.append(rt, dict, slot, Entry { hash, key, value: one }) {
        Ok(one)
    } else {
        insert_absent_slow(rt, dict, key, one, hash, true, Location::Vacant(slot)).map(|()| one)
    }
}

#[inline(never)]
fn increment_counter_str_miss(
    rt: &mut Rt,
    dict: Gc<Dict>,
    slot: usize,
    hash: i64,
    key: Value,
) -> PyResult<Value> {
    let one = Value::int(1).expect("one fits");
    let table = dict.embedded();
    let plain = PlainStrTable {
        table,
        indices: table.indices.get(),
        slots: table.slots.get(),
        entries: table.entries.get(),
    };
    if plain.append(rt, dict, slot, key, one, hash) {
        Ok(one)
    } else {
        insert_absent_slow(rt, dict, key, one, hash, false, Location::Vacant(slot)).map(|()| one)
    }
}

#[cold]
#[inline(never)]
fn increment_counter_slow(rt: &mut Rt, dict: Gc<Dict>, key: Value) -> Option<PyResult<Value>> {
    if dict.mode.get() & (MODE_WATCHED | MODE_TEMPLATE) != 0 || dict.shape.get() != 0 {
        return None;
    }
    let one = Value::int(1).expect("one fits");
    let hash = fast_key_hash(rt, key)?;
    Some(match locate_fast(rt, dict, key, hash)? {
        Location::Found { entry, .. } => {
            let count = entry_value(dict, entry);
            if !count.is_int() {
                return None;
            }
            let next = Value::int(count.as_int() + 1)?;
            set_entry_value(rt, dict, entry, next);
            Ok(next)
        }
        vacant => insert_absent(rt, dict, key, one, hash, vacant).map(|()| one),
    })
}

/// The miss arm of a counter step ([`increment_counter`]): one stored for an absent key and
/// returned; [`Value::UNBOUND`] with nothing changed for a present key, so compiled code that
/// recorded a miss leaves before the subscription on a hit and can be recorded again with
/// the hit inlined. `None` with nothing changed where [`increment_counter`] declines.
pub fn insert_counter_one(rt: &mut Rt, dict: Gc<Dict>, key: Value) -> Option<PyResult<Value>> {
    let mode = dict.mode.get();
    if dict.shape.0.get() == 0 {
        if key.is_int_or_bool() && mode & !MODE_COLLISIONS == MODE_GENERAL {
            return insert_counter_one_int(rt, dict, key);
        }
        if let Some(text) = Gc::<Str>::exact(key) && mode & !MODE_COLLISIONS == 0 {
            return insert_counter_one_str(rt, dict, key, text);
        }
    }
    insert_counter_one_slow(rt, dict, key)
}

#[inline(never)]
fn insert_counter_one_int(rt: &mut Rt, dict: Gc<Dict>, key: Value) -> Option<PyResult<Value>> {
    let table = dict.embedded();
    let slots = table.slots.get();
    if slots == 0 {
        return insert_counter_one_slow(rt, dict, key);
    }
    let plain = PlainTable {
        table,
        indices: table.indices.get(),
        slots,
        entries: table.entries.get(),
    };
    let hash = hashing::reserve(key.as_int());
    match plain.find(key, hash)? {
        Ok(_) => Some(Ok(Value::UNBOUND)),
        Err(slot) => Some(increment_counter_int_miss(rt, dict, slot, hash, key)),
    }
}

#[inline(never)]
fn insert_counter_one_str(
    rt: &mut Rt,
    dict: Gc<Dict>,
    key: Value,
    text: Gc<Str>,
) -> Option<PyResult<Value>> {
    let table = dict.embedded();
    let slots = table.slots.get();
    if slots == 0 {
        return insert_counter_one_slow(rt, dict, key);
    }
    let plain = PlainStrTable {
        table,
        indices: table.indices.get(),
        slots,
        entries: table.entries.get(),
    };
    let hash = string::hash(rt, text);
    match plain.find(key, text, hash) {
        Ok(_) => Some(Ok(Value::UNBOUND)),
        Err(slot) => Some(increment_counter_str_miss(rt, dict, slot, hash, key)),
    }
}

#[cold]
#[inline(never)]
fn insert_counter_one_slow(rt: &mut Rt, dict: Gc<Dict>, key: Value) -> Option<PyResult<Value>> {
    if dict.mode.get() & (MODE_WATCHED | MODE_TEMPLATE) != 0 || dict.shape.get() != 0 {
        return None;
    }
    let one = Value::int(1).expect("one fits");
    let hash = fast_key_hash(rt, key)?;
    Some(match locate_fast(rt, dict, key, hash)? {
        Location::Found { .. } => Ok(Value::UNBOUND),
        vacant => insert_absent(rt, dict, key, one, hash, vacant).map(|()| one),
    })
}

/// Replaces a known-safe existing key without running a comparison or watcher in Python.
pub fn replace_fast(rt: &mut Rt, dict: Gc<Dict>, key: Value, value: Value) -> bool {
    if dict.mode.get() & (MODE_WATCHED | MODE_TEMPLATE) != 0 {
        return false;
    }
    let Some(Location::Found { entry, .. }) =
        fast_key_hash(rt, key).and_then(|hash| locate_fast(rt, dict, key, hash))
    else {
        return false;
    };
    set_entry_value(rt, dict, entry, value);
    true
}

/// `del dict[key]` for a key that hashes and compares without Python.
///
/// The baseline tier's `DEL_ITEM` template. `Some(true)` once removed, `Some(false)` when absent, `None` when a
/// probed key needs the general equality (nothing changed).
pub fn remove_fast(rt: &mut Rt, dict: Gc<Dict>, key: Value) -> Option<bool> {
    if dict.mode.get() & (MODE_INLINE | MODE_TEMPLATE) != 0 {
        return None; // The general path can report allocation or immutability errors.
    }
    let hash = fast_key_hash(rt, key)?;
    Some(match locate_fast(rt, dict, key, hash)? {
        Location::Found { slot, entry } => {
            remove_at(rt, dict, slot, entry);
            true
        }
        _ => false,
    })
}

/// [`locate`] for a key that hashes without Python: `None` when a probed key needs the
/// general equality (which could run Python). Always inlined: the stores, deletes and
/// `setdefault` of compiled code and the interpreter spend most of their time in it, and
/// a call returned the location through memory.
#[inline(always)]
fn locate_fast(rt: &Rt, dict: Gc<Dict>, key: Value, hash: i64) -> Option<Location> {
    let slots = dict.slots();
    if slots == 0 {
        return Some(Location::Empty);
    }
    let table = dict.key_metadata().expect("nonempty dict key table");
    let indices = table.indices.get();
    let entries = table.entries.get();
    if dict.general() {
        with_index_unit!(slots, |U| locate_fast_unit::<U, true>(rt, indices, entries, slots, key, hash))
    } else {
        with_index_unit!(slots, |U| locate_fast_unit::<U, false>(rt, indices, entries, slots, key, hash))
    }
}

#[inline(always)]
fn locate_fast_unit<U: index::Unit, const GENERAL: bool>(
    rt: &Rt,
    indices: *const u8,
    entries: *const Value,
    slots: usize,
    key: Value,
    hash: i64,
) -> Option<Location> {
    let mut probe = Probe::new(hash, slots);
    let mut vacancy = None;
    loop {
        let slot = probe.slot;
        // SAFETY: probes supply slots within this table's index allocation.
        let raw = unsafe { index::load_unit::<U>(indices, slot) };
        if raw < U::DUMMY {
            let index = raw.to_usize();
            // SAFETY: `index` names an initialized live entry of this table.
            let (stored_hash, stored) = unsafe {
                if GENERAL {
                    let entry = entries.add(index * 3);
                    (entry.cast::<i64>().read(), entry.add(1).read())
                } else {
                    (0, entries.add(index * 2).read())
                }
            };
            if stored == key {
                return Some(Location::Found { slot, entry: index });
            }
            let cand_hash = if GENERAL {
                stored_hash
            } else {
                string::hash(rt, Gc::<Str>::downcast(stored).expect("string-only table"))
            };
            if cand_hash == hash && probe_key_eq(stored, key)? {
                return Some(Location::Found { slot, entry: index });
            }
        } else if raw == U::EMPTY {
            return Some(Location::Vacant(vacancy.unwrap_or(slot)));
        } else {
            vacancy.get_or_insert(slot);
        }
        probe.advance();
    }
}

/// A caller that already has the hash can upgrade to re-entrant equality without hashing again.
#[inline]
fn locate_hashed(rt: &mut Rt, dict: Gc<Dict>, key: Value, hash: i64) -> PyResult<Location> {
    if is_fast_key(key) && let Some(location) = locate_fast(rt, dict, key, hash) {
        return Ok(location);
    }
    locate(rt, dict, key, hash)
}

/// Inserts or replaces a value, keeping the original equal key and insertion position.
pub fn setitem(rt: &mut Rt, dict: Gc<Dict>, key: Value, value: Value) -> PyResult<()> {
    setitem_mode::<false>(rt, dict, key, value)
}

fn setitem_mode<const JS: bool>(rt: &mut Rt, dict: Gc<Dict>, key: Value, value: Value) -> PyResult<()> {
    if let Some(result) = store_string::<JS>(rt, dict, key, value) {
        return result;
    }
    let hash = container_hash(rt, key, key_context(dict))?;
    setitem_known_hash(rt, dict, key, value, hash)
}

/// `dict[key] = value` of an immediate int (or bool) `key` whose hash is `entry.hash`, in a
/// [`PlainTable`]: the value replaced, or the entry appended (the table grown first when
/// full). `None` with nothing changed for another table; `Some(None)` when a probed key
/// needs the general equality.
#[inline(always)]
fn store_plain(rt: &mut Rt, dict: Gc<Dict>, entry: Entry) -> Option<Option<PyResult<()>>> {
    let plain = PlainTable::of(&dict)?;
    let Some(found) = plain.find(entry.key, entry.hash) else {
        return Some(None);
    };
    Some(Some(match found {
        Ok(index) => {
            set_entry_value(rt, dict, index, entry.value);
            Ok(())
        }
        Err(slot) if plain.append(rt, dict, slot, entry) => Ok(()),
        Err(slot) => insert_absent(rt, dict, entry.key, entry.value, entry.hash, Location::Vacant(slot)),
    }))
}

/// Inserts using a precomputed Python hash.
pub fn setitem_known_hash(
    rt: &mut Rt,
    dict: Gc<Dict>,
    key: Value,
    value: Value,
    hash: i64,
) -> PyResult<()> {
    if key.is_int_or_bool()
        && let Some(Some(stored)) = store_plain(rt, dict, Entry { hash, key, value })
    {
        return stored;
    }
    let location = locate_hashed(rt, dict, key, hash)?;
    store_at(rt, dict, key, value, hash, location)
}

#[inline]
fn store_at(rt: &mut Rt, dict: Gc<Dict>, key: Value, value: Value, hash: i64, location: Location) -> PyResult<()> {
    match location {
        Location::Found { entry, .. } => replace_value(rt, dict, entry, key, value),
        vacant => insert_absent(rt, dict, key, value, hash, vacant),
    }
}

/// Stores `value` over the live entry `index` (looked up by `key`), telling the dict's
/// Stores `value` over the live entry `index` (looked up by `key`), telling the dict's
/// watchers first when the value changes. A dict that is not frozen, watched or described
/// pays one test of its mode byte.
fn replace_value(
    rt: &mut Rt,
    dict: Gc<Dict>,
    index: usize,
    key: Value,
    value: Value,
) -> PyResult<()> {
    if dict.mode.get() & (MODE_TEMPLATE | MODE_WATCHED | MODE_METADATA) != 0 {
        replace_guarded(rt, dict, index, key, value)?;
    }
    set_entry_value(rt, dict, index, value);
    Ok(())
}

/// What [`replace_value`] does before the store on a frozen, watched or described dict.
#[cold]
#[inline(never)]
fn replace_guarded(rt: &mut Rt, dict: Gc<Dict>, index: usize, key: Value, value: Value) -> PyResult<()> {
    if dict.mode.get() & MODE_TEMPLATE != 0 {
        return Err(rt.raise(Exc::TypeError, "cannot modify a frozendict"));
    }
    if dict.mode.get() & MODE_WATCHED != 0 && entry_value(dict, index) != value {
        notify(rt, dict, DictEvent::Modified, key, value);
    }
    if dict.shares_metadata() && (crate::runtime::is_lazy_import(value) || dict.holds_halves(index)) {
        // Readers find a shared layout's receiver by its mode and owner alone
        // ([`shared_layout_owner`]): one that takes a lazy import leaves the layout first,
        // and so does one whose accessor entry is stored to (a Python `d[key] = value`, a
        // redefinition as data), which moves the halves to its own descriptors and leaves
        // the entry an ordinary word. Its entries keep their indices.
        own_metadata(rt, dict)?;
    }
    Ok(())
}

/// Appends the absent `key` at `vacant`, the miss [`locate`] or [`locate_fast`] found.
///
/// Inlined: with room left, the table kind fitting the key and no watcher or JIT mark, the
/// insertion is a few stores; everything else is [`insert_absent_slow`].
#[inline(always)]
fn insert_absent(
    rt: &mut Rt,
    dict: Gc<Dict>,
    key: Value,
    value: Value,
    hash: i64,
    vacant: Location,
) -> PyResult<()> {
    let mode = dict.mode.get();
    let general = mode & MODE_GENERAL != 0 || !key.is_str();
    // One compare covers a full table, a table kind change and a watched or JIT-marked
    // dict (whose `MODE_WATCHED`/`MODE_JIT` bit makes `mode` differ from the wanted kind).
    if mode & !(MODE_COLLISIONS | MODE_DETACHED) == u8::from(general)
        && dict.usable() != 0
        && let Location::Vacant(slot) = vacant
    {
        let probe = Probe::new(hash, dict.slots());
        if probe.slot != slot {
            dict.mark_insert_path(probe, slot);
        }
        append_entry(rt, dict, slot, Entry { hash, key, value });
        return Ok(());
    }
    insert_absent_slow(rt, dict, key, value, hash, general, vacant)
}

/// [`insert_absent`] when the table is full, of the other kind, watched or JIT-marked.
#[inline(never)]
fn insert_absent_slow(
    rt: &mut Rt,
    dict: Gc<Dict>,
    key: Value,
    value: Value,
    hash: i64,
    general: bool,
    vacant: Location,
) -> PyResult<()> {
    if dict.mode.get() & MODE_TEMPLATE != 0 {
        return Err(rt.raise(Exc::TypeError, "cannot modify a frozendict"));
    }
    // Compact and projected layouts both set MODE_INLINE, so this test stays out
    // of ordinary table inserts. Only an object key loads the registered symbol type.
    let shape = dict.shape.strings();
    let symbol = key.is_obj() && shape != 0
        && rt.shared.get().literal_shapes.symbol_type == Some(rt.type_of(key))
        && !rt.is_lazy_import(value);
    // A rebuild of an already projected table spills its string prefix before
    // allocating. Its external values buffer can then be collected.
    let keep_shape = symbol && !(dict.shape.projected() && dict.shape.external() && dict.usable() == 0);
    if !symbol && dict.shape.projected() {
        dict.set_keys_version(rt, KEYS_UNVERSIONED);
    }
    if dict.mode.get() & MODE_WATCHED != 0 {
        cold_path();
        notify(rt, dict, DictEvent::Added, key, value);
    }
    let slot = insert_slot(rt, dict, hash, general, vacant)?;
    append_entry(rt, dict, slot, Entry { hash, key, value });
    if keep_shape {
        dict.mark_symbol_suffix(shape);
    }
    Ok(())
}

/// Buckets from which a dense table grows by resizing its buffer ([`grow_table`]): from
/// 2**19 a growth copies over 8 MiB of entries, which dominates its cost, so growing in
/// place pays. A smaller table keeps the allocate-and-copy path: its copy is cheap, and a
/// buffer allocated afresh reuses the resident pages of freed ones (the large-object cache)
/// where growing in place would touch fresh pages and move collections; in a loop that
/// builds a 120,000-entry dict (2**18 buckets) that cost more than the copy saved.
const GROW_IN_PLACE_SLOTS: usize = 1 << 19;

/// Size a compacted table for the live entries plus amortized growth room.
fn growth_slots(rt: &mut Rt, live: usize) -> PyResult<usize> {
    live.checked_mul(3)
        .and_then(|n| n.max(8).checked_next_power_of_two())
        .ok_or_else(|| rt.raise(Exc::MemoryError, ErrArg::Empty))
}

/// The bucket for a new entry when [`insert_absent`]'s fast test failed: rebuilds a full
/// table or one of the wrong kind, else uses the located vacancy (a watched dict).
fn insert_slot(
    rt: &mut Rt,
    dict: Gc<Dict>,
    hash: i64,
    general: bool,
    vacant: Location,
) -> PyResult<usize> {
    Ok(if dict.usable() == 0 || general != dict.general() {
        // Deleted entries and popitem do not restore append credits. Rebuilding only when
        // those credits run out preserves CPython's observable iterator cursor positions.
        let used = dict.used();
        let mut slots = growth_slots(rt, used)?;
        // A compact literal has no *private* append credits, and the first non-string
        // key must widen string entries. Neither means the bucket array is full.
        // Preserve its size if it still has room for the new key after compaction.
        if (dict.inline() || general != dict.general()) && used < entry_capacity(dict.slots()) {
            slots = slots.min(dict.slots());
        }
        let kind = if general {
            EntryKind::General
        } else {
            EntryKind::Strings
        };
        rebuild(rt, dict, slots, kind)?;
        dict.free_bucket(hash)
    } else {
        let Location::Vacant(slot) = vacant else {
            unreachable!("allocated table")
        };
        let probe = Probe::new(hash, dict.slots());
        if probe.slot != slot {
            dict.mark_insert_path(probe, slot);
        }
        slot
    })
}

/// Makes a resolved deletion writable, without changing its bucket or entry number.
fn prepare_removal(rt: &mut Rt, dict: Gc<Dict>) -> PyResult<()> {
    if dict.mode.get() & MODE_TEMPLATE != 0 {
        return Err(rt.raise(Exc::TypeError, "cannot modify a frozendict"));
    }
    if dict.inline() {
        clone_table(rt, dict, dict)?;
    }
    Ok(())
}

fn remove_at(rt: &mut Rt, dict: Gc<Dict>, slot: usize, index: usize) -> Entry {
    let mode = dict.mode.get();
    if mode & (MODE_INLINE | MODE_WATCHED | MODE_METADATA) != 0 {
        return remove_at_slow(rt, dict, slot, index);
    }
    // An ordinary private table: no inline string values, watcher or JS metadata follows
    // the hole, so read and clear the entry words directly.
    let table = dict.writable();
    let general = mode & MODE_GENERAL != 0;
    let words = if general { 3 } else { 2 };
    // SAFETY: `index` is a live entry of this exclusively owned table; key and value are
    // its last two words, after the hash of a general entry.
    let old = unsafe {
        let start = table.entries.get().add(index * words);
        let key = start.add(words - 2);
        let old = Entry {
            hash: if general { start.cast::<i64>().read() } else { 0 },
            key: key.read(),
            value: key.add(1).read(),
        };
        if general {
            start.cast::<i64>().write(HOLE.hash);
        }
        key.write(HOLE.key);
        key.add(1).write(HOLE.value);
        old
    };
    let replacement = if mode & MODE_COLLISIONS == 0 {
        EMPTY
    } else {
        // SAFETY: collision mode means the whole flag area was initialized.
        let low = unsafe { index::removal_byte(table.indices.get().wrapping_sub(table.slots.get()), slot) };
        (EMPTY & !0xff) | usize::from(low)
    };
    // SAFETY: the probe that found `index` supplied a slot of this index allocation.
    unsafe { index::store(table.indices.get(), slot, index_width(table.slots.get()), replacement) };
    table.used.set(table.used.get() - 1);
    dict.changed(rt);
    old
}

/// [`remove_at`] for inline or projected string values, a watched dict or JS metadata.
#[inline(never)]
fn remove_at_slow(rt: &mut Rt, dict: Gc<Dict>, slot: usize, index: usize) -> Entry {
    let old = dict.entry_unhashed(index);
    // A hole in the symbol suffix does not disturb a single inline string slot.
    let keep = dict.shape.projected() && !old.key.is_str();
    let shape = dict.shape.strings();
    if !keep {
        dict.spill_string_prefix();
    }
    notify(rt, dict, DictEvent::Deleted, old.key, Value::UNBOUND);
    dict.write_entry(index, HOLE);
    let replacement = if dict.mode.get() & MODE_COLLISIONS == 0 {
        EMPTY
    } else {
        // SAFETY: collision mode means the whole flag area was initialized.
        let low = unsafe { index::removal_byte(dict.probe_flags(), slot) };
        (EMPTY & !0xff) | usize::from(low)
    };
    dict.set_bucket(slot, replacement);
    dict.writable().used.set(dict.used() - 1);
    dict.changed(rt);
    if keep {
        dict.mark_symbol_suffix(shape);
    }
    if let Some(metadata) = dict.attached_metadata() {
        forget_metadata_key(rt, metadata, old);
    }
    old
}

/// A removed raw JS key must not resurrect an old descriptor when Python re-inserts it.
/// Metadata keys are exact strings, identity keys (symbols), or reserved immediate keys.
fn forget_metadata_key(rt: &mut Rt, metadata: Gc<Dict>, removed: Entry) {
    let text = Gc::<Str>::exact(removed.key);
    if metadata.slots() == 0 || (text.is_none() && !removed.key.is_obj()) {
        return;
    }
    let hash = text.map_or(removed.hash, |key| string::hash(rt, key));
    let table = TableView::of(&metadata);
    let mut probe = Probe::new(hash, metadata.slots());
    loop {
        let index = table.bucket(probe.slot);
        if index == EMPTY {
            break;
        }
        if index != DUMMY {
            let stored = table.key(index);
            if stored == removed.key
                || (text.zip(Gc::<Str>::exact(stored)).is_some_and(|(a, b)| string::eq(a, b)))
            {
                if metadata.inline() && metadata.used() == 1 {
                    // Its one entry lives in the template's key table: emptying the
                    // literal is the removal, and allocates nothing.
                    clear(rt, metadata);
                } else if metadata.inline() {
                    // A literal of several keys keeps its layout, which read caches prove
                    // the other keys by: `None` describes nothing, as an absent key.
                    set_entry_value(rt, metadata, index, Value::NONE);
                } else {
                    remove_at(rt, metadata, probe.slot, index);
                }
                break;
            }
        }
        probe.advance();
    }
}

fn pop_key(rt: &mut Rt, dict: Gc<Dict>, key: Value) -> PyResult<Option<Value>> {
    let hash = container_hash(rt, key, "dict key")?;
    pop_known_hash(rt, dict, key, hash)
}

/// Removes `key`, preserving misses as `None`.
#[inline]
pub fn remove(rt: &mut Rt, dict: Gc<Dict>, key: Value) -> PyResult<Option<Value>> {
    pop_key(rt, dict, key)
}

/// Removes an own JavaScript key, retaining a bounded ordinary string layout when possible.
pub fn remove_js_property(rt: &mut Rt, dict: Gc<Dict>, key: Value) -> PyResult<()> {
    if literal::try_delete(rt, dict, key)? {
        return Ok(());
    }
    delitem(rt, dict, key)
}

/// Removes a key using its precomputed hash, returning its value or a non-exception miss.
pub fn pop_known_hash(
    rt: &mut Rt,
    dict: Gc<Dict>,
    key: Value,
    hash: i64,
) -> PyResult<Option<Value>> {
    Ok(match locate_hashed(rt, dict, key, hash)? {
        Location::Found { slot, entry } => {
            prepare_removal(rt, dict)?;
            Some(remove_at(rt, dict, slot, entry).value)
        }
        _ => None,
    })
}

/// Copies dict storage into an exact dict without calling overridden iteration or key hashing.
pub fn copy(rt: &mut Rt, dict: Gc<Dict>) -> PyResult<Value> {
    methods::copy_dict(rt, dict)
}

/// A new exact dict with the keys of `source` and `values` as its first values.
///
/// `source` is a frozen dict's table: [`copy`] then a store per entry, without
/// the copy protocol's events (the fresh dict has no watcher) or a keys change per store.
/// The constructors of fresh JS errors build their instance dicts from one prepared table.
/// No value may be a lazy import.
///
/// # Errors
/// Allocation failures.
///
/// # Panics
/// When `source` is not a frozen dict's table, has holes, or fewer entries than `values`.
pub fn copy_with_values(rt: &mut Rt, source: Gc<Dict>, values: &[Value]) -> PyResult<Value> {
    assert!(frozen::is_frozen(source) && source.used() == source.entries_len() && values.len() <= source.entries_len());
    let result = new(rt)?;
    let target = Gc::<Dict>::exact(result).expect("fresh dict");
    clone_table(rt, target, source)?;
    for (index, &value) in values.iter().enumerate() {
        // SAFETY: the cloned table holds `source`'s dense entries, `index` among them, in
        // a private buffer nothing else has seen.
        unsafe { target.value_ptr(index).write(value) };
    }
    rt.barrier(target);
    Ok(result)
}

/// Deletes a resolved entry only if its current value passes a non-Python predicate.
pub fn delitem_if(
    rt: &mut Rt,
    mapping: Gc<Dict>,
    key: Value,
    predicate: impl FnOnce(&Rt, Value) -> bool,
) -> PyResult<bool> {
    let hash = container_hash(rt, key, "dict key")?;
    let Location::Found { slot, entry } = locate(rt, mapping, key, hash)? else {
        return Ok(false);
    };
    let value = mapping.entry_unhashed(entry).value;
    if !predicate(rt, value) {
        return Ok(false);
    }
    prepare_removal(rt, mapping)?;
    remove_at(rt, mapping, slot, entry);
    Ok(true)
}

/// Deletes a key or raises `KeyError` for a miss.
pub fn delitem(rt: &mut Rt, dict: Gc<Dict>, key: Value) -> PyResult<()> {
    if pop_key(rt, dict, key)?.is_some() {
        Ok(())
    } else {
        Err(rt.raise(Exc::KeyError, key))
    }
}

/// Tests membership with the full hash/equality protocol.
pub fn contains(rt: &mut Rt, dict: Gc<Dict>, key: Value) -> PyResult<bool> {
    Ok(lookup(rt, dict, key)?.is_some())
}

/// Empties dict storage directly, bypassing subclass overrides; iterators observe the mutation.
pub fn clear(rt: &mut Rt, dict: Gc<Dict>) {
    assert!(
        dict.mode.get() & MODE_TEMPLATE == 0,
        "cannot clear a frozen literal template"
    );
    if dict.shares_metadata() {
        // The template's descriptors describe only the keys being removed, and stay with
        // its other receivers.
        dict.mode.set(dict.mode.get() & !MODE_METADATA);
    }
    let metadata = dict.attached_metadata();
    if let Some(metadata) = metadata {
        for index in 0..dict.entries_len() {
            forget_metadata_key(rt, metadata, dict.entry_unhashed(index));
        }
    }
    if dict.slots() != 0 {
        notify(rt, dict, DictEvent::Cleared, Value::UNBOUND, Value::UNBOUND);
    }
    if dict.slots() == 0 && !dict.inline() {
        return;
    }
    let mutations = dict.mutations().wrapping_add(1);
    if dict.has_embedded_table() {
        // SAFETY: the table is physically embedded, with all fields interior-mutable.
        unsafe { dict.tail().cast::<Table>().write(Table {
            mutations: mutations.into(),
            metadata: Cell::new(metadata),
            ..Table::default()
        }); };
    } else if metadata.is_some() {
        // A compact receiver whose attached metadata must survive keeps an empty private
        // table: dropping the descriptor would drop the traced property state with it.
        // SAFETY: metadata is only ever attached to a compact receiver with a table
        // descriptor, and an inline receiver (whose tail word is its literal owner) never
        // has any.
        unsafe {
            let table = dict.tail().cast::<*mut Table>().read();
            debug_assert!(!table.is_null());
            table.write(Table {
                mutations: mutations.into(),
                metadata: Cell::new(metadata),
                ..Table::default()
            });
        }
        dict.mode.set(dict.mode.get() | MODE_DETACHED);
    } else {
        // Drop the owner (or entire detached buffer). No allocation even for dict.clear()
        // on a live compact instance. Its first reserved slot now retains its probe epoch.
        // SAFETY: a compact allocation always has a descriptor and at least one slot.
        unsafe {
            dict.tail().cast::<*mut Table>().write(null_mut());
            dict.inline_values().cast::<u64>().write(mutations);
        }
        dict.mode.set(dict.mode.get() | MODE_DETACHED);
    }
    dict.reset_layout(false);
    dict.invalidate_layout(rt);
}

/// Compares mappings without depending on insertion order.
pub fn eq(rt: &mut Rt, a: Gc<Dict>, b: Gc<Dict>) -> PyResult<bool> {
    rt.check_native_stack(" in comparison")?;
    if a == b {
        return Ok(true);
    }
    if len(a) != len(b) {
        return Ok(false);
    }
    let mut index = 0;
    while index < a.entries_len() {
        let entry = a.entry(rt, index);
        index += 1;
        if entry.key.is_missing() {
            continue;
        }
        let Some(value) = lookup_known_hash(rt, b, entry.key, entry.hash)? else {
            return Ok(false);
        };
        if !compare::eq(rt, entry.value, value)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Builds the recursive dictionary representation.
pub fn repr(rt: &mut Rt, dict: Gc<Dict>) -> PyResult<Value> {
    let this = dict.value(rt);
    let result = rt.repr_guard(this, |rt| {
        let mut text = Vec::<u32>::new();
        text.push(u32::from('{'));
        let mut index = 0;
        let mut first = true;
        while index < dict.entries_len() {
            let entry = dict.entry_unhashed(index);
            index += 1;
            if entry.key.is_missing() {
                continue;
            }
            if !first {
                text.extend([u32::from(','), u32::from(' ')]);
            }
            first = false;
            append_repr(rt, &mut text, entry.key)?;
            text.extend([u32::from(':'), u32::from(' ')]);
            append_repr(rt, &mut text, entry.value)?;
        }
        text.push(u32::from('}'));
        string::from_code_points(rt, &text)
    })?;
    match result {
        Some(value) => Ok(value),
        None => string::from_str(rt, "{...}"),
    }
}

fn append_repr(rt: &mut Rt, text: &mut Vec<u32>, value: Value) -> PyResult<()> {
    let rendered = object_repr(rt, value)?;
    text.extend(string::code_points(
        Gc::<Str>::downcast(rendered).expect("repr is a string"),
    ));
    Ok(())
}

/// Builds an iterator reduction using the interpreter's actual `builtins.iter`.
pub(crate) fn iterator_reduction(rt: &mut Rt, items: Value) -> PyResult<Value> {
    let builtins = rt.import_module("builtins")?;
    let name = intern::intern_static(rt, "iter")?;
    let iter = attribute::getattr(rt, builtins, name)?;
    let args = tuple::from_slice(rt, &[items])?;
    tuple::from_slice(rt, &[iter, args])
}

enum IterEntry {
    Item(Entry),
    End,
    KeysChanged,
}

#[inline]
fn iter_entry(
    dict: Gc<Dict>,
    ty: BuiltinType,
    cursor: &mut usize,
    remaining: &mut isize,
) -> IterEntry {
    let reverse = is_reverse(ty);
    loop {
        let index = if reverse {
            if *cursor == 0 {
                return IterEntry::End;
            }
            let index = *cursor - 1;
            if index >= dict.entries_len() {
                return IterEntry::End;
            }
            *cursor = index;
            index
        } else {
            let index = *cursor;
            if index >= dict.entries_len() {
                return IterEntry::End;
            }
            *cursor = index + 1;
            index
        };
        let entry = dict.entry_unhashed(index);
        if entry.key.is_missing() {
            continue;
        }
        // An entry beyond the expected count (forward and, since 3.15, reverse iteration).
        if *remaining == 0 {
            cold_path();
            return IterEntry::KeysChanged;
        }
        *remaining -= 1;
        return IterEntry::Item(entry);
    }
}

fn iter_value(rt: &mut Rt, ty: BuiltinType, entry: Entry) -> PyResult<Value> {
    match ty {
        BuiltinType::DictValueIterator | BuiltinType::DictReverseValueIterator => Ok(entry.value),
        BuiltinType::DictItemIterator | BuiltinType::DictReverseItemIterator => {
            tuple::from_slice(rt, &[entry.key, entry.value])
        }
        _ => Ok(entry.key),
    }
}

/// A forward or reverse dictionary iterator over keys, values, or items.
#[repr(C)]
pub struct DictIter {
    header: GcHeader,
    dict: ValueCell,
    size: Cell<usize>,
    cursor: Cell<usize>,
    remaining: Cell<isize>,
    failed: Cell<bool>,
}

// SAFETY: C layout, zero valid, and the sole object reference is traced.
unsafe impl HeapObject for DictIter {
    const KIND: ObjKind = ObjKind::DictIter;
    fn trace(&self, tracer: &mut Tracer) {
        tracer.value(self.dict.get());
    }
}

impl DictIter {
    /// Whether the iterator still owns an exact mutable dict.
    #[inline]
    pub const fn has_exact_source(&self) -> bool {
        self.dict.get().is_kind(abi::Kind::Dict)
    }
}

fn new_iter(rt: &mut Rt, dict: Gc<Dict>, ty: BuiltinType) -> PyResult<Value> {
    let it = rt.alloc::<DictIter>(rt.ty(ty), size_of::<DictIter>())?;
    it.dict.set(rt, it, dict.value(rt));
    it.size.set(len(dict));
    it.remaining.set(len(dict) as isize);
    if is_reverse(ty) {
        it.cursor.set(dict.entries_len());
    } else if let Some(first) = end_index(dict, false) {
        // Only holes precede the first live entry. Recording it (`end_index` does, for a
        // private table) passes each hole a FIFO deletion leaves (`del d[next(iter(d))]`)
        // once between rebuilds, not once per new iterator.
        it.cursor.set(first);
    }
    Ok(it.value(rt))
}

const fn is_reverse(ty: BuiltinType) -> bool {
    matches!(
        ty,
        BuiltinType::DictReverseKeyIterator
            | BuiltinType::DictReverseValueIterator
            | BuiltinType::DictReverseItemIterator
    )
}

/// Creates a forward iterator over keys.
pub fn iter(rt: &mut Rt, dict: Gc<Dict>) -> PyResult<Value> {
    new_iter(rt, dict, BuiltinType::DictKeyIterator)
}

/// The row writer of the item iterators ([`crate::typeobj::Type::iternext_into`]): the next
/// `(key, value)` written into `out` instead of a fresh tuple, with [`iter_next`]'s
/// errors. `None` for another width or an iterator of a non-exact dict.
fn items_next_into(
    rt: &mut Rt,
    iterator: Value,
    out: &mut abi::RootSlots<'_>,
) -> Option<PyResult<bool>> {
    let [key, value] = out.cells() else {
        return None;
    };
    let it = Gc::<DictIter>::downcast(iterator)?;
    if !it.has_exact_source() && !it.dict.get().is_none() {
        return None;
    }
    Some(next_entry_checked(rt, it).map(|entry| {
        entry.is_some_and(|entry| {
            key.set(entry.key);
            value.set(entry.value);
            true
        })
    }))
}

/// The next entry of `it` with [`iter_next`]'s size and key checks: `None` once exhausted.
fn next_entry_checked(rt: &mut Rt, it: Gc<DictIter>) -> PyResult<Option<Entry>> {
    let Some(dict) = storage(it.dict.get()) else {
        return Ok(None);
    };
    if it.failed.get() || len(dict) != it.size.get() {
        it.failed.set(true);
        return Err(rt.raise(
            Exc::RuntimeError,
            "dictionary changed size during iteration",
        ));
    }
    let ty = it.ty().builtin.get().expect("builtin iterator type");
    let mut cursor = it.cursor.get();
    let mut remaining = it.remaining.get();
    let entry = iter_entry(dict, ty, &mut cursor, &mut remaining);
    it.cursor.set(cursor);
    it.remaining.set(remaining);
    match entry {
        IterEntry::Item(entry) => Ok(Some(entry)),
        IterEntry::End => {
            it.dict.set_immediate(Value::NONE);
            Ok(None)
        }
        IterEntry::KeysChanged => {
            it.dict.set_immediate(Value::NONE);
            Err(rt.raise(
                Exc::RuntimeError,
                "dictionary keys changed during iteration",
            ))
        }
    }
}

/// Scans the current entries array, checking size and forward-iteration overproduction.
pub fn iter_next(rt: &mut Rt, it: Gc<DictIter>) -> PyResult<Option<Value>> {
    let Some(entry) = next_entry_checked(rt, it)? else {
        return Ok(None);
    };
    let ty = it.ty().builtin.get().expect("builtin iterator type");
    iter_value(rt, ty, entry).map(Some)
}

/// One forward step of the dict iterator `it`, whose `dict` and `kind` are already guarded.
///
/// No call, no allocation: `Some(Some(entry))` for the next entry, `Some(None)` when
/// exhausted, `None` when the step would raise (nothing changed: the general step decides).
#[inline(always)]
#[expect(
    clippy::option_option,
    reason = "three outcomes: an entry, exhausted, undecided"
)]
fn step_leaf(it: Gc<DictIter>, kind: BuiltinType, dict: Gc<Dict>) -> Option<Option<Entry>> {
    if it.failed.get() || len(dict) != it.size.get() {
        cold_path();
        return None;
    }
    let mut cursor = it.cursor.get();
    let mut remaining = it.remaining.get();
    let entry = match iter_entry(dict, kind, &mut cursor, &mut remaining) {
        IterEntry::Item(entry) => Some(entry),
        IterEntry::End => None,
        IterEntry::KeysChanged => return None,
    };
    it.cursor.set(cursor);
    it.remaining.set(remaining);
    if entry.is_none() {
        it.dict.set_immediate(Value::NONE);
    }
    Some(entry)
}

/// [`iter_next`] of a forward key or value iterator for interpreter leaf paths.
///
/// No call, no allocation: `Some(Some(item))`, `Some(None)` once exhausted, `None` when the general
/// step must decide (another iterator kind, or the step raises; nothing changed then).
#[inline(always)]
pub fn next_leaf(it: Gc<DictIter>) -> Option<Option<Value>> {
    let kind = it.ty().builtin.get()?;
    if !matches!(
        kind,
        BuiltinType::DictKeyIterator | BuiltinType::DictValueIterator
    ) {
        return None;
    }
    let Some(dict) = storage(it.dict.get()) else {
        return Some(None);
    };
    Some(step_leaf(it, kind, dict)?.map(|entry| {
        if kind == BuiltinType::DictValueIterator {
            entry.value
        } else {
            entry.key
        }
    }))
}

/// The next `(key, value)` of an exact forward item iterator over an exact dict.
///
/// As [`next_leaf`], a miss leaves the iterator unchanged; the generic step checks errors
/// and handles iterators whose backing dict is not exact.
#[inline(always)]
pub fn next_item_leaf(it: Gc<DictIter>) -> Option<Option<(Value, Value)>> {
    let kind = BuiltinType::DictItemIterator;
    if it.ty().builtin.get() != Some(kind) {
        return None;
    }
    let source = it.dict.get();
    if source.is_none() {
        return Some(None);
    }
    let dict = Gc::<Dict>::exact(source)?;
    Some(step_leaf(it, kind, dict)?.map(|entry| (entry.key, entry.value)))
}

/// What the next step of the dict iterator `it` finds, without taking it: `Some(true)` when
/// it is exhausted, `Some(false)` an entry, `None` when the step raises.
pub fn entry_ahead(it: Gc<DictIter>) -> Option<bool> {
    let Some(dict) = storage(it.dict.get()) else {
        return Some(true);
    };
    if it.failed.get() || len(dict) != it.size.get() {
        return None;
    }
    let ty = it.ty().builtin.get()?;
    let mut cursor = it.cursor.get();
    let mut remaining = it.remaining.get();
    match iter_entry(dict, ty, &mut cursor, &mut remaining) {
        IterEntry::Item(_) => Some(false),
        IterEntry::End => Some(true),
        IterEntry::KeysChanged => None,
    }
}

/// One step of the dict iterator `it` for compiled code that loads the entry itself.
///
/// Returns the address of the next entry's key word (its value word follows), null once exhausted (as
/// [`iter_next`] leaves it), or `None` when the step raises (the dict changed size or keys,
/// or the iterator failed before); nothing moved then, so the interpreter's step raises.
///
/// The address is valid until the next allocation or mutation of the dict.
#[inline]
pub fn next_entry_slot(it: Gc<DictIter>) -> Option<*const Value> {
    let Some(dict) = storage(it.dict.get()) else {
        return Some(core::ptr::null());
    };
    // Compiled callers require adjacent key and value words. Decline without advancing.
    if dict.inline() || dict.shape.projected() {
        return None;
    }
    if it.failed.get() || len(dict) != it.size.get() {
        cold_path();
        return None;
    }
    let ty = it.ty().builtin.get()?;
    let mut cursor = it.cursor.get();
    let mut remaining = it.remaining.get();
    match iter_entry(dict, ty, &mut cursor, &mut remaining) {
        IterEntry::Item(_) => {
            it.cursor.set(cursor);
            it.remaining.set(remaining);
            // The forward step leaves the cursor after the entry, the reverse one on it.
            let index = if is_reverse(ty) { cursor } else { cursor - 1 };
            let words = dict.entry_words();
            // SAFETY: `index` is an initialised entry below `entries_len`.
            Some(unsafe { dict.entries().add(index * words + words - 2) }.cast_const())
        }
        IterEntry::End => {
            it.cursor.set(cursor);
            it.remaining.set(remaining);
            it.dict.set_immediate(Value::NONE);
            Some(core::ptr::null())
        }
        IterEntry::KeysChanged => None,
    }
}
