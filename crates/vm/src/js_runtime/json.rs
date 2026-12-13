//! `JSON.parse`, `JSON.stringify` and `JSON.rawJSON`/`JSON.isRawJSON`, and the JSON Lines
//! scanner behind `Bun.JSONL`.

use core::cell::Cell;
use core::mem::MaybeUninit;
use std::borrow::Cow;

use abi::{RootRange, Value};
use fast_hash::FastSet;
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::json::{self, KEY_SLOTS, Text};
use objects::runtime::try_rooted;
use objects::tuple::{self, Tuple};
use objects::{Exc, Gc, MethodDef, NativeFn, PyResult, Rt, mro};
use xutf::{Utf16, Utf32, transcoded_len, unit_offset};

use super::ops_helpers::{get_prop, lookup_array_index, set_index};
use super::{
    JS_SYNTAX_ERROR_TYPE, add_natives, arg, int_value, is_callable, js_to_number, js_to_string, name,
    new_str, number_value, own_keys, syntax_error, type_error, type_rt,
};
use crate::registry::StateKey;
use crate::state::VmThread;

static JSON_FUNCTIONS: &[MethodDef] = &[
    MethodDef::method("parse", NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: parse }).with_js_length(2),
    MethodDef::method("stringify", NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: stringify }).with_js_length(3),
    MethodDef::method("rawJSON", NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: raw_json }).with_js_length(1),
    MethodDef::method("isRawJSON", NativeFn::Positional { min: 0, max: NativeFn::VARARGS, f: is_raw_json_fn }).with_js_length(1),
];

/// The objects `JSON.rawJSON` made (the `[[IsRawJSON]]` slot), weakly; unset until the first.
static RAW_JSON: StateKey = StateKey::new("js.JSON raw objects");

/// The `JSON` namespace dict.
pub fn install(rt: &mut Rt) -> PyResult<Value> {
    let json = dict::new(rt)?;
    abi::rooted(rt, 1, |rt, roots| {
        roots.set(0, json);
        let storage = Gc::<Dict>::exact(json).expect("fresh dict");
        add_natives(rt, storage, JSON_FUNCTIONS)?;
        super::properties::hide_entries(rt, storage)?;
        Ok(roots[0])
    })
}

// ---------------------------------------------------------------------------------------
// stringify.
// ---------------------------------------------------------------------------------------

/// JavaScriptCore's side-stack limit for JSON.stringify.
const STRINGIFY_DEPTH: usize = 40_000;

/// Serialization state. The side stack keeps finite nesting independent of Rust's stack.
struct Writer {
    stack: Vec<Container>,
    /// `[container, keys]` per frame, registered with the collector by `write`.
    path: Vec<Value>,
    /// Raw object identities of the containers on `path`.
    seen: FastSet<u64>,
    /// The indent unit (`""` for compact output).
    gap: String,
    indent: String,
    /// The replacer function, or `undefined`.
    replacer: Value,
    /// The allow-list of keys from an array replacer, if any.
    allow: Option<Gc<List>>,
}

struct Container {
    next: usize,
    end: usize,
    array: bool,
    wrote: bool,
}

/// Appends the `\uXXXX` escape of the UTF-16 unit `c`.
fn unit_escape(out: &mut Text, c: u32) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digit = |shift: u32| HEX[((c >> shift) & 15) as usize];
    out.ascii(&[b'\\', b'u', digit(12), digit(8), digit(4), digit(0)]);
}

/// Appends `text` as a JSON string literal.
#[inline]
fn quote_into(out: &mut Text, text: Gc<Str>) {
    if !out.plain_string(text) {
        quote_escaped(out, text);
    }
}

/// [`quote_into`] for a string that needs escapes or is not ASCII.
#[inline(never)]
fn quote_escaped(out: &mut Text, text: Gc<Str>) {
    out.byte(b'"');
    if let Some(units) = string::narrow_units(&text) {
        out.quote_units(units);
    } else if let Some(units) = string::ucs2_units(&text) {
        out.quote_units(units);
    } else {
        out.quote_units(string::ucs4_units(&text).expect("width-4 units"));
    }
    out.byte(b'"');
}

/// These types cannot supply a toJSON hook. No JS execution or VM allocation.
fn primitive(out: &mut Text, value: Value) -> bool {
    if value.is_int() {
        out.int(value.as_int());
    } else if value.is_float() {
        let f = value.as_f64();
        if f.is_finite() { out.js_number(f); } else { out.ascii(b"null"); }
    } else if let Some(text) = Gc::<Str>::exact(value) {
        quote_into(out, text);
    } else if value.is_none() {
        out.ascii(b"null");
    } else if value.is_bool() {
        out.ascii(if value.as_bool() { &b"true"[..] } else { b"false" });
    } else { return false; }
    true
}

/// Literal templates [`Compact`] has vetted in this traversal.
const TEMPLATES: usize = 16;
/// Owners one traversal vets for [`STRINGIFY_CACHE`]; later ones wait for another call.
const PENDING: usize = 8;
/// Containers [`Compact`] nests before it leaves the document to [`Writer`].
const COMPACT_DEPTH: usize = 512;

/// What the compact encoder learns that outlives one call, per runtime: the `toJSON` name,
/// the keys versions of `Object.prototype` and `Array.prototype` when the absence of
/// `toJSON` from them was last decided, that decision, then [`OWNER_SETS`] pairs of a
/// vetted literal key owner (direct mapped by address) and its rendered keys
/// ([`render_keys`]). The list keeps each cached owner alive, and objects never move, so
/// its address names it for as long as it is cached.
static STRINGIFY_CACHE: StateKey = StateKey::new("js.JSON stringify cache");
const CACHED_HOOK: usize = 0;
const CACHED_OBJECT_KEYS: usize = 1;
const CACHED_ARRAY_KEYS: usize = 2;
const CACHED_PLAIN: usize = 3;
const CACHED_OWNERS: usize = 4;
const OWNER_SETS: usize = 64;
const STRINGIFY_SLOTS: usize = CACHED_OWNERS + 2 * OWNER_SETS;
/// [`CACHED_PLAIN`] bit: no `toJSON` reaches an ordinary object.
const PLAIN_OBJECTS: i64 = 1;
/// [`CACHED_PLAIN`] bit: no `toJSON` reaches an ordinary array.
const PLAIN_ARRAYS: i64 = 2;
/// The longest rendered key piece: its length is one ASCII byte.
const RENDERED_PIECE: usize = 127;

thread_local! {
    /// The compact encoder's output buffer, kept between calls so that a short document
    /// allocates nothing but its result.
    static COMPACT_BUFFER: Cell<Option<Text>> = const { Cell::new(None) };
}
/// The longest document whose buffer [`COMPACT_BUFFER`] keeps.
const KEPT_BUFFER: usize = 1 << 20;

/// The [`STRINGIFY_CACHE`] list, created on first use.
fn stringify_cache(rt: &mut Rt) -> PyResult<Gc<List>> {
    if let Some(list) = Gc::exact(super::state_rt(rt, &STRINGIFY_CACHE)) {
        return Ok(list);
    }
    let mut slots = [Value::NONE; STRINGIFY_SLOTS];
    // Interned names are permanent.
    slots[CACHED_HOOK] = name(rt, "toJSON")?;
    let cache = list::from_slice(rt, &slots)?;
    super::vm_of(rt).set_state(&STRINGIFY_CACHE, cache);
    Ok(Gc::exact(cache).expect("fresh list"))
}

/// Whether no `toJSON` reaches ordinary objects and ordinary arrays through
/// `Object.prototype` and `Array.prototype` ([`PLAIN_OBJECTS`], [`PLAIN_ARRAYS`]). Decided
/// again only when either prototype's keys version moved: every key change and every
/// `[[Prototype]]` override of an exact dict assigns a new one.
fn plain_protos(rt: &mut Rt, cache: Gc<List>, hook: Value) -> i64 {
    let object = super::state_rt(rt, &super::JS_OBJECT_PROTO_KEY);
    let array = super::state_rt(rt, &super::JS_ARRAY_PROTO_KEY);
    let exact = Gc::<Dict>::exact(object).zip(Gc::<Dict>::exact(array));
    let version = |d: Gc<Dict>| int_value(i64::from(d.keys_version.get()));
    if let Some((o, a)) = exact
        && list::item_at(cache, CACHED_OBJECT_KEYS) == Some(version(o))
        && list::item_at(cache, CACHED_ARRAY_KEYS) == Some(version(a))
    {
        return list::item_at(cache, CACHED_PLAIN).map_or(0, Value::as_int);
    }
    let absent = |d| dict::lookup_fast(rt, d, hook) == Some(None);
    let objects = Gc::<Dict>::downcast(object).is_some_and(absent);
    let arrays = Gc::<Dict>::downcast(array).is_some_and(|d| {
        let parent = super::properties::prototype_or_default(rt, d);
        absent(d) && (parent.is_none() || (parent == object && objects))
    });
    let plain = if objects { PLAIN_OBJECTS } else { 0 } | if arrays { PLAIN_ARRAYS } else { 0 };
    if let Some((o, a)) = exact {
        let versions = (dict::keys_version(rt, o), dict::keys_version(rt, a));
        if versions.0 != 0 && versions.1 != 0 {
            for (slot, value) in [(CACHED_OBJECT_KEYS, version(o)), (CACHED_ARRAY_KEYS, version(a)), (CACHED_PLAIN, int_value(plain))] {
                // SAFETY: the cache is private and permanently STRINGIFY_SLOTS long.
                unsafe { list::set_item_unchecked(rt, cache, slot, value) };
            }
        }
    }
    plain
}

/// The direct-mapped [`STRINGIFY_CACHE`] set of a literal key owner.
const fn owner_set(owner: Value) -> usize {
    CACHED_OWNERS + 2 * address_hash(owner, OWNER_SETS)
}

/// A hash of `value`'s address below the power of two `sets`: heap objects of one size
/// class sit at a fixed stride, so the low address bits alone would share a set.
const fn address_hash(value: Value, sets: usize) -> usize {
    ((value.addr() as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> (64 - sets.trailing_zeros())) as usize
}

/// Appends a vetted owner's keys to `arena` as [`Compact::rendered`] reads them: `"k0":`,
/// `"k1":` and so on, each piece after its length byte. Returns their range; `None`,
/// with `arena` unchanged, when a key needs an escape or is longer than [`RENDERED_PIECE`]
/// allows.
fn render_keys(arena: &mut Vec<u8>, owner: Value) -> Option<(u32, u32)> {
    let table = dict::frozen_storage(owner).filter(|&t| dict::len(t) == dict::entries_end(t))?;
    let start = arena.len();
    let mut cursor = 0;
    while let Some((key, _)) = dict::next_item(table, &mut cursor) {
        let text = Gc::<Str>::exact(key).filter(|&text| string::json_plain(text));
        let Some(units) = text.as_ref().and_then(string::narrow_units).filter(|units| units.len() + 3 <= RENDERED_PIECE) else {
            arena.truncate(start);
            return None;
        };
        arena.push((units.len() + 3) as u8);
        arena.push(b'"');
        arena.extend_from_slice(units);
        arena.extend_from_slice(b"\":");
    }
    Some((u32::try_from(start).ok()?, u32::try_from(arena.len()).ok()?))
}

/// Where [`Compact::rendered`] reads an owner's keys ([`render_keys`]).
#[derive(Clone, Copy)]
enum Pieces {
    /// Rendered by an earlier call, in [`STRINGIFY_CACHE`].
    Cached(Gc<Str>),
    /// Rendered in this traversal, from this offset of [`Compact::arena`].
    Local(usize),
}

/// A key owner [`Compact`] vetted in this traversal, and the offset of its rendered keys in
/// [`Compact::arena`] ([`NO_PIECES`] when they have none).
#[derive(Clone, Copy)]
struct Vetted {
    owner: Value,
    pieces: u32,
}
const NO_PIECES: u32 = u32::MAX;

/// An owner vetted in a traversal, with the range of its rendered keys in
/// [`Compact::arena`] when it has them.
type PendingOwner = (Value, Option<(u32, u32)>);

/// Encodes `value` with indent unit `gap` into `out` when [`Compact`] can, then caches the
/// keys of the owners it vetted; `false` (with `out` partly written) when the document
/// needs [`Writer`].
fn compact_into(rt: &mut Rt, out: &mut Text, value: Value, gap: &str) -> PyResult<bool> {
    let cache = stringify_cache(rt)?;
    let hook = list::item_at(cache, CACHED_HOOK).expect("stringify cache");
    let plain = plain_protos(rt, cache, hook);
    // SAFETY: the encoder reads the cache list only while it encodes, which neither calls
    // user code nor allocates; it lets go of the slice before the list changes below.
    let slots = unsafe { list::items_slice(&cache) };
    let mut encoder = Compact::new(gap, hook, plain, slots);
    let encoded = if gap.is_empty() {
        encoder.emit::<false>(rt, out, value)
    } else {
        encoder.emit::<true>(rt, out, value)
    };
    if !encoded {
        return Ok(false);
    }
    if encoder.pending_len == 0 {
        return Ok(true);
    }
    encoder.cache = &[];
    // SAFETY: the encoder initialized `pending[..pending_len]`.
    let pending = encoder.pending[..encoder.pending_len].iter().map(|entry| unsafe { entry.assume_init() });
    abi::rooted(rt, PENDING, |rt, owners| {
        for (i, (owner, _)) in pending.clone().enumerate() {
            owners.set(i, owner);
        }
        for (owner, range) in pending {
            let keys = match range {
                // SAFETY: the length bytes are below 128 and the keys are printable ASCII.
                Some((start, end)) => unsafe { string::from_ascii_unchecked(rt, &encoder.arena[start as usize..end as usize])? },
                None => Value::NONE,
            };
            let slot = owner_set(owner);
            // SAFETY: the cache is private and permanently STRINGIFY_SLOTS long.
            unsafe {
                list::set_item_unchecked(rt, cache, slot, owner);
                list::set_item_unchecked(rt, cache, slot + 1, keys);
            }
        }
        Ok(true)
    })
}

/// `JSON.stringify(value)` without a replacer or indent, through [`Compact`] into a buffer
/// kept between calls; `None` when the document needs [`Writer`].
fn compact(rt: &mut Rt, value: Value) -> PyResult<Option<Value>> {
    let mut out = COMPACT_BUFFER.take().unwrap_or_default();
    out.clear();
    let text = if compact_into(rt, &mut out, value, "")? { Some(out.finish(rt)?) } else { None };
    if out.len() <= KEPT_BUFFER {
        COMPACT_BUFFER.set(Some(out));
    }
    Ok(text)
}

/// Encoding with no observable property accesses: ordinary dense arrays,
/// ordinary data dictionaries, and primitive leaves. No VM safepoint or user code
/// is allowed during this traversal, so prototype checks stay valid throughout.
struct Compact<'a> {
    gap: &'a str,
    /// Newline followed by the gap repeated to the deepest indent written so far.
    indent: String,
    numbers: json::NumberSpellings,
    hook: Value,
    arrays: bool,
    objects: bool,
    /// The containers being encoded, outermost first: `path[..depth]` is initialized.
    path: [MaybeUninit<Value>; COMPACT_DEPTH],
    depth: usize,
    /// The [`STRINGIFY_CACHE`] slots: owners cached by earlier calls are vetted.
    cache: &'a [Value],
    /// Key owners of inline literals ([`dict::inline_key_owner`]) whose keys are all
    /// strings in property order (no array index after another key) or skipped symbols,
    /// without `toJSON`:
    /// direct mapped by address. Such a dict's keys are exactly its owner's, so a dict
    /// with a vetted owner needs neither the `toJSON` probe nor the index checks. Nothing
    /// collects or moves during the traversal, and every owner stays reachable from the
    /// value being encoded.
    templates: [MaybeUninit<Vetted>; TEMPLATES],
    /// Bit `i` is set once `templates[i]` is initialized.
    ready: u16,
    /// The keys of the owners in `templates`, rendered ([`render_keys`]).
    arena: Vec<u8>,
    /// Owners vetted in this traversal and not yet in [`STRINGIFY_CACHE`], with the range
    /// of their rendered keys in `arena`: `pending[..pending_len]` is initialized.
    pending: [MaybeUninit<PendingOwner>; PENDING],
    pending_len: usize,
}

impl<'a> Compact<'a> {
    fn new(gap: &'a str, hook: Value, plain: i64, cache: &'a [Value]) -> Self {
        Self {
            gap,
            indent: String::new(),
            hook,
            arrays: plain & PLAIN_ARRAYS != 0,
            objects: plain & PLAIN_OBJECTS != 0,
            path: [const { MaybeUninit::uninit() }; COMPACT_DEPTH],
            depth: 0,
            cache,
            numbers: json::NumberSpellings::default(),
            templates: [const { MaybeUninit::uninit() }; TEMPLATES],
            ready: 0,
            arena: Vec::new(),
            pending: [const { MaybeUninit::uninit() }; PENDING],
            pending_len: 0,
        }
    }

    fn newline(&mut self, out: &mut Text, depth: usize) {
        let len = 1 + depth * self.gap.len();
        if self.indent.is_empty() { self.indent.push('\n'); }
        while self.indent.len() < len { self.indent.push_str(self.gap); }
        out.push_str(&self.indent[..len]);
    }

    const fn template_slot(owner: Value) -> usize {
        address_hash(owner, TEMPLATES)
    }

    /// Whether `value` is a container being encoded (a cycle).
    fn on_path(&self, value: Value) -> bool {
        // SAFETY: `path[..depth]` is initialized.
        self.path[..self.depth].iter().any(|item| unsafe { item.assume_init() } == value)
    }

    /// Encodes one value: leaves in line, containers through [`Self::container`].
    #[inline(always)]
    fn emit<const PRETTY: bool>(&mut self, rt: &Rt, out: &mut Text, value: Value) -> bool {
        if value.is_int() {
            out.int(value.as_int());
        } else if value.is_float() {
            self.float(out, value.as_f64());
        } else if let Some(text) = Gc::<Str>::exact(value) {
            quote_into(out, text);
        } else if value.is_none() {
            out.ascii(b"null");
        } else if value.is_bool() {
            out.ascii(if value.as_bool() { &b"true"[..] } else { b"false" });
        } else {
            return self.container::<PRETTY>(rt, out, value);
        }
        true
    }

    #[inline(never)]
    fn float(&mut self, out: &mut Text, f: f64) {
        if !f.is_finite() {
            out.ascii(b"null");
        } else if self.numbers.enabled() {
            out.ascii(self.numbers.get(f, |n, dst| {
                // SAFETY: the entry has NUMBER_ROOM bytes.
                unsafe { json::write_js_number(n, dst.as_mut_ptr()) }
            }));
        } else {
            out.js_number(f);
        }
    }

    /// Encodes an array or object, or declines anything else.
    #[inline(never)]
    fn container<const PRETTY: bool>(&mut self, rt: &Rt, out: &mut Text, value: Value) -> bool {
        if self.depth >= COMPACT_DEPTH || self.on_path(value) { return false; }
        self.path[self.depth].write(value);
        self.depth += 1;
        let encoded = if let Some(list) = Gc::<List>::exact(value) {
            self.array::<PRETTY>(rt, out, list)
        } else if let Some(d) = Gc::<Dict>::exact(value) {
            self.object::<PRETTY>(rt, out, d)
        } else {
            false
        };
        self.depth -= 1;
        encoded
    }

    /// Named properties, symbol keys and element attributes of an array are never
    /// serialized (an accessor element is a hole); only an own `toJSON` or a `[[Prototype]]`
    /// override changes its encoding.
    fn inert_array_props(&self, rt: &Rt, list: Gc<List>) -> bool {
        list::js_properties(list).is_none_or(|props| {
            Gc::<Dict>::exact(props).is_some_and(|storage| {
                super::properties::prototype(rt, storage).is_none()
                    && dict::lookup_fast(rt, storage, self.hook) == Some(None)
            })
        })
    }

    fn array<const PRETTY: bool>(&mut self, rt: &Rt, out: &mut Text, list: Gc<List>) -> bool {
        if !self.arrays || list::has_holes(list) || !self.inert_array_props(rt, list) { return false; }
        out.byte(b'[');
        // SAFETY: compact encoding neither calls user code nor mutates any object.
        let items = unsafe { list::items_slice(&list) };
        for (i, &item) in items.iter().enumerate() {
            if i != 0 { out.byte(b','); }
            if PRETTY { self.newline(out, self.depth); }
            if item.is_undefined() {
                out.ascii(b"null");
            } else if !self.emit::<PRETTY>(rt, out, item) { return false; }
        }
        if PRETTY && !items.is_empty() { self.newline(out, self.depth - 1); }
        out.byte(b']');
        true
    }

    fn object<const PRETTY: bool>(&mut self, rt: &Rt, out: &mut Text, d: Gc<Dict>) -> bool {
        if !self.objects || !super::properties::json_plain(rt, d) { return false; }
        let owner = dict::inline_key_owner(d);
        let mut vetted = false;
        if let Some(owner) = owner {
            let set = owner_set(owner);
            let slot = Self::template_slot(owner);
            // SAFETY: a ready slot was initialized.
            let local = (self.ready & (1 << slot) != 0).then(|| unsafe { self.templates[slot].assume_init() });
            let pieces = if self.cache[set] == owner {
                vetted = true;
                Gc::<Str>::exact(self.cache[set + 1]).map(Pieces::Cached)
            } else if let Some(local) = local && local.owner == owner {
                vetted = true;
                (local.pieces != NO_PIECES).then_some(Pieces::Local(local.pieces as usize))
            } else {
                None
            };
            if !PRETTY && let Some(pieces) = pieces {
                // SAFETY: an inline literal (it has an owner), unchanged during the traversal.
                let values = unsafe { dict::inline_values(d) }.expect("inline literal");
                return self.rendered(rt, out, pieces, values);
            }
        }
        if !vetted && dict::lookup_fast(rt, d, self.hook) != Some(None) { return false; }
        // Static literals remember their JS key order on the immutable
        // template. Reuse that proof even on the first visit in this call.
        let ordered = vetted || dict::ordered_literal_keys(d).is_some();
        out.byte(b'{');
        let mut cursor = 0;
        let mut last = None;
        let mut strings = false;
        let mut wrote = false;
        while let Some((key, item)) = dict::next_item(d, &mut cursor) {
            let Some(text) = Gc::<Str>::exact(key) else {
                // Symbol keys are never serialized, enumerable or not.
                if super::symbols::is_symbol_value(key) { continue; }
                return false;
            };
            if !ordered {
                if let Some(i) = super::canonical_index(key).filter(|&i| i < u32::MAX as usize) {
                    if strings || last.is_some_and(|prev| prev > i) { return false; }
                    last = Some(i);
                } else { strings = true; }
            }
            if item.is_undefined() { continue; }
            if wrote { out.byte(b','); }
            wrote = true;
            if PRETTY { self.newline(out, self.depth); }
            quote_into(out, text);
            out.byte(b':');
            if PRETTY { out.byte(b' '); }
            if !self.emit::<PRETTY>(rt, out, item) { return false; }
        }
        if PRETTY && wrote { self.newline(out, self.depth - 1); }
        out.byte(b'}');
        if let Some(owner) = owner.filter(|_| !vetted) {
            let range = render_keys(&mut self.arena, owner);
            let slot = Self::template_slot(owner);
            self.templates[slot].write(Vetted { owner, pieces: range.map_or(NO_PIECES, |(start, _)| start) });
            self.ready |= 1 << slot;
            if self.pending_len < PENDING {
                self.pending[self.pending_len].write((owner, range));
                self.pending_len += 1;
            }
        }
        true
    }

    /// The members of an inline literal whose owner's keys are rendered as `pieces`
    /// ([`render_keys`]): one piece per value, in the same order.
    fn rendered(&mut self, rt: &Rt, out: &mut Text, pieces: Pieces, values: &[Value]) -> bool {
        let (cached, mut at) = match pieces {
            Pieces::Cached(keys) => (Some(keys), 0),
            Pieces::Local(start) => (None, start),
        };
        let cached = cached.as_ref().map(|keys| string::narrow_units(keys).expect("ASCII keys"));
        let mut wrote = false;
        for &item in values {
            let piece = match cached {
                Some(keys) => &keys[at..],
                None => &self.arena[at..],
            };
            let len = usize::from(piece[0]);
            at += 1 + len;
            // An undefined property is omitted, with its separator.
            if item.is_undefined() { continue; }
            out.byte(if wrote { b',' } else { b'{' });
            wrote = true;
            out.ascii(&piece[1..=len]);
            if !self.emit::<false>(rt, out, item) { return false; }
        }
        out.ascii(if wrote { b"}" } else { b"{}" });
        true
    }
}

impl Writer {
    fn write(&mut self, rt: &mut Rt, out: &mut Text, holder: Value, key: Value, value: Value) -> PyResult<bool> {
        super::check_native_stack(rt)?;
        let mut range = RootRange::new(self.path.as_ptr(), 0);
        // SAFETY: `range` stays here through `write_rooted`, which updates it after every
        // path resize, before a GC safepoint. Unlink on both success and error.
        unsafe { rt.th.link_roots(&raw mut range) };
        let result = self.write_rooted(rt, out, holder, key, value, &raw mut range);
        // SAFETY: linked above.
        unsafe { rt.th.unlink_roots(&raw mut range) };
        result
    }

    fn write_rooted(
        &mut self, rt: &mut Rt, out: &mut Text, holder: Value, key: Value, value: Value, range: *mut RootRange,
    ) -> PyResult<bool> {
        let present = self.value(rt, out, holder, key, value, range)?;
        while let Some(frame) = self.stack.last_mut() {
            let &[holder, keys] = self.path.last_chunk::<2>().expect("one pair per container");
            if frame.next == frame.end {
                let frame = self.stack.pop().expect("a container is open");
                self.seen.remove(&holder.to_bits());
                self.path.truncate(self.path.len() - 2);
                // SAFETY: `write` keeps `range` live. The path has no intervening safepoints.
                unsafe { (*range).set(self.path.as_ptr(), self.path.len()) };
                self.indent.truncate(self.indent.len() - self.gap.len());
                if frame.wrote { self.newline(out); }
                out.byte(if frame.array { b']' } else { b'}' });
                continue;
            }
            let index = frame.next;
            let array = frame.array;
            let wrote = frame.wrote;
            frame.next += 1;
            let depth = self.stack.len();
            let start = out.len();
            if wrote { out.byte(b','); }
            self.newline(out);
            let (key, value) = if array {
                let key = int_value(index as i64);
                let item = if let Some(items) = super::arguments::array_items(rt, holder) {
                    lookup_array_index(rt, items, index)?.unwrap_or(Value::UNDEFINED)
                } else if let Some(tuple) = Gc::<Tuple>::downcast(holder) {
                    tuple::item(tuple, index)
                } else {
                    get_prop(rt, holder, key)?
                };
                (key, item)
            } else {
                let keys = Gc::<List>::exact(keys).expect("object keys");
                let key = list::item_at(keys, index).unwrap_or(Value::UNDEFINED);
                let item = get_prop(rt, holder, key)?;
                let key_text = js_to_string(rt, key)?;
                quote_into(out, Gc::<Str>::exact(key_text).expect("ToString returns a string"));
                out.byte(b':');
                if !self.gap.is_empty() { out.byte(b' '); }
                (key, item)
            };
            let present = self.value(rt, out, holder, key, value, range)?;
            if !present {
                if array {
                    out.ascii(b"null");
                } else {
                    out.truncate(start);
                    continue;
                }
            }
            self.stack[depth - 1].wrote = true;
        }
        Ok(present)
    }

    fn newline(&self, out: &mut Text) {
        if !self.gap.is_empty() {
            out.byte(b'\n');
            out.push_str(&self.indent);
        }
    }

    /// Serializes a scalar or opens a container; `false` for an omitted value.
    fn value(&mut self, rt: &mut Rt, out: &mut Text, holder: Value, key: Value, value: Value, range: *mut RootRange) -> PyResult<bool> {
        if self.replacer.is_undefined() && primitive(out, value) { return Ok(true); }
        abi::rooted(rt, 2, |rt, roots| {
            roots.set(0, value);
            self.value_rooted(rt, out, holder, key, roots, range)
        })
    }

    fn value_rooted(
        &mut self, rt: &mut Rt, out: &mut Text, holder: Value, key: Value,
        roots: &mut abi::RootSlots<'_>, range: *mut RootRange,
    ) -> PyResult<bool> {
        let mut value = roots[0];
        if super::bigint::integer(value).is_some() || !super::ops_helpers::is_primitive(value) {
            let to_json = name(rt, "toJSON")?;
            let method = get_prop(rt, value, to_json)?;
            if is_callable(rt, method) {
                roots.set(1, method);
                let key = js_to_string(rt, key)?;
                value = super::call_this(rt, method, value, &[key])?;
                roots.set(0, value);
                roots.set(1, Value::UNDEFINED);
            }
        }
        if !self.replacer.is_undefined() {
            let key = js_to_string(rt, key)?;
            value = super::call_this(rt, self.replacer, holder, &[key, value])?;
            roots.set(0, value);
        }
        if is_raw_json(rt, value)? {
            let key = name(rt, "rawJSON")?;
            let raw = get_prop(rt, value, key)?;
            raw_into(out, Gc::<Str>::downcast(raw).expect("rawJSON holds its source text"));
            return Ok(true);
        }
        let value = unwrap_primitive(rt, value)?;
        if value.is_undefined()
            || super::symbols::is_symbol(rt, value)
            || (is_callable(rt, value) && Gc::<Dict>::downcast(value).is_none())
        {
            return Ok(false);
        }
        if super::bigint::integer(value).is_some() {
            return Err(type_error(rt, "JSON.stringify cannot serialize BigInt."));
        }
        if primitive(out, value) { return Ok(true); }
        if value.is_bigint() {
            let f = js_to_number(rt, value)?;
            if f.is_finite() { out.js_number(f); } else { out.ascii(b"null"); }
            return Ok(true);
        }
        if !self.seen.insert(value.to_bits()) {
            return Err(type_error(rt, "Converting circular structure to JSON"));
        }
        if self.stack.len() >= STRINGIFY_DEPTH {
            return Err(super::raise_stack_overflow(rt));
        }
        // This may be a replacer's fresh result, or a property a child callback removes.
        let keys_slot = self.path.len() + 1;
        self.path.extend([value, Value::NONE]);
        // SAFETY: `write` keeps `range` live. The path has no intervening safepoints.
        unsafe { (*range).set(self.path.as_ptr(), self.path.len()) };
        let (array, len) = if let Some(list) = super::arguments::array_items(rt, value) {
            (true, list::len(list))
        } else if let Some(tuple) = Gc::<Tuple>::downcast(value) {
            (true, tuple::len(tuple))
        } else if super::proxy::is_array(rt, value)? {
            (true, array_like_len(rt, value)?)
        } else {
            let keys = match self.allow {
                Some(allow) => allow,
                None => own_keys(rt, value)?,
            };
            self.path[keys_slot] = keys.value(rt);
            (false, list::len(keys))
        };
        self.stack.push(Container { next: 0, end: len, array, wrote: false });
        self.indent.push_str(&self.gap);
        out.byte(if array { b'[' } else { b'{' });
        Ok(true)
    }
}

/// `SerializeJSONProperty`'s unwrapping: a `Number` object as `ToNumber` of it, a `String`
/// object as `ToString`, and a `Boolean` or `BigInt` object as its primitive data.
fn unwrap_primitive(rt: &mut Rt, value: Value) -> PyResult<Value> {
    if super::ops_helpers::is_primitive(value) {
        return Ok(value);
    }
    if super::globals::number_object_data(rt, value).is_some() {
        return Ok(super::number_value(js_to_number(rt, value)?));
    }
    if super::globals::string_object_data(rt, value).is_some() {
        return js_to_string(rt, value);
    }
    if let Some(bigint) = super::globals::bigint_object_data(rt, value) {
        return Ok(bigint);
    }
    Ok(super::globals::boolean_value_of(rt, value).map_or(value, Value::from_bool))
}

/// Appends the source text of a raw JSON value as it is; a lone surrogate in it becomes its
/// `\u` escape.
fn raw_into(out: &mut Text, text: Gc<Str>) {
    for point in string::code_points(text) {
        match char::from_u32(point) {
            Some(c) => out.push_char(c),
            None => unit_escape(out, point),
        }
    }
}

/// Whether `value` came from `JSON.rawJSON`.
fn is_raw_json(rt: &mut Rt, value: Value) -> PyResult<bool> {
    let table = super::state_rt(rt, &RAW_JSON);
    if table.is_unbound() || !value.is_heap() {
        return Ok(false);
    }
    Ok(super::weak_collections::get(rt, table, value)?.is_some())
}

/// `JSON.isRawJSON(value)`.
fn is_raw_json_fn(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    is_raw_json(rt, arg(args, 0)).map(Value::from_bool)
}

/// `JSON.rawJSON(text)`: a frozen null-prototype object whose `rawJSON` is `text`, which
/// `JSON.stringify` writes as it is.
///
/// # Errors
/// `SyntaxError` unless `text` is one JSON primitive (not an object or array) without
/// surrounding whitespace.
fn raw_json(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let source = js_to_string(rt, arg(args, 0))?;
    let text = Gc::<Str>::downcast(source).expect("ToString returns a string");
    let len = string::len(text);
    let padded = |at: usize| matches!(string::code_point_at(text, at), 0x09 | 0x0A | 0x0D | 0x20);
    if len == 0 || padded(0) || padded(len - 1) || matches!(string::code_point_at(text, 0), 0x5B | 0x7B) {
        return Err(syntax_error(rt, "JSON.rawJSON cannot be used with an empty string, whitespace at either end, an object or an array"));
    }
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, source);
        let cache = scanner_cache(rt)?;
        let bytes = syntax_bytes(&text, 0, len);
        let mut parser = Parser::new(text, &bytes, 0, cache, &[]);
        parser.value(rt, 0)?;
        if parser.at != len {
            return Err(parser.error(rt));
        }
        let object = super::properties::create(rt, Value::NONE)?;
        roots.set(1, object);
        let key = name(rt, "rawJSON")?;
        super::ops_helpers::set_prop(rt, object, key, source)?;
        super::properties::seal(rt, Gc::<Dict>::downcast(object).expect("an ordinary object"), true)?;
        let mut table = super::state_rt(rt, &RAW_JSON);
        if table.is_unbound() {
            table = super::weak_collections::new_map(rt)?;
            super::vm_of(rt).set_state(&RAW_JSON, table);
        }
        super::weak_collections::put(rt, table, object, Value::TRUE)?;
        Ok(object)
    })
}

/// `LengthOfArrayLike(value)`: `ToLength(Get(value, "length"))`.
fn array_like_len(rt: &mut Rt, value: Value) -> PyResult<usize> {
    let key = name(rt, "length")?;
    let raw = get_prop(rt, value, key)?;
    let n = js_to_number(rt, raw)?;
    if n.is_nan() || n <= 0.0 {
        return Ok(0);
    }
    let max_safe = 9_007_199_254_740_991.0_f64.min(usize::MAX as f64);
    Ok(n.trunc().min(max_safe) as usize)
}

/// Appends `value` to `allow` if it is a string/number (or boxed String/Number) replacer
/// key not yet seen.
fn push_replacer_key(
    rt: &mut Rt,
    allow: Gc<List>,
    seen: Gc<Dict>,
    index: usize,
    value: Value,
) -> PyResult<()> {
    let wrapper = super::globals::string_object_data(rt, value).is_some()
        || super::globals::number_object_data(rt, value).is_some();
    if value.is_str() || value.is_int() || value.is_bigint() || value.is_float() || wrapper {
        let key = js_to_string(rt, value)?;
        let first = int_value(index as i64);
        if dict::setdefault(rt, seen, key, first)? == first {
            list::append(rt, allow, key)?;
        }
    }
    Ok(())
}

/// Keeps the first occurrence of each replacer key, in input order.
fn replacer_keys(rt: &mut Rt, items: Gc<List>) -> PyResult<Gc<List>> {
    let count = list::len(items);
    abi::rooted(rt, 2, |rt, roots| {
        let allow = list::with_capacity(rt, count)?;
        roots.set(0, allow.value(rt));
        let seen = dict::with_capacity(rt, count)?;
        roots.set(1, seen.value(rt));
        for index in 0..count {
            let Some(value) = lookup_array_index(rt, items, index)? else { continue };
            push_replacer_key(rt, allow, seen, index, value)?;
        }
        Ok(allow)
    })
}

/// [`replacer_keys`] for a proxied array replacer (`LengthOfArrayLike` + `Get` per index).
fn replacer_keys_proxy(rt: &mut Rt, items: Value) -> PyResult<Gc<List>> {
    let count = array_like_len(rt, items)?;
    abi::rooted(rt, 3, |rt, roots| {
        roots.set(2, items);
        let initial = count.min(64);
        let allow = list::with_capacity(rt, initial)?;
        roots.set(0, allow.value(rt));
        let seen = dict::with_capacity(rt, initial)?;
        roots.set(1, seen.value(rt));
        for index in 0..count {
            let value = get_prop(rt, items, int_value(index as i64))?;
            push_replacer_key(rt, allow, seen, index, value)?;
        }
        Ok(allow)
    })
}

/// `JSON.stringify(value, replacer?, space?)`.
fn stringify(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let replacer_arg = arg(args, 1);
    let space = arg(args, 2);
    let plain = (replacer_arg.is_undefined() || replacer_arg.is_none()) && (space.is_undefined() || space.is_none());
    if plain && let Some(text) = compact(rt, arg(args, 0))? {
        return Ok(text);
    }
    abi::rooted(rt, 2, |rt, roots| {
        let (replacer, allow) = if is_callable(rt, replacer_arg) && Gc::<Dict>::downcast(replacer_arg).is_none() {
            (replacer_arg, None)
        } else if let Some(items) = super::arguments::array_items(rt, replacer_arg) {
            let allow = replacer_keys(rt, items)?;
            roots.set(1, allow.value(rt));
            (Value::UNDEFINED, Some(allow))
        } else if super::proxy::is_array(rt, replacer_arg)? {
            let allow = replacer_keys_proxy(rt, replacer_arg)?;
            roots.set(1, allow.value(rt));
            (Value::UNDEFINED, Some(allow))
        } else {
            (Value::UNDEFINED, None)
        };
        let space = if super::globals::number_object_data(rt, space).is_some() {
            super::number_value(js_to_number(rt, space)?)
        } else if super::globals::string_object_data(rt, space).is_some() {
            js_to_string(rt, space)?
        } else {
            space
        };
        let mut encoded_gap = false;
        let gap = if space.is_int() || space.is_float() {
            let n = js_to_number(rt, space)?.clamp(0.0, 10.0);
            let width = n as usize;
            " ".repeat(width)
        } else if space.is_str() {
            let text = Gc::<Str>::downcast(space).expect("string space");
            let mut units = [0u16; 10];
            let mut count = 0;
            while count < units.len() {
                let Some(u) = string::utf16_unit_at(text, count) else { break };
                units[count] = u;
                count += 1;
            }
            // ECMA-262 preserves embedded NUL; Node v26.2.0 truncates the gap there.
            // Only indentation can put a raw NUL in serialized JSON. Use it as
            // an internal escape for lone UTF-16 units (including a cut pair).
            let mut gap = String::new();
            for scalar in char::decode_utf16(units[..count].iter().copied()) {
                match scalar {
                    Ok('\0') => { encoded_gap = true; gap.push_str("\0\0"); }
                    Ok(c) => gap.push(c),
                    Err(e) => {
                        encoded_gap = true;
                        gap.push('\0');
                        gap.push(char::from_u32(u32::from(e.unpaired_surrogate()) - 0xd800 + 1).unwrap());
                    }
                }
            }
            gap
        } else {
            String::new()
        };
        let value = arg(args, 0);
        let mut out = Text::default();
        // `plain` documents already failed the compact encoder.
        let emitted = !plain && replacer.is_undefined() && allow.is_none() && compact_into(rt, &mut out, value, &gap)?;
        if !emitted {
            out.clear();
            let mut writer = Writer {
                stack: Vec::new(), path: Vec::new(), seen: FastSet::default(), gap,
                indent: String::new(), replacer, allow,
            };
            let holder = dict::new(rt)?;
            roots.set(0, holder);
            let empty = new_str(rt, "")?;
            dict::setitem(rt, Gc::<Dict>::exact(holder).expect("fresh dict"), empty, value)?;
            if !writer.write(rt, &mut out, holder, empty, value)? { return Ok(Value::UNDEFINED); }
        }
        if encoded_gap {
            let mut chars = out.as_str().chars();
            let mut points = Vec::new();
            while let Some(c) = chars.next() {
                points.push(if c == '\0' {
                    let code = u32::from(chars.next().expect("indent escape"));
                    if code == 0 { 0 } else { 0xd800 + code - 1 }
                } else { u32::from(c) });
            }
            return string::from_code_points(rt, &points);
        }
        out.finish(rt)
    })
}

// ---------------------------------------------------------------------------------------
// parse.
// ---------------------------------------------------------------------------------------

/// Small objects are buffered in inline root slots before their final layout is known.
const FIELDS: usize = 8;
const SHAPES: usize = 16;
/// After the key slots and shape windows: per nesting depth, the window of the object
/// last built there ([`Parser::hint`]).
const HINTS: usize = KEY_SLOTS + SHAPES * (FIELDS + 2);
const HINT_DEPTHS: usize = 8;
const CACHE: usize = HINTS + HINT_DEPTHS;
// Short enum-like values recur throughout large JSON arrays. Keep two candidates
// per set, in registered scratch slots owned by this parse, never by the runtime.
const VALUE_SLOTS: usize = 256;
const WIDE_FIELDS: usize = dict::MAX_JS_SHAPE_KEYS;
const _: () = assert!(VALUE_SLOTS.is_power_of_two());
const fn parse_slots(length: usize) -> usize {
    if length >= 2048 { VALUE_SLOTS } else { 0 }
}
static PARSE_CACHE: StateKey = StateKey::new("js.JSON scanner cache");

/// The scanner's key and shape cache, created on first use.
fn scanner_cache(rt: &mut Rt) -> PyResult<Gc<List>> {
    if let Some(list) = Gc::exact(super::state_rt(rt, &PARSE_CACHE)) {
        return Ok(list);
    }
    let cache = list::from_slice(rt, &[Value::NONE; CACHE])?;
    super::vm_of(rt).set_state(&PARSE_CACHE, cache);
    Ok(Gc::exact(cache).unwrap())
}

/// One syntax byte per source code point. All JSON grammar characters are ASCII:
/// saturating wide units at 0xff preserves token boundaries without mistaking a
/// non-ASCII point's low byte for syntax. Only a literal containing 0xff in a
/// projected window needs the original units. Latin-1 windows are borrowed.
fn syntax_bytes(text: &Gc<Str>, start: usize, end: usize) -> Cow<'_, [u8]> {
    if let Some(units) = string::narrow_units(text) {
        Cow::Borrowed(&units[start..end])
    } else if let Some(units) = string::ucs2_units(text) {
        Cow::Owned(units[start..end].iter().map(|&c| c.min(255) as u8).collect())
    } else {
        let units = string::ucs4_units(text).expect("wide string");
        Cow::Owned(units[start..end].iter().map(|&c| c.min(255) as u8).collect())
    }
}

/// The cursor is relative to the start of this JSON/JSONL window.
struct Parser<'a> {
    text: Gc<Str>,
    bytes: &'a [u8],
    projected: bool,
    start: usize,
    at: usize,
    values: &'a [Cell<Value>],
    cache: Gc<List>,
}

impl<'a> Parser<'a> {
    fn new(text: Gc<Str>, bytes: &'a Cow<'_, [u8]>, start: usize, cache: Gc<List>, values: &'a [Cell<Value>]) -> Self {
        Self { text, bytes, projected: matches!(bytes, Cow::Owned(_)), start, at: 0, cache, values }
    }
    fn cached(&self, i: usize) -> Value { list::item_at(self.cache, i).unwrap() }

    fn remember(&self, rt: &Rt, i: usize, value: Value) {
        // SAFETY: the cache is private, permanently of length CACHE and every caller
        // uses a key slot, a member of one of the fixed shape windows or a hint slot.
        unsafe { list::set_item_unchecked(rt, self.cache, i, value) };
    }

    #[inline]
    fn byte(&self, at: usize) -> Option<u8> {
        self.bytes.get(at).copied()
    }

    /// Skip exactly the JSON whitespace and return the first byte of the token.
    #[inline]
    fn token(&mut self) -> Option<u8> {
        let c = self.byte(self.at)?;
        if !json::is_whitespace(u32::from(c)) { return Some(c); }
        self.at = json::skip_whitespace_run(self.bytes, self.at + 1);
        self.byte(self.at)
    }

    /// A `SyntaxError` at the cursor.
    fn error(&self, rt: &mut Rt) -> objects::Raised {
        match self.byte(self.at) {
            Some(_) => {
                let at = self.start + self.at;
                syntax_error(rt, format_args!("Unexpected token '{}', in JSON at position {at}", char::from_u32(string::code_point_at(self.text, at)).unwrap_or('\u{fffd}')))
            }
            None => syntax_error(rt, "Unexpected end of JSON input"),
        }
    }

    /// Consumes `literal` or fails.
    fn expect(&mut self, rt: &mut Rt, literal: &str) -> PyResult<()> {
        for c in literal.bytes() {
            if self.byte(self.at) != Some(c) {
                return Err(self.error(rt));
            }
            self.at += 1;
        }
        Ok(())
    }

    /// Parses one value.
    #[inline]
    fn value(&mut self, rt: &mut Rt, depth: usize) -> PyResult<Value> {
        if depth > 512 {
            return Err(syntax_error(rt, "JSON nesting too deep"));
        }
        let token = self.token();
        self.value_at(rt, depth, token)
    }

    /// Parses the value starting with `token`: scalars in line, containers out of line.
    #[inline(always)]
    fn value_at(&mut self, rt: &mut Rt, depth: usize, token: Option<u8>) -> PyResult<Value> {
        match token {
            Some(b'"') => self.string(rt, false),
            Some(c) if c == b'-' || c.is_ascii_digit() => {
                if let Some(value) = self.short_int() { Ok(value) } else { self.number(rt) }
            }
            Some(b'{') => self.object(rt, depth),
            Some(b'[') => self.array(rt, depth),
            Some(b't') => self.expect(rt, "true").map(|()| Value::TRUE),
            Some(b'f') => self.expect(rt, "false").map(|()| Value::FALSE),
            Some(b'n') => self.expect(rt, "null").map(|()| Value::NONE),
            _ => Err(self.error(rt)),
        }
    }

    /// Consumes an integer token of at most 14 digits below 2^46 (what `number_value`
    /// keeps immediate) as an int; `None`, the cursor unmoved, for every other token, `-0`
    /// and malformed ones included.
    #[inline(always)]
    fn short_int(&mut self) -> Option<Value> {
        let bytes = &self.bytes[self.at..];
        let negative = bytes.first() == Some(&b'-');
        let start = usize::from(negative);
        let mut end = start;
        let mut n = 0_u64;
        while let Some(&c) = bytes.get(end) && c.is_ascii_digit() {
            if end - start == 14 { return None; }
            n = n * 10 + u64::from(c - b'0');
            end += 1;
        }
        let digits = end - start;
        if digits == 0 || (digits > 1 && bytes[start] == b'0') || matches!(bytes.get(end), Some(b'.' | b'e' | b'E'))
            || (negative && n == 0) || n >= 1 << 46
        {
            return None;
        }
        self.at += end;
        Some(int_value(if negative { -(n as i64) } else { n as i64 }))
    }

    /// Parses a number that [`Self::short_int`] declined.
    #[inline]
    fn number(&mut self, rt: &mut Rt) -> PyResult<Value> {
        let bytes = &self.bytes[self.at..];
        let token = json::number::scan(bytes, 0).ok_or_else(|| self.error(rt))?;
        self.at += token.end;
        // SAFETY: scan consumes only ASCII number grammar characters.
        let text = unsafe { std::str::from_utf8_unchecked(&bytes[..token.end]) };
        let f = token.float(text);
        Ok(if token.is_float { Value::from_f64(f) } else { number_value(f) })
    }

    /// Parses four hex digits.
    fn hex4(&mut self, rt: &mut Rt) -> PyResult<u32> {
        let mut value = 0;
        for _ in 0..4 {
            let Some(d) = self.byte(self.at).and_then(|c| char::from(c).to_digit(16)) else {
                return Err(self.error(rt));
            };
            value = value * 16 + d;
            self.at += 1;
        }
        Ok(value)
    }

    /// Parses a string literal.
    fn string(&mut self, rt: &mut Rt, key: bool) -> PyResult<Value> {
        self.at += 1;
        if let Some(body) = json::plain_body(self.bytes, self.at, true) {
            let start = self.at;
            self.at += body.len() + 1;
            if self.projected && body.contains(&0xff) {
                return string::substring(rt, self.text, self.start + start, self.start + self.at - 1);
            }
            if key && body.len() <= json::KEY_CACHED {
                let slot = json::key_slot(body);
                for i in [slot, slot ^ 1] {
                    let value = self.cached(i);
                    if Gc::<Str>::exact(value).is_some_and(|s| string::narrow_units(&s).is_some_and(|units| json::same_bytes(units, body))) { return Ok(value); }
                }
                let value = string::from_latin1_key(rt, body)?;
                self.remember(rt, if self.cached(slot ^ 1).is_none() { slot ^ 1 } else { slot }, value);
                return Ok(value);
            }
            if !key && !self.values.is_empty() && (2..=32).contains(&body.len()) {
                let last = body.len() - 1;
                let hash = ((usize::from(body[0]) ^ body.len()) * 7919)
                    ^ (usize::from(body[last]) * 7333) ^ usize::from(body[body.len() / 2]);
                let slot = hash & (VALUE_SLOTS - 2);
                for i in [slot, slot + 1] {
                    let value = self.values[i].get();
                    if Gc::<Str>::exact(value).is_some_and(|s| string::narrow_units(&s).is_some_and(|units| json::same_bytes(units, body))) {
                        return Ok(value);
                    }
                }
                let value = string::from_latin1(rt, body)?;
                self.values[slot + 1].set(self.values[slot].get());
                self.values[slot].set(value);
                return Ok(value);
            }
            return string::from_latin1(rt, body);
        }
        let mut points: Vec<u32> = Vec::new();
        loop {
            let Some(c) = self.byte(self.at) else {
                return Err(syntax_error(rt, "Unterminated string in JSON"));
            };
            self.at += 1;
            match char::from(c) {
                '"' => break,
                '\\' => {
                    let Some(escape) = self.byte(self.at) else { return Err(self.error(rt)) };
                    self.at += 1;
                    let point = match char::from(escape) {
                        '"' => 0x22,
                        '\\' => 0x5C,
                        '/' => 0x2F,
                        'b' => 0x08,
                        'f' => 0x0C,
                        'n' => 0x0A,
                        'r' => 0x0D,
                        't' => 0x09,
                        'u' => {
                            let unit = self.hex4(rt)?;
                            if (0xD800..0xDC00).contains(&unit)
                                && self.byte(self.at) == Some(b'\\')
                                && self.byte(self.at + 1) == Some(b'u')
                            {
                                let save = self.at;
                                self.at += 2;
                                let low = self.hex4(rt)?;
                                if (0xDC00..0xE000).contains(&low) {
                                    0x1_0000 + ((unit - 0xD800) << 10) + (low - 0xDC00)
                                } else {
                                    self.at = save;
                                    unit
                                }
                            } else {
                                unit
                            }
                        }
                        _ => {
                            self.at -= 1;
                            return Err(self.error(rt));
                        }
                    };
                    points.push(point);
                }
                c if u32::from(c) < 0x20 => {
                    self.at -= 1;
                    return Err(self.error(rt));
                }
                _ => points.push(if self.projected && c == 0xff {
                    string::code_point_at(self.text, self.start + self.at - 1)
                } else { u32::from(c) }),
            }
        }
        objects::string::from_code_points(rt, &points)
    }

    /// Parses an array.
    #[inline(never)]
    fn array(&mut self, rt: &mut Rt, depth: usize) -> PyResult<Value> {
        self.at += 1;
        let mut token = self.token();
        if token == Some(b']') {
            self.at += 1;
            return Ok(list::with_capacity(rt, 0)?.value(rt));
        }
        if depth >= 512 {
            return Err(syntax_error(rt, "JSON nesting too deep"));
        }
        // Buffer the first elements on the native root stack. A short array gets
        // one exact-sized allocation and a single copy, without append barriers.
        const SMALL: usize = 8;
        abi::rooted(rt, SMALL + 2, |rt, roots| {
            let mut count = 0;
            let mut spilled = None;
            loop {
                let item = self.value_at(rt, depth + 1, token)?;
                if count < SMALL {
                    roots.set(count, item);
                    count += 1;
                } else {
                    roots.set(SMALL + 1, item);
                    let list = match spilled {
                        Some(list) => list,
                        None => {
                            let list = list::with_capacity(rt, SMALL * 2)?;
                            roots.set(SMALL, list.value(rt));
                            list::extend_from_slice(rt, list, &roots[..SMALL])?;
                            spilled = Some(list);
                            list
                        }
                    };
                    list::append(rt, list, item)?;
                }
                match self.token() {
                    Some(b']') => { self.at += 1; break; }
                    Some(b',') => { self.at += 1; token = self.token(); }
                    _ => return Err(self.error(rt)),
                }
            }
            if let Some(list) = spilled { Ok(list.value(rt)) } else { list::from_slice(rt, &roots[..count]) }
        })
    }

    #[inline(never)]
    fn object(&mut self, rt: &mut Rt, depth: usize) -> PyResult<Value> {
        self.at += 1;
        let token = self.token();
        if token == Some(b'}') {
            self.at += 1;
            return dict::new(rt);
        }
        abi::rooted(rt, 2 * FIELDS, |rt, fields| {
            self.members::<FIELDS>(rt, depth, fields, 0, token)
        })
    }

    fn members<const N: usize>(
        &mut self, rt: &mut Rt, depth: usize, fields: &mut abi::RootSlots<'_>,
        mut count: usize, mut token: Option<u8>,
    ) -> PyResult<Value> {
        let hint = if N == FIELDS { self.hint(depth) } else { 0 };
        let mut hinted = hint != 0;
        loop {
            if token != Some(b'"') { return Err(self.error(rt)); }
            let key = if let Some(key) = self.hinted_key(hint, count) {
                key
            } else {
                hinted = false;
                self.string(rt, true)?
            };
            fields.set(count, key);
            if self.token() != Some(b':') { return Err(self.error(rt)); }
            self.at += 1;
            fields.set(N + count, self.value(rt, depth + 1)?);
            count += 1;
            match self.token() {
                Some(b'}') => { self.at += 1; break; }
                Some(b',') => { self.at += 1; token = self.token(); }
                _ => return Err(self.error(rt)),
            }
            if count == N {
                if N == FIELDS {
                    return try_rooted(rt, 2 * WIDE_FIELDS + 1, |rt, wide| {
                        wide.copy_from_slice(0, &fields[..count]);
                        wide.copy_from_slice(WIDE_FIELDS, &fields[N..N + count]);
                        self.members::<WIDE_FIELDS>(rt, depth, wide, count, token)
                    });
                }
                return self.spill_object(rt, depth, &fields[..N], &fields[N..2 * N], token);
            }
        }
        if N == WIDE_FIELDS {
            return self.wide_object(rt, fields, count);
        }
        self.small_object(rt, fields, count, depth, hinted.then_some(hint))
    }

    /// The shape window [`Self::small_object`] last used at `depth`, or 0.
    fn hint(&self, depth: usize) -> usize {
        let window = self.cached(HINTS + depth.min(HINT_DEPTHS - 1));
        if window.is_int() { window.as_int() as usize } else { 0 }
    }

    /// Only an object whose fields no longer fit the native root window needs
    /// extra slots for its destination and pending key/value.
    fn spill_object(
        &mut self, rt: &mut Rt, depth: usize, keys: &[Value], values: &[Value], mut token: Option<u8>,
    ) -> PyResult<Value> {
        let out = dict::with_capacity(rt, keys.len() + 1)?;
        abi::rooted(rt, 3, |rt, roots| {
            roots.set(0, out.value(rt));
            for (&key, &value) in keys.iter().zip(values) { dict::setitem(rt, out, key, value)?; }
            loop {
                if token != Some(b'"') { return Err(self.error(rt)); }
                let key = self.string(rt, true)?;
                roots.set(1, key);
                if self.token() != Some(b':') { return Err(self.error(rt)); }
                self.at += 1;
                let item = self.value(rt, depth + 1)?;
                roots.set(2, item);
                dict::setitem(rt, out, key, item)?;
                match self.token() {
                    Some(b'}') => { self.at += 1; return Ok(roots[0]); }
                    Some(b',') => { self.at += 1; token = self.token(); }
                    _ => return Err(self.error(rt)),
                }
            }
        })
    }

    /// The key at the cursor when it is spelled as the `index`th key of `window` is, then
    /// consumed; otherwise `None` with the cursor unmoved. A window key that needs no
    /// escape matches the source bytes exactly. Values parsed since the window was read
    /// may have replaced it: [`Self::small_object`] checks the whole layout again.
    #[inline]
    fn hinted_key(&mut self, window: usize, index: usize) -> Option<Value> {
        if window == 0 || index >= FIELDS { return None; }
        let key = self.cached(window + index);
        let text = Gc::<Str>::exact(key).filter(|&text| string::json_plain(text))?;
        let units = string::narrow_units(&text)?;
        let start = self.at + 1;
        let end = start + units.len();
        if self.bytes.get(end) != Some(&b'"') || !json::same_bytes(&self.bytes[start..end], units) { return None; }
        self.at = end + 1;
        Some(key)
    }

    fn small_object(&mut self, rt: &mut Rt, fields: &mut abi::RootSlots<'_>, count: usize, depth: usize, hinted: Option<usize>) -> PyResult<Value> {
        let keys = &fields[..count];
        let holds = |slot: usize| self.cached(slot + FIELDS + 1) == int_value(count as i64) && keys.iter().enumerate().all(|(i, k)| self.cached(slot + i) == *k);
        if let Some(slot) = hinted.filter(|&slot| holds(slot)) {
            return dict::from_literal_template(rt, Gc::downcast(self.cached(slot + FIELDS)).unwrap(), &fields[FIELDS..FIELDS + count]);
        }
        // The key cache hands out one string per spelling, so the key identities name
        // the layout. A pair of windows holds it: its newest layout first.
        let hash = keys.iter().fold(count as u64, |h, k| (h ^ k.addr() as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let pair = (hash >> (64 - SHAPES.trailing_zeros())) as usize & !1;
        let window = |shape: usize| KEY_SLOTS + shape * (FIELDS + 2);
        let slot = if let Some(slot) = [window(pair), window(pair | 1)].into_iter().find(|&slot| holds(slot)) {
            slot
        } else {
            // A duplicate overwrites its first occurrence rather than adding a field.
            if keys.iter().enumerate().any(|(i, k)| keys[..i].iter().any(|p| string::eq(Gc::exact(*p).unwrap(), Gc::exact(*k).unwrap()))) {
                let out = dict::new(rt)?;
                return abi::rooted(rt, 1, |rt, root| {
                    root.set(0, out);
                    for i in 0..count { dict::setitem(rt, Gc::exact(out).unwrap(), fields[i], fields[FIELDS + i])?; }
                    Ok(out)
                });
            }
            let template = dict::literal_template(rt, keys.iter().copied())?;
            if keys.iter().any(|k| string::len(Gc::exact(*k).unwrap()) > json::KEY_CACHED) {
                fields.set(0, template);
                return dict::from_literal_template(rt, Gc::downcast(template).unwrap(), &fields[FIELDS..FIELDS + count]);
            }
            let (slot, older) = (window(pair), window(pair | 1));
            for i in 0..FIELDS + 2 { self.remember(rt, older + i, self.cached(slot + i)); }
            for (i, &k) in keys.iter().enumerate() { self.remember(rt, slot + i, k); }
            self.remember(rt, slot + FIELDS, template);
            self.remember(rt, slot + FIELDS + 1, int_value(count as i64));
            slot
        };
        let hint = HINTS + depth.min(HINT_DEPTHS - 1);
        if self.cached(hint) != int_value(slot as i64) {
            self.remember(rt, hint, int_value(slot as i64));
        }
        dict::from_literal_template(rt, Gc::downcast(self.cached(slot + FIELDS)).unwrap(), &fields[FIELDS..FIELDS + count])
    }

    fn wide_object(&mut self, rt: &mut Rt, fields: &mut abi::RootSlots<'_>, count: usize) -> PyResult<Value> {
        if let Some(template) = dict::shared_js_template(rt, fields[..count].iter().copied())? {
            return dict::from_literal_template(rt, template, &fields[WIDE_FIELDS..WIDE_FIELDS + count]);
        }
        let out = dict::with_capacity(rt, count)?;
        fields.set(2 * WIDE_FIELDS, out.value(rt));
        for i in 0..count { dict::setitem(rt, out, fields[i], fields[WIDE_FIELDS + i])?; }
        Ok(out.value(rt))
    }
}

/// Applies a `reviver` bottom-up (`InternalizeJSONProperty`).
fn revive(rt: &mut Rt, reviver: Value, holder: Value, key: Value) -> PyResult<Value> {
    let value = super::ops_helpers::get_elem(rt, holder, key)?;
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, value);
        roots.set(1, holder);
        revive_value(rt, reviver, holder, key, value)
    })
}

fn revive_value(rt: &mut Rt, reviver: Value, holder: Value, key: Value, value: Value) -> PyResult<Value> {
    if let Some(items) = Gc::<List>::exact(value) {
        for index in 0..list::len(items) {
            let at = int_value(i64::try_from(index).unwrap_or(0));
            let revived = revive(rt, reviver, value, at)?;
            if revived.is_undefined() {
                list::delete_js_index(rt, items, index)?;
            } else {
                set_index(rt, items, index, revived)?;
            }
        }
    } else if super::proxy::is_array(rt, value)? {
        let len = array_like_len(rt, value)?;
        for index in 0..len {
            let at = int_value(i64::try_from(index).unwrap_or(0));
            let revived = revive(rt, reviver, value, at)?;
            abi::rooted(rt, 2, |rt, roots| -> PyResult<()> {
                roots.set(0, revived);
                let prop = js_to_string(rt, at)?;
                roots.set(1, prop);
                if revived.is_undefined() {
                    let _ = super::proxy::delete(rt, value, prop)?;
                } else {
                    let _ = super::proxy::create_data_property(rt, value, prop, revived)?;
                }
                Ok(())
            })?;
        }
    } else if let Some(storage) = Gc::<Dict>::downcast(value) {
        let keys = own_keys(rt, value)?;
        abi::rooted(rt, 1, |rt, roots| -> PyResult<()> {
            roots.set(0, keys.value(rt));
            for index in 0..list::len(keys) {
                let child = list::item_at(keys, index).unwrap_or(Value::UNDEFINED);
                let revived = revive(rt, reviver, value, child)?;
                if revived.is_undefined() {
                    if dict::contains(rt, storage, child)? {
                        dict::remove_js_property(rt, storage, child)?;
                    }
                } else {
                    dict::setitem(rt, storage, child, revived)?;
                }
            }
            Ok(())
        })?;
    } else if super::proxy::is_proxy(rt, value) {
        let keys = own_keys(rt, value)?;
        abi::rooted(rt, 2, |rt, roots| -> PyResult<()> {
            roots.set(0, keys.value(rt));
            for index in 0..list::len(keys) {
                let child = list::item_at(keys, index).unwrap_or(Value::UNDEFINED);
                let revived = revive(rt, reviver, value, child)?;
                roots.set(1, revived);
                if revived.is_undefined() {
                    let _ = super::proxy::delete(rt, value, child)?;
                } else {
                    let _ = super::proxy::create_data_property(rt, value, child, revived)?;
                }
            }
            Ok(())
        })?;
    }
    let key = js_to_string(rt, key)?;
    super::call_this(rt, reviver, holder, &[key, value])
}

/// `JSON.parse(text, reviver?)`.
fn parse(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let source = js_to_string(rt, arg(args, 0))?;
    let text = Gc::<Str>::downcast(source).expect("ToString returns a string");
    let end = string::len(text);
    let value = try_rooted(rt, 1 + parse_slots(end), |rt, root| {
        root.set(0, source);
        let cache = scanner_cache(rt)?;
        let bytes = syntax_bytes(&text, 0, end);
        let mut parser = Parser::new(text, &bytes, 0, cache, &root.cells()[1..]);
        let value = parser.value(rt, 0)?;
        if parser.token().is_some() { return Err(parser.error(rt)); }
        Ok(value)
    })?;
    let reviver = arg(args, 1);
    if !is_callable(rt, reviver) {
        return Ok(value);
    }
    abi::rooted(rt, 2, |rt, roots| {
        roots.set(0, value);
        let holder = dict::new(rt)?;
        roots.set(1, holder);
        let empty = new_str(rt, "")?;
        dict::setitem(rt, Gc::<Dict>::exact(holder).expect("fresh dict"), empty, value)?;
        revive(rt, reviver, holder, empty)
    })
}

// ---------------------------------------------------------------------------------------
// JSON Lines.
// ---------------------------------------------------------------------------------------

static JSONL_FUNCTIONS: &[MethodDef] = &[
    MethodDef::method("parseChunk", NativeFn::Positional { min: 3, max: 3, f: parse_chunk }),
];
static JSONL_MODULE: StateKey = StateKey::new("js.library.jsonl");

/// `parseChunk`'s stop states: only whitespace after the last value, a value cut off by the
/// window's end, a syntax error.
const WHOLE: i64 = 0;
const PARTIAL: i64 = 1;
const MALFORMED: i64 = 2;

/// Clears a pending `SyntaxError` ([`syntax_error`]'s, the scanner's only failure besides
/// running out of memory) and returns true; leaves anything else pending.
fn catch_syntax_error(rt: &mut Rt) -> bool {
    let Some(syntax) = type_rt(rt, &JS_SYNTAX_ERROR_TYPE) else {
        return rt.catch(Exc::SyntaxError);
    };
    let matched = rt.exception_class().is_some_and(|class| mro::is_subtype(class, syntax));
    if matched {
        rt.clear_exception();
    }
    matched
}

/// `internal:jsonl`, the scanner behind `Bun.JSONL` (`lib/ts/internal/bun/jsonl.ts`).
pub(super) fn jsonl_module(vm: &mut VmThread) -> PyResult<Value> {
    let cached = vm.state(&JSONL_MODULE);
    if !cached.is_unbound() {
        return Ok(cached);
    }
    abi::rooted(vm, 1, |vm, roots| {
        let module = dict::new(&mut vm.rt)?;
        roots.set(0, module);
        add_natives(&mut vm.rt, Gc::<Dict>::exact(module).expect("fresh dict"), JSONL_FUNCTIONS)?;
        vm.set_state(&JSONL_MODULE, module);
        Ok(module)
    })
}

/// `parseChunk(text, start, end)`: the JSON values of `text` between the UTF-16 offsets
/// `start <= end`, one per line (a value may span lines; two may not share one), as
/// `[values, read, state]`. `read` is the UTF-16 offset just after the last value (`start`
/// without one); `state` is [`WHOLE`], [`PARTIAL`] or [`MALFORMED`].
fn parse_chunk(rt: &mut Rt, _: Value, args: &[Value]) -> PyResult<Value> {
    let Some(text) = Gc::<Str>::exact(args[0]) else {
        return Err(type_error(rt, "parseChunk() expects a string"));
    };
    let wide = string::ucs4_units(&text);
    let mut offsets = [0; 2];
    for (offset, &bound) in offsets.iter_mut().zip(&args[1..]) {
        // Fractions and out-of-range numbers saturate; the caller passes clamped integers.
        let units = js_to_number(rt, bound)? as usize;
        *offset = wide.map_or(units.min(string::len(text)), |points| unit_offset::<Utf32, Utf16>(points, units).min(points.len()));
    }
    let [start, end] = offsets;
    let end = end.max(start);
    let length = end - start;
    try_rooted(rt, 1 + parse_slots(length), |rt, root| {
        let values = list::with_capacity(rt, 0)?;
        root.set(0, values.value(rt));
        let cache = scanner_cache(rt)?;
        let bytes = syntax_bytes(&text, start, end);
        let mut parser = Parser::new(text, &bytes, start, cache, &root.cells()[1..]);
        let mut read = start;
        let state = loop {
            // The next value must begin a line of its own, except the first.
            let mut fresh = parser.at == 0;
            while let Some(c) = parser.byte(parser.at).filter(|&c| json::is_whitespace(u32::from(c))) {
                fresh |= c == b'\n';
                parser.at += 1;
            }
            if parser.byte(parser.at).is_none() {
                break WHOLE;
            }
            if !fresh {
                break MALFORMED;
            }
            match parser.value(rt, 0) {
                Ok(value) => {
                    list::append(rt, values, value)?;
                    read = start + parser.at;
                }
                Err(raised) => {
                    if !catch_syntax_error(rt) {
                        return Err(raised);
                    }
                    break if parser.at >= length { PARTIAL } else { MALFORMED };
                }
            }
        };
        let read = wide.map_or(read, |points| transcoded_len::<Utf32, Utf16>(&points[..read]));
        list::from_slice(rt, &[values.value(rt), int_value(read as i64), int_value(state)])
    })
}
