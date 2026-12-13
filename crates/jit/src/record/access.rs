//! Recording of memory access (jit-ir.md §3.5): globals through their keys-version guards,
//! attribute loads, stores and method loads through the quickened site's plan, list and tuple
//! items, exact-dict items through helpers, cells and `UNPACK`.
//!
//! Every lowering first checks at record time that the plan the trace specialises on holds
//! for the values in the slots (the interpreter is about to take the same hit); otherwise the
//! instruction runs through `CALLG` ([`generic::callg`]), as it does for every form without a
//! lowering. The guards come first and the slot writes last, so an exit re-executes the
//! instruction from the unchanged state.

use abi::{FUNC_SLOT, GcHeader, Kind, Op, Value};
use compiler::opflags::SUPER_JS;
use compiler::{CellSource, CodeFlags, FunctionInputs};
use objects::dict::{self, Dict};
use objects::instance::Instance;
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::tuple::{self, Tuple};
use objects::{BuiltinType, Gc, Rt, Slot, Type, TypeFlags, format, instance, set};
use vm::code::AttrCache;
use vm::function::frame_function;
use vm::generator::GenState;
use vm::jit_api::AnchorKind;
use vm::js_runtime::JsLeaf;
use vm::module::{self, Module};

use super::{
    Abort, AboveResult, ConcatPart, FreshKind, Insn, Mode, Pending, RecResult, Recorder, Scratch,
    SliceSource, calls, generic,
};
use crate::helpers::{self, ir_ok};
use crate::ir::ops::{
    DictProbeKind, DictProbeLayout, FPM_TRUNC, TableProbeLayout, TableProbeMatch, XLOAD_READONLY, XLOAD_VALUE,
    conv_mode,
};
use crate::ir::{Field, IrBuf, IrOp, IrRef, IrType, Operand, RangeBound};

/// The `aux_version` flag of a class-receiver `LOAD_METHOD_FUNC` plan (the interpreter's
/// `ON_CLASS`): `index` holds the class's version, the low bits the call's form.
const METHOD_ON_CLASS: u32 = 1 << 31;
/// The low bits of a [`METHOD_ON_CLASS`] plan whose cached value is a builtin
/// `classmethod_descriptor`, called with the class first (the interpreter's
/// `CLASS_DESCRIPTOR`).
const CLASS_DESCRIPTOR: u32 = 3;
/// The `used` count of an instance's `hdr.aux` word, in place (bits 8..16).
const USED_MASK: u32 = 0xff00;
/// Bit position of `used` in `hdr.aux`.
const USED_SHIFT: u32 = 8;
/// `XLOAD` width code of an 8-byte word.
pub(super) const XLOAD_WORD: u16 = 3;
/// Byte offset of the frame header's function word from `BASE` (slots are 8-byte `Value`s).
const FUNC_OFFSET: i64 = FUNC_SLOT as i64 * 8;

// ── shared building blocks (also used by `calls` and `iter`) ────────────────────────────

/// The runtime of the thread being recorded.
pub(super) const fn runtime<'a>(rec: &Recorder) -> &'a Rt {
    // SAFETY: `before` stored the running handler's state, whose thread is the recording's
    // and outlives the recording; the recorder only reads the runtime while the interpreter
    // is stopped between two instructions.
    unsafe { Rt::from_thread_ref(rec.st().th) }
}

/// A `u32` constant.
pub(super) fn k32(rec: &mut Recorder, bits: u32) -> RecResult<IrRef> {
    ir_ok(rec.ir().k32(IrType::U32, bits))
}

/// An `i64` constant.
pub(super) fn ki64(rec: &mut Recorder, value: i64) -> RecResult<IrRef> {
    ir_ok(rec.ir().ki64(value))
}

/// Notes the initial `hdr.aux` of an instance allocation without emitting a store.
pub(super) fn note_instance_shape(rec: &mut Recorder, class: Gc<Type>, class_ref: IrRef) {
    let capacity = instance::capacity(runtime(rec), class);
    let aux = instance::aux_word(
        u32::from(capacity),
        0,
        instance::trailing_fields(class.layout()) as u32,
    );
    rec.ir().note_allocation_shape(class_ref, aux);
}

/// A raw address constant.
pub(super) fn kptr(rec: &mut Recorder, address: usize) -> RecResult<IrRef> {
    ir_ok(rec.ir().kptr(address as u64))
}

/// The `Value` bits of `value` as a `val` constant (not rooted: only for values the trace
/// roots otherwise or that are not heap objects).
pub(super) fn kval(rec: &mut Recorder, value: Value) -> RecResult<IrRef> {
    ir_ok(rec.ir().kval(value.to_bits()))
}

/// The address of item `index` (`i64`) of the item array at `items` (`ptr`): the `AREF` that
/// `ALOAD`/`ASTORE` take as their operand.
pub(super) fn aref(rec: &mut Recorder, items: IrRef, index: IrRef) -> RecResult<IrRef> {
    rec.emit(IrOp::AREF, IrType::PTR, items.0, index.0)
}

/// Guards that the type of the heap object `object` has version `version` (`FLOAD hdr.type`,
/// `FLOAD type.version == K32`): versions are unique per type and change with every change
/// of the type or its bases. It stays a guard with trace dependencies (`crate::deps`): a
/// `hdr.type == K` compare costs more instructions than the version compare (a 64-bit
/// address to materialise against a small immediate).
pub(super) fn guard_type_version(rec: &mut Recorder, object: IrRef, version: u32) -> RecResult<()> {
    // Loading the exact str type via the immutable template need not force a NEWSTR
    // into existence. The type's mutable version is still guarded.
    let object = super::join::contents(rec, object);
    let ty = rec.emit(IrOp::FLOAD, IrType::PTR, object.0, Field::HdrType as u16)?;
    let loaded = rec.emit(IrOp::FLOAD, IrType::U32, ty.0, Field::TypeVersion as u16)?;
    let expected = k32(rec, version)?;
    rec.guard(IrOp::EQ, loaded, expected)
}

/// Guards that the heap object `object` has exactly the type `ty`: its `hdr.type` word is
/// that type's address.
pub(super) fn guard_type_is(rec: &mut Recorder, object: IrRef, ty: Gc<Type>) -> RecResult<()> {
    // Loading the exact str type via the immutable template need not force a NEWSTR
    // into existence.
    let object = super::join::contents(rec, object);
    // `__class__` assignment rejects objects whose type is immutable (except `module`
    // subclasses), so a rooted constant `KOBJ` of such a type keeps its `hdr.type` forever.
    if object.is_const() && rec.ir().op(object) == IrOp::KOBJ {
        let addr = rec.ir().payload(object) as usize;
        let rt = runtime(rec);
        // SAFETY: `KOBJ` constants are live rooted heap objects.
        let header = unsafe { &*core::ptr::with_exposed_provenance::<abi::GcHeader>(addr) };
        if header.ty() == ty.header_ptr().as_ptr().cast()
            && ty.has_flags(TypeFlags::IMMUTABLE)
            && !objects::mro::is_subtype(ty, rt.ty(BuiltinType::Module))
        {
            return Ok(());
        }
    }
    let loaded = rec.emit(IrOp::FLOAD, IrType::PTR, object.0, Field::HdrType as u16)?;
    let expected = kptr(rec, ty.header_ptr().as_ptr() as usize)?;
    rec.guard(IrOp::EQ, loaded, expected)
}

/// Guard a recorded shape: identity belongs to each receiver, but the mutable version
/// belongs to the class. Multiple instances in the trace share the latter guard (or
/// its invalidation dependency). NEWOBJ's class identity forwards from the allocation.
pub(super) fn guard_shape(rec: &mut Recorder, object: IrRef, observed: Value, version: u32) -> RecResult<()> {
    let rt = runtime(rec);
    let class = rt.type_of(observed);
    let class_value = class.value(rt);
    let class_ref = rec.kobj(class_value)?;
    guard_type_is(rec, object, class)?;
    crate::deps::guard_version(rec, class_value, class_ref, Field::TypeVersion, version, class.version.get())
}

/// The value of slot `slot` for a use that stores it into `Value` memory or passes it as a
/// `val`: its ref of any type ([`Recorder::get_val`]), except a wide int (`i64`), which is
/// narrowed to an immediate `int` (guarded) when it was one at recording, else boxed
/// ([`box_wide`]).
pub(super) fn value_ref(rec: &mut Recorder, slot: usize) -> RecResult<IrRef> {
    let r = rec.get_val(slot)?;
    if rec.ir().ty(r).base() != IrType::I64 {
        return Ok(r);
    }
    if rec.value(slot).is_int() {
        return narrow(rec, r);
    }
    box_wide(rec, r)
}

/// The typed ref of slot `slot` when its value is a heap object, `None` for an unboxed kind.
pub(super) fn heap_ref(rec: &mut Recorder, slot: usize) -> RecResult<Option<IrRef>> {
    let r = rec.get(slot)?;
    Ok(rec.ir().ty(r).is_heap().then_some(r))
}

/// Dict storage with the base slot, for a receiver whose type is guardable.
pub(super) fn dict_slot(rt: &Rt, value: Value, slot: Slot) -> Option<Gc<Dict>> {
    Gc::<Dict>::exact(value)
        .or_else(|| dict::base_slot(rt, value, slot).filter(|dict| dict.ty().version.get() != 0))
}

/// Guards a dict subclass's slot by its version; the exact dict tag already proves it.
pub(super) fn guard_dict(rec: &mut Recorder, slot: usize, dict: Gc<Dict>) -> RecResult<IrRef> {
    let receiver = rec.get(slot)?;
    if rec.value(slot).kind() != Kind::Dict {
        guard_type_version(rec, receiver, dict.ty().version.get())?;
    }
    Ok(receiver)
}

/// The address of the value word the dict in `slot` (the dict `map`) holds for the entry
/// `shared` locates (`js_runtime::shared_slot`): a receiver sharing the descriptors of its
/// layout, an object literal with accessors or an object given them by
/// `Object.defineProperty`.
///
/// Such a receiver has neither a shape id nor a keys version to guard. Its mode byte
/// (value words and shared descriptors, nothing else) and its owner word, the accessor form
/// of its template, identify it instead: together they fix its keys, their entry numbers,
/// which of them are accessors and that each has one value word, none of them a lazy
/// import. Any change of those (a descriptor write, a deletion, a new key) gives the object
/// a table of its own, which clears the inline bit this guards; defining another accessor
/// replaces the owner. A literal's layout keeps every receiver's words inline. Receivers of
/// a layout `Object.defineProperty` led to keep them inline or in a buffer (the first
/// literal of a site, a wide one), which the mode byte's buffer bit tells: the guard admits
/// both and the load selects the base, so one site's objects share the trace.
pub(super) fn shared_layout_slot(
    rec: &mut Recorder,
    slot: usize,
    map: Gc<Dict>,
    shared: vm::js_runtime::SharedSlot,
) -> RecResult<IrRef> {
    let receiver = guard_dict(rec, slot, map)?;
    let mode = rec.emit(IrOp::FLOAD, IrType::U8, receiver.0, Field::DictMode as u16)?;
    let buffered_mode = if shared.inline {
        let expected = ir_ok(rec.ir().k32(IrType::U8, u32::from(dict::SHARED_ACCESSOR_MODE)))?;
        rec.guard(IrOp::EQ, mode, expected)?;
        None
    } else {
        let mode = rec.emit(IrOp::CONV, IrType::I64, mode.0, conv_mode(IrType::U8, IrType::I64))?;
        let buffer_bit = ki64(rec, i64::from(dict::MODE_BUFFERED_VALUES))?;
        let buffered_mode = ki64(rec, i64::from(dict::SHARED_ACCESSOR_MODE | dict::MODE_BUFFERED_VALUES))?;
        let either = rec.emit(IrOp::BOR, IrType::I64, mode.0, buffer_bit.0)?;
        rec.guard(IrOp::EQ, either, buffered_mode)?;
        Some((mode, buffered_mode))
    };
    let loaded = rec.emit(IrOp::FLOAD, IrType::VAL, receiver.0, Field::DictLiteralOwner as u16)?;
    let template = rec.kobj(shared.owner)?;
    let template = rec.boxed(template)?;
    rec.guard(IrOp::EQ, loaded, template)?;
    let mut values = rec.emit(IrOp::FREF, IrType::PTR, receiver.0, Field::DictInlineValues as u16)?;
    if let Some((mode, buffered_mode)) = buffered_mode {
        // Read whichever storage the receiver has: an inline one's first word is a value,
        // not a buffer, and is selected away.
        let buffer = rec.emit(IrOp::FLOAD, IrType::PTR, receiver.0, Field::DictExternalValues as u16)?;
        let buffered = rec.emit(IrOp::CMPEQ, IrType::BOOL, mode.0, buffered_mode.0)?;
        let bases = rec.emit(IrOp::CARG, IrType::NIL, buffer.0, values.0)?;
        values = rec.emit(IrOp::SELECT, IrType::PTR, buffered.0, bases.0)?;
    }
    let index = ki64(rec, i64::from(shared.index))?;
    aref(rec, values, index)
}

/// The getter an accessor's value word at `at` holds (`js_runtime::SharedWord`): the word
/// itself, or with `pair` the first item of the `(getter, setter)` tuple it is, whose kind
/// and length are guarded and whose items never change. The caller guards the function.
pub(super) fn accessor_word_getter(rec: &mut Recorder, at: IrRef, pair: bool) -> RecResult<IrRef> {
    if !pair {
        return rec.emit(IrOp::ALOAD, IrType::VAL, at.0, 0);
    }
    let pair = rec.emit(IrOp::ALOAD, IrType::TUPLE.guarded(), at.0, 0)?;
    let len = rec.emit(IrOp::FLOAD, IrType::I64, pair.0, Field::TupleLen as u16)?;
    let two = ki64(rec, 2)?;
    rec.guard(IrOp::EQ, len, two)?;
    let items = rec.emit(IrOp::FREF, IrType::PTR, pair.0, Field::TupleItem0 as u16)?;
    let first = ki64(rec, 0)?;
    let at = aref(rec, items, first)?;
    rec.emit(IrOp::ALOAD, IrType::VAL, at.0, 0)
}

/// The current frame's actual function: its inlined SSA ref, or the loop frame's function
/// word as a `func` (`XLOAD [BASE - 16]`).
pub(super) fn frame_function_ref(rec: &mut Recorder) -> RecResult<IrRef> {
    if let Some(function) = rec.inlined_function() {
        return Ok(function);
    }
    let offset = ki64(rec, FUNC_OFFSET)?;
    let at = rec.emit(IrOp::ADD, IrType::PTR, IrRef::BASE.0, offset.0)?;
    rec.emit(IrOp::XLOAD, IrType::FUNC, at.0, XLOAD_VALUE | XLOAD_WORD)
}

/// The function the current frame runs (the interpreter wrote every frame's header).
pub(super) const fn frame_function_value(rec: &Recorder) -> Value {
    // SAFETY: the recorded frame is live and its header holds its function.
    unsafe { vm::frame::header(rec.st().base, FUNC_SLOT) }
}

// ── globals ─────────────────────────────────────────────────────────────────────────────

/// `LOAD_GLOBAL`: the `LOAD_GLOBAL_CACHED` plan as the identity of the frame function's
/// globals (and builtins) dict, its keys-version guard and a load through the cached value
/// slot; anything else through `CALLG`.
pub(super) fn load_global(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let code = rec.code();
    let Some(site) = code.global_sites().get(insn.d as usize).copied() else {
        return generic::callg(rec, insn);
    };
    if insn.form != Op::LOAD_GLOBAL_CACHED {
        return uncached_global(rec, insn, site.name);
    }
    // SAFETY: every running frame's header holds an exact function.
    let function = unsafe { frame_function(frame_function_value(rec)) };
    let (globals, builtins) = (function.globals(), function.builtins());
    // A recorded version is a real one only when nonzero and not the uncacheable mark: the
    // field reads 0 after any key change and `u32::MAX` while uncacheable.
    let matches = |namespace: Value, version: u32| {
        version != 0
            && version != u32::MAX
            && Gc::<Dict>::exact(namespace).is_some_and(|dict| dict.keys_version.get() == version)
    };
    let hit = matches(globals, site.globals_version)
        && (site.builtins_version == 0 || matches(builtins, site.builtins_version))
        && !site.slot.is_null();
    if !hit {
        return generic::callg(rec, insn);
    }
    // The name lives in builtins when its version was recorded, else in globals.
    let in_globals = site.builtins_version == 0;
    let holder = Gc::<Dict>::exact(if in_globals { globals } else { builtins })
        .ok_or(Abort("global namespace"))?;
    let detached = if holder.has_embedded_table() || dict::inline_key_owner(holder).is_some() {
        None
    } else {
        let Some(word) = dict::detached_value_word(holder, site.slot) else {
            // The cached pointer is in storage no field of the holder leads to (a projected
            // dict's string values).
            return uncached_global(rec, insn, site.name);
        };
        Some(word)
    };
    let func = frame_function_ref(rec)?;
    // The holder's entry is read where it is: a key appended to an embedded table later (a
    // lazily resolved global) does not move it. A name found in the builtins also relies on
    // its absence from the globals, which an appended key can end.
    let slot = Some(site.slot);
    if in_globals {
        guard_namespace(rec, func, Field::FuncGlobals, globals, site.globals_version, slot)?;
    } else {
        guard_namespace(rec, func, Field::FuncGlobals, globals, site.globals_version, None)?;
        guard_namespace(rec, func, Field::FuncBuiltins, builtins, site.builtins_version, slot)?;
    }
    let value = match detached {
        Some(word) => detached_global_value(rec, holder, word)?,
        None => slot_value(rec, holder, site.slot)?,
    };
    rec.set(insn.a, value);
    Ok(())
}

/// The value of the global whose entry is item `word` of the detached table of the
/// namespace `dict` ([`dict::detached_value_word`]): `FLOAD dict.table`, the table pointer
/// read where the load is (a rebuild or a growth replaces the buffer), then `AREF` and
/// `ALOAD`. The caller checked the dict's keys version ([`guard_namespace`]), which a
/// clear, a rebuild and a growth reset, so the table is there with the entry in place.
fn detached_global_value(rec: &mut Recorder, dict: Gc<Dict>, word: usize) -> RecResult<IrRef> {
    let dict_ref = rec.kobj(dict.value(runtime(rec)))?;
    let table = rec.emit(IrOp::FLOAD, IrType::PTR, dict_ref.0, Field::DictTable as u16)?;
    let index = ki64(rec, i64::try_from(word).map_err(|_| Abort("entry index"))?)?;
    let at = aref(rec, table, index)?;
    rec.emit(IrOp::ALOAD, IrType::VAL, at.0, 0)
}

/// The value at `slot`, an entry value of `dict`'s current storage, loaded through the dict
/// (`FREF dict.inline_values` or the live buffer pointer, followed by `AREF` and `ALOAD`).
/// The caller guarded the dict's keys version, which pins the storage.
pub(super) fn slot_value(rec: &mut Recorder, dict: Gc<Dict>, slot: *const Value) -> RecResult<IrRef> {
    // SAFETY: the version-guarded receiver is live and unchanged during inspection.
    let (base, field, entries) = if let Some(values) = unsafe { dict::inline_values(dict) } {
        let ptr = values.as_ptr();
        let (op, field) = compact_values_field(ptr.addr() != dict.as_ptr().addr() + Dict::INLINE_VALUES_OFFSET);
        (op, field, ptr)
    } else {
        if !dict.has_embedded_table() {
            return Err(Abort("external dict storage"));
        }
        // SAFETY: only an embedded table has an entries field at this offset.
        let ptr = unsafe {
            dict.as_ptr().cast::<u8>().add(Dict::ENTRIES_OFFSET).cast::<*const Value>().read()
        };
        (IrOp::FLOAD, Field::DictEntries, ptr)
    };
    let words = (slot as usize)
        .checked_sub(entries as usize)
        .filter(|bytes| bytes.is_multiple_of(size_of::<Value>()))
        .and_then(|bytes| i64::try_from(bytes / size_of::<Value>()).ok())
        .ok_or(Abort("entry outside its dict"))?;
    let dict_ref = rec.kobj(dict.value(runtime(rec)))?;
    let storage = rec.emit(base, IrType::PTR, dict_ref.0, field as u16)?;
    let index = ki64(rec, words)?;
    let at = aref(rec, storage, index)?;
    rec.emit(IrOp::ALOAD, IrType::VAL, at.0, 0)
}

/// `LOAD_GLOBAL` at a site that is not (or no longer) cached: the `global_lookup` helper on
/// the frame function's globals and builtins (the interpreter's uncached lookup) and an
/// `UNBOUND` guard (a missing name raises, a lazy import resolves: the interpreter does
/// both); a value the interpreter would not find this way at recording through `CALLG`.
fn uncached_global(rec: &mut Recorder, insn: &Insn, name: Value) -> RecResult<()> {
    // SAFETY: every running frame's header holds an exact function.
    let function = unsafe { frame_function(frame_function_value(rec)) };
    let found = helpers::global_lookup_now(function.globals(), function.builtins(), name);
    if found.is_unbound() {
        return generic::callg(rec, insn);
    }
    let func = frame_function_ref(rec)?;
    let globals = rec.emit(IrOp::FLOAD, IrType::VAL, func.0, Field::FuncGlobals as u16)?;
    let builtins = rec.emit(IrOp::FLOAD, IrType::VAL, func.0, Field::FuncBuiltins as u16)?;
    let name = rec.kobj(name)?;
    let value = helpers::call(rec, helpers::GLOBAL_LOOKUP, &[globals, builtins, name])?;
    let unbound = kval(rec, Value::UNBOUND)?;
    rec.guard(IrOp::NE, value, unbound)?;
    rec.set(insn.a, value);
    Ok(())
}

/// Guards that the function `func`'s namespace `field` is the dict `dict` and that its keys
/// version is `version`. A constant `func` (an inlined frame's, its identity guarded) needs
/// no namespace guard: `__globals__` and `__builtins__` are fixed when a function is made.
/// With the value `slot` of an entry it holds, the load relies on that entry only, not on
/// the absence of any key ([`guard_entry_layout`]).
fn guard_namespace(
    rec: &mut Recorder,
    func: IrRef,
    field: Field,
    dict: Value,
    version: u32,
    slot: Option<*const Value>,
) -> RecResult<()> {
    if !func.is_const() {
        let loaded = rec.emit(IrOp::FLOAD, IrType::VAL, func.0, field as u16)?;
        let bits = kval(rec, dict)?;
        rec.guard(IrOp::EQ, loaded, bits)?;
    }
    let expected = rec.kobj(dict)?;
    match slot {
        Some(slot) => guard_entry_layout(rec, expected, Gc::<Dict>::downcast(dict), version, slot),
        None => guard_keys_version(rec, expected, Gc::<Dict>::downcast(dict), version),
    }
}

/// A dict entry a trace loads, checked in place ([`guard_entries_in_place`]): the constant
/// dict and the entry of its table.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct EntryPlace {
    dict: IrRef,
    entry: dict::TableEntry,
}

/// [`guard_keys_version`] for a trace that loads only the entry of `mapping` whose value is
/// at `slot`, valid at `version`. The trace depends on the dict's layout, which a key
/// appended without moving the other entries keeps (`crate::deps::depend_layout`), and a
/// loop root that calls checks the entry in place again ([`guard_entries_in_place`]), not
/// the version an append changes. Storage other than an embedded table is checked again by
/// its version (an append to it is no plain append: `objects::JitDepChange`). When the
/// trace may not depend on the dict (past a call, or an unstable dict), it guards the
/// version.
pub(super) fn guard_entry_layout(
    rec: &mut Recorder,
    dict: IrRef,
    mapping: Option<Gc<Dict>>,
    version: u32,
    slot: *const Value,
) -> RecResult<()> {
    if let Some(mapping) = mapping
        && version != 0
        && version != u32::MAX
        && mapping.keys_version.get() == version
        && crate::deps::depend_layout(rec, mapping.value(runtime(rec)))?
    {
        match dict::table_entry_at(mapping, slot) {
            Some(entry) => rec.note_layout_slot(EntryPlace { dict, entry }),
            None => rec.note_dependency(dict, Field::DictKeysVersion, version),
        }
        return Ok(());
    }
    guard_keys_version(rec, dict, mapping, version)
}

/// Guards that the entries `places` are still where they were: per dict, its keys are not
/// uncacheable (a lazy-import object stored over an entry, which a load must resolve), it
/// keeps an embedded table of the same entry layout, initialized past the last of them; and
/// each entry holds its key. Keys are unique and a removal writes a hole over its key, so
/// the key word still holding the key means the entry is the one loaded, wherever the
/// table's buffer is now (a growth that keeps every index moves it).
pub(crate) fn guard_entries_in_place(rec: &mut Recorder, places: &[EntryPlace]) -> RecResult<()> {
    let mut checked = vec![false; places.len()];
    for (at, first) in places.iter().enumerate() {
        if checked[at] {
            continue;
        }
        let same = |place: &EntryPlace| place.dict == first.dict && place.entry.general == first.entry.general;
        let dict = first.dict;
        let version = rec.emit(IrOp::FLOAD, IrType::U32, dict.0, Field::DictKeysVersion as u16)?;
        let uncacheable = k32(rec, u32::MAX)?;
        rec.guard(IrOp::NE, version, uncacheable)?;
        let mode = rec.emit(IrOp::FLOAD, IrType::U8, dict.0, Field::DictMode as u16)?;
        let mask = ir_ok(rec.ir().k32(
            IrType::U8,
            u32::from(dict::MODE_GENERAL | dict::MODE_INLINE | dict::MODE_DETACHED),
        ))?;
        let layout = rec.emit(IrOp::BAND, IrType::U8, mode.0, mask.0)?;
        let general = u32::from(if first.entry.general { dict::MODE_GENERAL } else { 0 });
        let expected = ir_ok(rec.ir().k32(IrType::U8, general))?;
        rec.guard(IrOp::EQ, layout, expected)?;
        let last = places.iter().filter(|place| same(place)).map(|place| place.entry.index).max();
        let len = rec.emit(IrOp::FLOAD, IrType::I64, dict.0, Field::DictEntriesLen as u16)?;
        let last = ki64(rec, i64::try_from(last.unwrap_or(0)).map_err(|_| Abort("entry index"))?)?;
        rec.guard(IrOp::ULT, last, len)?;
        let storage = rec.emit(IrOp::FLOAD, IrType::PTR, dict.0, Field::DictEntries as u16)?;
        for (index, place) in places.iter().enumerate().skip(at) {
            if checked[index] || !same(place) {
                continue;
            }
            checked[index] = true;
            let word = ki64(rec, i64::try_from(place.entry.key_word).map_err(|_| Abort("entry index"))?)?;
            let address = aref(rec, storage, word)?;
            let key = rec.emit(IrOp::ALOAD, IrType::VAL, address.0, 0)?;
            // The key is a constant of the trace (rooted), compared by its boxed bits with
            // the `val` word loaded.
            rec.kobj(place.entry.key)?;
            let expected = kval(rec, place.entry.key)?;
            rec.guard(IrOp::EQ, key, expected)?;
        }
    }
    Ok(())
}

/// Guards that the dict constant `dict` (the dict `mapping`) has keys version `version`:
/// nothing when the trace may depend on the dict's keys (`crate::deps`: a key change
/// invalidates it), else `FLOAD dict.keys_version == K32`.
pub(super) fn guard_keys_version(
    rec: &mut Recorder,
    dict: IrRef,
    mapping: Option<Gc<Dict>>,
    version: u32,
) -> RecResult<()> {
    if let Some(mapping) = mapping
        && version != 0
        && version != u32::MAX
        && mapping.keys_version.get() == version
        && crate::deps::depend(rec, mapping.value(runtime(rec)))?
    {
        rec.note_dependency(dict, Field::DictKeysVersion, version);
        return Ok(());
    }
    let loaded = rec.emit(
        IrOp::FLOAD,
        IrType::U32,
        dict.0,
        Field::DictKeysVersion as u16,
    )?;
    let expected = k32(rec, version)?;
    rec.guard(IrOp::EQ, loaded, expected)
}

// ── attributes ──────────────────────────────────────────────────────────────────────────

/// A load plan of an attribute site (or polymorphic entry) that holds for the receiver at
/// record time, its type version already matched.
#[derive(Clone, Copy)]
enum Load {
    /// Inline value `index` of an `Instance`.
    Inline(u32),
    /// A class attribute of the receiver's type (no shadow check).
    Constant(Value),
    /// The class attribute is unshadowed while the receiver still has inline storage.
    UnshadowedInline(Value),
    /// The class attribute is unshadowed while the receiver still has inline storage and
    /// shared-key slot `index` is unset (`used <= index` or `slot(index) == UNBOUND`).
    UnshadowedInlineSlot {
        /// The attribute.
        value: Value,
        /// The shared-key inline slot index that must be unset.
        index: u32,
    },
    /// A class attribute of the receiver's type behind the `NoDict` shadow check: the
    /// instance (with `capacity` inline values) has trailing field `field` (its `__dict__`)
    /// unbound.
    Unshadowed {
        /// The attribute.
        value: Value,
        /// The instance's inline-value capacity (fixes the field's offset).
        capacity: u32,
        /// The `__dict__` field index.
        field: u32,
    },
    /// Trailing field `field` (a `__slots__` member) of an `Instance` with `capacity` inline
    /// values; unbound raises, so it is guarded bound.
    Field {
        /// The instance's inline-value capacity (fixes the field's offset).
        capacity: u32,
        /// The field index.
        field: u32,
    },
    /// A bound member of a native family's trailing layout.
    NativeField(u32),
    /// An attribute in the receiver's ordinary dictionary, by name.
    Namespace(Value),
    /// A class attribute whose name is absent from the native receiver's dictionary.
    NativeUnshadowed {
        /// The name the instance namespace must not shadow.
        name: Value,
        /// The guarded class attribute.
        value: Value,
    },
    /// A class attribute read from the class itself, guarded by its version.
    ClassConstant {
        /// The class's own version.
        class_version: u32,
        /// The attribute.
        value: Value,
    },
    /// A builtin `classmethod_descriptor` of the class receiver, guarded by the class's
    /// version: a method load calls it with the class first (`bytes.fromhex(…)`).
    ClassMethod {
        /// The class's own version.
        class_version: u32,
        /// The descriptor.
        value: Value,
    },
    /// Entry `index` of a module's namespace at keys version `keys`.
    Module {
        /// The module object.
        module: Value,
        /// Its namespace.
        namespace: Gc<Dict>,
        /// The entry index.
        index: u32,
        /// The namespace's keys version.
        keys: u32,
    },
}

/// The plan fields of a site or a polymorphic entry.
#[derive(Clone, Copy)]
struct PlanWords {
    /// The plan's form byte.
    form: u8,
    /// The receiver's type version.
    version: u32,
    /// `AttrCache::index`.
    index: u32,
    /// `AttrCache::aux_version`.
    aux: u32,
    /// `AttrCache::cached`.
    cached: Value,
}

impl PlanWords {
    /// The monomorphic plan of `site` under form `form`.
    const fn of_site(site: &AttrCache, form: Op) -> Self {
        Self {
            form: form as u8,
            version: site.type_version,
            index: site.index,
            aux: site.aux_version,
            cached: site.cached,
        }
    }
}

/// The plan words of the attribute site of `insn` for `object`: the site's own plan, or for
/// a `_POLY` form the entry whose type version is the receiver's.
fn plan_words(rec: &Recorder, insn: &Insn, object: Value) -> Option<PlanWords> {
    let code = rec.code();
    let site = *code.attr_sites().get(insn.c)?;
    if !matches!(
        insn.form,
        Op::LOAD_ATTR_POLY | Op::LOAD_METHOD_POLY | Op::STORE_ATTR_POLY
    ) {
        return Some(PlanWords::of_site(&site, insn.form));
    }
    if site.poly.is_null() {
        return None;
    }
    let version = runtime(rec).type_of(object).version.get();
    // SAFETY: a non-null `poly` is the site's live entry table, released only with the code,
    // which the recording roots.
    let poly = unsafe { &*site.poly };
    let entry = poly
        .entries
        .iter()
        .take(poly.len as usize)
        .find(|entry| entry.type_version == version)?;
    let form = if insn.form == Op::LOAD_METHOD_POLY {
        Op::LOAD_METHOD_FUNC as u8
    } else {
        entry.form
    };
    Some(PlanWords {
        form,
        version: entry.type_version,
        index: entry.index,
        aux: entry.aux_version,
        cached: entry.cached,
    })
}

/// The load plan for `object` when the plan words hold for it now.
fn load_plan(rt: &Rt, object: Value, plan: PlanWords) -> Option<Load> {
    if plan.version == 0 || rt.type_of(object).version.get() != plan.version {
        return None;
    }
    if plan.form == Op::LOAD_ATTR_SLOT as u8 {
        if plan.aux != INSTANCE_FIELDS {
            return (!instance::field(rt, object, plan.index).is_unbound())
                .then_some(Load::NativeField(plan.index));
        }
        let capacity = instance_fields(rt, object, plan.index)?;
        // SAFETY: an `Instance` whose layout has the field.
        let bound = !unsafe { instance::field_unchecked(object, plan.index) }.is_unbound();
        return bound.then_some(Load::Field {
            capacity,
            field: plan.index,
        });
    }
    if plan.form == Op::LOAD_ATTR_DICT as u8 {
        // SAFETY: the version matched one recorded for an inline-values plan: an Instance.
        unsafe { instance::inline_value_unchecked(object, plan.index) }?;
        Some(Load::Inline(plan.index))
    } else if plan.form == Op::LOAD_METHOD_FUNC as u8 && plan.aux & METHOD_ON_CLASS != 0 {
        let class = Gc::<Type>::downcast(object)?;
        if class.version.get() != plan.index {
            return None;
        }
        // A `staticmethod`/`classmethod` plan: only `wrapper_plan` lowers it.
        match plan.aux & !METHOD_ON_CLASS {
            0 => Some(Load::ClassConstant {
                class_version: plan.index,
                value: plan.cached,
            }),
            CLASS_DESCRIPTOR => Some(Load::ClassMethod {
                class_version: plan.index,
                value: plan.cached,
            }),
            _ => None,
        }
    } else if plan.form == Op::LOAD_ATTR_CLASS as u8 || plan.form == Op::LOAD_METHOD_FUNC as u8 {
        if plan.form == Op::LOAD_METHOD_FUNC as u8 || plan.aux == 0 {
            // A `staticmethod`/`classmethod` staged as `LOAD_METHOD_FUNC` (the wrapper cached)
            // is not called with the receiver: only `wrapper_plan` lowers it.
            let wrapped = rt.is_exact(plan.cached, BuiltinType::StaticMethod)
                || rt.is_exact(plan.cached, BuiltinType::ClassMethod);
            if plan.form == Op::LOAD_METHOD_FUNC as u8 && wrapped {
                return None;
            }
            match objects::attrs::ShadowCheck::decode(plan.index) {
                objects::attrs::ShadowCheck::None => Some(Load::Constant(plan.cached)),
                objects::attrs::ShadowCheck::NoDict { field } => {
                    // Inline storage cannot coexist with a materialised or replaced dict. The
                    // type-version guard also excludes a newly added inline key shadowing this name.
                    if Gc::<Instance>::downcast(object).is_some_and(|instance| instance.limit() != 0) {
                        return Some(Load::UnshadowedInline(plan.cached));
                    }
                    // The general `NoDict` shadow check reads the instance's `__dict__` field.
                    let shadow = no_dict(rt, object, field)?;
                    Some(Load::Unshadowed {
                        value: plan.cached,
                        capacity: shadow,
                        field,
                    })
                }
                objects::attrs::ShadowCheck::NoDictAndUnset { index, .. } => {
                    if Gc::<Instance>::downcast(object).is_some_and(|instance| {
                        instance.limit() != 0 && instance::inline_value(object, index).is_none()
                    }) {
                        return Some(Load::UnshadowedInlineSlot {
                            value: plan.cached,
                            index,
                        });
                    }
                    None
                }
            }
        } else {
            let class = Gc::<Type>::downcast(object)?;
            (class.version.get() == plan.aux).then_some(Load::ClassConstant {
                class_version: plan.aux,
                value: plan.cached,
            })
        }
    } else if plan.form == Op::LOAD_ATTR_MODULE as u8 || plan.form == Op::LOAD_METHOD_MODULE as u8 {
        let namespace = module::namespace(Gc::<Module>::downcast(object)?);
        let real = plan.aux != 0 && plan.aux != u32::MAX;
        (real && namespace.keys_version.get() == plan.aux).then_some(Load::Module {
            module: object,
            namespace,
            index: plan.index,
            keys: plan.aux,
        })
    } else {
        None
    }
}

/// The inline value `index` of the instance `receiver` (`object`), its type version `version`
/// guarded as an attribute load's plan guards it.
pub(super) fn inline_load(
    rec: &mut Recorder,
    object: IrRef,
    receiver: Value,
    version: u32,
    index: u32,
) -> RecResult<IrRef> {
    emit_load(rec, object, receiver, version, Load::Inline(index))
}

/// The attribute `name` of `receiver` (`object`) found in its instance dict, its type version
/// `version` guarded as an attribute load's plan guards it.
pub(super) fn namespace_load(
    rec: &mut Recorder,
    object: IrRef,
    receiver: Value,
    version: u32,
    name: Value,
) -> RecResult<IrRef> {
    emit_load(rec, object, receiver, version, Load::Namespace(name))
}

/// Emits the guards and the load of `plan` on the receiver `object` (a heap ref, `receiver` at
/// record time) whose type version is `version`; the loaded value's ref.
fn emit_load(
    rec: &mut Recorder,
    object: IrRef,
    receiver: Value,
    version: u32,
    plan: Load,
) -> RecResult<IrRef> {
    guard_shape(rec, object, receiver, version)?;
    match plan {
        Load::Inline(index) => {
            let instance = Gc::<Instance>::downcast(receiver).ok_or(Abort("not an instance"))?;
            let slot = inline_slot(rec, object, instance, index)?;
            bound_load(rec, slot, objects::instance::inline_value(receiver, index))
        }
        Load::Constant(value) => rec.constant(value),
        Load::NativeField(field) => {
            if let Some(at) = family_field_ref(rec, object, receiver, field)? {
                let result = rec.emit(IrOp::XLOAD, IrType::VAL, at.0, XLOAD_VALUE | XLOAD_WORD)?;
                let unbound = kval(rec, Value::UNBOUND)?;
                rec.guard(IrOp::NE, result, unbound)?;
                return Ok(result);
            }
            let field = ki64(rec, i64::from(field))?;
            let result = helpers::call(rec, helpers::ATTR_FIELD, &[object, field])?;
            let unbound = kval(rec, Value::UNBOUND)?;
            rec.guard(IrOp::NE, result, unbound)?;
            Ok(result)
        }
        Load::Namespace(name) => {
            if let Some((_, (at, _, value))) = namespace_probe(rec, object, receiver, name, false)?
                && !runtime(rec).is_lazy_import(value)
            {
                let ty = super::value_type(value);
                if ty.is_heap() || ty == IrType::INT || ty == IrType::FLT {
                    let result = rec.emit(IrOp::ALOAD, ty.guarded(), at.0, 0)?;
                    if ty == IrType::OBJ { guard_not_lazy(rec, result)?; }
                    return Ok(result);
                }
                if value.is_undefined() || super::is_kpri(ty) {
                    let result = rec.emit(IrOp::ALOAD, IrType::VAL, at.0, 0)?;
                    let expected = kval(rec, value)?;
                    rec.guard(IrOp::EQ, result, expected)?;
                    return rec.constant(value);
                }
            }
            let result = namespace_lookup(rec, object, name)?;
            let missing = kval(rec, Value::MISSING)?;
            let unbound = kval(rec, Value::UNBOUND)?;
            rec.guard(IrOp::NE, result, missing)?;
            rec.guard(IrOp::NE, result, unbound)?;
            Ok(result)
        }
        Load::NativeUnshadowed { name, value } => {
            if unshadowed_inline(rec, object, receiver, name)? {
                return rec.constant(value);
            }
            let result = namespace_lookup(rec, object, name)?;
            let missing = kval(rec, Value::MISSING)?;
            rec.guard(IrOp::EQ, result, missing)?;
            rec.constant(value)
        }
        Load::Field { capacity, field } => {
            let at = field_ref(rec, object, capacity, field)?;
            let observed = objects::instance::field(runtime(rec), receiver, field);
            bound_load(rec, at, Some(observed))
        }
        Load::UnshadowedInline(value) => {
            let instance = Gc::<Instance>::downcast(receiver).ok_or(Abort("not an instance"))?;
            let aux = rec.emit(IrOp::FLOAD, IrType::U32, object.0, Field::HdrAux as u16)?;
            if instance.used() != 0 {
                // A nonempty initialized prefix also rules out a materialized dict.
                guard_inline(rec, aux, instance, 0)?;
            } else {
                let mask = k32(rec, LIMIT_MASK)?;
                let limit = rec.emit(IrOp::BAND, IrType::U32, aux.0, mask.0)?;
                let zero = k32(rec, 0)?;
                rec.guard(IrOp::NE, limit, zero)?;
            }
            rec.constant(value)
        }
        Load::UnshadowedInlineSlot { value, index } => {
            guard_inline_slot_unset(rec, object, receiver, index)?;
            rec.constant(value)
        }
        Load::Unshadowed {
            value,
            capacity,
            field,
        } => {
            if field == u32::from(instance::INLINE_DICT_FIELD) {
                let aux = rec.emit(IrOp::FLOAD, IrType::U32, object.0, Field::HdrAux as u16)?;
                let mask = k32(rec, LIMIT_MASK)?;
                let limit = rec.emit(IrOp::BAND, IrType::U32, aux.0, mask.0)?;
                let zero = k32(rec, 0)?;
                rec.guard(IrOp::EQ, limit, zero)?;
                let at = rec.emit(IrOp::IREF, IrType::PTR, object.0, 0)?;
                let dict = rec.emit(IrOp::ILOAD, IrType::VAL, at.0, 0)?;
                let unbound = kval(rec, Value::UNBOUND)?;
                rec.guard(IrOp::EQ, dict, unbound)?;
            } else {
                let at = field_ref(rec, object, capacity, field)?;
                let dict = rec.emit(IrOp::ILOAD, IrType::VAL, at.0, 0)?;
                let unbound = kval(rec, Value::UNBOUND)?;
                rec.guard(IrOp::EQ, dict, unbound)?;
            }
            rec.constant(value)
        }
        Load::ClassConstant {
            class_version,
            value,
        }
        | Load::ClassMethod {
            class_version,
            value,
        } => {
            let loaded = rec.emit(IrOp::FLOAD, IrType::U32, object.0, Field::TypeVersion as u16)?;
            let expected = k32(rec, class_version)?;
            rec.guard(IrOp::EQ, loaded, expected)?;
            rec.constant(value)
        }
        Load::Module {
            module,
            namespace,
            index,
            keys,
        } => {
            let expected = rec.kobj(module)?;
            rec.guard(IrOp::EQ, object, expected)?;
            let dict = rec.kobj(namespace.value(runtime(rec)))?;
            if namespace.has_embedded_table() {
                // SAFETY: a module plan is made at the namespace's current keys version
                // (`keys`), so `index` is a live entry of its current storage.
                let slot = unsafe { dict::value_slot(namespace, index) };
                guard_entry_layout(rec, dict, Some(namespace), keys, slot)?;
            } else {
                guard_keys_version(rec, dict, Some(namespace), keys)?;
            }
            versioned_slot(rec, namespace, dict, index)
        }
    }
}

/// The live dictionary and entry for an instance field. Its class fixes the dict-field
/// offset, not the table: probe the dictionary loaded from *this* instance. The full
/// table-mode guard in `first_probe` excludes JS descriptors and table-layout changes.
fn namespace_probe(
    rec: &mut Recorder, receiver: IrRef, object: Value, name: Value, store: bool,
) -> RecResult<Option<(IrRef, (IrRef, IrRef, Value))>> {
    let rt = runtime(rec);
    let layout = rt.type_of(object).layout();
    if !layout.has_dict() { return Ok(None); }
    let field = u32::from(layout.dict_field);
    let Some(capacity) = instance_fields(rt, object, field) else { return Ok(None) };
    let Some(map) = Gc::<Dict>::exact(instance::field(rt, object, field)) else { return Ok(None) };
    if !map.has_embedded_table() || dict::metadata(map).is_some() { return Ok(None); }
    let dict_field = field_ref(rec, receiver, capacity, field)?;
    let live = rec.emit(IrOp::ILOAD, IrType::DICT.guarded(), dict_field.0, 0)?;
    Ok(first_probe(rec, map, live, name, None, store)?.map(|entry| (live, entry)))
}

/// The address of trailing field `field` of `object` (`receiver` at record time) when it is a
/// builtin-family object (a `dict`, `int`, `str`, `list`, `tuple`, `bytes`, `set` … subclass
/// instance): [`instance::fields_at`]'s formula evaluated on the object, its pinned word
/// guarded (the guarded type version fixes the family and field count). `None`, with nothing
/// emitted, for other receivers.
fn family_field_ref(rec: &mut Recorder, object: IrRef, receiver: Value, field: u32) -> RecResult<Option<IrRef>> {
    let fields = instance::trailing_fields(runtime(rec).type_of(receiver).layout()) as u32;
    let Some(at) = instance::fields_at(receiver).filter(|_| field < fields) else {
        return Ok(None);
    };
    let base = rec.emit(IrOp::FREF, IrType::PTR, object.0, Field::HdrType as u16)?;
    let word = |rec: &mut Recorder, offset: usize| -> RecResult<IrRef> {
        if offset == GcHeader::AUX_OFFSET {
            return rec.emit(IrOp::FLOAD, IrType::U32, object.0, Field::HdrAux as u16);
        }
        let at = js_probe_address(rec, base, offset as i64)?;
        rec.emit(IrOp::XLOAD, IrType::U32, at.0, 2)
    };
    if let Some(pin) = at.pin {
        if pin.wide {
            let at = js_probe_address(rec, base, pin.offset as i64)?;
            let bits = rec.emit(IrOp::XLOAD, IrType::I64, at.0, XLOAD_WORD)?;
            let expected = ki64(rec, (pin.value & pin.mask).cast_signed())?;
            let bits = if pin.mask == u64::MAX {
                bits
            } else {
                let mask = ki64(rec, pin.mask.cast_signed())?;
                rec.emit(IrOp::BAND, IrType::I64, bits.0, mask.0)?
            };
            rec.guard(IrOp::EQ, bits, expected)?;
        } else {
            let mut bits = word(rec, pin.offset)?;
            if pin.mask != u64::from(u32::MAX) {
                let mask = k32(rec, pin.mask as u32)?;
                bits = rec.emit(IrOp::BAND, IrType::U32, bits.0, mask.0)?;
            }
            let expected = k32(rec, pin.value as u32)?;
            rec.guard(IrOp::EQ, bits, expected)?;
        }
    }
    let tail = (at.extra + 8 * field as usize) as i64;
    let Some(count) = at.count else {
        return js_probe_address(rec, base, at.offset(0) as i64 + 8 * i64::from(field)).map(Some);
    };
    // The length word is immutable for the object's lifetime.
    let count = if count.wide {
        let at = js_probe_address(rec, base, count.offset as i64)?;
        rec.emit(IrOp::XLOAD, IrType::I64, at.0, XLOAD_WORD | XLOAD_READONLY)?
    } else {
        let narrow = word(rec, count.offset)?;
        rec.emit(IrOp::CONV, IrType::I64, narrow.0, conv_mode(IrType::U32, IrType::I64))?
    };
    let mut offset = count;
    if at.shift != 0 {
        let shift = ki64(rec, i64::from(at.shift))?;
        offset = rec.emit(IrOp::BSHL, IrType::I64, offset.0, shift.0)?;
    }
    // Word-sized steps from a word-aligned base need no rounding.
    let aligned = at.base % 8 == 0 && at.shift >= 3;
    let bias = ki64(rec, at.base as i64 + if aligned { 0 } else { 7 })?;
    offset = rec.emit(IrOp::ADD, IrType::I64, offset.0, bias.0)?;
    if !aligned {
        let round = ki64(rec, -8)?;
        offset = rec.emit(IrOp::BAND, IrType::I64, offset.0, round.0)?;
    }
    if tail != 0 {
        let tail = ki64(rec, tail)?;
        offset = rec.emit(IrOp::ADD, IrType::I64, offset.0, tail.0)?;
    }
    rec.emit(IrOp::ADD, IrType::PTR, base.0, offset.0).map(Some)
}

/// The instance-namespace shadow check of a class attribute `name` of a receiver whose type
/// has a `__dict__` field, in IR: the field read in place (an `Instance`'s after its inline
/// capacity, a builtin-family object's where [`family_field_ref`] locates it) and guarded unset, or
/// an exact dict there probed for `name`'s absence. False, with any emitted load harmless,
/// when only `attr_lookup` can tell.
pub(super) fn unshadowed_inline(rec: &mut Recorder, object: IrRef, receiver: Value, name: Value) -> RecResult<bool> {
    let rt = runtime(rec);
    let layout = rt.type_of(receiver).layout();
    if !layout.has_dict() || layout.dict_field == instance::INLINE_DICT_FIELD {
        return Ok(false);
    }
    let field = u32::from(layout.dict_field);
    let observed = instance::field(rt, receiver, field);
    let loaded = if let Some(capacity) = instance_fields(rt, receiver, field) {
        let at = field_ref(rec, object, capacity, field)?;
        rec.emit(IrOp::ILOAD, IrType::VAL, at.0, 0)?
    } else if let Some(at) = family_field_ref(rec, object, receiver, field)? {
        rec.emit(IrOp::XLOAD, IrType::VAL, at.0, XLOAD_VALUE | XLOAD_WORD)?
    } else {
        return Ok(false);
    };
    if observed.is_unbound() {
        let unbound = kval(rec, Value::UNBOUND)?;
        rec.guard(IrOp::EQ, loaded, unbound)?;
        return Ok(true);
    }
    guard_dict_lacks(rec, loaded, observed, name)
}

/// Guards that `loaded`, a `Value` the recording saw as `observed`, is an exact dict without
/// descriptor metadata (no accessor and no `[[Prototype]]` override) that lacks `name`: the
/// own-property check of a receiver whose own properties live in such a table. False, with
/// nothing guarded, when `observed` is not one.
pub(super) fn guard_dict_lacks(rec: &mut Recorder, loaded: IrRef, observed: Value, name: Value) -> RecResult<bool> {
    let Some(map) = Gc::<Dict>::exact(observed).filter(|&map| dict::metadata(map).is_none()) else {
        return Ok(false);
    };
    let live = rec.emit(IrOp::UNBOX, IrType::DICT.guarded(), loaded.0, 0)?;
    guard_plain_js_dict(rec, live)?;
    Ok(dict_probe(rec, map, live, name, None, 0, DictProbeKind::Absent)?.is_some())
}

fn namespace_lookup(rec: &mut Recorder, object: IrRef, name: Value) -> RecResult<IrRef> {
    let name = rec.kobj(name)?;
    helpers::call(rec, helpers::ATTR_LOOKUP, &[object, name])
}

/// The load of a bound attribute at `at`. A tag or singleton guard also rejects `UNBOUND`:
/// later method calls, numerical uses and nullish tests can reuse the typed result.
///
/// # Errors
/// As [`Recorder::emit`].
fn bound_load(rec: &mut Recorder, at: IrRef, observed: Option<Value>) -> RecResult<IrRef> {
    if let Some(value) = observed {
        let t = super::value_type(value);
        if t.is_heap() || t == IrType::INT || t == IrType::FLT {
            return rec.emit(IrOp::ILOAD, t.guarded(), at.0, 0);
        }
        if value.is_undefined() || super::is_kpri(t) {
            let loaded = rec.emit(IrOp::ILOAD, IrType::VAL, at.0, 0)?;
            let expected = kval(rec, value)?;
            rec.guard(IrOp::EQ, loaded, expected)?;
            return rec.constant(value);
        }
    }
    let loaded = rec.emit(IrOp::ILOAD, IrType::VAL, at.0, 0)?;
    let unbound = kval(rec, Value::UNBOUND)?;
    rec.guard(IrOp::NE, loaded, unbound)?;
    Ok(loaded)
}

/// The `hdr.aux` capacity byte of an instance: its inline values.
const CAPACITY_MASK: u32 = 0xff;

/// `AttrCache::aux_version` of a field plan for an `Instance`-family receiver.
const INSTANCE_FIELDS: u32 = 1;

/// The inline capacity of `object` when it is an `Instance` whose type's layout has trailing
/// field `field`.
pub(super) fn instance_fields(rt: &Rt, object: Value, field: u32) -> Option<u32> {
    Gc::<Instance>::downcast(object)?;
    if field >= instance::trailing_fields(rt.type_of(object).layout()) as u32 {
        return None;
    }
    // SAFETY: an `Instance`'s header word `aux` holds its capacity in bits 0..8.
    let aux = unsafe {
        object
            .as_ptr::<u32>()
            .add((Field::HdrAux.offset() / 4) as usize)
            .read()
    };
    Some(aux & CAPACITY_MASK)
}

/// The inline capacity of `object` when it is an `Instance` whose type's layout has trailing
/// field `field` and that field is unbound now (the `NoDict` shadow check holds, read
/// without a call as `method_hit_leaf` reads it); `None` otherwise.
fn no_dict(rt: &Rt, object: Value, field: u32) -> Option<u32> {
    if field == u32::from(instance::INLINE_DICT_FIELD) {
        let instance = Gc::<Instance>::downcast(object)?;
        if !instance::has_inline_dict(instance.ty().layout()) {
            return None;
        }
        return instance::field(rt, object, field).is_unbound().then_some(0);
    }
    let capacity = instance_fields(rt, object, field)?;
    // SAFETY: an `Instance` whose type's layout has the field.
    unsafe { instance::field_unchecked(object, field) }
        .is_unbound()
        .then_some(capacity)
}

/// The address of trailing field `field` of the instance `object` (a heap ref) whose inline
/// capacity was `capacity` at recording: the capacity guarded (it fixes where the fields
/// start, `16 + 8 * capacity`), then `IREF obj, capacity + field`.
pub(super) fn field_ref(rec: &mut Recorder, object: IrRef, capacity: u32, field: u32) -> RecResult<IrRef> {
    // An `Instance`'s inline capacity (bits 0..8 of `hdr.aux`) is fixed for its lifetime, so
    // a rooted `KOBJ` constant never needs a runtime capacity check.
    if !(object.is_const() && rec.ir().op(object) == IrOp::KOBJ) {
        let aux = rec.emit(IrOp::FLOAD, IrType::U32, object.0, Field::HdrAux as u16)?;
        let mask = k32(rec, CAPACITY_MASK)?;
        let loaded = rec.emit(IrOp::BAND, IrType::U32, aux.0, mask.0)?;
        let expected = k32(rec, capacity)?;
        rec.guard(IrOp::EQ, loaded, expected)?;
    }
    let word = u16::try_from(capacity + field).map_err(|_| Abort("field out of range"))?;
    rec.emit(IrOp::IREF, IrType::PTR, object.0, word)
}

/// The `obj` ref of slot `slot` when its value is a `Kind::Obj` object: its typed ref, or a
/// `val` (an attribute load's or helper's result) `UNBOX`ed with a guard. `None` for another
/// kind.
pub(super) fn object_ref(rec: &mut Recorder, slot: usize) -> RecResult<Option<IrRef>> {
    if !rec.value(slot).is_obj() {
        return Ok(None);
    }
    let r = rec.get(slot)?;
    match rec.ir().ty(r).base() {
        IrType::OBJ => Ok(Some(r)),
        IrType::VAL => rec.emit(IrOp::UNBOX, IrType::OBJ.guarded(), r.0, 0).map(Some),
        _ => Ok(None),
    }
}

/// The `obj` ref of a call's receiver: its slot's ([`object_ref`]) or, for a bound receiver,
/// the rooted constant.
pub(super) fn receiver_object(rec: &mut Recorder, (slot, receiver): (Option<usize>, Value)) -> RecResult<IrRef> {
    match slot {
        Some(slot) => object_ref(rec, slot)?.ok_or(Abort("receiver is not an object")),
        None => rec.kobj(receiver),
    }
}

/// Whether the collection leaf `leaf` on `receiver` runs on the receiver itself: an exact
/// `Map`/`Set` object whose table exists in its table field ([`js_table`]), or for
/// `IteratorNext` an exact Map/Set iterator.
pub(super) fn js_table_fits(rec: &Recorder, leaf: JsLeaf, receiver: Value) -> bool {
    if !receiver.is_obj() {
        return false;
    }
    if leaf == JsLeaf::IteratorNext {
        return JsLeaf::iterator_class(runtime(rec), receiver).is_some();
    }
    (leaf.table_classes(runtime(rec), receiver).is_some() || leaf.absent_table(runtime(rec), receiver).is_some())
        && instance_fields(runtime(rec), receiver, JsLeaf::TABLE_FIELD).is_some()
}

/// The result (a constant) of the collection leaf `leaf` on the `Map`/`Set` `receiver` (in slot
/// `slot`, or bound) when it has no table yet ([`JsLeaf::absent_table`]): guards the receiver's exact
/// class, its inline capacity and the unbound table field, which the first insertion fills.
pub(super) fn js_absent_table(
    rec: &mut Recorder,
    leaf: JsLeaf,
    (slot, receiver): (Option<usize>, Value),
) -> RecResult<Option<Value>> {
    let field = JsLeaf::TABLE_FIELD;
    let Some((class, result)) = leaf.absent_table(runtime(rec), receiver) else {
        return Ok(None);
    };
    let capacity = instance_fields(runtime(rec), receiver, field).ok_or(Abort("no collection table field"))?;
    let object = receiver_object(rec, (slot, receiver))?;
    guard_type_is(rec, object, class)?;
    let at = field_ref(rec, object, capacity, field)?;
    let table = rec.emit(IrOp::ILOAD, IrType::VAL, at.0, 0)?;
    let unbound = kval(rec, Value::UNBOUND)?;
    rec.guard(IrOp::EQ, table, unbound)?;
    Ok(Some(result))
}

/// The table (an `obj` ref) of the `Map`/`Set` (or versioned subclass instance) `receiver` (in slot `slot`, or bound) for
/// the collection leaf `leaf`, which [`js_table_fits`] accepted, so the leaf's helper works on
/// the table directly: guards the receiver's exact class, its inline capacity (where its
/// fields start) and the class of the table its table field holds.
pub(super) fn js_table(
    rec: &mut Recorder,
    leaf: JsLeaf,
    (slot, receiver): (Option<usize>, Value),
) -> RecResult<IrRef> {
    let field = JsLeaf::TABLE_FIELD;
    let (class, table_class) =
        leaf.table_classes(runtime(rec), receiver).ok_or(Abort("not an exact Map/Set with a table"))?;
    let capacity = instance_fields(runtime(rec), receiver, field).ok_or(Abort("no collection table field"))?;
    let object = receiver_object(rec, (slot, receiver))?;
    guard_type_is(rec, object, class)?;
    let at = field_ref(rec, object, capacity, field)?;
    let table = rec.emit(IrOp::ILOAD, IrType::VAL, at.0, 0)?;
    let table = rec.emit(IrOp::UNBOX, IrType::OBJ.guarded(), table.0, 0)?;
    guard_type_is(rec, table, table_class)?;
    Ok(table)
}

/// The address of inline value `index` of the instance `object`, after guarding that the
/// instance's `used` count covers it.
fn inline_slot(
    rec: &mut Recorder,
    object: IrRef,
    instance: Gc<Instance>,
    index: u32,
) -> RecResult<IrRef> {
    let aux = rec.emit(IrOp::FLOAD, IrType::U32, object.0, Field::HdrAux as u16)?;
    guard_inline(rec, aux, instance, index)?;
    let lit = u16::try_from(index).map_err(|_| Abort("inline index out of range"))?;
    rec.emit(IrOp::IREF, IrType::PTR, object.0, lit)
}

/// Proves the slot is initialized; a full instance shares one guard across all its slots.
fn guard_inline(rec: &mut Recorder, aux: IrRef, instance: Gc<Instance>, index: u32) -> RecResult<()> {
    if instance.used() == instance.limit() && instance.used() != 0 {
        let full = k32(rec, instance.header().aux())?;
        return rec.guard(IrOp::EQ, aux, full);
    }
    let mask = k32(rec, USED_MASK)?;
    let used = rec.emit(IrOp::BAND, IrType::U32, aux.0, mask.0)?;
    let needed = k32(rec, (index + 1) << USED_SHIFT)?;
    rec.guard(IrOp::UGE, used, needed)
}

/// Guards that `object` (`receiver` at record time) is an active inline `Instance`
/// (`limit != 0`, so no materialised dict exists) whose inline slot `index` is unset
/// (`index >= used`, or `index < used` with `slot(index) == UNBOUND`).
fn guard_inline_slot_unset(
    rec: &mut Recorder,
    object: IrRef,
    receiver: Value,
    index: u32,
) -> RecResult<()> {
    let instance = Gc::<Instance>::downcast(receiver).ok_or(Abort("not an instance"))?;
    let aux = rec.emit(IrOp::FLOAD, IrType::U32, object.0, Field::HdrAux as u16)?;
    if (index as usize) < instance.used() {
        // `used >= index + 1 >= 1` also rules out a materialised dict (`used == 0`).
        guard_inline(rec, aux, instance, index)?;
        let lit = u16::try_from(index).map_err(|_| Abort("inline index out of range"))?;
        let slot = rec.emit(IrOp::IREF, IrType::PTR, object.0, lit)?;
        let value = rec.emit(IrOp::ILOAD, IrType::VAL, slot.0, 0)?;
        let unbound = kval(rec, Value::UNBOUND)?;
        rec.guard(IrOp::EQ, value, unbound)
    } else {
        let limit_mask = k32(rec, LIMIT_MASK)?;
        let limit = rec.emit(IrOp::BAND, IrType::U32, aux.0, limit_mask.0)?;
        let zero = k32(rec, 0)?;
        rec.guard(IrOp::NE, limit, zero)?;
        let used_mask = k32(rec, USED_MASK)?;
        let used = rec.emit(IrOp::BAND, IrType::U32, aux.0, used_mask.0)?;
        let bound = k32(rec, index << USED_SHIFT)?;
        rec.guard(IrOp::ULE, used, bound)
    }
}

/// An existing symbol pair on a JS class instance. Guard the actual key in the instance,
/// not just the type: unrelated symbols may occupy this position on different instances.
pub(super) fn js_symbol(rec: &mut Recorder, insn: &Insn) -> RecResult<bool> {
    let object = rec.value(insn.b);
    let Some((version, index)) = vm::js_runtime::inline_symbol_slot(runtime(rec), object, rec.value(insn.c)) else {
        return if insn.op == Op::JS_SET_ELEM {
            Ok(js_symbol_add(rec, insn)? || js_symbol_store(rec, insn)?)
        } else {
            js_symbol_miss(rec, insn)
        };
    };
    let Some(receiver) = heap_ref(rec, insn.b)? else { return Ok(false) };
    guard_shape(rec, receiver, object, version)?;
    let instance = Gc::<Instance>::downcast(object).expect("an inline symbol pair belongs to an instance");
    let slot = inline_slot(rec, receiver, instance, index + 1)?;
    // Anonymous symbol pair indices fit in IREF's slot immediate.
    let at = rec.emit(IrOp::IREF, IrType::PTR, receiver.0, index as u16)?;
    let key = rec.emit(IrOp::ILOAD, IrType::VAL, at.0, 0)?;
    let Some(expected) = heap_ref(rec, insn.c)? else { return Ok(false) };
    let expected = rec.boxed(expected)?;
    rec.guard(IrOp::EQ, key, expected)?;
    if insn.op == Op::JS_GET_ELEM {
        let value = rec.emit(IrOp::ILOAD, IrType::VAL, slot.0, 0)?;
        rec.set(insn.a, value);
    } else {
        let value = value_ref(rec, insn.a)?;
        rec.emit(IrOp::ISTORE, IrType::NIL, slot.0, value.0)?;
        rec.emit(IrOp::OBAR, IrType::NIL, receiver.0, 0)?;
    }
    Ok(true)
}

/// A new symbol pair on a JS class instance (`this[kType] = t` in a constructor), as
/// `vm::js_runtime::inline_symbol_add` proves it: the class version pins the symbol mask
/// and the descriptor-free MRO, the exact header word pins the receiver's inline count and
/// capacity, and each existing pair's key slot must hold another symbol.
fn js_symbol_add(rec: &mut Recorder, insn: &Insn) -> RecResult<bool> {
    let object = rec.value(insn.b);
    let key = rec.value(insn.c);
    let Some((version, used, index)) = vm::js_runtime::inline_symbol_add(runtime(rec), object, key) else {
        return Ok(false);
    };
    // Only a gap-free append: the slots before `index` are all initialized.
    if used != index || runtime(rec).is_lazy_import(rec.value(insn.a)) {
        return Ok(false);
    }
    let Some(receiver) = heap_ref(rec, insn.b)? else { return Ok(false) };
    let operand = value_ref(rec, insn.c)?;
    let value = value_ref(rec, insn.a)?;
    let (observed_aux, expected) = guard_symbol_absent(rec, receiver, operand, (object, key), version)?;
    let lit = u16::try_from(index).map_err(|_| Abort("inline index out of range"))?;
    let key_slot = rec.emit(IrOp::IREF, IrType::PTR, receiver.0, lit)?;
    let value_slot = rec.emit(IrOp::IREF, IrType::PTR, receiver.0, lit + 1)?;
    // The pair first, then the count that makes the collector trace it.
    rec.emit(IrOp::ISTORE, IrType::NIL, key_slot.0, expected.0)?;
    rec.emit(IrOp::ISTORE, IrType::NIL, value_slot.0, value.0)?;
    let next = k32(rec, instance::aux_with_used(observed_aux, index + 2))?;
    let field = rec.emit(IrOp::FREF, IrType::PTR, receiver.0, Field::HdrAux as u16)?;
    rec.emit(IrOp::FSTORE, IrType::NIL, field.0, next.0)?;
    rec.emit(IrOp::OBAR, IrType::NIL, receiver.0, 0)?;
    Ok(true)
}

/// The proof that the JS class instance `receiver` (seen as `object`) holds no own pair of
/// the ordinary symbol `key` (in `operand`), under the class version `version` the caller's
/// `vm::js_runtime` plan returned: the symbol's identity, the class guard, the exact header
/// word (inline count, limit and capacity: a new pair or a dict changes it) and each present
/// pair's key slot holding another symbol. The observed header word and the boxed symbol.
fn guard_symbol_absent(
    rec: &mut Recorder, receiver: IrRef, operand: IrRef, (object, key): (Value, Value), version: u32,
) -> RecResult<(u32, IrRef)> {
    let instance = Gc::<Instance>::downcast(object).expect("an inline symbol pair belongs to an instance");
    // The plan holds for this ordinary symbol only, not for a string or `@@iterator`.
    let constant = super::calls::guard_identity(rec, operand, key)?;
    guard_shape(rec, receiver, object, version)?;
    let observed_aux = instance.header().aux();
    let aux = rec.emit(IrOp::FLOAD, IrType::U32, receiver.0, Field::HdrAux as u16)?;
    let exact = k32(rec, observed_aux)?;
    rec.guard(IrOp::EQ, aux, exact)?;
    let expected = rec.boxed(constant)?;
    for position in objects::attrs::inline_symbol_positions(object) {
        let at = rec.emit(IrOp::IREF, IrType::PTR, receiver.0, position as u16)?;
        let other = rec.emit(IrOp::ILOAD, IrType::VAL, at.0, 0)?;
        rec.guard(IrOp::NE, other, expected)?;
    }
    Ok((observed_aux, expected))
}

/// `R[B][sym] = R[A]` on a JS class instance where neither an inline overwrite nor a
/// gap-free inline append applies (its properties live in its dict, or a new pair does not
/// fit inline): the class and its version, which pin `vm::js_runtime::instance_symbol_store_plan`
/// (no descriptor on the class side decides the store), the symbol's identity, then
/// `js_symbol_store`, which writes the receiver's own storage and declines (`MISSING`, guarded)
/// a receiver whose dict carries descriptor metadata.
fn js_symbol_store(rec: &mut Recorder, insn: &Insn) -> RecResult<bool> {
    let object = rec.value(insn.b);
    let key = rec.value(insn.c);
    let Some(version) = vm::js_runtime::instance_symbol_store_plan(runtime(rec), object, key) else {
        return Ok(false);
    };
    if runtime(rec).is_lazy_import(rec.value(insn.a)) {
        return Ok(false);
    }
    let Some(receiver) = heap_ref(rec, insn.b)? else { return Ok(false) };
    let operand = value_ref(rec, insn.c)?;
    let value = value_ref(rec, insn.a)?;
    guard_shape(rec, receiver, object, version)?;
    let constant = super::calls::guard_identity(rec, operand, key)?;
    let symbol = rec.boxed(constant)?;
    let done = helpers::call(rec, helpers::members::JS_SYMBOL_STORE, &[receiver, symbol, value])?;
    rec.guard_accepted(done)?;
    Ok(true)
}

/// `R[A] = R[B][sym]` of an ordinary symbol a JS class instance lacks (`node[kCache]` before
/// the first store): `undefined`, as `vm::js_runtime::inline_symbol_miss` proves it, with the
/// receiver's own absence guarded ([`guard_symbol_absent`]) and `Object.prototype`'s pinned
/// by its keys version. A receiver whose inline storage was retired reads its dict instead
/// ([`js_symbol_dict`]).
fn js_symbol_miss(rec: &mut Recorder, insn: &Insn) -> RecResult<bool> {
    let object = rec.value(insn.b);
    let key = rec.value(insn.c);
    if let Some(version) = vm::js_runtime::inline_symbol_miss(runtime_mut(rec), object, key) {
        let Some(root) = absent_from_object_proto(rec, key) else { return Ok(false) };
        let Some(receiver) = heap_ref(rec, insn.b)? else { return Ok(false) };
        let operand = value_ref(rec, insn.c)?;
        guard_symbol_absent(rec, receiver, operand, (object, key), version)?;
        guard_object_proto(rec, root)?;
        let undefined = rec.kval(Value::UNDEFINED)?;
        rec.set(insn.a, undefined);
        return Ok(true);
    }
    js_symbol_dict(rec, insn)
}

/// `R[A] = R[B][sym]` of an ordinary symbol on a JS class instance whose properties live in
/// its materialized dict (a symbol stored past the inline limit retires inline storage), as
/// `vm::js_runtime::instance_symbol_dict` trains it: the class and its version, the live dict
/// read in place, then `js_dict_symbol` on it, which reads the entry or (for a miss proven on
/// the class side, `Object.prototype` pinned by its keys version) `undefined`, and declines
/// with `MISSING` otherwise (a receiver still inline, an accessor).
fn js_symbol_dict(rec: &mut Recorder, insn: &Insn) -> RecResult<bool> {
    let object = rec.value(insn.b);
    let key = rec.value(insn.c);
    let Some((version, found)) = vm::js_runtime::instance_symbol_dict(runtime_mut(rec), object, key) else {
        return Ok(false);
    };
    let root = if found {
        None
    } else {
        let Some(root) = absent_from_object_proto(rec, key) else { return Ok(false) };
        Some(root)
    };
    let operand = value_ref(rec, insn.c)?;
    let Some((live, _)) = native_slot(rec, insn.b, object)? else { return Ok(false) };
    let Some(receiver) = heap_ref(rec, insn.b)? else { return Ok(false) };
    guard_shape(rec, receiver, object, version)?;
    let constant = super::calls::guard_identity(rec, operand, key)?;
    let symbol = rec.boxed(constant)?;
    if let Some(root) = root {
        guard_object_proto(rec, root)?;
    }
    if found
        && let Some(map) = Gc::<Dict>::exact(objects::instance::field(
            runtime(rec), object, u32::from(runtime(rec).type_of(object).layout().dict_field),
        ))
        && let Some(value) = symbol_entry(rec, map, live, key)?
    {
        rec.set(insn.a, value);
        return Ok(true);
    }
    let miss = ki64(rec, i64::from(!found))?;
    let value = helpers::call(rec, helpers::members::JS_DICT_SYMBOL, &[live, symbol, miss])?;
    rec.guard_accepted(value)?;
    rec.set(insn.a, value);
    Ok(true)
}

/// The own data value of the constant symbol `key` (its identity guarded by the caller) in the
/// dict `live` (`map` now, which holds it), probed in the trace with the symbol's identity hash
/// ([`dict::symbol_probe_layout`]) under the guards that `live` is an exact dict without
/// descriptor metadata (which could make the entry an accessor). `None`, the guards possibly
/// emitted, when the table cannot be probed so (a compact literal layout, a collision).
pub(super) fn symbol_entry(rec: &mut Recorder, map: Gc<Dict>, live: IrRef, key: Value) -> RecResult<Option<IrRef>> {
    if dict::metadata(map).is_some() || map.shape.get() != 0 {
        return Ok(None);
    }
    let receiver = slice_typed(rec, live, IrType::DICT)?;
    guard_plain_js_dict(rec, receiver)?;
    match js_own_probe(rec, map, receiver, key, None, false)? {
        Some((at, _, observed)) => dict_entry_load(rec, at, observed).map(Some),
        None => Ok(None),
    }
}

/// `Object.prototype` with its keys version when it lacks `key` and that version can pin it.
fn absent_from_object_proto(rec: &Recorder, key: Value) -> Option<(Gc<Dict>, u32)> {
    // SAFETY: recorded frames always belong to this runtime's live VM.
    let root = vm::js_runtime::object_proto(unsafe { vm::VmThread::from_rt_ref(runtime(rec)) });
    let root = Gc::<Dict>::exact(root)?;
    let keys = objects::dict::keys_version(runtime_mut(rec), root);
    (keys != 0 && objects::dict::lookup_fast(runtime(rec), root, key) == Some(None)).then_some((root, keys))
}

/// Guards `Object.prototype`'s keys version ([`absent_from_object_proto`]).
fn guard_object_proto(rec: &mut Recorder, (root, keys): (Gc<Dict>, u32)) -> RecResult<()> {
    let base = rec.kobj(root.value(runtime(rec)))?;
    guard_keys_version(rec, base, Some(root), keys)
}

/// `R[A] = R[B].lastIndex` (`JS_GET_PROP`) or `R[B].lastIndex = R[A]` (`JS_SET_PROP`) of a
/// plain `RegExp` whose `lastIndex` still lives in its trailing field
/// (`vm::js_runtime::regexp_last_index_slot`): the exact class, the field's address and the
/// guard that it is bound (a property dict that took `lastIndex` over leaves it `UNBOUND`),
/// then the load, or the store and its barrier. `false` (nothing emitted) otherwise, and for a
/// receiver this trace allocated, whose trailing fields the sink pass replays.
pub(super) fn regexp_last_index(rec: &mut Recorder, insn: &Insn, name: Value) -> RecResult<bool> {
    let object = rec.value(insn.b);
    let rt = runtime(rec);
    let Some(field) = vm::js_runtime::regexp_last_index_slot(rt, object, name) else { return Ok(false) };
    let Some(capacity) = instance_fields(rt, object, field) else { return Ok(false) };
    let store = insn.op == Op::JS_SET_PROP;
    if store && rt.is_lazy_import(rec.value(insn.a)) {
        return Ok(false);
    }
    let Some(receiver) = heap_ref(rec, insn.b)? else { return Ok(false) };
    if !receiver.is_const() && rec.ir().op(receiver) == IrOp::NEWOBJ {
        return Ok(false);
    }
    guard_type_is(rec, receiver, rt.type_of(object))?;
    let at = field_ref(rec, receiver, capacity, field)?;
    let current = rec.emit(IrOp::ILOAD, IrType::VAL, at.0, 0)?;
    let unbound = rec.kval(Value::UNBOUND)?;
    rec.guard(IrOp::NE, current, unbound)?;
    if store {
        let value = value_ref(rec, insn.a)?;
        rec.emit(IrOp::ISTORE, IrType::NIL, at.0, value.0)?;
        rec.emit(IrOp::OBAR, IrType::NIL, receiver.0, 0)?;
    } else {
        rec.set(insn.a, current);
    }
    Ok(true)
}

/// Read the native receiver's actual property slot, never a training-time map
/// pointer. Guard the class before using its trailing field or generator layout.
fn native_slot(rec: &mut Recorder, slot: usize, object: Value) -> RecResult<Option<(IrRef, Value)>> {
    let Some(receiver) = heap_ref(rec, slot)? else { return Ok(None) };
    let class = runtime(rec).type_of(object);
    guard_type_is(rec, receiver, class)?;
    if vm::generator::AnyGen::downcast(object).is_some() {
        let offset = vm::generator::GenCore::JS_EXPANDO_OFFSET - abi::GcHeader::SIZE;
        let at = rec.emit(IrOp::IREF, IrType::PTR, receiver.0, (offset / 8) as u16)?;
        let live = rec.emit(IrOp::ILOAD, IrType::VAL, at.0, 0)?;
        return Ok(Some((live, Value::NONE)));
    }
    let field = u32::from(class.layout().dict_field);
    let live = if let Some(capacity) = instance_fields(runtime(rec), object, field) {
        let at = field_ref(rec, receiver, capacity, field)?;
        rec.emit(IrOp::ILOAD, IrType::VAL, at.0, 0)?
    } else if let Some(at) = family_field_ref(rec, receiver, object, field)? {
        // Other storage families put their variable tail after their content (a native
        // payload's size is its pinned operations table's).
        rec.emit(IrOp::XLOAD, IrType::VAL, at.0, XLOAD_VALUE | XLOAD_WORD)?
    } else {
        let index = ki64(rec, i64::from(field))?;
        helpers::call(rec, helpers::ATTR_FIELD, &[receiver, index])?
    };
    Ok(Some((live, Value::UNBOUND)))
}

/// Prove that a lookup can start at its usual prototype/Python namespace. In
/// particular a trace recorded on a Python generator can later see a JS
/// generator of the very same type; guard their shared slot in either case.
pub(super) fn guard_pristine_native(rec: &mut Recorder, slot: usize, object: Value) -> RecResult<bool> {
    let rt = runtime(rec);
    if !vm::js_runtime::native_expando_receiver(rt, object)
        && !vm::generator::AnyGen::downcast(object).is_some_and(|g| g.kind() != vm::generator::GenKind::Coroutine)
    {
        return Ok(true);
    }
    if vm::js_runtime::native_expando_storage(rt, object).is_some() { return Ok(false); }
    guard_no_native_properties(rec, slot, object)
}

/// Guards that the receiver in `slot`, observed as `object` without an own-property table,
/// still has its exact class and no table; `false` when the trace cannot read its slot.
pub(super) fn guard_no_native_properties(rec: &mut Recorder, slot: usize, object: Value) -> RecResult<bool> {
    let Some((live, empty)) = native_slot(rec, slot, object)? else { return Ok(false) };
    let empty = rec.kval(empty)?;
    rec.guard(IrOp::EQ, live, empty)?;
    Ok(true)
}

/// Existing ordinary data, with a unique keys version pinning the table, its
/// descriptor-free state and the entry's word offset. Computed symbols compare
/// the live table key, not a weak constant or a symbol description.
pub(super) fn native_own_entry(
    rec: &mut Recorder, insn: &Insn, key: Value, computed: bool,
) -> RecResult<bool> {
    let object = rec.value(insn.b);
    let rt = runtime(rec);
    let Some(map) = vm::js_runtime::native_expando_storage(rt, object) else { return Ok(false) };
    if !map.value(rt).is_dict() || !map.has_embedded_table() || map.shape.strings() != 0
        || dict::metadata(map).is_some() || !vm::js_runtime::native_expando_cacheable_key(rt, object, key)
        || vm::generator::AnyGen::downcast(object).is_some()
    {
        return Ok(false);
    }
    let symbol = vm::js_runtime::napi_api::is_symbol(rt, key);
    let (index, word, previous) = if symbol {
        // A general Python table could contain a colliding key whose equality
        // runs code. The plain-table certificate rules that out before scanning.
        if !computed || !dict::learn_plain_table(rt, map) { return Ok(false) }
        let mut cursor = 0;
        loop {
            let Some((candidate, value)) = dict::next_item(map, &mut cursor) else { return Ok(false) };
            if candidate == key {
                let Ok(index) = u32::try_from(cursor - 1) else { return Ok(false) };
                // Symbol entries have three words: cached hash, key, value.
                break (index, cursor * 3 - 1, value);
            }
        }
    } else {
        let Some(entry) = Gc::<Str>::exact(key).and_then(|name| dict::str_entry_slot(rt, map, name)) else {
            return Ok(false);
        };
        entry
    };
    let version = dict::keys_version(runtime_mut(rec), map);
    if version == 0 { return Ok(false); }
    let Some((live, _)) = native_slot(rec, insn.b, object)? else { return Ok(false) };
    let map_ref = rec.emit(IrOp::UNBOX, IrType::DICT.guarded(), live.0, 0)?;
    guard_keys_version(rec, map_ref, None, version)?;
    let entries = rec.emit(IrOp::FLOAD, IrType::PTR, map_ref.0, Field::DictEntries as u16)?;
    if computed {
        let operand = value_ref(rec, insn.c)?;
        if symbol {
            let offset = ki64(rec, word as i64 - 1)?;
            let at = aref(rec, entries, offset)?;
            let candidate = rec.emit(IrOp::ALOAD, IrType::VAL, at.0, 0)?;
            let actual = rec.boxed(operand)?;
            rec.guard(IrOp::EQ, candidate, actual)?;
        } else {
            calls::guard_identity(rec, operand, key)?;
        }
    }
    let offset = ki64(rec, word as i64)?;
    let at = aref(rec, entries, offset)?;
    if matches!(insn.op, Op::JS_SET_PROP | Op::JS_SET_ELEM) {
        if runtime(rec).is_lazy_import(rec.value(insn.a)) { return Ok(false) }
        let value = value_ref(rec, insn.a)?;
        let Some(value) = plain_store_value(rec, insn.a, value)? else { return Ok(false) };
        let entry = ki64(rec, i64::from(index))?;
        store_entry(rec, map_ref, (at, entry, previous), value)?;
    } else {
        let value = dict_entry_load(rec, at, previous)?;
        rec.set(insn.a, value);
    }
    Ok(true)
}

/// A named read of an own data entry of a native receiver whose storage neither a keys
/// version nor a plain-table certificate pins across receivers (an error's `message`, or
/// what its constructor stored): the class guard, then a leaf helper that checks the
/// trained entry index, the name and its data attributes on the live storage.
pub(super) fn native_own_data(rec: &mut Recorder, insn: &Insn, key: Value) -> RecResult<bool> {
    let object = rec.value(insn.b);
    if vm::generator::AnyGen::downcast(object).is_some() { return Ok(false) }
    let Some(bits) = vm::jit_api::js_cache::native_data_bits(runtime_mut(rec), object, key) else {
        return Ok(false);
    };
    let Some((live, _)) = native_slot(rec, insn.b, object)? else { return Ok(false) };
    let bits = ki64(rec, bits.cast_signed())?;
    let name = rec.kobj(key)?;
    let value = helpers::call(rec, helpers::members::JS_NATIVE_DATA, &[live, bits, name])?;
    let missing = rec.kval(Value::MISSING)?;
    rec.guard(IrOp::NE, value, missing)?;
    rec.set(insn.a, value);
    Ok(true)
}

/// `LOAD_ATTR`: the `_DICT`, `_CLASS` and `_MODULE` plans (and those entries of `_POLY`)
/// inline; the rest through `CALLG`.
pub(super) fn load_attr(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    if insn.form == Op::LOAD_ATTR_PROPERTY {
        return accessor(rec, insn, true);
    }
    let object = rec.value(insn.b);
    let plan = plan_words(rec, insn, object)
        .and_then(|words| load_plan(runtime(rec), object, words).map(|plan| (words.version, plan)))
        .or_else(|| probed_load(rec, insn, object, false));
    let Some((version, plan)) = plan else {
        return descriptor_attr(rec, insn, object);
    };
    let Some(receiver) = heap_ref(rec, insn.b)? else {
        return generic::callg(rec, insn);
    };
    let value = emit_load(rec, receiver, object, version, plan)?;
    rec.set(insn.a, value);
    Ok(())
}

/// Lowers `JS_GET_PROP` on ordinary Python-backed storage: a quickened JS getter as
/// an inlined frame, otherwise an inline value, slot, class value or instance dictionary.
/// `false` leaves the lookup to `CALLG`.
pub(super) fn js_load_attr(rec: &mut Recorder, insn: &Insn, object: Value) -> RecResult<bool> {
    if insn.form == Op::JS_GET_PROP_CACHED
        && let Some(site) = rec.code().attr_sites().get(insn.c)
        && let Some((descriptor, getter)) = vm::jit_api::js_cache::getter_hit(runtime(rec), site, object)
    {
        let field = objects::descr::PROPERTY_GETTER_FIELD as u32;
        let Some(capacity) = instance_fields(runtime(rec), descriptor, field) else { return Ok(false) };
        let Some(receiver) = heap_ref(rec, insn.b)? else { return Ok(false) };
        guard_type_version(rec, receiver, runtime(rec).type_of(object).version.get())?;
        let prop = rec.kobj(descriptor)?;
        let at = field_ref(rec, prop, capacity, field)?;
        let current = rec.emit(IrOp::ILOAD, IrType::VAL, at.0, 0)?;
        let function = getter.value(runtime(rec));
        let expected = kval(rec, function)?;
        rec.guard(IrOp::EQ, current, expected)?;
        rec.push_above_frame(function, &[receiver], AboveResult::Write(insn.a))?;
        return Ok(true);
    }
    let cached = rec
        .code()
        .attr_sites()
        .get(insn.c)
        .filter(|site| site.form == Op::LOAD_ATTR_DICT as u8 && site.type_version != 0)
        .and_then(|site| {
            let words = PlanWords::of_site(site, Op::LOAD_ATTR_DICT);
            load_plan(runtime(rec), object, words).map(|plan| (words.version, plan))
        });
    let Some((version, plan)) = cached.or_else(|| probed_load(rec, insn, object, false)) else {
        return Ok(false);
    };
    let Some(receiver) = heap_ref(rec, insn.b)? else {
        return Ok(false);
    };
    let value = emit_load(rec, receiver, object, version, plan)?;
    rec.set(insn.a, value);
    Ok(true)
}

/// Lowers a `JavaScript` method load (`JS_LOAD_METHOD`) of an object whose lookup is Python's
/// (`js_runtime::uses_python_methods`: a JS/TS class instance, an async generator, a
/// collection, a Python object) or of a class's own wrapper, through the Python
/// method/wrapper/attribute probe.
///
/// Matches `js_load_method_slow`'s Python tail + `CALL_METHOD` semantics:
/// - `staticmethod`/`classmethod` wrappers stage `(callable, NO_SELF | cls)`;
/// - class `METHOD_DESCRIPTOR`s (e.g. `Counter.prototype.step`, which has
///   `CodeFlags::METHOD`, a Python method, or a native method such as an async generator's
///   `next`) stage `(descriptor, receiver)` as the interpreter does
///   (`attrs::unbound_method`), with no bound method;
/// - shadowed instance attributes and plain class values are raw callables. The VM's
///   observed result fixes whether they bind the receiver, guarded after the instruction.
///
/// Returns `Ok(true)` if lowered, `Ok(false)` to fall back to `CALLG`.
pub(super) fn js_load_method(rec: &mut Recorder, insn: &Insn, object: Value) -> RecResult<bool> {
    if let Some(plan) = wrapper_plan(rec, insn) {
        wrapper_method(rec, insn, plan)?;
        return Ok(true);
    }
    let cached_method = rec
        .code()
        .attr_sites()
        .get(insn.c)
        .filter(|site| site.form == Op::LOAD_METHOD_FUNC as u8 && site.type_version != 0)
        .and_then(|site| {
            let words = PlanWords::of_site(site, Op::LOAD_METHOD_FUNC);
            load_plan(runtime(rec), object, words).map(|plan| (words.version, plan))
        });
    let (version, plan, binds_self) = if let Some((version, plan)) =
        cached_method.or_else(|| probed_load(rec, insn, object, true))
    {
        let binds_self = !matches!(plan, Load::Module { .. } | Load::Namespace(_) | Load::Inline(_));
        (version, plan, binds_self)
    } else if let Some((version, plan)) = probed_load(rec, insn, object, false) {
        (version, plan, false)
    } else {
        return Ok(false);
    };
    let Some(receiver) = heap_ref(rec, insn.b)? else {
        return Ok(false);
    };
    let callee = emit_load(rec, receiver, object, version, plan)?;
    if binds_self {
        rec.set(insn.a, callee);
        rec.set(insn.a + 2, receiver);
    } else {
        rec.scratch = Scratch {
            x: callee,
            y: receiver,
            mode: Mode::Identity,
        };
        rec.pending = Pending::Js;
    }
    Ok(true)
}

/// Lowers a `JavaScript` property store (`JS_SET_PROP`) of a non-container heap object through
/// the Python attribute store probe (`attribute::setattr`): inline value (overwrite or append),
/// slot field, or namespace dict replacement. Returns `Ok(true)` if lowered, `Ok(false)` to fall
/// back to `CALLG`.
pub(super) fn js_store_attr(rec: &mut Recorder, insn: &Insn, object: Value) -> RecResult<bool> {
    let code = rec.code();
    let Some(site) = code.attr_sites().get(insn.c).copied() else {
        return Ok(false);
    };
    let at = StoreAt::of(insn);
    if site.form == Op::STORE_ATTR_DICT as u8
        && site.type_version != 0
        && runtime(rec).type_of(object).version.get() == site.type_version
    {
        return store_inline(rec, at, site.type_version, site.index);
    }
    let rt = runtime_mut(rec);
    match objects::attrs::probe_store(rt, object, site.name) {
        Ok(plan) => store_planned(rec, at, plan, site.name),
        Err(_) => {
            rt.clear_exception();
            Ok(false)
        }
    }
}

/// `LOAD_ATTR` of an exact Python method or a builtin getset descriptor. Retain the
/// bound function and receiver separately so an inlined consumer needs no method object.
fn descriptor_attr(rec: &mut Recorder, insn: &Insn, object: Value) -> RecResult<()> {
    if vm::generator::AnyGen::downcast(object).is_some()
        && rec.frames.iter().any(|frame| frame.generator.is_some())
    {
        // A generator whose body the trace inlined runs in the interpreter's eyes, but its
        // object says suspended until an exit pushes its frame (ADR 0117): `gi_running`,
        // `gi_frame` and the like would read wrong in a callee of the body.
        return Err(Abort(
            "generator attribute inside an inlined generator body",
        ));
    }
    let code = rec.code();
    let Some(name) = code.attr_sites().get(insn.c).map(|site| site.name) else {
        return generic::callg(rec, insn);
    };
    let rt = runtime_mut(rec);
    let plan = match objects::attrs::probe_load(rt, object, name) {
        Ok(objects::attrs::LoadPlan::Method { type_version, function, shadow })
            if Gc::<vm::function::Function>::exact(function).is_some()
                && !rt.heap().alloc_observed() =>
        {
            let Some((version, plan)) = method_plan(rt, object, name, type_version, function, shadow) else {
                return generic::callg(rec, insn);
            };
            let Some(receiver) = heap_ref(rec, insn.b)? else {
                return generic::callg(rec, insn);
            };
            let function = emit_load(rec, receiver, object, version, plan)?;
            helpers::guard_unobserved_allocs(rec)?;
            let bound = rec.emit(IrOp::NEWMETHOD, IrType::OBJ.guarded(), function.0, receiver.0)?;
            rec.set(insn.a, bound);
            return Ok(());
        }
        Ok(objects::attrs::LoadPlan::Method { type_version, function, shadow })
            if native_method(rt, object, function) =>
        {
            // A native method of the receiver's type, bound as its descriptor's `__get__`
            // binds it (a `builtin_function_or_method`): the plan's guards fix the lookup,
            // which then runs no Python.
            let Some((version, plan)) = method_plan(rt, object, name, type_version, function, shadow) else {
                return generic::callg(rec, insn);
            };
            let Some(receiver) = heap_ref(rec, insn.b)? else {
                return generic::callg(rec, insn);
            };
            emit_load(rec, receiver, object, version, plan)?;
            let name = rec.kobj(name)?;
            let bound = helpers::call(rec, helpers::GETATTR, &[receiver, name])?;
            rec.set(insn.a, bound);
            return Ok(());
        }
        Ok(objects::attrs::LoadPlan::NativeGetter {
            type_version,
            descriptor,
        }) if type_version != 0 => Some((type_version, descriptor)),
        Ok(_) => None,
        Err(_) => {
            rt.clear_exception();
            None
        }
    };
    let Some((type_version, descriptor)) = plan else {
        return generic::callg(rec, insn);
    };
    let Some(receiver) = heap_ref(rec, insn.b)? else {
        return generic::callg(rec, insn);
    };
    guard_type_version(rec, receiver, type_version)?;
    let descriptor = rec.kobj(descriptor)?;
    let value = helpers::call(rec, helpers::GETSET_GET, &[descriptor, receiver])?;
    rec.set(insn.a, value);
    Ok(())
}

/// Whether `function` (a method plan's descriptor) is an exact native `method_descriptor`
/// whose `__get__` binds `object` (its type derives from the descriptor's owner).
fn native_method(rt: &Rt, object: Value, function: Value) -> bool {
    rt.is_exact(function, BuiltinType::MethodDescriptor)
        && matches!(
            objects::descr::native_entry(function),
            Some(objects::descr::NativeEntry::Unbound { owner, .. })
                if objects::descr::receiver_fits(rt.type_of(object), owner)
        )
}

/// The runtime of the thread being recorded, for the record-time probes of `objects::attrs`
/// (which take it mutably: they may add a shared key, as the store that follows would).
pub(super) const fn runtime_mut<'a>(rec: &Recorder) -> &'a mut Rt {
    // SAFETY: `before` stored the running handler's state, whose thread is the recording's;
    // the interpreter is stopped between two instructions and no other runtime borrow of
    // the recorder is live across this call's use.
    unsafe { Rt::from_thread(rec.st().th) }
}

/// The load plan of the attribute site of `insn` for `object` resolved at recording
/// (`objects::attrs::probe_load`, which runs no Python and allocates nothing), for sites the
/// interpreter keeps generic or polymorphic beyond its entries: an inline value, a slot field
/// of an `Instance`, or a class attribute (a plain value; with `method`, also a method
/// descriptor, as `LOAD_METHOD_FUNC` stages it) behind its shadow check. `None` otherwise.
fn probed_load(rec: &Recorder, insn: &Insn, object: Value, method: bool) -> Option<(u32, Load)> {
    let code = rec.code();
    let name = code.attr_sites().get(insn.c)?.name;
    let rt = runtime_mut(rec);
    // A module's own `__getattribute__` keeps `probe_load` generic; an exact module whose
    // namespace value no type descriptor overrides is an entry of its namespace, as the
    // interpreter's module plan (`LOAD_ATTR_MODULE`) resolves it.
    if let Some(namespace) = vm::modules::cache_namespace(rt, object, name) {
        let index = dict::str_entry_index(namespace, Gc::<Str>::exact(name)?)?;
        let keys = dict::keys_version(rt, namespace);
        let load = Load::Module { module: object, namespace, index, keys };
        return (keys != 0 && keys != vm::quicken::POISON)
            .then(|| (rt.type_of(object).version.get(), load));
    }
    let Ok(plan) = objects::attrs::probe_load(rt, object, name) else {
        rt.clear_exception();
        return None;
    };
    let plan_of = |form: Op, version: u32, index: u32, aux: u32, cached: Value| PlanWords {
        form: form as u8,
        version,
        index,
        aux,
        cached,
    };
    let shadow_index = objects::attrs::ShadowCheck::encode;
    let words = match plan {
        // (A method load of an instance value stages it with `NO_SELF`, as one of the
        // instance's dictionary does: `load_method`.)
        objects::attrs::LoadPlan::InlineValue {
            type_version,
            index,
        } => plan_of(Op::LOAD_ATTR_DICT, type_version, index, 0, Value::NONE),
        objects::attrs::LoadPlan::DictValue { type_version, .. } => {
            return Some((type_version, Load::Namespace(name)));
        }
        objects::attrs::LoadPlan::Field {
            type_version,
            field,
        } if !method && instance_fields(rt, object, field).is_none() => {
            let bound = !instance::field(rt, object, field).is_unbound();
            return bound.then_some((type_version, Load::NativeField(field)));
        }
        objects::attrs::LoadPlan::ClassValue {
            type_version,
            value,
            shadow,
        } if !method && native_unshadowed(rt, object, name, shadow) => {
            return Some((type_version, Load::NativeUnshadowed { name, value }));
        }
        objects::attrs::LoadPlan::Field {
            type_version,
            field,
        } if !method => plan_of(
            Op::LOAD_ATTR_SLOT,
            type_version,
            field,
            INSTANCE_FIELDS,
            Value::NONE,
        ),
        objects::attrs::LoadPlan::ClassValue {
            type_version,
            value,
            shadow,
        } if !method => plan_of(
            Op::LOAD_ATTR_CLASS,
            type_version,
            shadow_index(shadow),
            0,
            value,
        ),
        objects::attrs::LoadPlan::Method {
            type_version,
            function,
            shadow,
        } if method => return method_plan(rt, object, name, type_version, function, shadow),
        _ => return None,
    };
    load_plan(rt, object, words).map(|plan| (words.version, plan))
}

/// Resolves the descriptor's class-version and instance-shadow guards for both `obj.f`
/// and `obj.f(...)`.
fn method_plan(
    rt: &Rt,
    object: Value,
    name: Value,
    version: u32,
    function: Value,
    shadow: objects::attrs::ShadowCheck,
) -> Option<(u32, Load)> {
    if version == 0 {
        return None;
    }
    if native_unshadowed(rt, object, name, shadow) {
        return Some((version, Load::NativeUnshadowed { name, value: function }));
    }
    let words = PlanWords {
        form: Op::LOAD_METHOD_FUNC as u8,
        version,
        index: shadow.encode(),
        aux: 0,
        cached: function,
    };
    load_plan(rt, object, words).map(|plan| (version, plan))
}

fn native_unshadowed(
    rt: &Rt,
    object: Value,
    name: Value,
    shadow: objects::attrs::ShadowCheck,
) -> bool {
    shadow.dict_field().is_some()
        && (Gc::<Instance>::downcast(object).is_none()
            || objects::attrs::existing_dict(rt, object).is_some())
        && objects::attrs::existing_dict(rt, object).is_none_or(|dict| {
            dict::metadata(dict).is_none()
                && matches!(dict::lookup_fast(rt, dict, name), Some(None))
        })
}

/// `LOAD_ATTR_PROPERTY`/`STORE_ATTR_PROPERTY` on the site's plan: the property's getter
/// (`fget(obj)`) or setter (`fset(obj, value)`) inlined as a frame above the current one.
///
/// The receiver's type version is guarded (it fixes the property and its accessor); the
/// accessor must be an exact non-resumable function taking exactly those arguments, as the
/// interpreter's plan requires. The getter's result goes to A, the setter's is dropped,
/// as the interpreter's `enter_py_above` continuations do. Anything else stops the
/// recording (`call into Python`): a trace never runs the accessor as a nested activation.
fn accessor(rec: &mut Recorder, insn: &Insn, load: bool) -> RecResult<()> {
    let object = rec.value(insn.b);
    let code = rec.code();
    let Some(site) = code.attr_sites().get(insn.c).copied() else {
        return Err(Abort("call into Python: accessor site"));
    };
    let arity = if load { 1 } else { 2 };
    let planned =
        site.type_version != 0 && runtime(rec).type_of(object).version.get() == site.type_version;
    // The site's `cached` is alive only while its type version matches (sites do not trace
    // their plan's objects): read it only then.
    if !planned {
        return Err(Abort("call into Python: accessor"));
    }
    // The instance leads the arguments: a class accessor (`METHOD | JS_THIS`) has no fast
    // arity, only a receiver arity.
    let function = Gc::<vm::function::Function>::exact(site.cached).filter(|function| {
        usize::from(function.receiver_arity()) == arity && !function.code().is_resumable()
    });
    if function.is_none() {
        return Err(Abort("call into Python: accessor"));
    }
    let Some(receiver) = heap_ref(rec, insn.b)? else {
        return Err(Abort("call into Python: accessor receiver"));
    };
    guard_type_version(rec, receiver, site.type_version)?;
    let (args, after) = if load {
        (vec![receiver], AboveResult::Write(insn.a))
    } else {
        let value = value_ref(rec, insn.a)?;
        (vec![receiver, value], AboveResult::Discard)
    };
    rec.push_above_frame(site.cached, &args, after)
}

/// `LOAD_METHOD`: `_FUNC` and `_POLY` (a method of the receiver's type: the function to A,
/// the receiver to A+2) and `_MODULE` (the attribute to A, `NO_SELF` to A+2) inline; A+1 is
/// untouched, as in the interpreter. The rest through `CALLG`.
pub(super) fn load_method(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let object = rec.value(insn.b);
    // An immediate has no heap header or instance dictionary. Keep its SSA ref through
    // LOAD_METHOD so a numeric intrinsic can consume the producing expression directly.
    if (object.is_int() || object.is_float())
        && let Some(site) = rec.code().attr_sites().get(insn.c)
        && let Some(name) = Gc::<Str>::exact(site.name)
    {
        let rt = runtime(rec);
        let ty = rt.type_of(object);
        if let Some(function) = objects::mro::lookup_cached(rt, ty, name)
            && let Some(objects::descr::NativeEntry::Unbound { def, owner }) = objects::descr::native_entry(function)
            && owner == ty && def.intrinsic.is_some() && ty.version.get() != 0
        {
            let receiver = rec.get(insn.b)?;
            if rec.ty(receiver) == super::value_type(object) {
                let version = ty.version.get();
                let class = ty.value(rt);
                let class_ref = rec.kobj(class)?;
                crate::deps::guard_version(rec, class, class_ref, Field::TypeVersion, version, version)?;
                let callee = rec.kobj(function)?;
                rec.set(insn.a, callee);
                rec.set(insn.a + 2, receiver);
                return Ok(());
            }
        }
    }
    // (The interpreter also stages a `staticmethod`/`classmethod` as `LOAD_METHOD_FUNC`, with
    // the wrapper as its cached value: what the site finds decides, not its form.)
    if insn.form != Op::LOAD_METHOD_MODULE
        && let Some(plan) = wrapper_plan(rec, insn)
    {
        return wrapper_method(rec, insn, plan);
    }
    let plan = plan_words(rec, insn, object)
        .and_then(|words| load_plan(runtime(rec), object, words).map(|plan| (words.version, plan)))
        .or_else(|| probed_load(rec, insn, object, true))
        .or_else(|| class_attribute(rec, insn, object));
    let Some((version, plan)) = plan else {
        return generic::callg(rec, insn);
    };
    let Some(receiver) = heap_ref(rec, insn.b)? else {
        return generic::callg(rec, insn);
    };
    let callee = emit_load(rec, receiver, object, version, plan)?;
    // An instance's own attribute (inline or in its dictionary), a module's and a class's
    // own are called as found: `NO_SELF`.
    let second = if matches!(
        plan,
        Load::Module { .. } | Load::Namespace(_) | Load::ClassConstant { .. } | Load::Inline(_)
    ) {
        kval(rec, Value::NO_SELF)?
    } else {
        receiver
    };
    rec.set(insn.a, callee);
    rec.set(insn.a + 2, second);
    Ok(())
}

/// The plan of `LOAD_METHOD` on a class (`objects::attrs::MethodPlan::OnClass`), the class's
/// version behind its metatype's: an attribute class access returns as found (a plain value,
/// a Python function or a native method descriptor such as `object.__setattr__`) called
/// unbound (`NO_SELF`), or a builtin `classmethod_descriptor` called with the class first, as
/// calling what the interpreter's generic lookup returns does. (`wrapper_plan` lowers a
/// `staticmethod`/`classmethod`.)
fn class_attribute(rec: &Recorder, insn: &Insn, object: Value) -> Option<(u32, Load)> {
    use objects::attrs::{ClassCall, MethodPlan};
    let name = rec.code().attr_sites().get(insn.c)?.name;
    let rt = runtime_mut(rec);
    match objects::attrs::probe_method(rt, object, name) {
        Ok(MethodPlan::OnClass {
            type_version,
            class_version,
            value,
            call: ClassCall::Unbound,
        }) => Some((
            type_version,
            Load::ClassConstant {
                class_version,
                value,
            },
        )),
        Ok(MethodPlan::OnClass {
            type_version,
            class_version,
            value,
            call: ClassCall::ClassDescriptor,
        }) => Some((
            type_version,
            Load::ClassMethod {
                class_version,
                value,
            },
        )),
        Ok(_) => None,
        Err(_) => {
            rt.clear_exception();
            None
        }
    }
}

/// Fixes the identity and version of a class receiver, for accesses to its own namespace.
pub(super) fn guard_class_version(
    rec: &mut Recorder,
    receiver: IrRef,
    object: Value,
    version: u32,
) -> RecResult<IrRef> {
    let class = Gc::<Type>::downcast(object).ok_or(Abort("not a class receiver"))?;
    let expected = rec.kobj(object)?;
    rec.guard(IrOp::EQ, receiver, expected)?;
    crate::deps::guard_version(rec, object, expected, Field::TypeVersion, version, class.version.get())?;
    Ok(expected)
}

/// Load the current callable from a rooted staticmethod wrapper. A class version
/// pins the wrapper itself, not the field its own `__init__` can replace.
pub(super) fn wrapped_callable(rec: &mut Recorder, wrapper: Value) -> RecResult<IrRef> {
    let field = objects::descr::WRAPPED_CALLABLE_FIELD;
    let capacity = instance_fields(runtime(rec), wrapper, field).ok_or(Abort("invalid static wrapper"))?;
    let wrapper = rec.kobj(wrapper)?;
    let at = field_ref(rec, wrapper, capacity, field)?;
    rec.emit(IrOp::ILOAD, IrType::VAL, at.0, 0)
}

/// Reads an own JS constructor data property behind the class-version proof from the VM.
/// Wrapped callables are reloaded, and the method form also guards the `this` convention.
pub(super) fn js_class_static(rec: &mut Recorder, insn: &Insn, name: Gc<Str>, method: bool) -> RecResult<bool> {
    use vm::js_runtime::ClassStatic;
    let rt = runtime(rec);
    let object = rec.value(insn.b);
    let Some(member) = vm::js_runtime::class_static(rt, object, name) else {
        return Ok(false);
    };
    let class = Gc::<Type>::downcast(object).expect("constructor static");
    let Some(receiver) = heap_ref(rec, insn.b)? else { return Ok(false); };
    let class = guard_class_version(rec, receiver, object, class.version.get())?;
    guard_type_is(rec, class, rt.ty(BuiltinType::Type))?;
    let (observed, value) = match member {
        ClassStatic::Value(value) => (value, rec.constant(value)?),
        ClassStatic::Wrapper(wrapper) => {
            let field = objects::descr::WRAPPED_CALLABLE_FIELD;
            let observed = instance::field(rt, wrapper, field);
            let held = wrapped_callable(rec, wrapper)?;
            if !method {
                let unbound = rec.kval(Value::UNBOUND)?;
                rec.guard(IrOp::NE, held, unbound)?;
            }
            (observed, held)
        }
    };
    let value = if method {
        // The class proof pins one particular wrapper, not one wrapper per receiver.
        // Guard its mutable payload directly so an inlined method can address its
        // own closure cells instead of walking func.closure on every invocation.
        let value = if !value.is_const() && Gc::<vm::function::Function>::exact(observed).is_some() {
            calls::guard_identity(rec, value, observed)?
        } else {
            value
        };
        let callee = super::js::guard_method_callee(rec, value, observed)?;
        let this = if vm::js_runtime::binds_receiver(observed) { class } else { rec.kval(Value::NO_SELF)? };
        rec.set(insn.a + 2, this);
        callee
    } else {
        value
    };
    rec.set(insn.a, value);
    Ok(true)
}

/// How a [`WrapperPlan`] guards that an instance receiver has no shadowing `__dict__`.
#[derive(Clone, Copy)]
enum WrapperShadow {
    /// Inline storage is active (`limit != 0`), so no dict exists.
    Inline,
    /// Inline-dict instance was retired (`limit == 0`), and slot 0 is `UNBOUND`.
    RetiredInlineDict,
    /// Active inline storage (`limit != 0`) and shared-key inline slot is unset.
    InlineSlot(u32),
    /// Ordinary trailing `__dict__` field at `(capacity, field)` is `UNBOUND`.
    Trailing(u32, u32),
}

/// A `staticmethod`/`classmethod` class attribute reached by `LOAD_METHOD`, resolved at
/// recording (whatever form the interpreter staged the site in).
#[derive(Clone, Copy)]
struct WrapperPlan {
    /// The wrapper (fixed by the version guard: the class attribute).
    wrapper: Value,
    /// Its inline capacity (where its trailing fields start).
    capacity: u32,
    /// The callable the wrapper holds (its `__init__` can replace it: guarded).
    callable: Value,
    /// A `classmethod` (the class goes to A+2) rather than a `staticmethod` (`NO_SELF`).
    class_method: bool,
    /// The receiver is a class: the attribute was found in its own MRO.
    on_class: bool,
    /// The version guarded: the receiver's type's (instances) or the class's own.
    version: u32,
    /// The `NoDict` shadow check of an instance receiver.
    shadow: Option<WrapperShadow>,
}

/// The [`WrapperPlan`] of `LOAD_METHOD A, B, C` for the receiver in B now: the site's name
/// found (the cached MRO lookup) as an exact `staticmethod`/`classmethod` holding a callable;
/// for an instance receiver, of a type without a custom `__getattribute__`, with its shadow
/// check holding ([`objects::attrs::shadow_check`]); for a class receiver, of metatype exactly
/// `type` (whose own MRO lacks the name, so no metaclass descriptor intervenes).
fn wrapper_plan(rec: &Recorder, insn: &Insn) -> Option<WrapperPlan> {
    let rt = runtime(rec);
    let object = rec.value(insn.b);
    let code = rec.code();
    let name = Gc::<Str>::exact(code.attr_sites().get(insn.c)?.name)?;
    let type_type = rt.ty(BuiltinType::Type);
    let class = Gc::<Type>::downcast(object).filter(|_| rt.type_of(object) == type_type);
    let (owner, version) = if let Some(class) = class {
        if objects::mro::lookup_cached(rt, type_type, name).is_some() {
            return None;
        }
        (class, class.version.get())
    } else {
        let ty = rt.type_of(object);
        if ty.has_flags(TypeFlags::CUSTOM_GETATTRIBUTE) || Gc::<Type>::downcast(object).is_some() {
            return None;
        }
        (ty, ty.version.get())
    };
    if version == 0 {
        return None;
    }
    let found = objects::mro::lookup_cached(rt, owner, name)?;
    let class_method = if rt.is_exact(found, BuiltinType::ClassMethod) {
        true
    } else if rt.is_exact(found, BuiltinType::StaticMethod) {
        false
    } else {
        return None;
    };
    let callable = objects::descr::wrapped_callable(rt, found).filter(|value| !value.is_none())?;
    let capacity = instance_fields(rt, found, objects::descr::WRAPPED_CALLABLE_FIELD)?;
    let shadow = if class.is_some() {
        None
    } else {
        match objects::attrs::shadow_check(owner, name)? {
            objects::attrs::ShadowCheck::None => None,
            objects::attrs::ShadowCheck::NoDict { field } => {
                if Gc::<Instance>::downcast(object).is_some_and(|inst| inst.limit() != 0) {
                    Some(WrapperShadow::Inline)
                } else if field == u32::from(instance::INLINE_DICT_FIELD) {
                    no_dict(rt, object, field)?;
                    Some(WrapperShadow::RetiredInlineDict)
                } else {
                    Some(WrapperShadow::Trailing(no_dict(rt, object, field)?, field))
                }
            }
            objects::attrs::ShadowCheck::NoDictAndUnset { index, .. } => {
                if Gc::<Instance>::downcast(object)
                    .is_some_and(|inst| inst.limit() != 0 && instance::inline_value(object, index).is_none())
                {
                    Some(WrapperShadow::InlineSlot(index))
                } else {
                    return None;
                }
            }
        }
    };
    Some(WrapperPlan {
        wrapper: found,
        capacity,
        callable,
        class_method,
        on_class: class.is_some(),
        version,
        shadow,
    })
}

/// `LOAD_METHOD` of a `staticmethod`/`classmethod` ([`wrapper_plan`]): the version guard
/// (the receiver's type, or a class receiver's own version behind its metatype), the shadow
/// check, then the callable to A and `NO_SELF` (staticmethod) or the class (classmethod) to
/// A+2: the paired `CALL_METHOD` calls `callable(cls, ...)` exactly as calling the bound
/// method the interpreter would make.
fn wrapper_method(rec: &mut Recorder, insn: &Insn, plan: WrapperPlan) -> RecResult<()> {
    let Some(receiver) = heap_ref(rec, insn.b)? else {
        return generic::callg(rec, insn);
    };
    let rt = runtime(rec);
    let class = if plan.on_class {
        guard_type_is(rec, receiver, rt.ty(BuiltinType::Type))?;
        let loaded = rec.emit(IrOp::FLOAD, IrType::U32, receiver.0, Field::TypeVersion as u16)?;
        let expected = k32(rec, plan.version)?;
        rec.guard(IrOp::EQ, loaded, expected)?;
        // A unique version fixes the class, which goes to A+2 as a constant.
        rec.kobj(rec.value(insn.b))?
    } else {
        guard_type_version(rec, receiver, plan.version)?;
        match plan.shadow {
            None => {}
            Some(WrapperShadow::Inline) => {
                let aux = rec.emit(IrOp::FLOAD, IrType::U32, receiver.0, Field::HdrAux as u16)?;
                let mask = k32(rec, LIMIT_MASK)?;
                let limit = rec.emit(IrOp::BAND, IrType::U32, aux.0, mask.0)?;
                let zero = k32(rec, 0)?;
                rec.guard(IrOp::NE, limit, zero)?;
            }
            Some(WrapperShadow::RetiredInlineDict) => {
                let aux = rec.emit(IrOp::FLOAD, IrType::U32, receiver.0, Field::HdrAux as u16)?;
                let mask = k32(rec, LIMIT_MASK)?;
                let limit = rec.emit(IrOp::BAND, IrType::U32, aux.0, mask.0)?;
                let zero = k32(rec, 0)?;
                rec.guard(IrOp::EQ, limit, zero)?;
                let at = rec.emit(IrOp::IREF, IrType::PTR, receiver.0, 0)?;
                let dict = rec.emit(IrOp::ILOAD, IrType::VAL, at.0, 0)?;
                let unbound = kval(rec, Value::UNBOUND)?;
                rec.guard(IrOp::EQ, dict, unbound)?;
            }
            Some(WrapperShadow::InlineSlot(index)) => {
                let observed = rec.value(insn.b);
                guard_inline_slot_unset(rec, receiver, observed, index)?;
            }
            Some(WrapperShadow::Trailing(capacity, field)) => {
                let at = field_ref(rec, receiver, capacity, field)?;
                let dict = rec.emit(IrOp::ILOAD, IrType::VAL, at.0, 0)?;
                let unbound = kval(rec, Value::UNBOUND)?;
                rec.guard(IrOp::EQ, dict, unbound)?;
            }
        }
        let ty = rt.type_of(rec.value(insn.b));
        rec.kobj(ty.value(rt))?
    };
    // The wrapper's callable now (`staticmethod.__init__` may have replaced it since).
    let wrapper = rec.kobj(plan.wrapper)?;
    let at = field_ref(
        rec,
        wrapper,
        plan.capacity,
        objects::descr::WRAPPED_CALLABLE_FIELD,
    )?;
    let held = rec.emit(IrOp::ILOAD, IrType::VAL, at.0, 0)?;
    let expected = kval(rec, plan.callable)?;
    rec.guard(IrOp::EQ, held, expected)?;
    let callable = rec.constant(plan.callable)?;
    if insn.op == Op::JS_LOAD_METHOD && !plan.class_method {
        rec.scratch = Scratch {
            x: callable,
            y: receiver,
            mode: Mode::Identity,
        };
        rec.pending = Pending::Js;
        return Ok(());
    }
    let second = if plan.class_method {
        class
    } else {
        kval(rec, Value::NO_SELF)?
    };
    rec.set(insn.a, callable);
    rec.set(insn.a + 2, second);
    Ok(())
}

/// `STORE_ATTR` by the site's plan: an inline value (`STORE_ATTR_DICT`, [`store_inline`]), an
/// `Instance` slot field ([`store_field`]), a property setter inlined ([`accessor`]); a
/// polymorphic site (`STORE_ATTR_POLY`) by its entry for the receiver's type version (either
/// store guards that version); a site the interpreter keeps generic, or a polymorphic one
/// without an entry for the receiver, takes the plan `objects::attrs::probe_store` resolves
/// at recording; anything else through `CALLG`.
pub(super) fn store_attr(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    if insn.form == Op::STORE_ATTR_PROPERTY {
        return accessor(rec, insn, false);
    }
    let code = rec.code();
    let Some(site) = code.attr_sites().get(insn.c).copied() else {
        return generic::callg(rec, insn);
    };
    let at = StoreAt::of(insn);
    if insn.form == Op::STORE_ATTR_POLY
        && let Some(words) = plan_words(rec, insn, rec.value(insn.b))
    {
        if words.form == Op::STORE_ATTR_DICT as u8 {
            let lowered = store_inline(rec, at, words.version, words.index)?;
            return or_callg(rec, insn, lowered);
        }
        if words.form == Op::STORE_ATTR_SLOT as u8 {
            let lowered = store_field(rec, at, words.version, words.index)?;
            return or_callg(rec, insn, lowered);
        }
    }
    let lowered = match insn.form {
        Op::STORE_ATTR_DICT => store_inline(rec, at, site.type_version, site.index)?,
        Op::STORE_ATTR_SLOT => store_field(rec, at, site.type_version, site.index)?,
        Op::STORE_ATTR_NAMESPACE => store_namespace(rec, at, site.type_version, site.name)?,
        // A site the interpreter keeps generic: the plan resolved at recording (which may add
        // the name to the class's shared keys, as the store that follows would).
        _ => match objects::attrs::probe_store(runtime_mut(rec), rec.value(insn.b), site.name) {
            Ok(plan) => store_planned(rec, at, plan, site.name)?,
            Err(_) => {
                runtime_mut(rec).clear_exception();
                false
            }
        },
    };
    or_callg(rec, insn, lowered)
}

/// `insn` through `CALLG` unless a store lowered it.
fn or_callg(rec: &mut Recorder, insn: &Insn, lowered: bool) -> RecResult<()> {
    if lowered {
        Ok(())
    } else {
        generic::callg(rec, insn)
    }
}

/// The registers of an attribute store: the receiver and the value stored.
#[derive(Clone, Copy)]
pub(super) struct StoreAt {
    pub receiver: usize,
    pub value: usize,
}

impl StoreAt {
    /// `STORE_ATTR A, B, C`'s (and `JS_SET_PROP`'s): the value in A, the receiver in B.
    const fn of(insn: &Insn) -> Self {
        Self {
            receiver: insn.b,
            value: insn.a,
        }
    }
}

/// The store of `name` by `plan`, one of `objects::attrs::probe_store`'s; `false` when the
/// plan has no lowering here or no longer holds.
fn store_planned(
    rec: &mut Recorder,
    at: StoreAt,
    plan: objects::attrs::StorePlan,
    name: Value,
) -> RecResult<bool> {
    match plan {
        objects::attrs::StorePlan::InlineValue {
            type_version,
            index,
        } => store_inline(rec, at, type_version, index),
        objects::attrs::StorePlan::Field {
            type_version,
            field,
        } => store_field(rec, at, type_version, field),
        objects::attrs::StorePlan::DictValue { type_version, .. } => {
            store_namespace(rec, at, type_version, name)
        }
        _ => Ok(false),
    }
}

/// `object.__setattr__(obj, name, value)` with `obj` and `value` in `at`'s registers and
/// `name` an exact `str` the caller guarded: the store `objects::attrs::probe_generic_store`
/// plans, which bypasses the class's own `__setattr__` as the call does (a frozen dataclass's
/// generated `__init__`). `false` when that store has no lowering (nothing emitted).
pub(super) fn object_setattr(rec: &mut Recorder, at: StoreAt, name: Value) -> RecResult<bool> {
    let rt = runtime_mut(rec);
    match objects::attrs::probe_generic_store(rt, rec.value(at.receiver), name) {
        Ok(plan) => store_planned(rec, at, plan, name),
        Err(_) => {
            rt.clear_exception();
            Ok(false)
        }
    }
}

fn store_namespace(rec: &mut Recorder, at: StoreAt, version: u32, name: Value) -> RecResult<bool> {
    let rt = runtime(rec);
    if version == 0
        || rt.type_of(rec.value(at.receiver)).version.get() != version
    {
        return Ok(false);
    }
    let Some(receiver) = heap_ref(rec, at.receiver)? else {
        return Ok(false);
    };
    guard_type_version(rec, receiver, version)?;
    let object = rec.value(at.receiver);
    let value = value_ref(rec, at.value)?;
    if !runtime(rec).is_lazy_import(rec.value(at.value))
        && let Some((map, entry)) = namespace_probe(rec, receiver, object, name, true)?
        && let Some(plain) = plain_store_value(rec, at.value, value)?
    {
        store_entry(rec, map, entry, plain)?;
        return Ok(true);
    }
    let name = rec.kobj(name)?;
    let replaced = helpers::call(rec, helpers::ATTR_REPLACE, &[receiver, name, value])?;
    let success = kval(rec, Value::TRUE)?;
    rec.guard(IrOp::EQ, replaced, success)?;
    Ok(true)
}

/// A store into inline value `index` of an `Instance` whose type version is `version`
/// (`STORE_ATTR_DICT`'s plan): overwriting a bound value (`ISTORE` + `OBAR`) or appending
/// the next one within the instance's limit (`used == index`, then `ISTORE` and the `used`
/// count raised in `hdr.aux`, + `OBAR`), as `instance::set_inline_value_unchecked` does;
/// `false` for anything else (nothing emitted).
fn store_inline(rec: &mut Recorder, at: StoreAt, version: u32, index: u32) -> RecResult<bool> {
    let object = rec.value(at.receiver);
    if version == 0 || runtime(rec).type_of(object).version.get() != version {
        return Ok(false);
    }
    let Some(observed) = Gc::<Instance>::downcast(object) else {
        return Ok(false);
    };
    let bound = instance::inline_value(object, index).is_some();
    let append = observed.used() == index as usize && observed.limit() > index as usize;
    if !bound && !append {
        return Ok(false);
    }
    let Some(receiver) = heap_ref(rec, at.receiver)? else {
        return Ok(false);
    };
    let value = value_ref(rec, at.value)?;
    guard_shape(rec, receiver, object, version)?;
    if bound {
        let slot = inline_slot(rec, receiver, observed, index)?;
        let old = rec.emit(IrOp::ILOAD, IrType::VAL, slot.0, 0)?;
        let unbound = kval(rec, Value::UNBOUND)?;
        rec.guard(IrOp::NE, old, unbound)?;
        rec.emit(IrOp::ISTORE, IrType::NIL, slot.0, value.0)?;
    } else {
        // One guard checks both append conditions and lets the next aux be a constant.
        let observed_aux = observed.header().aux();
        let aux = rec.emit(IrOp::FLOAD, IrType::U32, receiver.0, Field::HdrAux as u16)?;
        let expected = k32(rec, observed_aux)?;
        rec.guard(IrOp::EQ, aux, expected)?;
        let lit = u16::try_from(index).map_err(|_| Abort("inline index out of range"))?;
        let slot = rec.emit(IrOp::IREF, IrType::PTR, receiver.0, lit)?;
        // The value first, then the count that makes the collector trace it.
        rec.emit(IrOp::ISTORE, IrType::NIL, slot.0, value.0)?;
        let next = k32(rec, instance::aux_with_used(observed_aux, index + 1))?;
        let field = rec.emit(IrOp::FREF, IrType::PTR, receiver.0, Field::HdrAux as u16)?;
        rec.emit(IrOp::FSTORE, IrType::NIL, field.0, next.0)?;
    }
    rec.emit(IrOp::OBAR, IrType::NIL, receiver.0, 0)?;
    Ok(true)
}

/// A store into slot field `field` of an `Instance` whose type version is `version`: the
/// version guard, the field's address ([`field_ref`]), `ISTORE` + `OBAR`. `false` (nothing
/// emitted) for a receiver this trace allocated: the sink pass replays `IREF` stores of an
/// allocation as inline values, which a trailing field is not.
fn store_field(rec: &mut Recorder, at: StoreAt, version: u32, field: u32) -> RecResult<bool> {
    let object = rec.value(at.receiver);
    let rt = runtime(rec);
    let ty = rt.type_of(object);
    if version == 0
        || ty.version.get() != version
        || field >= instance::trailing_fields(ty.layout()) as u32
    {
        return Ok(false);
    }
    let capacity = instance_fields(rt, object, field);
    let Some(receiver) = heap_ref(rec, at.receiver)? else {
        return Ok(false);
    };
    if !receiver.is_const() && rec.ir().op(receiver) == IrOp::NEWOBJ {
        return Ok(false);
    }
    let value = value_ref(rec, at.value)?;
    guard_type_version(rec, receiver, version)?;
    let Some(capacity) = capacity else {
        let field = ki64(rec, i64::from(field))?;
        helpers::call(rec, helpers::ATTR_FIELD_SET, &[receiver, field, value])?;
        return Ok(true);
    };
    let address = field_ref(rec, receiver, capacity, field)?;
    rec.emit(IrOp::ISTORE, IrType::NIL, address.0, value.0)?;
    rec.emit(IrOp::OBAR, IrType::NIL, receiver.0, 0)?;
    Ok(true)
}

/// The `limit` count of an instance's `hdr.aux` word, in place (bits 16..24).
const LIMIT_MASK: u32 = 0x00ff_0000;

// ── items ───────────────────────────────────────────────────────────────────────────────

/// A sequence family with inline item addressing.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Seq {
    /// An exact list (`list.items` buffer).
    List,
    /// An exact tuple (inline items from `tuple.item0`).
    Tuple,
}

/// An item index as recorded.
#[derive(Clone, Copy)]
pub(super) enum Key {
    /// An immediate int in a slot; `negative` is the sign it had at record time.
    Slot {
        /// The `int` ref.
        key: IrRef,
        /// The key was negative.
        negative: bool,
    },
    /// A constant index.
    Const(i64),
}

/// The sequence kind of `value` and its length, when it is an exact list or tuple.
fn sequence(value: Value) -> Option<(Seq, usize)> {
    if let Some(items) = Gc::<List>::exact(value) {
        Some((Seq::List, list::len(items)))
    } else {
        Gc::<Tuple>::exact(value).map(|items| (Seq::Tuple, tuple::len(items)))
    }
}

/// The position `key` names in a sequence of length `len` (Python's negative-index rule),
/// when it is in range.
pub(super) fn position(key: i64, len: usize) -> Option<usize> {
    let len = i64::try_from(len).ok()?;
    let index = if key < 0 { key + len } else { key };
    if (0..len).contains(&index) {
        usize::try_from(index).ok()
    } else {
        None
    }
}

/// The sequence ref `object` of kind `seq` (typed `list`/`tuple`): its length (`i64`).
fn seq_len(rec: &mut Recorder, seq: Seq, object: IrRef) -> RecResult<IrRef> {
    let field = match seq {
        Seq::List => Field::ListLen,
        Seq::Tuple => Field::TupleLen,
    };
    rec.emit(IrOp::FLOAD, IrType::I64, object.0, field as u16)
}

/// An ordinary array with no holes, property overrides or write restrictions.
pub(super) fn guard_dense_list(rec: &mut Recorder, list: IrRef) -> RecResult<()> {
    let aux = rec.emit(IrOp::FLOAD, IrType::U32, list.0, Field::HdrAux as u16)?;
    let zero = k32(rec, 0)?;
    rec.guard(IrOp::EQ, aux, zero)
}

/// All in-bounds reads find own data elements. An indexed accessor leaves a hole;
/// named properties, a prototype override and write restrictions alone do not.
pub(super) fn guard_dense_elements(rec: &mut Recorder, list: IrRef) -> RecResult<()> {
    let aux = rec.emit(IrOp::FLOAD, IrType::U32, list.0, Field::HdrAux as u16)?;
    let mask = k32(rec, list::JS_HOLES)?;
    let holes = rec.emit(IrOp::BAND, IrType::U32, aux.0, mask.0)?;
    let zero = k32(rec, 0)?;
    rec.guard(IrOp::EQ, holes, zero)
}

/// The address of the first item of the sequence `object` (`ptr`).
fn seq_items(rec: &mut Recorder, seq: Seq, object: IrRef) -> RecResult<IrRef> {
    match seq {
        Seq::List => rec.emit(IrOp::FLOAD, IrType::PTR, object.0, Field::ListItems as u16),
        Seq::Tuple => rec.emit(IrOp::FREF, IrType::PTR, object.0, Field::TupleItem0 as u16),
    }
}

/// The address and physical index of item `key` of the sequence `object` (of length
/// `len_now` at recording), behind the guards (`CONV int→i64`, the negative-index fix-up,
/// `ABC`).
fn item_ref(
    rec: &mut Recorder,
    seq: Seq,
    object: IrRef,
    key: Key,
    len_now: usize,
) -> RecResult<(IrRef, IrRef)> {
    let len = seq_len(rec, seq, object)?;
    let index = checked_index(rec, len, key, len_now)?;
    let items = seq_items(rec, seq, object)?;
    Ok((aref(rec, items, index)?, index))
}

/// `Array.prototype.at`: reuse the sequence index proof, but first exclude holes whose
/// prototype lookup could call guest code.
pub(super) fn dense_list_item(rec: &mut Recorder, items: IrRef, key: Key, len: usize) -> RecResult<IrRef> {
    guard_dense_elements(rec, items)?;
    let (at, _) = item_ref(rec, Seq::List, items, key, len)?;
    rec.emit(IrOp::ALOAD, IrType::VAL, at.0, 0)
}

/// The guards that `key` names no position of the list `items` under the negative-index
/// rule (`Array.prototype.at` of an empty array, or past either end), so the read gives
/// `undefined` without looking at an element.
pub(super) fn list_index_misses(rec: &mut Recorder, items: IrRef, key: Key) -> RecResult<()> {
    let len = seq_len(rec, Seq::List, items)?;
    let zero = ki64(rec, 0)?;
    let (raw, negative) = match key {
        Key::Slot { key, negative } => {
            let mode = conv_mode(IrType::INT, IrType::I64);
            let raw = rec.emit(IrOp::CONV, IrType::I64, key.0, mode)?;
            rec.guard(if negative { IrOp::LT } else { IrOp::GE }, raw, zero)?;
            (raw, negative)
        }
        Key::Const(key) => (ki64(rec, key)?, key < 0),
    };
    if negative {
        let index = rec.emit(IrOp::ADD, IrType::I64, raw.0, len.0)?;
        rec.guard(IrOp::LT, index, zero)
    } else {
        rec.guard(IrOp::GE, raw, len)
    }
}

fn checked_index(rec: &mut Recorder, len: IrRef, key: Key, len_now: usize) -> RecResult<IrRef> {
    let index = match key {
        Key::Slot { key, negative } => {
            let mode = conv_mode(IrType::INT, IrType::I64);
            let raw = rec.emit(IrOp::CONV, IrType::I64, key.0, mode)?;
            let zero = ki64(rec, 0)?;
            if negative {
                rec.guard(IrOp::LT, raw, zero)?;
                rec.emit(IrOp::ADD, IrType::I64, raw.0, len.0)?
            } else {
                rec.guard(IrOp::GE, raw, zero)?;
                range_bound(rec, key, len, len_now)?;
                raw
            }
        }
        Key::Const(key) if key < 0 => {
            let offset = ki64(rec, key)?;
            rec.emit(IrOp::ADD, IrType::I64, len.0, offset.0)?
        }
        Key::Const(key) => ki64(rec, key)?,
    };
    rec.guard(IrOp::ABC, len, index)?;
    Ok(index)
}

/// The length of a guarded bytes or bytearray source.
pub(super) fn bytes_len(rec: &mut Recorder, source: IrRef, ty: BuiltinType) -> RecResult<IrRef> {
    let field = if ty == BuiltinType::Bytes {
        Field::BytesLen
    } else {
        Field::ByteArrayLen
    };
    rec.emit(IrOp::FLOAD, IrType::I64, source.0, field as u16)
}

/// Re-read the mutable live window after calls or resizes; the allocation's base can
/// differ from the first logical byte (for example after deleting a prefix).
fn bytearray_at(rec: &mut Recorder, source: IrRef, index: IrRef) -> RecResult<IrRef> {
    let data = rec.emit(
        IrOp::FLOAD,
        IrType::PTR,
        source.0,
        Field::ByteArrayData as u16,
    )?;
    rec.emit(IrOp::ADD, IrType::PTR, data.0, index.0)
}

/// Loads one byte of `source` after the caller has guarded its type and index bounds.
pub(super) fn byte_at(
    rec: &mut Recorder,
    source: IrRef,
    ty: BuiltinType,
    index: IrRef,
) -> RecResult<IrRef> {
    let (at, flags) = if ty == BuiltinType::Bytes {
        let data = rec.emit(IrOp::FREF, IrType::PTR, source.0, Field::BytesData as u16)?;
        (
            rec.emit(IrOp::ADD, IrType::PTR, data.0, index.0)?,
            XLOAD_READONLY,
        )
    } else {
        (bytearray_at(rec, source, index)?, 0)
    };
    let b = rec.emit(IrOp::XLOAD, IrType::U8, at.0, flags)?;
    let raw = rec.emit(
        IrOp::CONV,
        IrType::I64,
        b.0,
        conv_mode(IrType::U8, IrType::I64),
    )?;
    narrow(rec, raw)
}

/// A boxed equality result for exact byte sequences; other operands replay the comparison.
pub(super) fn bytes_equal(rec: &mut Recorder, a: IrRef, b: IrRef) -> RecResult<IrRef> {
    let result = helpers::call(rec, helpers::BYTES_EQ, &[a, b])?;
    let missing = kval(rec, Value::MISSING)?;
    rec.guard(IrOp::NE, result, missing)?;
    Ok(result)
}

/// Items a range iterator must have left at recording for a range bound (`range_bound`).
const RANGE_BOUND_ITEMS: i64 = 16;

/// Guard the interval of remaining range items, including the just-yielded item and
/// their shifts from zero to a constant index displacement. `opt::loop_` only uses
/// the proof with the same length and an item known to come from a successful step.
fn range_bound(rec: &mut Recorder, key: IrRef, len: IrRef, len_now: usize) -> RecResult<()> {
    if key.is_const()
        || rec.depth() != 0
        || rec.baseslot != 0
        || rec.snap_override.is_some()
        || rec.elided.is_some()
        || rec.start.kind != AnchorKind::Loop
        || rec.start.parent.is_some()
    {
        return Ok(());
    }
    // The loop's `ITER_NEXT`: at the header, or (a rotated `for` loop) the back edge itself.
    let iter_next = |pc: u32| super::decode(rec.code(), pc).filter(|i| i.op == Op::ITER_NEXT);
    let Some(header) = iter_next(rec.header).or_else(|| iter_next(rec.latch)) else {
        return Ok(());
    };
    // The iterator and its state now: the items it has left are `current + k * step` for
    // `k < remaining`, the last one `current + (remaining - 1) * step`.
    let Some((current, step, remaining)) = range_state(rec.value(header.b)) else {
        return Ok(());
    };
    let Some(it) = heap_ref(rec, header.b)? else {
        return Ok(());
    };
    let (base, shift) = crate::opt::narrow::index_shift(rec.ir(), key).unwrap_or((key, 0));
    let item = rec.ir().ins(base);
    let loaded =
        item.op() == IrOp::FLOAD && item.op1 == it.0 && item.op2 == Field::RangeItCurrent as u16;
    let mut slot = base;
    if rec.ir().op(slot) == IrOp::UNBOX {
        slot = rec.ir().ins(slot).ref1();
    }
    let slot_ins = rec.ir().ins(slot);
    let from_slot =
        !slot.is_const() && slot_ins.op() == IrOp::SLOAD && usize::from(slot_ins.op1) == header.a;
    if !(loaded || from_slot)
        || rec
            .ir()
            .range_bounds()
            .iter()
            .any(|b| b.iterator == it && b.len == len
                && (b.shift.min(0)..=b.shift.max(0)).contains(&shift))
    {
        return Ok(());
    }
    let Some(last) = remaining
        .checked_sub(1)
        .and_then(|r| r.checked_mul(step))
        .and_then(|offset| offset.checked_add(current))
    else {
        return Ok(());
    };
    let ascending = step > 0;
    // Include the item just yielded: the loop snapshot can carry it to the first access
    // of the next group even when the bound was recorded after the final iterator step.
    let in_range = |index: i64| usize::try_from(index).is_ok_and(|index| index < len_now);
    let (low_now, high_now) = if ascending {
        (current - step, last)
    } else {
        (last, current - step)
    };
    // The bound costs about as much as the checks of two items: a loop with only a few items
    // left at recording (an inner `range(3)`, entered once per outer iteration) runs better
    // without it.
    // Immediate counters use signed 47-bit payloads. Bounding |step| and the remaining count
    // at run time leaves room in i64 for (remaining - 1) * step (below 2^62), current, and an
    // index shift. A bound on the step alone would have to be small (2^16), and a loop with a
    // larger stride (a sieve marking the multiples of a prime) would fail it at every entry.
    const MAX_BOUND_STEP: i64 = 1 << 31;
    const MAX_BOUND_ITEMS: i64 = 1 << 31;
    if remaining < RANGE_BOUND_ITEMS
        || remaining > MAX_BOUND_ITEMS
        || step.unsigned_abs() > MAX_BOUND_STEP as u64
        || !low_now.checked_add(shift.min(0)).is_some_and(in_range)
        || !high_now.checked_add(shift.max(0)).is_some_and(in_range)
    {
        return Ok(());
    }
    let ty = runtime(rec).ty(BuiltinType::RangeIterator);
    guard_type_is(rec, it, ty)?;
    let int = IrType::INT.guarded();
    let current_ref = rec.emit(IrOp::FLOAD, int, it.0, Field::RangeItCurrent as u16)?;
    let step_ref = rec.emit(IrOp::FLOAD, int, it.0, Field::RangeItStep as u16)?;
    let remaining_ref = rec.emit(IrOp::FLOAD, int, it.0, Field::RangeItRemaining as u16)?;
    let zero = ir_ok(rec.ir().kint(0))?;
    rec.guard(if ascending { IrOp::GT } else { IrOp::LT }, step_ref, zero)?;
    let step_limit = ir_ok(rec.ir().kint(if ascending { MAX_BOUND_STEP } else { -MAX_BOUND_STEP }))?;
    rec.guard(if ascending { IrOp::LE } else { IrOp::GE }, step_ref, step_limit)?;
    let items_limit = ir_ok(rec.ir().kint(MAX_BOUND_ITEMS))?;
    let items_guard = rec.emit(IrOp::LE, IrType::NIL.guarded(), remaining_ref.0, items_limit.0)?;
    let mode = conv_mode(IrType::INT, IrType::I64);
    let first64 = rec.emit(IrOp::CONV, IrType::I64, current_ref.0, mode)?;
    let step64 = rec.emit(IrOp::CONV, IrType::I64, step_ref.0, mode)?;
    let remaining64 = rec.emit(IrOp::CONV, IrType::I64, remaining_ref.0, mode)?;
    let one = ki64(rec, 1)?;
    let before_last = rec.emit(IrOp::SUB, IrType::I64, remaining64.0, one.0)?;
    let offset = rec.emit(IrOp::MUL, IrType::I64, before_last.0, step64.0)?;
    let last_ref = rec.emit(IrOp::ADD, IrType::I64, first64.0, offset.0)?;
    let previous = rec.emit(IrOp::SUB, IrType::I64, first64.0, step64.0)?;
    let (low, high) = if ascending {
        (previous, last_ref)
    } else {
        (last_ref, previous)
    };
    let (low, high) = if shift < 0 {
        let delta = ki64(rec, shift)?;
        (rec.emit(IrOp::ADD, IrType::I64, low.0, delta.0)?, high)
    } else if shift > 0 {
        let delta = ki64(rec, shift)?;
        (low, rec.emit(IrOp::ADD, IrType::I64, high.0, delta.0)?)
    } else {
        (low, high)
    };
    let zero64 = ki64(rec, 0)?;
    let low_guard = rec.emit(IrOp::GE, IrType::NIL.guarded(), low.0, zero64.0)?;
    let high_guard = rec.emit(IrOp::ABC, IrType::NIL.guarded(), len.0, high.0)?;
    rec.ir().add_range_bound(RangeBound {
        iterator: it,
        len,
        current: base,
        shift,
        ascending,
        members: [
            step64,
            items_guard,
            before_last,
            offset,
            last_ref,
            previous,
            low_guard,
            high_guard,
        ],
    });
    Ok(())
}

/// `(current, step, remaining)` of an exact range iterator whose state is immediate ints.
fn range_state(iterator: Value) -> Option<(i64, i64, i64)> {
    let range = Gc::<objects::range::RangeIter>::downcast(iterator)?;
    if !objects::range::is_small_iterator(range) {
        return None;
    }
    let read = |offset: usize| {
        // SAFETY: an exact range iterator with immediate state holds three `Value` cells at
        // these offsets (`objects::range::RangeIter`), live while its frame slot holds it.
        unsafe { iterator.as_ptr::<u8>().add(offset).cast::<Value>().read() }
    };
    let current = read(objects::range::RangeIter::CURRENT_OFFSET);
    let step = read(objects::range::RangeIter::STEP_OFFSET);
    let remaining = read(objects::range::RangeIter::REMAINING_OFFSET);
    Some((current.as_int(), step.as_int(), remaining.as_int()))
}

/// The exact Python function a type slot of `object`'s type holds when it takes `arity`
/// arguments (`objects::slots::python_slot`, as the interpreter's `python_dunder`): the
/// interpreter runs it as a frame above the current one; the type's version fixes it.
fn python_dunder(rt: &Rt, object: Value, slot: Slot, arity: usize) -> Option<Value> {
    let plan = objects::slots::python_slot(rt, rt.type_of(object), slot)?;
    let function = Gc::<vm::function::Function>::exact(plan.function)?;
    (usize::from(function.fast_arity()) == arity && !function.code().is_resumable())
        .then_some(plan.function)
}

/// The recorded key of `GET_ITEM`/`SET_ITEM` (register C) or `GET_ITEM_K`/`SET_ITEM_K`
/// (constant C) and its runtime value.
fn item_key(rec: &Recorder, insn: &Insn) -> Option<(Value, bool)> {
    if matches!(insn.op, Op::GET_ITEM_K | Op::SET_ITEM_K) {
        let code = rec.code();
        code.consts().get(insn.c).map(|&key| (key, true))
    } else {
        Some((rec.value(insn.c), false))
    }
}

/// The `Key` of an int key: a constant, or the typed slot C with its record-time sign.
fn int_key(rec: &mut Recorder, insn: &Insn, key: Value, constant: bool) -> RecResult<Key> {
    if constant {
        return Ok(Key::Const(key.as_int()));
    }
    let r = rec.get(insn.c)?;
    Ok(Key::Slot {
        key: r,
        negative: key.as_int() < 0,
    })
}

/// The key operand of a helper call: the constant or the slot's value.
fn key_operand(rec: &mut Recorder, insn: &Insn, key: Value, constant: bool) -> RecResult<IrRef> {
    if constant {
        rec.constant(key)
    } else {
        value_ref(rec, insn.c)
    }
}

/// Load the cached one-character string for an in-range index into a Latin-1 str.
pub(super) fn latin1_str_item(rec: &mut Recorder, receiver: IrRef, key: Key) -> RecResult<IrRef> {
    let len = rec.emit(
        IrOp::FLOAD,
        IrType::I64,
        receiver.0,
        Field::StrLength as u16,
    )?;
    let (raw, negative) = match key {
        Key::Const(key) => (ki64(rec, key)?, key < 0),
        Key::Slot { key, negative } => {
            let mode = conv_mode(IrType::INT, IrType::I64);
            let raw = rec.emit(IrOp::CONV, IrType::I64, key.0, mode)?;
            if negative {
                let zero = ki64(rec, 0)?;
                rec.guard(IrOp::LT, raw, zero)?;
            }
            (raw, negative)
        }
    };
    let index = if negative {
        rec.emit(IrOp::ADD, IrType::I64, len.0, raw.0)?
    } else {
        // An index that changes sign fails the unsigned bounds guard in `latin1_item_at`.
        raw
    };
    latin1_item_at(rec, receiver, len, index)
}

/// The address of the canonical units of the str `source`, whose storage kind a guard on
/// its state's [`Str::PREFIX_FLAG`] proved (`inline` when clear, see [`storage_bits`]):
/// inline at `StrData`, or out of line (an append-buffer prefix or a shared slice) at the
/// immutable pointer in the descriptor there.
pub(in crate::record) fn str_units(rec: &mut Recorder, source: IrRef, inline: bool) -> RecResult<IrRef> {
    let data = rec.emit(IrOp::FREF, IrType::PTR, source.0, Field::StrData as u16)?;
    if inline {
        return Ok(data);
    }
    let offset = ki64(rec, Str::PREFIX_UNITS_OFFSET as i64)?;
    let slot = rec.emit(IrOp::ADD, IrType::PTR, data.0, offset.0)?;
    rec.emit(IrOp::XLOAD, IrType::PTR, slot.0, 3 | XLOAD_READONLY)
}

/// A readable word that [`any_str_units`] addresses instead of an inline str's descriptor,
/// so that the load it selects away never reads past the str.
static NO_DESCRIPTOR: usize = 0;

/// The address of the canonical units of the str `source` of either storage kind, from its
/// state word `state` (`i64`): [`Str::PREFIX_FLAG`] selects the pointer in the descriptor at
/// `StrData` (an out-of-line str) over `StrData` itself (an inline one). Loop-invariant for
/// a loop-invariant str, so a loop over strs of both kinds needs no side trace for either.
fn any_str_units(rec: &mut Recorder, source: IrRef, state: IrRef) -> RecResult<IrRef> {
    let data = rec.emit(IrOp::FREF, IrType::PTR, source.0, Field::StrData as u16)?;
    let flag = ki64(rec, i64::from(Str::PREFIX_FLAG))?;
    let flag = rec.emit(IrOp::BAND, IrType::I64, state.0, flag.0)?;
    let zero = ki64(rec, 0)?;
    let indirect = rec.emit(IrOp::CMPNE, IrType::BOOL, flag.0, zero.0)?;
    let offset = ki64(rec, Str::PREFIX_UNITS_OFFSET as i64)?;
    let descriptor = rec.emit(IrOp::ADD, IrType::PTR, data.0, offset.0)?;
    let nothing = kptr(rec, (&raw const NO_DESCRIPTOR).addr())?;
    let pair = rec.emit(IrOp::CARG, IrType::NIL, descriptor.0, nothing.0)?;
    let slot = rec.emit(IrOp::SELECT, IrType::PTR, indirect.0, pair.0)?;
    let units = rec.emit(IrOp::XLOAD, IrType::PTR, slot.0, 3 | XLOAD_READONLY)?;
    let pair = rec.emit(IrOp::CARG, IrType::NIL, units.0, data.0)?;
    rec.emit(IrOp::SELECT, IrType::PTR, indirect.0, pair.0)
}

/// The value the [`Str::PREFIX_FLAG`] bit of a guarded state word must have for an
/// observed storage kind, `inline` or out of line ([`str_units`]).
pub(in crate::record) const fn storage_bits(inline: bool) -> i64 {
    if inline { 0 } else { Str::PREFIX_FLAG as i64 }
}

/// A Latin-1 character at a physical (non-Python) index of a str of either storage kind.
pub(super) fn latin1_item_at(rec: &mut Recorder, receiver: IrRef, len: IrRef, index: IrRef) -> RecResult<IrRef> {
    let unit = latin1_unit_at(rec, receiver, len, index)?;
    cached_latin1_char(rec, unit)
}

/// The Latin-1 unit (`i64`) at a physical index of a str of either storage kind
/// ([`any_str_units`]): the index guarded below `len`, the str guarded one byte wide.
pub(in crate::record) fn latin1_unit_at(
    rec: &mut Recorder,
    receiver: IrRef,
    len: IrRef,
    index: IrRef,
) -> RecResult<IrRef> {
    rec.guard(IrOp::ABC, len, index)?;
    let state = rec.emit(IrOp::FLOAD, IrType::U32, receiver.0, Field::StrState as u16)?;
    let state = rec.emit(
        IrOp::CONV,
        IrType::I64,
        state.0,
        conv_mode(IrType::U32, IrType::I64),
    )?;
    let mask = ki64(rec, 6)?;
    let wide = rec.emit(IrOp::BAND, IrType::I64, state.0, mask.0)?;
    let zero = ki64(rec, 0)?;
    rec.guard(IrOp::EQ, wide, zero)?;
    let data = any_str_units(rec, receiver, state)?;
    let at = rec.emit(IrOp::ADD, IrType::PTR, data.0, index.0)?;
    let unit = rec.emit(IrOp::XLOAD, IrType::U8, at.0, XLOAD_READONLY)?;
    rec.emit(
        IrOp::CONV,
        IrType::I64,
        unit.0,
        conv_mode(IrType::U8, IrType::I64),
    )
}

/// Load the exact one-character str from the rooted cache; `unit` is an in-bounds `i64`.
pub(super) fn cached_latin1_char(rec: &mut Recorder, unit: IrRef) -> RecResult<IrRef> {
    let address = runtime(rec).shared().consts.latin1_chars.as_ptr() as usize;
    // The optimiser folds the length, width and unit of a str loaded from it (`opt::mem`).
    rec.ir().note_char_table(address as u64);
    let table = kptr(rec, address)?;
    let slot = aref(rec, table, unit)?;
    rec.emit(IrOp::ALOAD, IrType::STR, slot.0, 0)
}


/// `GET_ITEM`/`GET_ITEM_K`: an exact list or tuple at an immediate int in range (`ALOAD`),
/// an exact str at an int (inline Latin-1 or `str_item` + `MISSING` guard), or a dict (exact,
/// or a subclass instance with dict's `__getitem__`) whose key needs no Python: present, or
/// absent from a subclass instance whose `__missing__` runs without the interpreter
/// ([`missing_hook`]); the rest through `CALLG`.
pub(super) fn get_item(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let object = rec.value(insn.b);
    let Some((key, constant)) = item_key(rec, insn) else {
        return generic::callg(rec, insn);
    };
    if let Some(value) = super::fixed_dict::get(rec, insn, key, constant) {
        rec.set(insn.a, value);
        return Ok(());
    }
    let sequence_hit =
        sequence(object).filter(|&(_, len)| key.is_int() && position(key.as_int(), len).is_some());
    if let Some((seq, len_now)) = sequence_hit {
        let receiver = rec.get(insn.b)?;
        let key = int_key(rec, insn, key, constant)?;
        let (at, _) = item_ref(rec, seq, receiver, key, len_now)?;
        let value = rec.emit(IrOp::ALOAD, IrType::VAL, at.0, 0)?;
        rec.set(insn.a, value);
        return Ok(());
    }
    if key.is_int()
        && let Some(ty) = objects::bytes::exact_type(runtime(rec), object)
        && let Some(len_now) = objects::bytes::len(object)
        && position(key.as_int(), len_now).is_some()
        && let Some(receiver) = heap_ref(rec, insn.b)?
    {
        guard_type_is(rec, receiver, runtime(rec).ty(ty))?;
        let key = int_key(rec, insn, key, constant)?;
        let len = bytes_len(rec, receiver, ty)?;
        let index = checked_index(rec, len, key, len_now)?;
        let value = byte_at(rec, receiver, ty, index)?;
        rec.set(insn.a, value);
        return Ok(());
    }
    if let Some(text) = Gc::<Str>::exact(object)
        && key.is_int()
    {
        let len = objects::string::len(text);
        if objects::string::unit_width(text) == 1 && position(key.as_int(), len).is_some() {
            let receiver = rec.get(insn.b)?;
            let key = int_key(rec, insn, key, constant)?;
            let value = latin1_str_item(rec, receiver, key)?;
            rec.set(insn.a, value);
            return Ok(());
        }
        // The shared one-character strs (`MISSING` past them or out of range: the
        // interpreter decides, raising or allocating).
        let receiver = rec.get(insn.b)?;
        let key = key_operand(rec, insn, key, constant)?;
        let value = helpers::call(rec, helpers::STR_ITEM, &[receiver, key])?;
        let missing = kval(rec, Value::MISSING)?;
        rec.guard(IrOp::NE, value, missing)?;
        rec.set(insn.a, value);
        return Ok(());
    }
    if let Some(slice) = Gc::<objects::slice::Slice>::downcast(key) {
        if constant {
            super::slice_use::python_constant_slice(rec, insn, slice)?;
        }
        // Exact short unit slices copy inline; the helper handles the remaining shapes.
        let receiver = value_ref(rec, insn.b)?;
        let key_ref = key_operand(rec, insn, key, constant)?;
        if reversed_fresh_copy(rec, insn, receiver, key_ref)? {
            return Ok(());
        }
        let (start, stop, step) = objects::slice::parts(slice);
        if constant
            && is_unit_step(step)
            && list::unit_part(start)
            && list::unit_part(stop)
            && let Some((seq, len)) = sequence(object)
        {
            let a = rec.constant(start)?;
            let b = rec.constant(stop)?;
            let value = if let Some(count) = small_slice_count(start, stop, len) {
                copy_unit_slice(rec, seq, receiver, len, count, [(a, start), (b, stop)])?
            } else {
                item_slice(rec, receiver, key_ref)?
            };
            rec.set(insn.a, value);
            if step.is_none() {
                let source = SliceSource {
                    seq: (insn.b, receiver),
                    start: (None, a),
                    stop: (None, b),
                };
                rec.set_fresh(value, insn.a, FreshKind::Slice(source));
            }
            return Ok(());
        }
        let value = if !constant
            && is_unit_step(step)
            && list::unit_part(start)
            && list::unit_part(stop)
            && let Some((seq, len)) = sequence(object)
            && let Some(count) = small_slice_count(start, stop, len)
        {
            let key = slice_typed(rec, key_ref, IrType::OBJ)?;
            guard_type_is(rec, key, runtime(rec).ty(BuiltinType::Slice))?;
            let actual = rec.emit(IrOp::FLOAD, IrType::VAL, key.0, Field::SliceStep as u16)?;
            let expected = kval(rec, step)?;
            rec.guard(IrOp::EQ, actual, expected)?;
            let a = rec.emit(IrOp::FLOAD, IrType::VAL, key.0, Field::SliceStart as u16)?;
            let b = rec.emit(IrOp::FLOAD, IrType::VAL, key.0, Field::SliceStop as u16)?;
            copy_unit_slice(rec, seq, receiver, len, count, [(a, start), (b, stop)])?
        } else {
            item_slice(rec, receiver, key_ref)?
        };
        rec.set(insn.a, value);
        if !constant && step.is_none() {
            let kind = FreshKind::SliceBy {
                seq: (insn.b, receiver),
                slice: (insn.c, key_ref),
            };
            rec.set_fresh(value, insn.a, kind);
        }
        return Ok(());
    }
    if buffer_word_item(rec, insn, key, constant, Slot::GetItem)? {
        return Ok(());
    }
    if let Some(getter) = python_dunder(runtime(rec), object, Slot::GetItem, 2) {
        let receiver = heap_ref(rec, insn.b)?.ok_or(Abort("call into Python: __getitem__"))?;
        guard_type_version(rec, receiver, runtime(rec).type_of(object).version.get())?;
        let key = key_operand(rec, insn, key, constant)?;
        return rec.push_above_frame(getter, &[receiver, key], AboveResult::Write(insn.a));
    }
    let rt = runtime(rec);
    let Some((dict, found)) = dict_slot(rt, object, Slot::GetItem)
        .and_then(|dict| Some((dict, dict::lookup_fast(rt, dict, key)?)))
    else {
        let ty = rt.type_of(object);
        // A trace body takes int keys; a typed entry over values or a leaf body takes any.
        if ty.version.get() != 0
            && let Some(getter) = ty.slot(Slot::GetItem)
            && (calls::has_direct_slot(getter, 1) || (key.is_int() && calls::may_trace_native(rec, getter)))
            && let Some(receiver) = heap_ref(rec, insn.b)?
        {
            guard_type_version(rec, receiver, ty.version.get())?;
            let key = key_operand(rec, insn, key, constant)?;
            let item = calls::trace_slot(rec, getter, object, &[receiver, key])?;
            rec.set(insn.a, item);
            return Ok(());
        }
        return generic::callg(rec, insn);
    };
    if increment_item(rec, insn, dict, key, constant, found)? {
        return Ok(());
    }
    if found.is_none() {
        if missing_hook(rec, insn, dict, key, constant)? {
            return Ok(());
        }
        return generic::callg(rec, insn);
    }
    let receiver = guard_dict(rec, insn.b, dict)?;
    if let Some((at, _, observed)) = item_entry(
        rec,
        dict,
        receiver,
        key,
        (!constant).then_some(insn.c),
        false,
    )? {
        let value = dict_entry_load(rec, at, observed)?;
        rec.set(insn.a, value);
        return Ok(());
    }
    let key = key_operand(rec, insn, key, constant)?;
    let value = helpers::call(rec, helpers::DICT_GET, &[receiver, key])?;
    let missing = kval(rec, Value::MISSING)?;
    rec.guard(IrOp::NE, value, missing)?;
    rec.set(insn.a, value);
    Ok(())
}

/// The constant format and class provider operands of a guarded native buffer's queries.
pub(super) fn buffer_query(
    rec: &mut Recorder,
    code: u8,
    provider: Option<objects::buffer::CountedContiguousFn>,
) -> RecResult<[IrRef; 2]> {
    Ok([ki64(rec, i64::from(code))?, kptr(rec, provider.map_or(0, |get| get as usize))?])
}

/// Load the current word count and address of element zero of a guarded native buffer.
pub(super) fn buffer_layout(rec: &mut Recorder, receiver: IrRef, query: [IrRef; 2]) -> RecResult<(IrRef, IrRef)> {
    let len = helpers::call(rec, helpers::BUFFER_LEN, &[receiver, query[0], query[1]])?;
    let zero = ki64(rec, 0)?;
    let base = buffer_at(rec, receiver, zero, query)?;
    Ok((base, len))
}

fn buffer_at(rec: &mut Recorder, receiver: IrRef, index: IrRef, query: [IrRef; 2]) -> RecResult<IrRef> {
    let ptr = helpers::call(rec, helpers::BUFFER_AT, &[receiver, index, query[0], query[1]])?;
    let null = kptr(rec, 0)?;
    rec.guard(IrOp::NE, ptr, null)?;
    Ok(ptr)
}

/// Exact native subscriptions whose registered descriptor implements buffer item semantics.
/// Subclasses (which can change slots), other formats and coercive operands stay generic.
fn buffer_word_item(rec: &mut Recorder, insn: &Insn, key: Value, constant: bool, slot: Slot) -> RecResult<bool> {
    if !key.is_int() {
        return Ok(false);
    }
    let rt = runtime(rec);
    let object = rec.value(insn.b);
    let class = rt.type_of(object);
    let Some(method) = class.slot(slot) else { return Ok(false) };
    let Some(objects::descr::NativeEntry::Unbound { def, owner }) = objects::descr::native_entry(method)
        else { return Ok(false) };
    if owner != class || !class.has_flags(TypeFlags::IMMUTABLE) || class.version.get() == 0
        || def.intrinsic != Some(objects::Intrinsic::BufferItem)
    {
        return Ok(false);
    }
    let Some(provider) = helpers::buffer_provider(rt, object) else { return Ok(false) };
    let Some((code, count, _)) = helpers::buffer_word(rt, object, key.as_int()) else { return Ok(false) };
    let float = code == b'f';
    let ty = match code {
        b'f' => IrType::U32,
        b'i' => IrType::I32,
        b'q' | b'l' => IrType::I64,
        _ => return Ok(false),
    };
    let store = slot == Slot::SetItem;
    if store {
        let rhs = rec.value(insn.a);
        if !(rhs.is_int_or_bool() || float && rhs.is_float()
            || ty == IrType::I64 && rhs.is_bigint() && objects::int::to_i64(rhs).is_some())
            || ty == IrType::I32 && rhs.is_int() && i32::try_from(rhs.as_int()).is_err()
        {
            return Ok(false);
        }
    }

    let Some(receiver) = heap_ref(rec, insn.b)? else { return Ok(false) };
    guard_shape(rec, receiver, object, class.version.get())?;
    let method = rec.kobj(method)?;
    calls::guard_definition(rec, method, def)?;
    let index = int_key(rec, insn, key, constant)?;
    let bits = if store {
        let value = if rec.holds_wide(insn.a) { rec.get_val(insn.a)? } else { rec.get(insn.a)? };
        let value = if rec.value(insn.a).is_bool() { super::arith::to_int(rec, value)? } else { value };
        let source = rec.ty(value);
        if float {
            let number = match source {
                IrType::FLT => value,
                IrType::INT | IrType::I64 => rec.emit(IrOp::CONV, IrType::FLT, value.0, conv_mode(source, IrType::FLT))?,
                _ => return Ok(false),
            };
            Some(rec.emit(IrOp::F32PACK, ty, number.0, 0)?)
        } else {
            let wide = match source {
                IrType::INT | IrType::I64 => widen(rec, value)?,
                IrType::BIGINT if ty == IrType::I64 => {
                    // The high word must be the sign extension of the low one. Unlike
                    // UNBOX_WIDE's refusal sentinel this admits the full signed range.
                    let [low, high] = inline_int_words(rec, value)?;
                    let shift = ki64(rec, 63)?;
                    let sign = rec.emit(IrOp::BSAR, IrType::I64, low.0, shift.0)?;
                    rec.guard(IrOp::EQ, high, sign)?;
                    low
                }
                _ => return Ok(false),
            };
            if ty == IrType::I64 {
                Some(wide)
            } else {
                let min = ki64(rec, i64::from(i32::MIN))?;
                let max = ki64(rec, i64::from(i32::MAX))?;
                rec.guard(IrOp::GE, wide, min)?;
                rec.guard(IrOp::LE, wide, max)?;
                Some(rec.emit(IrOp::CONV, ty, wide.0, conv_mode(IrType::I64, ty))?)
            }
        }
    } else {
        None
    };
    let query = buffer_query(rec, code, provider)?;
    // For varying immediate indices check the live extent and base independently of
    // the position. Both queries can leave the loop; a call that resizes kills them.
    let at = match index {
        Key::Const(i) => {
            let i = ki64(rec, i)?;
            buffer_at(rec, receiver, i, query)?
        }
        Key::Slot { key: r, .. } if rec.ty(r) == IrType::INT && r.is_const() => {
            let i = ki64(rec, key.as_int())?;
            buffer_at(rec, receiver, i, query)?
        }
        Key::Slot { key: r, .. } if rec.ty(r) == IrType::INT => {
            let (base, len) = buffer_layout(rec, receiver, query)?;
            let position = checked_index(rec, len, index, count)?;
            if ty == IrType::I64 {
                aref(rec, base, position)?
            } else {
                let shift = ki64(rec, 2)?;
                let bytes = rec.emit(IrOp::BSHL, IrType::I64, position.0, shift.0)?;
                rec.emit(IrOp::ADD, IrType::PTR, base.0, bytes.0)?
            }
        }
        Key::Slot { key: r, .. } if rec.ty(r) == IrType::I64 => buffer_at(rec, receiver, r, query)?,
        _ => return Ok(false),
    };
    if let Some(bits) = bits {
        rec.emit(IrOp::XSTORE, IrType::NIL, at.0, bits.0)?;
    } else {
        let width = if ty == IrType::I64 { 3 } else { 2 };
        let bits = rec.emit(IrOp::XLOAD, ty, at.0, width)?;
        let value = if float {
            rec.emit(IrOp::F32UNPACK, IrType::FLT, bits.0, 0)?
        } else if ty == IrType::I64 {
            bits
        } else {
            rec.emit(IrOp::CONV, IrType::INT, bits.0, conv_mode(ty, IrType::INT))?
        };
        rec.set(insn.a, value);
    }
    // The address may come from a query before an allocation: the owner, not the
    // address, roots the storage across it.
    rec.emit(IrOp::USE, IrType::NIL, receiver.0, 0)?;
    Ok(true)
}

/// How a missing key of a dict counts as zero without Python, for the counter step
/// ([`dict::increment_counter`]): what `d[k] += 1` or `d[k] = d.get(k, 0) + 1` reads for it.
#[derive(Clone, Copy)]
enum Zero {
    /// `dict.get(key, 0)`: the default, for any dict.
    Default,
    /// A native `__missing__` with a counter body (`defaultdict(int)`'s).
    Native {
        hook: Value,
        def: &'static objects::MethodDef,
        increment: &'static objects::typeobj::DictIncrement,
    },
    /// A Python `__missing__` whose whole body returns the int zero (`Counter`'s).
    Python(Gc<vm::function::Function>),
}

/// The counter step of [`Zero::Default`] and [`Zero::Python`] receivers: the receiver's
/// own table, with nothing else consulted (the trace guards the receiver's type).
static COUNTER: objects::typeobj::TraceFn = counter_body;

fn counter_body(rt: &mut Rt, receiver: Value, args: &[Value], _names: Value) -> Option<objects::PyResult<Value>> {
    let &[key] = args else { return None };
    dict::increment_counter(rt, Gc::<Dict>::downcast(receiver)?, key)
}

/// The miss arm of [`COUNTER`] ([`dict::insert_counter_one`]).
static COUNTER_MISS: objects::typeobj::TraceFn = counter_miss_body;

fn counter_miss_body(rt: &mut Rt, receiver: Value, args: &[Value], _names: Value) -> Option<objects::PyResult<Value>> {
    let &[key] = args else { return None };
    dict::insert_counter_one(rt, Gc::<Dict>::downcast(receiver)?, key)
}

/// How `dict` (the storage of `object`) counts a missing key as zero, for subscription: by
/// its type's native `__missing__` with a counter body, or a Python one that returns `0`.
fn zero_missing(rec: &Recorder, dict: Gc<Dict>, object: Value) -> Option<Zero> {
    let rt = runtime(rec);
    let hook = dict.ty().slot(Slot::Missing)?;
    if let Some(objects::descr::NativeEntry::Unbound { def, owner }) = objects::descr::native_entry(hook) {
        let increment = def.dict_increment.as_ref()?;
        return (dict.ty() == owner && (increment.accepts)(rt, object) && calls::may_trace_native(rec, hook))
            .then_some(Zero::Native { hook, def, increment });
    }
    let function = Gc::<vm::function::Function>::exact(python_dunder(rt, object, Slot::Missing, 2)?)?;
    returns_zero(function).then_some(Zero::Python(function))
}

/// Whether the whole body of `function` returns the int zero: `ENTER`, then `LOAD_SMALLINT`
/// or `LOAD_CONST` of `0` and its `RETURN`. Nothing else runs, so a call can be skipped.
fn returns_zero(function: Gc<vm::function::Function>) -> bool {
    let code = function.code();
    if function.version() == 0 || code.is_resumable() || code.has_flags(CodeFlags::JS) {
        return false;
    }
    let Some(enter) = super::decode(code, 0).filter(|enter| enter.op == Op::ENTER) else {
        return false;
    };
    let Some(load) = super::decode(code, enter.next) else {
        return false;
    };
    let zero = match load.op {
        Op::LOAD_SMALLINT => load.sd == 0,
        Op::LOAD_CONST => code.consts().get(load.d as usize).copied() == Value::int(0),
        _ => false,
    };
    zero && super::decode(code, load.next).is_some_and(|ret| ret.op == Op::RETURN && ret.a == load.a)
}

/// The fused `IADDVK 1` (or `ADDVK 1`) at `after` and the `SET_ITEM`/`SET_ITEM_K` after it
/// storing the sum into slot `object` at the key of `key` (a slot, or `None` for the
/// constant `constant`), when the read's result in slot `result` is used by nothing else.
fn counter_tail(
    rec: &mut Recorder,
    (result, after): (usize, u32),
    object: usize,
    key: (Option<usize>, Value),
    add_ops: &[Op],
) -> RecResult<Option<(Insn, Insn)>> {
    let Some(add) = super::decode(rec.code, after) else {
        return Ok(None);
    };
    if !add_ops.contains(&add.op) || add.b != result || rec.code.consts().get(add.c).copied() != Value::int(1) {
        return Ok(None);
    }
    let Some(store) = super::decode(rec.code, add.next) else {
        return Ok(None);
    };
    let same_key = match key {
        (Some(slot), _) => {
            // Boxed refs: comparing typed ones would guard an int key's type in the trace.
            store.op == Op::SET_ITEM && (store.c == slot || rec.get_val(store.c)? == rec.get_val(slot)?)
        }
        (None, constant) => {
            store.op == Op::SET_ITEM_K && rec.code.consts().get(store.c).copied() == Some(constant)
        }
    };
    if !same_key || store.a != add.a || (store.b != object && rec.get(store.b)? != rec.get(object)?) {
        return Ok(None);
    }
    let aliases_operand = |slot| slot == object || slot == store.b || key.0.is_some_and(|key| slot == key || slot == store.c);
    if aliases_operand(result)
        || aliases_operand(add.a)
        || (add.a != result
            && rec.live.index_of(store.next).is_none_or(|row| rec.live.contains(row, result as u32)))
    {
        return Ok(None);
    }
    Ok(Some((add, store)))
}

/// The guards of a recorded counter hit where a miss is legitimate (`zero` is set): they share
/// one snapshot flagged speculated, so when misses make them hot the engine stops inlining
/// hits at this instruction and records [`counter_step`] instead.
fn speculate_hit(rec: &mut Recorder, zero: Option<Zero>) -> RecResult<bool> {
    if zero.is_none() {
        return Ok(true);
    }
    if !super::divisor::allowed(rec.code().at(rec.pc).addr()) {
        return Ok(false);
    }
    rec.take_snapshot(rec.pc, crate::ir::snap::SNAP_SPECULATED)?;
    rec.needsnap = false;
    Ok(true)
}

/// One counter step on the guarded `receiver` at `key`, hit or miss: the new count, or an
/// exit before the subscription (nothing changed) when [`dict::increment_counter`] declines.
/// With `miss`, its miss arm ([`dict::insert_counter_one`]) instead: `UNBOUND` on a hit.
fn counter_step(rec: &mut Recorder, receiver: IrRef, key: IrRef, zero: Zero, miss: bool) -> RecResult<IrRef> {
    let run = match zero {
        Zero::Default => {
            if miss { &COUNTER_MISS } else { &COUNTER }
        }
        Zero::Native { hook, def, increment } => {
            let hook = rec.kobj(hook)?;
            calls::guard_definition(rec, hook, def)?;
            if miss { &increment.miss } else { &increment.run }
        }
        Zero::Python(function) => {
            // The type version fixes which function `__missing__` is; its version fixes its code.
            let value = function.value(runtime(rec));
            let constant = rec.kobj(value)?;
            let version = function.version();
            crate::deps::guard_version(rec, value, constant, Field::FuncVersion, version, version)?;
            if miss { &COUNTER_MISS } else { &COUNTER }
        }
    };
    calls::direct_native(rec, run, receiver, &[key])
}

/// The count of a counter step on a key the recording found missing: the miss arm and a
/// guard that it missed (one, flagged as a `dict.get` miss guard), so a table that is
/// filled first and counted into later leaves before the subscription on its hits and,
/// when that turns hot, is recorded again with the hit inlined ([`inline_hit`]). Inside an
/// inner loop of the recording (exits there split a flattened nest), or where the
/// instruction refused the inline hit, one step for hit and miss alike instead.
fn counter_miss(
    rec: &mut Recorder,
    (receiver, key): (IrRef, IrRef),
    zero: Zero,
    (dict, key_value): (Gc<Dict>, Value),
) -> RecResult<IrRef> {
    let inlinable = (key_value.is_int() || Gc::<Str>::exact(key_value).is_some())
        && dict.has_embedded_table()
        && dict.shape.get() == 0;
    // A loop header past the recording's own, at or before this instruction: an inner loop.
    let inner_loop = !rec.frames.is_empty() || rec.code().loops().iter().any(|&at| at > rec.header && at <= rec.pc);
    if !inlinable || inner_loop || !super::divisor::allowed(rec.code().at(rec.pc).addr()) {
        return counter_step(rec, receiver, key, zero, false);
    }
    let result = counter_step(rec, receiver, key, zero, true)?;
    let one = rec.kint(1)?;
    let boxed = rec.boxed(one)?;
    guard_get_miss(rec, IrOp::EQ, result, boxed)?;
    Ok(one)
}

/// The inline counter hit on the dict in slot `object` (storage `dict`) at an int or exact
/// `str` key (a slot, or `None` for a constant) whose entry held `previous`: the entry
/// loaded, plus one (guarded against overflow), stored; the new count. `None` with at most
/// guards emitted when the hit cannot be inlined, or when misses at this instruction are
/// legitimate (`zero`) and have refused it ([`speculate_hit`]).
fn inline_hit(
    rec: &mut Recorder,
    (object, dict): (usize, Gc<Dict>),
    (key, key_slot): (Value, Option<usize>),
    previous: Value,
    zero: Option<Zero>,
) -> RecResult<Option<IrRef>> {
    let probed_key = key.is_int() || Gc::<Str>::exact(key).is_some();
    if !probed_key || !dict.has_embedded_table() || dict.shape.get() != 0 || !speculate_hit(rec, zero)? {
        return Ok(None);
    }
    // An existing key never invokes __missing__ or consults the factory.
    // DPROBE guards the live table, equality and watchers; overflow and a
    // changed value type exit before the one store.
    let probed = guard_dict(rec, object, dict).and_then(|receiver| {
        let hit = first_probe(rec, dict, receiver, key, key_slot, true)?;
        let Some(hit) = hit else { return Ok(None) };
        let old = dict_entry_load(rec, hit.0, previous)?;
        let one = rec.kint(1)?;
        let value = rec.emit(IrOp::ADDOV, IrType::INT.guarded(), old.0, one.0)?;
        Ok(Some((receiver, hit, value)))
    });
    rec.needsnap = true;
    let Some((receiver, hit, value)) = probed? else {
        return Ok(None);
    };
    store_entry(rec, receiver, hit, value)?;
    Ok(Some(value))
}

/// Fuse `GET_ITEM; IADDVK 1; SET_ITEM` of one dict and key: an inline hit (the entry loaded,
/// plus one, stored), or, for a receiver whose missing keys count as zero without Python
/// ([`zero_missing`]), one native step for hit and miss alike ([`counter_step`]). Such a
/// receiver gets the inline hit only while hits at the instruction stay hits ([`speculate_hit`]).
/// Guard failures resume before the subscription, unchanged.
fn increment_item(
    rec: &mut Recorder,
    get: &Insn,
    dict: Gc<Dict>,
    key: Value,
    constant: bool,
    found: Option<Value>,
) -> RecResult<bool> {
    if !(key.is_int() || Gc::<Str>::exact(key).is_some())
        || !rec.frames.is_empty()
        || rec.elided.is_some()
        || rec.snap_override.is_some()
        || rec.uprec
        || dict::watchers(dict) != 0
        || found.is_some_and(|v| !v.is_int() || Value::int(v.as_int() + 1).is_none())
    {
        return Ok(false);
    }
    let key_slot = (!constant).then_some(get.c);
    let Some((add, store)) = counter_tail(rec, (get.a, get.next), get.b, (key_slot, key), &[Op::IADDVK])? else {
        return Ok(false);
    };
    let rt = runtime(rec);
    let object = rec.value(get.b);
    if dict_slot(rt, object, Slot::SetItem) != Some(dict) {
        return Ok(false);
    }
    let zero = zero_missing(rec, dict, object);
    if let Some(previous) = found
        && let Some(count) = inline_hit(rec, (get.b, dict), (key, key_slot), previous, zero)?
    {
        rec.set(add.a, count);
        rec.dict_increment = Some((add.pc, store.pc, store.next));
        return Ok(true);
    }
    let Some(zero) = zero else {
        return Ok(false);
    };
    let receiver = guard_dict(rec, get.b, dict)?;
    let key_ref = key_operand(rec, get, key, constant)?;
    let count = if found.is_none() {
        counter_miss(rec, (receiver, key_ref), zero, (dict, key))?
    } else {
        counter_step(rec, receiver, key_ref, zero, false)?
    };
    rec.set(add.a, count);
    rec.dict_increment = Some((add.pc, store.pc, store.next));
    Ok(true)
}

/// Fuse `CALL_METHOD dict.get(key, 0); ADDVK 1; SET_ITEM dict[key]` of an int or str key
/// (the receiver in slot `B`, the key in `B + 1`, the literal default in `B + 2`; the caller
/// guarded the callee as `dict.get`) when the receiver stores without Python: the inline hit
/// while hits at the instruction stay hits ([`inline_hit`]), else one counter step for hit
/// and miss alike ([`counter_step`]). `false` with at most guards emitted otherwise.
pub(super) fn get_increment(rec: &mut Recorder, insn: &Insn, mapping: Gc<Dict>, found: Option<Value>) -> RecResult<bool> {
    if insn.c != 2
        || !rec.frames.is_empty()
        || rec.elided.is_some()
        || rec.snap_override.is_some()
        || rec.uprec
        || dict::watchers(mapping) != 0
        || Value::int(0) != Some(rec.value(insn.b + 2))
        || found.is_some_and(|v| !v.is_int() || Value::int(v.as_int() + 1).is_none())
    {
        return Ok(false);
    }
    let key = rec.value(insn.b + 1);
    if !(key.is_int() || Gc::<Str>::exact(key).is_some()) {
        return Ok(false);
    }
    let zero = rec.kint(0)?;
    if rec.get(insn.b + 2)? != zero {
        return Ok(false);
    }
    let Some((add, store)) =
        counter_tail(rec, (insn.a, insn.next), insn.b, (Some(insn.b + 1), key), &[Op::ADDVK, Op::IADDVK])?
    else {
        return Ok(false);
    };
    let object = rec.value(insn.b);
    if dict_slot(runtime(rec), object, Slot::SetItem) != Some(mapping) {
        return Ok(false);
    }
    let hit = match found {
        Some(previous) => inline_hit(rec, (insn.b, mapping), (key, Some(insn.b + 1)), previous, Some(Zero::Default))?,
        None => None,
    };
    let count = match hit {
        Some(count) => count,
        None => {
            let receiver = guard_dict(rec, insn.b, mapping)?;
            let key = value_ref(rec, insn.b + 1)?;
            counter_step(rec, receiver, key, Zero::Default, false)?
        }
    };
    rec.set(add.a, count);
    rec.dict_increment = Some((add.pc, store.pc, store.next));
    Ok(true)
}

/// `R[B][key]` of a dict subclass instance (`dict`, its storage) without the key, decided
/// without Python, whose `__missing__` is a plain Python function (inlined above the frame,
/// as the interpreter's `GET_ITEM_DICT` runs it) or a native one with a trace body
/// (`defaultdict`'s with a builtin factory): the type version guarded (it fixes the hook),
/// the absence guarded ([`guard_absent`]), then the hook. `false` with nothing emitted for
/// an exact dict (`KeyError`) or another hook.
fn missing_hook(
    rec: &mut Recorder,
    insn: &Insn,
    dict: Gc<Dict>,
    key: Value,
    constant: bool,
) -> RecResult<bool> {
    let object = rec.value(insn.b);
    if Gc::<Dict>::exact(object).is_some() {
        return Ok(false);
    }
    let rt = runtime(rec);
    let python = python_dunder(rt, object, Slot::Missing, 2);
    let Some(hook) = python.or_else(|| {
        rt.type_of(object)
            .slot(Slot::Missing)
            .filter(|&hook| calls::may_trace_native(rec, hook))
    }) else {
        return Ok(false);
    };
    let receiver = guard_dict(rec, insn.b, dict)?;
    let key = key_operand(rec, insn, key, constant)?;
    let found = helpers::call(rec, helpers::DICT_LOOKUP, &[receiver, key])?;
    guard_absent(rec, found)?;
    if python.is_some() {
        rec.push_above_frame(hook, &[receiver, key], AboveResult::Write(insn.a))?;
        return Ok(true);
    }
    let hook = rec.kobj(hook)?;
    let value = calls::trace_native(rec, hook, IrRef::NONE, &[receiver, key])?;
    rec.set(insn.a, value);
    Ok(true)
}

/// Guards a `dict_lookup` result absent (`MISSING`; `UNBOUND`, a key needing Python, exits
/// too). In a root loop the absence guard gets a snapshot of its own, flagged
/// `SNAP_DICT_GET_MISS`: when it becomes hot (a table filled, then updated) the engine
/// replaces the trace once, and only a genuine hit, not a key needing Python, re-trains it.
pub(super) fn guard_absent(rec: &mut Recorder, found: IrRef) -> RecResult<()> {
    let missing = kval(rec, Value::MISSING)?;
    if !rec.side && !rec.entry && !rec.stitch {
        let unbound = kval(rec, Value::UNBOUND)?;
        rec.guard(IrOp::NE, found, unbound)?;
    }
    guard_get_miss(rec, IrOp::EQ, found, missing)
}

/// Guards the hit or miss a collection probe recorded (`found` `op` `missing`). Its snapshot,
/// flagged `SNAP_BRANCH`, resumes before the probing call: the program branches on the
/// outcome, so the side traces of these exits are its other paths, which the per-site side
/// cap does not count.
fn guard_outcome(rec: &mut Recorder, op: IrOp, found: IrRef, missing: IrRef) -> RecResult<()> {
    rec.take_snapshot(rec.pc, crate::ir::snap::SNAP_BRANCH)?;
    rec.needsnap = false;
    rec.guard(op, found, missing)?;
    rec.needsnap = true;
    Ok(())
}

fn guard_get_miss(rec: &mut Recorder, op: IrOp, found: IrRef, missing: IrRef) -> RecResult<()> {
    if rec.side || rec.entry || rec.stitch {
        return rec.guard(op, found, missing);
    }
    rec.take_snapshot(rec.pc, crate::ir::snap::SNAP_DICT_GET_MISS)?;
    rec.needsnap = false;
    rec.guard(op, found, missing)?;
    rec.needsnap = true;
    Ok(())
}

/// The traced value address, physical entry index and recorded value of a dict key,
/// from the first matching bucket in its probe sequence. Stores cannot bypass watchers.
pub(super) fn first_probe(
    rec: &mut Recorder,
    dict: Gc<Dict>,
    receiver: IrRef,
    key: Value,
    slot: Option<usize>,
    store: bool,
) -> RecResult<Option<(IrRef, IrRef, Value)>> {
    if slot.is_some() && dict.shape.get() != 0 {
        // Equal shapes have the same ordered spellings, not the same storage or key
        // identities. An identity hit on this rooted template proves the live index.
        let owner = dict::inline_key_owner(dict).expect("nonzero shape has a template");
        let table = dict::frozen_storage(owner).expect("literal template is frozen");
        let Some(value) = dict::lookup_fast(runtime(rec), dict, key).flatten() else {
            return Ok(None);
        };
        let template = rec.kobj(owner)?;
        let Some(hit) = dict_probe(rec, table, template, key, slot, 0, DictProbeKind::Entry)? else {
            return Ok(None);
        };
        guard_dict_keys(rec, receiver, dict)?;
        let (op, field) = compact_values_field(dict.shape.get() & dict::DictShape::EXTERNAL_VALUES != 0);
        let values = rec.emit(op, IrType::PTR, receiver.0, field as u16)?;
        return Ok(Some((aref(rec, values, hit.index)?, hit.index, value)));
    }
    let forbidden = if store { dict::MODE_WATCHED | dict::MODE_TEMPLATE } else { 0 };
    let probe = dict_probe(rec, dict, receiver, key, slot, forbidden, DictProbeKind::Entry)?;
    probe_value_entry(rec, probe)
}

/// JS object literals can outgrow their inline storage. Their table fields then live
/// in a separate allocation. Use the *live* descriptor, never an embedded-table offset.
pub(super) fn js_own_probe(
    rec: &mut Recorder, dict: Gc<Dict>, receiver: IrRef, key: Value, slot: Option<usize>, store: bool,
) -> RecResult<Option<(IrRef, IrRef, Value)>> {
    if let Some(slot) = slot && certified_detached(rec, dict) {
        let forbidden = if store { dict::MODE_WATCHED | dict::MODE_TEMPLATE } else { 0 };
        let probe = detached_probe(rec, dict, receiver, (slot, key), forbidden, DictProbeKind::Entry)?;
        return probe_value_entry(rec, probe);
    }
    first_probe(rec, dict, receiver, key, slot, store)
}

fn certified_detached(rec: &Recorder, dict: Gc<Dict>) -> bool {
    !dict.has_embedded_table() && dict.shape.get() == 0 && vm::js_runtime::learn_plain_table(runtime(rec), dict)
}

fn detached_probe(
    rec: &mut Recorder, dict: Gc<Dict>, receiver: IrRef, (slot, key): (usize, Value), forbidden: u8, kind: DictProbeKind,
) -> RecResult<Option<DictProbe>> {
    guard_plain_table(rec, receiver)?;
    emit_dict_probe(rec, dict, receiver, key, forbidden, kind, true, |rec| rec.get(slot))
}

fn probe_value_entry(rec: &mut Recorder, probe: Option<DictProbe>) -> RecResult<Option<(IrRef, IrRef, Value)>> {
    let Some(DictProbe { index, entries, layout, value: Some(value), .. }) = probe else {
        return Ok(None);
    };
    let first = dict_entry_word(rec, index, layout)?;
    let last = ki64(rec, 1 + i64::from(layout.general))?;
    let value_index = rec.emit(IrOp::ADD, IrType::I64, first.0, last.0)?;
    Ok(Some((aref(rec, entries, value_index)?, index, value)))
}

/// Probe a JS table for an int (also a float the int converts to), a nonintegral float, a
/// cached-hash string, an identity-only object tag or a word-sized `BigInt`, whose probe the
/// hash decides and whose found key is then checked by value ([`guard_bigint_entry`]).
/// Ambiguous comparisons or a changed outcome resume before the native call; the outcome
/// guards take branch snapshots ([`guard_outcome`]). `has` of a key the probe decides exactly
/// is the hit as a `bool`, with no outcome guard. A mutation that needs table bookkeeping
/// hands its proved bucket to the runtime.
pub(super) fn js_collection_probe(
    rec: &mut Recorder,
    leaf: JsLeaf,
    receiver: (Option<usize>, Value),
    key_slot: Option<usize>,
    value_slot: Option<usize>,
) -> RecResult<Option<IrRef>> {
    if let Some(result) = js_absent_table(rec, leaf, receiver)? {
        return rec.kval(result).map(Some);
    }
    if let Some(result) = leaf.empty_lookup(runtime(rec), receiver.1) {
        // The brand and GC storage are still checked. Unlike a miss in a
        // populated table this needs neither a hash nor a guard on the key.
        let storage = js_table(rec, leaf, receiver)?;
        let count = js_table_len(rec, storage)?;
        let zero = rec.kint(0)?;
        rec.guard(IrOp::EQ, count, zero)?;
        return rec.kval(result).map(Some);
    }
    let Some(key_slot) = key_slot else {
        return Ok(None);
    };
    let key_now = rec.value(key_slot);
    let Some(probe) = leaf.collection_probe(runtime(rec), receiver.1, key_now) else {
        return js_hinted_text(rec, leaf, receiver, key_slot);
    };
    // A counter step inlines only a hit (its caller speculates on hits staying hits).
    if leaf == JsLeaf::MapIncrement && !probe.hit {
        return Ok(None);
    }
    let delete = matches!(leaf, JsLeaf::MapDelete | JsLeaf::SetDelete);
    let append = matches!(leaf, JsLeaf::MapSet | JsLeaf::SetAdd) && !probe.hit;
    let [stride, key_offset, value_offset, hash_offset] = probe.entry_layout;
    let word = match super::js::bigint::classify(rec, key_now) {
        Some(super::js::bigint::Big::Word(n)) => Some(n),
        Some(super::js::bigint::Big::Wide) => return Ok(None),
        None => None,
    };
    // An integral float is the int key it normalizes to (`collection_probe` admits one only in
    // the immediate int range); the trace converts it under a guard.
    let int_key = key_now.is_int() || key_now.is_float() && key_now.as_f64().fract() == 0.0;
    let matching = if word.is_some() {
        TableProbeMatch::Hash
    } else if key_now.is_str() {
        TableProbeMatch::Exact
    } else {
        TableProbeMatch::Identity
    };
    let Some(layout) = TableProbeLayout::new(stride, key_offset, hash_offset, matching, delete || append) else {
        return Ok(None);
    };

    // Prepare an argument that may box a wide integer before taking live table pointers.
    let value = if leaf == JsLeaf::MapSet {
        Some(match value_slot {
            Some(slot) => value_ref(rec, slot)?,
            None => rec.kval(Value::UNDEFINED)?,
        })
    } else { None };
    let storage = js_table(rec, leaf, receiver)?;
    // `map.delete(map.keys().next().value)`: the key this trace read at the head, nothing
    // having touched the table since, is the oldest entry; it goes without a probe.
    // The key is the stored one itself, so a hash-decided `BigInt` needs no check either.
    if delete && probe.hit && front_key_is(rec, storage, key_slot)? {
        helpers::call(rec, helpers::natives::JS_TABLE_DELETE_FRONT, &[storage])?;
        return Ok(Some(IrBuf::kbool(true)));
    }
    let header = rec.emit(IrOp::FREF, IrType::PTR, storage.0, Field::HdrType as u16)?;
    let [mask, slots, entries] = probe.table_layout;
    let mask = js_probe_load(rec, header, mask, IrType::I64)?;
    let zero = ki64(rec, 0)?;
    rec.guard(IrOp::NE, mask, zero)?;
    let slots = js_probe_load(rec, header, slots, IrType::PTR)?;
    let entries = js_probe_load(rec, header, entries, IrType::PTR)?;

    let (multiplier, shift) = probe.hash_mix;
    let multiplier = ki64(rec, multiplier)?;
    // The word of a `BigInt` key; its object is boxed only to be stored (an append), so a
    // query BigInt that nothing stores need not be allocated.
    let (key, boxed, word) = match word {
        Some(n) => {
            let word = super::js::bigint::word_operand(rec, key_slot, n)?;
            let boxed = if append {
                let object = rec.get(key_slot)?;
                Some(rec.boxed(object)?)
            } else {
                None
            };
            (None, boxed, Some(word))
        }
        None => {
            let key = js_probe_number(rec, key_slot, key_now, int_key)?;
            let expected = if int_key { IrType::INT } else { super::value_type(key_now) };
            if rec.ty(key).base() != expected {
                return Ok(None);
            }
            if expected == IrType::OBJ {
                guard_not_bigint(rec, key)?;
            }
            (Some(key), Some(rec.boxed(key)?), None)
        }
    };
    let hash = if !key_now.is_str() {
        let raw = if let Some(word) = word {
            // `Key::js_bigint` of an inline `w`: `w + (w >> 63) * multiplier`, apart from
            // the ints' hashes.
            let count = ki64(rec, 63)?;
            let sign = rec.emit(IrOp::BSAR, IrType::I64, word.0, count.0)?;
            let high = rec.emit(IrOp::MUL, IrType::I64, sign.0, multiplier.0)?;
            let raw = rec.emit(IrOp::ADD, IrType::I64, word.0, high.0)?;
            let domain = ki64(rec, probe.bigint_domain)?;
            rec.emit(IrOp::BXOR, IrType::I64, raw.0, domain.0)?
        } else if int_key {
            widen(rec, key.expect("an int key"))?
        } else {
            // `get` has guarded the tag. Unlike a normalized JS number, these
            // objects' (and nonintegral floats') hash input is the complete tagged Value,
            // not its payload.
            let boxed = boxed.expect("a boxed key");
            rec.emit(IrOp::CONV, IrType::I64, boxed.0, conv_mode(IrType::VAL, IrType::I64))?
        };
        let shift = ki64(rec, shift)?;
        let mixed = rec.emit(IrOp::MUL, IrType::I64, raw.0, multiplier.0)?;
        let high = rec.emit(IrOp::BSHR, IrType::I64, mixed.0, shift.0)?;
        rec.emit(IrOp::BXOR, IrType::I64, mixed.0, high.0)?
    } else {
        let key = key.expect("a string key");
        let hash = rec.emit(IrOp::FLOAD, IrType::I64, key.0, Field::StrHash as u16)?;
        let uncached = ki64(rec, -1)?;
        rec.guard(IrOp::NE, hash, uncached)?;
        hash
    };

    let layout = k32(rec, layout.bits())?;
    // A hash-decided probe reads no key: pass a constant, which keeps the query unboxed.
    let probed = match (word, boxed) {
        (None, Some(boxed)) => boxed,
        _ => rec.kval(Value::UNBOUND)?,
    };
    let args = rec.emit(IrOp::CARG, IrType::NIL, slots.0, probed.0)?;
    let args = rec.emit(IrOp::CARG, IrType::NIL, args.0, hash.0)?;
    let args = rec.emit(IrOp::CARG, IrType::NIL, args.0, mask.0)?;
    let args = rec.emit(IrOp::CARG, IrType::NIL, args.0, layout.0)?;
    let pos = rec.emit(IrOp::TPROBE, IrType::I64.guarded(), entries.0, args.0)?;
    let entry_of = |rec: &mut Recorder, pos: IrRef| -> RecResult<IrRef> {
        let stride = ki64(rec, stride)?;
        let offset = rec.emit(IrOp::MUL, IrType::I64, pos.0, stride.0)?;
        rec.emit(IrOp::ADD, IrType::PTR, entries.0, offset.0)
    };
    if delete {
        guard_outcome(rec, if probe.hit { IrOp::GE } else { IrOp::LT }, pos, zero)?;
        if probe.hit {
            if let Some(word) = word {
                // The bucket's entry position, a `u32`.
                let two = ki64(rec, 2)?;
                let offset = rec.emit(IrOp::BSHL, IrType::I64, pos.0, two.0)?;
                let at = rec.emit(IrOp::ADD, IrType::PTR, slots.0, offset.0)?;
                let index = rec.emit(IrOp::XLOAD, IrType::U32, at.0, 2)?;
                let index = rec.emit(IrOp::CONV, IrType::I64, index.0, conv_mode(IrType::U32, IrType::I64))?;
                let entry = entry_of(rec, index)?;
                guard_bigint_entry(rec, entry, key_offset, word)?;
            }
            helpers::call(rec, helpers::natives::JS_TABLE_REMOVE, &[storage, pos])?;
        }
        return Ok(Some(IrBuf::kbool(probe.hit)));
    }
    if append {
        // A fill phase followed by overwrites should retrain on the first hot hit,
        // not probe once in the miss root and a second time in its side trace.
        guard_get_miss(rec, IrOp::LT, pos, zero)?;
        let object = receiver_object(rec, receiver)?;
        let boxed = boxed.expect("an appended key is boxed");
        helpers::call(rec, helpers::natives::JS_TABLE_APPEND, &[storage, boxed, value.unwrap_or(boxed), hash, pos])?;
        return Ok(Some(object));
    }
    let missing = ki64(rec, -1)?;
    if leaf == JsLeaf::MapIncrement {
        // The count one more than the int at the entry the hit found, stored there: the
        // outcome guard's snapshot is speculated (a miss refuses the site, which then takes
        // the native step for hit and miss alike); the others exit before the store.
        super::divisor::speculated_guard(rec, IrOp::NE, pos, missing)?;
        let entry = entry_of(rec, pos)?;
        if let Some(word) = word {
            guard_bigint_entry(rec, entry, key_offset, word)?;
        }
        let at = js_probe_address(rec, entry, value_offset)?;
        let old = rec.emit(IrOp::XLOAD, IrType::VAL, at.0, XLOAD_VALUE | XLOAD_WORD)?;
        let old = rec.emit(IrOp::UNBOX, IrType::INT.guarded(), old.0, 0)?;
        let one = rec.kint(1)?;
        let count = rec.emit(IrOp::ADDOV, IrType::INT.guarded(), old.0, one.0)?;
        rec.emit(IrOp::XSTORE, IrType::NIL, at.0, count.0)?;
        return Ok(Some(count));
    }
    if matches!(leaf, JsLeaf::MapHas | JsLeaf::SetHas) && word.is_none() {
        // An exact probe's position is the answer: hit and miss alike stay in the trace, and
        // a branch on it exits as a branch does.
        return rec.emit(IrOp::CMPNE, IrType::BOOL, pos.0, missing.0).map(Some);
    }
    if probe.hit {
        guard_outcome(rec, IrOp::NE, pos, missing)?;
        if let Some(word) = word {
            let entry = entry_of(rec, pos)?;
            guard_bigint_entry(rec, entry, key_offset, word)?;
        }
    } else if leaf == JsLeaf::MapGet {
        // Only a newly present key reaches the retrain exit; ambiguous equality has
        // already exited through TPROBE's own guard.
        guard_get_miss(rec, IrOp::EQ, pos, missing)?;
        return rec.kval(Value::UNDEFINED).map(Some);
    } else {
        guard_outcome(rec, IrOp::EQ, pos, missing)?;
    }
    if matches!(leaf, JsLeaf::MapHas | JsLeaf::SetHas) {
        return rec.constant(Value::from_bool(probe.hit)).map(Some);
    }

    if leaf == JsLeaf::SetAdd {
        // Adding an existing member neither replaces its key nor moves it in insertion order.
        return receiver_object(rec, receiver).map(Some);
    }
    let entry = entry_of(rec, pos)?;
    let at = js_probe_address(rec, entry, value_offset)?;
    if leaf == JsLeaf::MapGet {
        return rec.emit(IrOp::XLOAD, IrType::VAL, at.0, XLOAD_VALUE | XLOAD_WORD).map(Some);
    }

    let object = receiver_object(rec, receiver)?;
    let value = value.expect("Map.set value");
    // An `XSTORE` of a `flt` writes raw binary64 bits (jit-ir.md §2); the entry holds a `Value`.
    let value = if rec.ty(value) == IrType::FLT { rec.boxed(value)? } else { value };
    rec.emit(IrOp::XSTORE, IrType::NIL, at.0, value.0)?;
    if !crate::opt::mem::immediate_value(rec.ir(), value) {
        rec.emit(IrOp::OBAR, IrType::NIL, storage.0, 0)?;
    }
    Ok(Some(object))
}

/// `get`/`has` of a string key the table's hint answers (`JsLeaf::hinted_text`): a key built
/// afresh for each lookup (a template literal), whose hash is not cached, or a distinct copy
/// of the stored key, which the hash-decided probe leaves to the helper. The trace reads the
/// hinted entry, guards its key a string equal to the query by content ([`str_equal`], inline
/// for short Latin-1 keys), and reads its value. Another hint or a changed entry leaves the
/// trace, whose side trace takes the helper.
fn js_hinted_text(
    rec: &mut Recorder,
    leaf: JsLeaf,
    receiver: (Option<usize>, Value),
    key_slot: usize,
) -> RecResult<Option<IrRef>> {
    let key_now = rec.value(key_slot);
    let Some(stored_now) = leaf.hinted_text(runtime(rec), receiver.1, key_now) else {
        return Ok(None);
    };
    let query = rec.get(key_slot)?;
    if !matches!(rec.ty(query).base(), IrType::STR | IrType::VAL) {
        return Ok(None);
    }
    let query = slice_typed(rec, query, IrType::STR)?;
    let storage = js_table(rec, leaf, receiver)?;
    let header = rec.emit(IrOp::FREF, IrType::PTR, storage.0, Field::HdrType as u16)?;
    let at = js_probe_address(rec, header, JsLeaf::TABLE_HINT_POS_OFFSET)?;
    // Width code 2: a `u32`.
    let pos = rec.emit(IrOp::XLOAD, IrType::U32, at.0, 2)?;
    let none = ir_ok(rec.ir().k32(IrType::U32, JsLeaf::TABLE_NO_HINT))?;
    rec.guard(IrOp::NE, pos, none)?;
    let pos = rec.emit(IrOp::CONV, IrType::I64, pos.0, conv_mode(IrType::U32, IrType::I64))?;
    let entries = js_probe_load(rec, header, JsLeaf::TABLE_ENTRIES_OFFSET, IrType::PTR)?;
    let [stride, key_offset, value_offset, _] = JsLeaf::ITERATOR_ENTRY_LAYOUT;
    let stride = ki64(rec, stride)?;
    let offset = rec.emit(IrOp::MUL, IrType::I64, pos.0, stride.0)?;
    let entry = rec.emit(IrOp::ADD, IrType::PTR, entries.0, offset.0)?;
    let at = js_probe_address(rec, entry, key_offset)?;
    let stored = rec.emit(IrOp::XLOAD, IrType::VAL, at.0, XLOAD_VALUE | XLOAD_WORD)?;
    let stored = rec.emit(IrOp::UNBOX, IrType::STR.guarded(), stored.0, 0)?;
    let [x, y] = str_equal(rec, (stored, stored_now), (query, key_now))?;
    rec.guard(IrOp::EQ, x, y)?;
    if leaf != JsLeaf::MapGet {
        return rec.constant(Value::TRUE).map(Some);
    }
    let at = js_probe_address(rec, entry, value_offset)?;
    rec.emit(IrOp::XLOAD, IrType::VAL, at.0, XLOAD_VALUE | XLOAD_WORD).map(Some)
}

/// The key in register `slot` (whose value is `now`) in its table form: a `flt` whose value
/// is an int now becomes that int (guarded integral and in range, `-0` as `0`, as
/// SameValueZero normalizes it), and one that is a nonintegral float now stays one, guarded
/// neither NaN nor integral (an integral float, an infinity included, is another key form).
fn js_probe_number(rec: &mut Recorder, slot: usize, now: Value, int_key: bool) -> RecResult<IrRef> {
    let mut key = rec.get(slot)?;
    if rec.ty(key).base() == IrType::VAL {
        // A key loaded untyped (an array item, a property) is guarded to its observed kind.
        key = slice_typed(rec, key, super::value_type(now))?;
    }
    if rec.ty(key).base() != IrType::FLT {
        return Ok(key);
    }
    if int_key {
        return rec.emit(IrOp::CONV, IrType::INT.guarded(), key.0, conv_mode(IrType::FLT, IrType::INT));
    }
    if now.is_float() {
        // IEEE `==` fails for NaN; an integral float or an infinity equals its truncation.
        rec.guard(IrOp::EQ, key, key)?;
        let truncated = rec.emit(IrOp::FPMATH, IrType::FLT, key.0, FPM_TRUNC)?;
        rec.guard(IrOp::NE, key, truncated)?;
    }
    Ok(key)
}

/// Guards that the `obj` key `key` is no `BigInt` (nor an `int` subclass instance): its
/// header's immutable kind. Any other `obj` is the same table key only as itself, so its
/// boxed bits are its hash input and bit equality decides the probe.
fn guard_not_bigint(rec: &mut Recorder, key: IrRef) -> RecResult<()> {
    let header = rec.emit(IrOp::FREF, IrType::PTR, key.0, Field::HdrType as u16)?;
    let offset = ki64(rec, GcHeader::KIND_OFFSET as i64)?;
    let at = rec.emit(IrOp::ADD, IrType::PTR, header.0, offset.0)?;
    let kind = rec.emit(IrOp::XLOAD, IrType::U8, at.0, XLOAD_READONLY)?;
    let bigint = ir_ok(rec.ir().k32(IrType::U8, abi::ObjKind::BigInt as u32))?;
    rec.guard(IrOp::NE, kind, bigint)
}

/// Guards that the table entry at `entry`, the first with a word-sized `BigInt` query's hash,
/// holds that `BigInt` (`word`): any other key (a hash collision) leaves the trace.
fn guard_bigint_entry(rec: &mut Recorder, entry: IrRef, key_offset: i64, word: IrRef) -> RecResult<()> {
    let at = js_probe_address(rec, entry, key_offset)?;
    let stored = rec.emit(IrOp::XLOAD, IrType::VAL, at.0, XLOAD_VALUE | XLOAD_WORD)?;
    let stored = rec.emit(IrOp::UNBOX, IrType::OBJ.guarded(), stored.0, 0)?;
    let stored = super::js::bigint::stored_word(rec, stored)?;
    rec.guard(IrOp::EQ, stored, word)
}

/// The first key (with `values`, its value) of a guarded Map/Set table, as a fresh iterator's
/// first `next().value`, without the iterator or its result. For a table `empty` now the live
/// count is guarded zero and the result is `undefined`; otherwise it is guarded nonzero and
/// the entry at the table's head is read: no live entry precedes the head, which names a live
/// entry while any is.
pub(super) fn js_table_first(rec: &mut Recorder, table: IrRef, values: bool, empty: bool) -> RecResult<IrRef> {
    let header = rec.emit(IrOp::FREF, IrType::PTR, table.0, Field::HdrType as u16)?;
    let count = js_probe_load(rec, header, JsLeaf::TABLE_LIVE_OFFSET, IrType::I64)?;
    let zero = ki64(rec, 0)?;
    if empty {
        rec.guard(IrOp::EQ, count, zero)?;
        return rec.kval(Value::UNDEFINED);
    }
    rec.guard(IrOp::NE, count, zero)?;
    let head = js_probe_load(rec, header, JsLeaf::TABLE_HEAD_OFFSET, IrType::I64)?;
    let entries = js_probe_load(rec, header, JsLeaf::TABLE_ENTRIES_OFFSET, IrType::PTR)?;
    let [stride, key_offset, value_offset, _] = JsLeaf::ITERATOR_ENTRY_LAYOUT;
    let stride = ki64(rec, stride)?;
    let offset = rec.emit(IrOp::MUL, IrType::I64, head.0, stride.0)?;
    let entry = rec.emit(IrOp::ADD, IrType::PTR, entries.0, offset.0)?;
    let at = js_probe_address(rec, entry, if values { value_offset } else { key_offset })?;
    rec.emit(IrOp::XLOAD, IrType::VAL, at.0, XLOAD_VALUE | XLOAD_WORD)
}

/// Whether slot `slot` holds the key [`js_table_first`] read at the head of `table` (that
/// load, or an unboxing of it) with no call that may write a table (`CALLS`, `CALLA`, `CALLG`)
/// since: the oldest live key now.
fn front_key_is(rec: &mut Recorder, table: IrRef, slot: usize) -> RecResult<bool> {
    let mut key = rec.get(slot)?;
    let ir = rec.ir();
    if !key.is_const() && ir.op(key) == IrOp::UNBOX {
        key = IrRef(ir.ins(key).op1);
    }
    if key.is_const() || ir.op(key) != IrOp::XLOAD || ir.ty(key).base() != IrType::VAL {
        return Ok(false);
    }
    if ir.inst_refs().skip_while(|&r| r <= key).any(|r| matches!(ir.op(r), IrOp::CALLS | IrOp::CALLA | IrOp::CALLG)) {
        return Ok(false);
    }
    let ins = |r: u16| ir.ins(IrRef(r));
    let op = |r: u16| if IrRef(r).is_const() { IrOp::KINT } else { ir.op(IrRef(r)) };
    let constant = |r: u16| ir.const_raw(IrRef(r)).map(|bits| bits as i64);
    // `address + offset` with a constant offset, or the address itself for offset 0 (folded).
    let offset_from = |address: u16, offset: i64| -> Option<u16> {
        if op(address) == IrOp::ADD && constant(ins(address).op2) == Some(offset) {
            Some(ins(address).op1)
        } else {
            (offset == 0).then_some(address)
        }
    };
    // A word of the table's header at `field`: `XLOAD (ADD (FREF table) field)`.
    let table_word = |load: u16, field: i64| {
        op(load) == IrOp::XLOAD
            && offset_from(ins(load).op1, field).is_some_and(|base| op(base) == IrOp::FREF && ins(base).op1 == table.0)
    };
    let [stride, key_offset, _, _] = JsLeaf::ITERATOR_ENTRY_LAYOUT;
    let Some(entry) = offset_from(ins(key.0).op1, key_offset) else { return Ok(false) };
    if op(entry) != IrOp::ADD {
        return Ok(false);
    }
    let (entries, scaled) = (ins(entry).op1, ins(entry).op2);
    // `head * stride`, or the shift a power-of-two stride folds to.
    let head = match op(scaled) {
        IrOp::MUL if constant(ins(scaled).op2) == Some(stride) => ins(scaled).op1,
        IrOp::BSHL if constant(ins(scaled).op2) == Some(i64::from(stride.trailing_zeros())) => ins(scaled).op1,
        _ => return Ok(false),
    };
    Ok(table_word(entries, JsLeaf::TABLE_ENTRIES_OFFSET) && table_word(head, JsLeaf::TABLE_HEAD_OFFSET))
}

/// `size` of an exact Map/Set's guarded table. Entry indices are u32, so its
/// live count fits an immediate and needs no integer range guard or boxing call.
pub(super) fn js_table_len(rec: &mut Recorder, table: IrRef) -> RecResult<IrRef> {
    let header = rec.emit(IrOp::FREF, IrType::PTR, table.0, Field::HdrType as u16)?;
    let count = js_probe_load(rec, header, JsLeaf::TABLE_LIVE_OFFSET, IrType::I64)?;
    rec.emit(IrOp::CONV, IrType::INT, count.0, conv_mode(IrType::I64, IrType::INT))
}

fn js_probe_load(rec: &mut Recorder, ptr: IrRef, offset: i64, ty: IrType) -> RecResult<IrRef> {
    let at = js_probe_address(rec, ptr, offset)?;
    rec.emit(IrOp::XLOAD, ty, at.0, XLOAD_WORD)
}

fn js_probe_address(rec: &mut Recorder, ptr: IrRef, offset: i64) -> RecResult<IrRef> {
    let offset = ki64(rec, offset)?;
    rec.emit(IrOp::ADD, IrType::PTR, ptr.0, offset.0)
}

struct DictProbe {
    index: IrRef,
    entries: IrRef,
    indices: IrRef,
    slots: IrRef,
    mode: u8,
    layout: DictProbeLayout,
    value: Option<Value>,
}

/// [`guard_dict_miss`] for a `dict.get` that misses: in a root loop its guards share one
/// snapshot flagged `SNAP_DICT_GET_MISS`, as [`guard_absent`]'s does, so a table that is
/// filled, then updated, re-trains the loop once instead of growing a side trace.
pub(super) fn guard_dict_get_miss(rec: &mut Recorder, receiver: IrRef, dict: Gc<Dict>, slot: usize) -> RecResult<bool> {
    if rec.side || rec.entry || rec.stitch {
        return guard_dict_miss(rec, receiver, dict, slot);
    }
    rec.take_snapshot(rec.pc, crate::ir::snap::SNAP_DICT_GET_MISS)?;
    rec.needsnap = false;
    let proved = guard_dict_miss(rec, receiver, dict, slot);
    rec.needsnap = true;
    proved
}

/// Checks a dynamic own-key miss without pinning the receiver's shape. For compact
/// objects the probe follows the live template, not the one seen while recording.
pub(super) fn guard_dict_miss(rec: &mut Recorder, receiver: IrRef, dict: Gc<Dict>, slot: usize) -> RecResult<bool> {
    let key = rec.value(slot);
    let probe = if certified_detached(rec, dict) {
        detached_probe(rec, dict, receiver, (slot, key), 0, DictProbeKind::Absent)?
    } else {
        dict_probe(rec, dict, receiver, key, Some(slot), 0, DictProbeKind::Absent)?
    };
    Ok(probe.is_some())
}


/// Guard the table layout and the recorded outcome of its perturb probe. An
/// ambiguous comparison exits before the bytecode; deletion also needs the bucket.
fn dict_probe(
    rec: &mut Recorder,
    dict: Gc<Dict>,
    receiver: IrRef,
    key: Value,
    slot: Option<usize>,
    forbidden: u8,
    kind: DictProbeKind,
) -> RecResult<Option<DictProbe>> {
    emit_dict_probe(rec, dict, receiver, key, forbidden, kind, false, |rec| match slot {
        Some(slot) if key.is_bigint() => rec.get_val(slot),
        Some(slot) => rec.get(slot),
        None => rec.constant(key),
    })
}

/// `key_ref` is evaluated only if the recorded table supports an identity probe. For a
/// heap int keep its original boxed word: equality of two *different* ints with the same
/// hash cannot be decided by identity and must exit before any write.
fn emit_dict_probe(
    rec: &mut Recorder,
    dict: Gc<Dict>,
    receiver: IrRef,
    key: Value,
    forbidden: u8,
    kind: DictProbeKind,
    detached_table: bool,
    key_ref: impl FnOnce(&mut Recorder) -> RecResult<IrRef>,
) -> RecResult<Option<DictProbe>> {
    let compact_miss = kind == DictProbeKind::Absent && dict.shape.get() != 0;
    let table = if compact_miss {
        dict::inline_key_owner(dict).and_then(dict::frozen_storage).expect("compact literal template")
    } else {
        dict
    };
    // A JS symbol hashes by identity: the trace probes the constant key with its hash.
    let mut symbol_hash = None;
    let shape = if detached_table { dict::detached_named_probe_layout(table, key) }
        else if key.is_obj() && dict.shape.get() == 0 {
            dict::symbol_probe_layout(runtime(rec), table, key).map(|(mode, slots, previous, hash)| {
                symbol_hash = Some(hash);
                (mode, slots, previous)
            })
        }
        else { dict::identity_probe_layout(table, key) };
    let Some((mode, slots, previous)) = shape else {
        return Ok(None);
    };
    if mode & forbidden != 0 || previous.is_none() != (kind == DictProbeKind::Absent) {
        return Ok(None);
    }
    let Some(layout) = DictProbeLayout::for_table(slots, mode & dict::MODE_GENERAL != 0, kind)
    else {
        return Ok(None);
    };
    if key.is_bigint() && Gc::<objects::int::BigInt>::exact(key).and_then(|key| key.inline()).is_none() {
        return Ok(None);
    }
    let key_ref = key_ref(rec)?;
    if symbol_hash.is_some() && !key_ref.is_const() {
        // Only a constant symbol (its identity guarded) has the hash computed here.
        return Ok(None);
    }
    if key.is_bigint() && rec.ty(key_ref).base() == IrType::I64 && kind != DictProbeKind::Absent {
        // Re-boxing this SSA word cannot reproduce a stored heap key's identity.
        return Ok(None);
    }
    let minus_one = ki64(rec, -1)?;
    let hash = if let Some(hash) = symbol_hash {
        ki64(rec, hash)?
    } else if key.is_int() {
        rec.emit(
            IrOp::CONV,
            IrType::I64,
            key_ref.0,
            conv_mode(IrType::INT, IrType::I64),
        )?
    } else if key.is_bigint() {
        let sign_bit = ki64(rec, 63)?;
        let (raw, sign) = if rec.ty(key_ref).base() == IrType::I64 {
            (key_ref, rec.emit(IrOp::BSAR, IrType::I64, key_ref.0, sign_bit.0)?)
        } else {
            let object = slice_typed(rec, key_ref, IrType::BIGINT)?;
            let [low, high] = inline_int_words(rec, object)?;
            let sign = rec.emit(IrOp::BSAR, IrType::I64, low.0, sign_bit.0)?;
            rec.guard(IrOp::EQ, high, sign)?;
            (low, sign)
        };
        let hash = wide_key_hash(rec, raw, sign)?;
        if objects::int::to_i64(key).is_some_and(|n| n % objects::hashing::MODULUS == -1) {
            rec.guard(IrOp::EQ, hash, minus_one)?;
            ki64(rec, -2)?
        } else {
            hash
        }
    } else {
        rec.emit(IrOp::FLOAD, IrType::I64, key_ref.0, Field::StrHash as u16)?
    };
    // An uncached string or an unexpected reserved hash takes the slow path.
    rec.guard(IrOp::NE, hash, minus_one)?;
    let receiver = if compact_miss {
        // A nonzero shape guarantees an embedded, exact-string key table on the owner.
        guard_inline_template(rec, receiver)?;
        rec.emit(IrOp::FLOAD, IrType::OBJ.guarded(), receiver.0, Field::DictLiteralOwner as u16)?
    } else {
        let loaded_mode = rec.emit(IrOp::FLOAD, IrType::U8, receiver.0, Field::DictMode as u16)?;
        let expected_mode = ir_ok(rec.ir().k32(IrType::U8, u32::from(mode)))?;
        rec.guard(IrOp::EQ, loaded_mode, expected_mode)?;
        receiver
    };
    let detached = if detached_table {
        let tail = rec.emit(IrOp::FREF, IrType::PTR, receiver.0, Field::DictLiteralOwner as u16)?;
        let table = js_probe_load(rec, tail, 0, IrType::PTR)?;
        let null = kptr(rec, 0)?;
        rec.guard(IrOp::NE, table, null)?;
        Some(table)
    } else { None };
    let member = |rec: &mut Recorder, field: Field| {
        let ty = field.kind().ir_type();
        if let Some(table) = detached {
            js_probe_load(rec, table, i64::from(field.offset()) - size_of::<Dict>() as i64, ty)
        } else {
            rec.emit(IrOp::FLOAD, ty, receiver.0, field as u16)
        }
    };
    let slots = member(rec, Field::DictSlots)?;
    let (lower, upper) = layout.slot_bounds();
    let upper = ki64(rec, upper)?;
    rec.guard(IrOp::ULE, slots, upper)?;
    // Smaller tables (including clear()) may have narrower indices or no buffer at all.
    let lower = ki64(rec, lower)?;
    rec.guard(IrOp::UGT, slots, lower)?;
    let one = ki64(rec, 1)?;
    let mask = rec.emit(IrOp::SUB, IrType::I64, slots.0, one.0)?;
    let boxed = if kind == DictProbeKind::Absent && rec.ty(key_ref).base() == IrType::I64 {
        // On a miss probe *any* equal hash must exit, whether or not the keys are
        // identical. No live entry holds MISSING, so the hash check decides it without
        // allocating a temporary BigInt for the identity check.
        kval(rec, Value::MISSING)?
    } else {
        rec.boxed(key_ref)?
    };
    let flags = ir_ok(rec.ir().k32(IrType::U32, layout.bits()))?;
    let entries = member(rec, Field::DictEntries)?;
    let indices = member(rec, Field::DictIndices)?;
    let args = rec.emit(IrOp::CARG, IrType::NIL, indices.0, boxed.0)?;
    let args = rec.emit(IrOp::CARG, IrType::NIL, args.0, hash.0)?;
    let args = rec.emit(IrOp::CARG, IrType::NIL, args.0, mask.0)?;
    let args = rec.emit(IrOp::CARG, IrType::NIL, args.0, flags.0)?;
    let index = rec.emit(IrOp::DPROBE, IrType::I64.guarded(), entries.0, args.0)?;
    Ok(Some(DictProbe {
        index,
        entries,
        indices,
        slots,
        mode,
        layout,
        value: previous,
    }))
}

/// CPython's signed reduction by 2**61 - 1 before the reserved -1 remapping. The first
/// fold is at most modulus + 3, so the carry of `fold + 1` supplies the final subtraction:
/// `(fold + carry) & modulus`. No integer division or sign-dependent guard.
fn wide_key_hash(rec: &mut Recorder, raw: IrRef, sign: IrRef) -> RecResult<IrRef> {
    let mask = ki64(rec, objects::hashing::MODULUS)?;
    let digits = ki64(rec, 61)?;
    let one = ki64(rec, 1)?;
    let mag = rec.emit(IrOp::ABS, IrType::I64, raw.0, 0)?;
    let low = rec.emit(IrOp::BAND, IrType::I64, mag.0, mask.0)?;
    let high = rec.emit(IrOp::BSHR, IrType::I64, mag.0, digits.0)?;
    let fold = rec.emit(IrOp::ADD, IrType::I64, low.0, high.0)?;
    let next = rec.emit(IrOp::ADD, IrType::I64, fold.0, one.0)?;
    let carry = rec.emit(IrOp::BSHR, IrType::I64, next.0, digits.0)?;
    let adjusted = rec.emit(IrOp::ADD, IrType::I64, fold.0, carry.0)?;
    let residue = rec.emit(IrOp::BAND, IrType::I64, adjusted.0, mask.0)?;
    let signed = rec.emit(IrOp::BXOR, IrType::I64, residue.0, sign.0)?;
    rec.emit(IrOp::SUB, IrType::I64, signed.0, sign.0)
}

fn dict_entry_word(rec: &mut Recorder, entry: IrRef, layout: DictProbeLayout) -> RecResult<IrRef> {
    let stride = ki64(rec, 2 + i64::from(layout.general))?;
    rec.emit(IrOp::MUL, IrType::I64, entry.0, stride.0)
}

fn store_dict_field(
    rec: &mut Recorder,
    receiver: IrRef,
    field: Field,
    value: IrRef,
) -> RecResult<()> {
    let address = rec.emit(IrOp::FREF, IrType::PTR, receiver.0, field as u16)?;
    rec.emit(IrOp::FSTORE, IrType::NIL, address.0, value.0)?;
    Ok(())
}

fn adjust_dict_field(
    rec: &mut Recorder,
    receiver: IrRef,
    field: Field,
    delta: i64,
) -> RecResult<()> {
    let count = rec.emit(IrOp::FLOAD, IrType::I64, receiver.0, field as u16)?;
    let delta = ki64(rec, delta)?;
    let count = rec.emit(IrOp::ADD, IrType::I64, count.0, delta.0)?;
    store_dict_field(rec, receiver, field, count)
}

/// Emits the write barrier for one physical entry. The checked boxed form is needed only
/// when the runtime tag is unknown: `BOX` of a typed immediate cannot introduce an edge.
pub(super) fn item_barrier(rec: &mut Recorder, owner: IrRef, index: IrRef, value: IrRef) -> RecResult<()> {
    let ir = rec.ir();
    if crate::opt::mem::immediate_value(ir, value) {
        return Ok(());
    }
    // A dict subclass (including JS constructor receivers) is guarded by
    // class version but tagged OBJ. ABAR selects its range helper from the
    // exact owner tag; use the whole-owner barrier for this representation.
    if ir.ty(owner).base() == IrType::OBJ {
        rec.emit(IrOp::OBAR, IrType::NIL, owner.0, 0)?;
        return Ok(());
    }
    let dynamic = ir.ty(value).base() == IrType::VAL
        && !value.is_const()
        && (ir.op(value) != IrOp::BOX || ir.ty(value).is_phi());
    let slot = if dynamic {
        rec.emit(IrOp::CARG, IrType::NIL, index.0, value.0)?
    } else {
        index
    };
    rec.emit(IrOp::ABAR, IrType::NIL, owner.0, slot.0)?;
    Ok(())
}

/// `SET_ITEM`/`SET_ITEM_K`: an exact list at an immediate int in range (`ASTORE` + `ABAR`),
/// a receiver with the base dict slot, or a native slot with a non-reentrant trace body.
pub(super) fn set_item(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let object = rec.value(insn.b);
    let Some((key, constant)) = item_key(rec, insn) else {
        return generic::callg(rec, insn);
    };
    if constant
        && let Some(list) = Gc::<List>::exact(object)
        && !list::has_holes(list)
        && let Some(slice) = Gc::<objects::slice::Slice>::downcast(key)
    {
        let (start, stop, step) = objects::slice::parts(slice);
        if step.is_none() && list::unit_part(start) && list::unit_part(stop) {
            let target = value_ref(rec, insn.b)?;
            let value = value_ref(rec, insn.a)?;
            let a = rec.constant(start)?;
            let b = rec.constant(stop)?;
            if fuse_reverse_store(
                rec,
                target,
                value,
                insn.next,
                [(a, start), (b, stop)],
                list::len(list),
            )? {
                return Ok(());
            }
        }
    }
    let list_hit = Gc::<List>::exact(object)
        .filter(|&list| !list::has_holes(list))
        .map(list::len)
        .filter(|&len| key.is_int() && position(key.as_int(), len).is_some());
    if let Some(len_now) = list_hit {
        let receiver = rec.get(insn.b)?;
        let index = int_key(rec, insn, key, constant)?;
        let value = value_ref(rec, insn.a)?;
        guard_dense_list(rec, receiver)?;
        let (at, index) = item_ref(rec, Seq::List, receiver, index, len_now)?;
        rec.emit(IrOp::ASTORE, IrType::NIL, at.0, value.0)?;
        return item_barrier(rec, receiver, index, value);
    }
    let rhs = rec.value(insn.a);
    if key.is_int()
        && rhs.is_int()
        && u8::try_from(rhs.as_int()).is_ok()
        && runtime(rec).is_exact(object, BuiltinType::ByteArray)
        && let Some(len_now) = objects::bytes::len(object)
        && position(key.as_int(), len_now).is_some()
        && let Some(receiver) = heap_ref(rec, insn.b)?
    {
        guard_type_is(rec, receiver, runtime(rec).ty(BuiltinType::ByteArray))?;
        let key = int_key(rec, insn, key, constant)?;
        let len = bytes_len(rec, receiver, BuiltinType::ByteArray)?;
        let index = checked_index(rec, len, key, len_now)?;
        let value = rec.get(insn.a)?;
        let raw = rec.emit(
            IrOp::CONV,
            IrType::I64,
            value.0,
            conv_mode(IrType::INT, IrType::I64),
        )?;
        let max = ki64(rec, 255)?;
        rec.guard(IrOp::ULE, raw, max)?;
        let byte = rec.emit(
            IrOp::CONV,
            IrType::U8,
            raw.0,
            conv_mode(IrType::I64, IrType::U8),
        )?;
        let at = bytearray_at(rec, receiver, index)?;
        rec.emit(IrOp::XSTORE, IrType::NIL, at.0, byte.0)?;
        return Ok(());
    }
    if buffer_word_item(rec, insn, key, constant, Slot::SetItem)? {
        return Ok(());
    }
    // A key `lookup_fast` can probe is one `set_fast` stores without Python.
    if let Some(setter) = python_dunder(runtime(rec), object, Slot::SetItem, 3) {
        let receiver = heap_ref(rec, insn.b)?.ok_or(Abort("call into Python: __setitem__"))?;
        guard_type_version(rec, receiver, runtime(rec).type_of(object).version.get())?;
        let key = key_operand(rec, insn, key, constant)?;
        let value = value_ref(rec, insn.a)?;
        return rec.push_above_frame(setter, &[receiver, key, value], AboveResult::Discard);
    }
    let rt = runtime(rec);
    if let Some(dict) = overwrite_slot(rt, object, key)
        && (key.is_int() || key.is_str())
    {
        // A native `__setitem__` whose overwrite is dict's (an `OrderedDict`'s), on a key
        // present now: the class version pins the setter, the probe guards the hit.
        let receiver = guard_dict(rec, insn.b, dict)?;
        let value = value_ref(rec, insn.a)?;
        if !matches!(rec.ir().ty(value).base(), IrType::VAL | IrType::OBJ)
            && let Some(found) = item_entry(rec, dict, receiver, key, (!constant).then_some(insn.c), true)?
        {
            return store_entry(rec, receiver, found, value);
        }
    }
    let Some(dict) = dict_slot(rt, object, Slot::SetItem)
        .filter(|&dict| dict::lookup_fast(rt, dict, key).is_some())
    else {
        let ty = rt.type_of(object);
        if ty.version.get() != 0
            && let Some(setter) = ty.slot(Slot::SetItem)
            && calls::may_trace_native(rec, setter)
            && let Some(receiver) = heap_ref(rec, insn.b)?
        {
            guard_type_version(rec, receiver, ty.version.get())?;
            let key = key_operand(rec, insn, key, constant)?;
            let value = value_ref(rec, insn.a)?;
            calls::trace_slot(rec, setter, object, &[receiver, key, value])?;
            return Ok(());
        }
        return generic::callg(rec, insn);
    };
    let receiver = guard_dict(rec, insn.b, dict)?;
    let value = value_ref(rec, insn.a)?;
    if constant && store_named_entry(rec, dict, receiver, key, insn.a, value)? {
        return Ok(());
    }
    if constant && let Some(template) = dict::lookup_transition(runtime(rec), dict, key) {
        return add_dict_key(rec, receiver, template, value);
    }
    // Both a generic boxed value and the generic heap-object tag can hold a lazy import.
    let plain = !matches!(rec.ir().ty(value).base(), IrType::VAL | IrType::OBJ);
    if plain
        && let Some(found) = item_entry(
            rec,
            dict,
            receiver,
            key,
            (!constant).then_some(insn.c),
            true,
        )?
    {
        // Re-emitting the probe lets the memory optimiser reuse the load's address/key
        // guard, but only if no intervening call/store could have invalidated them.
        return store_entry(rec, receiver, found, value);
    }
    let key = key_operand(rec, insn, key, constant)?;
    let result = helpers::call(rec, helpers::DICT_SET, &[receiver, key, value])?;
    let missing = kval(rec, Value::MISSING)?;
    rec.guard(IrOp::NE, result, missing)
}

/// The storage of the dict subclass instance `object` whose type's `__setitem__` is a native
/// marked [`objects::MethodDef::dict_overwrite`] (not dict's own), when `key` is present now
/// and the type has a version.
fn overwrite_slot(rt: &Rt, object: Value, key: Value) -> Option<Gc<Dict>> {
    let dict = Gc::<Dict>::downcast(object).filter(|dict| !object.is_kind(Kind::Dict) && dict.ty().version.get() != 0)?;
    let setter = dict.ty().slot(Slot::SetItem)?;
    let objects::descr::NativeEntry::Unbound { def, .. } = objects::descr::native_entry(setter)? else { return None };
    (def.dict_overwrite && dict::lookup_fast(rt, dict, key)?.is_some() && dict::watchers(dict) == 0).then_some(dict)
}

/// A Python constant subscript or JS named write to an existing string-key entry.
fn store_named_entry(
    rec: &mut Recorder, dict: Gc<Dict>, receiver: IrRef, key: Value, slot: usize, value: IrRef,
) -> RecResult<bool> {
    if !runtime(rec).is_lazy_import(rec.value(slot))
        && let Some(found) = guarded_str_entry(rec, dict, receiver, key)?
    {
        // A raw VAL input (e.g. a loop-carried float) must not silently become a
        // lazy import. Specialize its tag first; generic OBJ needs the flag check too.
        if let Some(typed) = plain_store_value(rec, slot, value)? {
            store_entry(rec, receiver, found, typed)?;
            return Ok(true);
        }
    }
    Ok(false)
}

fn plain_store_value(rec: &mut Recorder, slot: usize, value: IrRef) -> RecResult<Option<IrRef>> {
    let typed = if rec.ty(value).base() == IrType::VAL { rec.get(slot)? } else { value };
    if rec.ty(typed).base() == IrType::OBJ { guard_not_lazy(rec, typed)?; }
    Ok((rec.ty(typed).base() != IrType::VAL || typed.is_const()).then_some(typed))
}

fn guard_not_lazy(rec: &mut Recorder, object: IrRef) -> RecResult<()> {
    let class = rec.emit(IrOp::FLOAD, IrType::PTR, object.0, Field::HdrType as u16)?;
    let flags = rec.emit(IrOp::FLOAD, IrType::U32, class.0, Field::TypeFlags as u16)?;
    let mask = k32(rec, objects::TypeFlags::LAZY_IMPORT.bits())?;
    let lazy = rec.emit(IrOp::BAND, IrType::U32, flags.0, mask.0)?;
    let zero = k32(rec, 0)?;
    rec.guard(IrOp::EQ, lazy, zero)
}

/// A shaped constant-key Python subscript can skip hashing entirely. For ordinary dicts
/// keep the probe reusable across unrelated receivers instead of pinning a keys version.
fn item_entry(
    rec: &mut Recorder,
    dict: Gc<Dict>,
    receiver: IrRef,
    key: Value,
    slot: Option<usize>,
    store: bool,
) -> RecResult<Option<(IrRef, IrRef, Value)>> {
    if slot.is_none() && dict.shape.get() != 0 {
        guarded_str_entry(rec, dict, receiver, key)
    } else {
        first_probe(rec, dict, receiver, key, slot, store)
    }
}

/// Resolves a named access to the live value word and its physical entry index (for the
/// write barrier). A nonzero shape proves a slot at a constant offset on the current
/// receiver, **not** object identity. An ordinary table needs its unique version guard.
/// Neither guard admits watched dicts or dicts with lazy-import entries.
fn guarded_str_entry(
    rec: &mut Recorder,
    dict: Gc<Dict>,
    receiver: IrRef,
    key: Value,
) -> RecResult<Option<(IrRef, IrRef, Value)>> {
    let Some(text) = Gc::<Str>::exact(key) else {
        return Ok(None);
    };
    let shape = dict.shape.strings();
    let inline = shape != 0;
    if !inline && !dict.has_embedded_table() {
        return Ok(None);
    }
    let Some((entry_index, word_offset, previous)) = dict::str_entry_slot(runtime(rec), dict, text) else {
        return Ok(None);
    };
    let Ok(word_offset) = i64::try_from(word_offset) else {
        return Ok(None);
    };
    if inline {
        guard_string_shape(rec, receiver, shape)?;
    } else if !guard_dict_keys(rec, receiver, dict)? {
        return Ok(None);
    }
    let (op, field) = if inline {
        compact_values_field(shape & dict::DictShape::EXTERNAL_VALUES != 0)
    } else {
        (IrOp::FLOAD, Field::DictEntries)
    };
    let storage = rec.emit(op, IrType::PTR, receiver.0, field as u16)?;
    let index = ki64(rec, word_offset)?;
    let at = aref(rec, storage, index)?;
    let entry = ki64(rec, i64::from(entry_index))?;
    Ok(Some((at, entry, previous)))
}

fn compact_values_field(external: bool) -> (IrOp, Field) {
    if external { (IrOp::FLOAD, Field::DictExternalValues) }
    else { (IrOp::FREF, Field::DictInlineValues) }
}

/// The ordered string slots (including their absence) survive a symbol-only suffix.
pub(super) fn guard_string_shape(rec: &mut Recorder, receiver: IrRef, shape: u16) -> RecResult<()> {
    let bits = rec.emit(IrOp::FLOAD, IrType::U16, receiver.0, Field::DictShape as u16)?;
    let mask = ir_ok(rec.ir().k32(IrType::U16, u32::from(dict::DictShape::SYMBOL_SUFFIX - 1)))?;
    let strings = rec.emit(IrOp::BAND, IrType::U16, bits.0, mask.0)?;
    let expected = ir_ok(rec.ir().k32(IrType::U16, u32::from(shape)))?;
    rec.guard(IrOp::EQ, strings, expected)
}

/// Prove an own string is absent on a receiver whose metadata affects only symbol keys
/// or is the accessor descriptors its layout shares.
/// For a materialized table the certificate fixes no key positions.
pub(super) fn ordinary_named_miss(
    rec: &mut Recorder, receiver: IrRef, map: Gc<Dict>, key: Value,
) -> RecResult<bool> {
    if map.shape.strings() != 0 {
        guard_string_shape(rec, receiver, map.shape.strings())?;
    } else if let Some(owner) = dict::shared_layout_owner(map) {
        // The layout fixes the receiver's keys and its default prototype: writing an
        // override first gives the receiver descriptors of its own, clearing the mode.
        let mode = rec.emit(IrOp::FLOAD, IrType::U8, receiver.0, Field::DictMode as u16)?;
        let mode = rec.emit(IrOp::CONV, IrType::I64, mode.0, conv_mode(IrType::U8, IrType::I64))?;
        let buffer_bit = ki64(rec, i64::from(dict::MODE_BUFFERED_VALUES))?;
        let either = rec.emit(IrOp::BOR, IrType::I64, mode.0, buffer_bit.0)?;
        let shared = ki64(rec, i64::from(dict::SHARED_ACCESSOR_MODE | dict::MODE_BUFFERED_VALUES))?;
        rec.guard(IrOp::EQ, either, shared)?;
        let loaded = rec.emit(IrOp::FLOAD, IrType::VAL, receiver.0, Field::DictLiteralOwner as u16)?;
        let template = rec.kobj(owner)?;
        let template = rec.boxed(template)?;
        rec.guard(IrOp::EQ, loaded, template)?;
    } else {
        if !vm::js_runtime::learn_plain_table(runtime(rec), map) || map.keys_version.get() == dict::KEYS_UNCACHEABLE {
            return Ok(false);
        }
        guard_plain_table(rec, receiver)?;
        if dict::plain_layout(map) != 0
            && let Some(text) = Gc::<Str>::exact(key)
            && let Some(slots) = dict::named_indices(runtime(rec), text)
        {
            let index = named_layout_index(rec, receiver, slots)?;
            let absent = ir_ok(rec.ir().k32(IrType::U8, u32::from(dict::NAMED_ABSENT)))?;
            rec.guard(IrOp::EQ, index, absent)?;
        } else if dict_probe(rec, map, receiver, key, None, 0, DictProbeKind::Absent)?.is_none() {
            let key = rec.kobj(key)?;
            let actual = helpers::call(rec, helpers::DICT_LOOKUP, &[receiver, key])?;
            let missing = rec.kval(Value::MISSING)?;
            rec.guard(IrOp::EQ, actual, missing)?;
        }
    }
    Ok(true)
}

/// Use the same immutable projection for layout-dependent named hits and misses.
fn named_layout_index(rec: &mut Recorder, receiver: IrRef, slots: *const u8) -> RecResult<IrRef> {
    let layout = rec.emit(IrOp::FLOAD, IrType::U8, receiver.0, Field::DictPlainLayout as u16)?;
    let layout = rec.emit(IrOp::CONV, IrType::I64, layout.0, conv_mode(IrType::U8, IrType::I64))?;
    let projection = kptr(rec, slots.addr())?;
    let addr = rec.emit(IrOp::ADD, IrType::PTR, projection.0, layout.0)?;
    rec.emit(IrOp::XLOAD, IrType::U8, addr.0, 0)
}

fn guard_plain_table(rec: &mut Recorder, receiver: IrRef) -> RecResult<()> {
    let shape = rec.emit(IrOp::FLOAD, IrType::U16, receiver.0, Field::DictShape as u16)?;
    let plain = ir_ok(rec.ir().k32(IrType::U16, u32::from(dict::DictShape::PLAIN_TABLE)))?;
    rec.guard(IrOp::EQ, shape, plain)?;
    let version = rec.emit(IrOp::FLOAD, IrType::U32, receiver.0, Field::DictKeysVersion as u16)?;
    let invalid = k32(rec, dict::KEYS_UNCACHEABLE)?;
    rec.guard(IrOp::NE, version, invalid)
}

/// A materialized dictionary's keys version belongs to one object. At a failed
/// guard's side entry, probe the live receiver instead of specializing on the next
/// object's version. Shared shapes and constant receivers still admit a fixed layout.
pub(super) fn specialize_dict_layout(rec: &Recorder, receiver: IrRef, dict: Gc<Dict>) -> bool {
    !rec.side || rec.count > 1 || receiver.is_const() || dict.shape.strings() != 0
}

/// Only a complete shape has a frozen template in the descriptor word.
pub(super) fn guard_inline_template(rec: &mut Recorder, receiver: IrRef) -> RecResult<()> {
    let shape = rec.emit(IrOp::FLOAD, IrType::U16, receiver.0, Field::DictShape as u16)?;
    let zero = ir_ok(rec.ir().k32(IrType::U16, 0))?;
    rec.guard(IrOp::NE, shape, zero)?;
    let suffix = ir_ok(rec.ir().k32(IrType::U16, u32::from(dict::DictShape::SYMBOL_SUFFIX)))?;
    rec.guard(IrOp::ULT, shape, suffix)
}

/// Guards the complete key layout (including absences) of a dict. Returns `false` for
/// tables with neither an inline shape nor a cacheable keys version.
pub(super) fn guard_dict_keys(rec: &mut Recorder, receiver: IrRef, dict: Gc<Dict>) -> RecResult<bool> {
    let shape = dict.shape.get();
    let (field, expected) = if shape != 0 {
        (Field::DictShape, ir_ok(rec.ir().k32(IrType::U16, u32::from(shape)))?)
    } else {
        let version = dict::keys_version(runtime_mut(rec), dict);
        if version == 0 {
            return Ok(false);
        }
        (Field::DictKeysVersion, k32(rec, version)?)
    };
    let loaded = rec.emit(IrOp::FLOAD, field.kind().ir_type(), receiver.0, field as u16)?;
    rec.guard(IrOp::EQ, loaded, expected)?;
    Ok(true)
}

/// A nonzero shape implies a fixed arity. Only an embedded table has a count field at
/// `DictUsed`: an arbitrary dict in the same trace slot can be inline or detached.
pub(super) fn dict_len(rec: &mut Recorder, receiver: IrRef, dict: Gc<Dict>) -> RecResult<IrRef> {
    if dict.shape.get() != 0 {
        guard_dict_keys(rec, receiver, dict)?;
        return ki64(rec, dict::len(dict) as i64);
    }
    if !dict.has_embedded_table() {
        return helpers::call(rec, helpers::shapes::DICT_LEN, &[receiver]);
    }
    let mode = rec.emit(IrOp::FLOAD, IrType::U8, receiver.0, Field::DictMode as u16)?;
    let mask = ir_ok(rec.ir().k32(IrType::U8, u32::from(dict::MODE_INLINE | dict::MODE_DETACHED)))?;
    let layout = rec.emit(IrOp::BAND, IrType::U8, mode.0, mask.0)?;
    let zero = ir_ok(rec.ir().k32(IrType::U8, 0))?;
    rec.guard(IrOp::EQ, layout, zero)?;
    rec.emit(IrOp::FLOAD, IrType::I64, receiver.0, Field::DictUsed as u16)
}

/// Loads a dict entry value word at `at` (`AREF`), typed and guarded as `int`/`flt` when
/// the recorded value `observed` is one so forwarded stores keep typed loop PHIs.
fn dict_entry_load(rec: &mut Recorder, at: IrRef, observed: Value) -> RecResult<IrRef> {
    let ty = if observed.is_int() {
        IrType::INT.guarded()
    } else if observed.is_float() {
        IrType::FLT.guarded()
    } else {
        IrType::VAL
    };
    rec.emit(IrOp::ALOAD, ty, at.0, 0)
}

/// Resolve one fixed name over a range of complete compact layouts and their
/// symbol-suffix projections. Shape zero (materialized dictionaries) declines.
pub(super) fn projected_compact_slot(
    rec: &mut Recorder, receiver: IrRef, slots: *const u8, max_shape: u16, present: bool, external: bool,
) -> RecResult<Option<IrRef>> {
    let bits = rec.emit(IrOp::FLOAD, IrType::U16, receiver.0, Field::DictShape as u16)?;
    let storage = dict::DictShape::EXTERNAL_VALUES;
    let mask = if present { dict::DictShape::SYMBOL_SUFFIX - 1 } else { storage - 1 };
    let mask = ir_ok(rec.ir().k32(IrType::U16, u32::from(mask)))?;
    let shape = rec.emit(IrOp::BAND, IrType::U16, bits.0, mask.0)?;
    let bias = if present && external { storage } else { 0 };
    let lower = ir_ok(rec.ir().k32(IrType::U16, u32::from(bias)))?;
    let limit = ir_ok(rec.ir().k32(IrType::U16, u32::from(bias + max_shape)))?;
    rec.guard(if bias == 0 { IrOp::NE } else { IrOp::UGT }, shape, lower)?;
    rec.guard(IrOp::ULE, shape, limit)?;
    let shape = if bias == 0 { shape } else {
        let mask = ir_ok(rec.ir().k32(IrType::U16, u32::from(storage - 1)))?;
        rec.emit(IrOp::BAND, IrType::U16, shape.0, mask.0)?
    };

    let offset = rec.emit(IrOp::CONV, IrType::I64, shape.0, conv_mode(IrType::U16, IrType::I64))?;
    let projection = kptr(rec, slots.addr())?;
    let addr = rec.emit(IrOp::ADD, IrType::PTR, projection.0, offset.0)?;
    let index = rec.emit(IrOp::XLOAD, IrType::U8, addr.0, 0)?;
    let absent = ir_ok(rec.ir().k32(IrType::U8, u32::from(u8::MAX)))?;
    rec.guard(if present { IrOp::NE } else { IrOp::EQ }, index, absent)?;
    if !present { return Ok(None); }
    let version = rec.emit(IrOp::FLOAD, IrType::U32, receiver.0, Field::DictKeysVersion as u16)?;
    let invalid = k32(rec, dict::KEYS_UNCACHEABLE)?;
    rec.guard(IrOp::NE, version, invalid)?;
    let (op, field) = compact_values_field(external);
    let values = rec.emit(op, IrType::PTR, receiver.0, field as u16)?;
    let word = rec.emit(IrOp::CONV, IrType::I64, index.0, conv_mode(IrType::U8, IrType::I64))?;
    let at = aref(rec, values, word)?;
    rec.emit(IrOp::ALOAD, IrType::VAL, at.0, 0).map(Some)
}

/// A shared named layout fixes string ordinals, not how a table stores its entries.
fn materialized_table(
    rec: &mut Recorder, receiver: IrRef, map: Gc<Dict>, general: bool,
) -> RecResult<IrRef> {
    let mode = rec.emit(IrOp::FLOAD, IrType::U8, receiver.0, Field::DictMode as u16)?;
    let flags = dict::MODE_DETACHED | dict::MODE_GENERAL;
    let mask = ir_ok(rec.ir().k32(IrType::U8, u32::from(flags)))?;
    let layout = rec.emit(IrOp::BAND, IrType::U8, mode.0, mask.0)?;
    let bits = if general { dict::MODE_GENERAL } else { 0 }
        | if map.has_embedded_table() { 0 } else { dict::MODE_DETACHED };
    let expected = ir_ok(rec.ir().k32(IrType::U8, u32::from(bits)))?;
    rec.guard(IrOp::EQ, layout, expected)?;
    let descriptor = rec.emit(IrOp::FREF, IrType::PTR, receiver.0, Field::DictLiteralOwner as u16)?;
    if map.has_embedded_table() {
        return Ok(descriptor);
    }
    let table = js_probe_load(rec, descriptor, 0, IrType::PTR)?;
    let null = kptr(rec, 0)?;
    rec.guard(IrOp::NE, table, null)?;
    Ok(table)
}

/// Predict a materialized JS object's entry position without pinning the receiver's
/// keys version. The certificate excludes string descriptors and user key comparisons;
/// it does not imply presence, order, storage kind, or a stable entry buffer.
pub(super) fn predicted_named_entry(
    rec: &mut Recorder, insn: &Insn, map: Gc<Dict>, name: Value,
) -> RecResult<Option<IrRef>> {
    let Some(text) = Gc::<Str>::exact(name) else { return Ok(None); };
    if !vm::js_runtime::learn_plain_table(runtime(rec), map)
        || map.keys_version.get() == dict::KEYS_UNCACHEABLE
    {
        return Ok(None);
    }
    let Some((index, value_word, observed)) = dict::str_entry_slot(runtime(rec), map, text) else {
        return Ok(None);
    };
    let receiver = guard_dict(rec, insn.b, map)?;
    guard_plain_table(rec, receiver)?;
    // The name's bounded projection maps *any* registered layout to its own
    // ordinal. It doesn't specialize on a different whole object at each exit.
    let general = (value_word + 1) / (index as usize + 1) == 3;
    if dict::plain_layout(map) != 0 && let Some(slots) = dict::named_indices(runtime(rec), text) {
        let index = named_layout_index(rec, receiver, slots)?;
        let absent = ir_ok(rec.ir().k32(IrType::U8, u32::from(dict::NAMED_ABSENT)))?;
        rec.guard(IrOp::ULT, index, absent)?;
        let index = rec.emit(IrOp::CONV, IrType::I64, index.0, conv_mode(IrType::U8, IrType::I64))?;
        let table = materialized_table(rec, receiver, map, general)?;
        let entries = js_probe_load(rec, table, (Dict::ENTRIES_OFFSET - size_of::<Dict>()) as i64, IrType::PTR)?;
        let stride = ki64(rec, if general { 3 } else { 2 })?;
        let first = rec.emit(IrOp::MUL, IrType::I64, index.0, stride.0)?;
        let value = ki64(rec, if general { 2 } else { 1 })?;
        let word = rec.emit(IrOp::ADD, IrType::I64, first.0, value.0)?;
        let at = aref(rec, entries, word)?;
        return rec.emit(IrOp::ALOAD, IrType::VAL, at.0, 0).map(Some);
    }
    // The immutable name at this live slot can witness its spelling even when
    // the source and the bytecode refer to distinct equal string objects.
    // SAFETY: `index` was freshly resolved and no guest code ran.
    let physical_key = unsafe { dict::key_at(map, index) };
    // At a side entry this named load has already failed a specialization. A
    // detached identity probe still specializes on the stored spelling and entry
    // format; repeating it here grows a chain at this very instruction. Use the
    // existing live-table fallback below for that case, not another guessed probe.
    let specialize = specialize_dict_layout(rec, receiver, map);
    if specialize && !receiver.is_const() && dict::plain_layout(map) == 0 && !map.has_embedded_table()
        && let Some(probe) = emit_dict_probe(rec, map, receiver, physical_key, 0,
            DictProbeKind::Entry, true, |rec| rec.constant(physical_key))?
    {
        // A materialized dictionary without a reusable layout id has no slot
        // witness across receivers. Follow its actual perturb buckets instead
        // of taking a side exit for each different ordinal; an ambiguous equal
        // hash still replays normal JS lookup.
        let first = dict_entry_word(rec, probe.index, probe.layout)?;
        let offset = ki64(rec, 1 + i64::from(probe.layout.general))?;
        let word = rec.emit(IrOp::ADD, IrType::I64, first.0, offset.0)?;
        let at = aref(rec, probe.entries, word)?;
        return rec.emit(IrOp::ALOAD, IrType::VAL, at.0, 0).map(Some);
    }
    if !receiver.is_const()
        && (!specialize
            || rec.code().attr_sites().get(insn.c).is_some_and(|site|
                vm::jit_api::js_cache::varying_plain_entry(site, index)))
    {
        // A different ordinal is not a JS control-flow branch. Resolve it against the
        // live table (including its shared string-layout cache). Leave the result
        // boxed: a changed value tag belongs to the consumer, not the property guard.
        let key = rec.kobj(name)?;
        let value = helpers::call(rec, helpers::DICT_GET, &[receiver, key])?;
        let missing = rec.kval(Value::MISSING)?;
        rec.guard(IrOp::NE, value, missing)?;
        return Ok(Some(value));
    }
    let table = materialized_table(rec, receiver, map, general)?;
    let len = js_probe_load(rec, table, (Dict::ENTRIES_LEN_OFFSET - size_of::<Dict>()) as i64, IrType::I64)?;
    let minimum = ki64(rec, i64::from(index))?;
    rec.guard(IrOp::UGT, len, minimum)?;
    let entries = js_probe_load(rec, table, (Dict::ENTRIES_OFFSET - size_of::<Dict>()) as i64, IrType::PTR)?;
    let key_word = ki64(rec, (value_word - 1) as i64)?;
    let at = aref(rec, entries, key_word)?;
    let live = rec.emit(IrOp::ALOAD, IrType::VAL, at.0, 0)?;
    if physical_key != name && let Some(bytes) = objects::string::narrow_units(&text)
        && (1..=8).contains(&bytes.len()) {
        // Decoded or copied objects can give each row its own equal key. Check short
        // inline Latin-1 spellings without hashing or pinning any one key object.
        let key = rec.emit(IrOp::UNBOX, IrType::STR.guarded(), live.0, 0)?;
        let len = rec.emit(IrOp::FLOAD, IrType::I64, key.0, Field::StrLength as u16)?;
        let expected = ki64(rec, bytes.len() as i64)?;
        rec.guard(IrOp::EQ, len, expected)?;
        let state = rec.emit(IrOp::FLOAD, IrType::U32, key.0, Field::StrState as u16)?;
        let mask = k32(rec, Str::PREFIX_FLAG | 6)?;
        let state = rec.emit(IrOp::BAND, IrType::U32, state.0, mask.0)?;
        let zero = k32(rec, 0)?;
        rec.guard(IrOp::EQ, state, zero)?;
        let base = rec.emit(IrOp::FREF, IrType::PTR, key.0, Field::StrData as u16)?;
        let mut offset = 0;
        for (width, ty, mode) in [(8, IrType::I64, 3), (4, IrType::U32, 2), (2, IrType::U16, 1), (1, IrType::U8, 0)] {
            if offset + width > bytes.len() { continue; }
            let at = js_probe_address(rec, base, offset as i64)?;
            let got = rec.emit(IrOp::XLOAD, ty, at.0, mode | XLOAD_READONLY)?;
            let mut raw = [0u8; 8];
            raw[..width].copy_from_slice(&bytes[offset..offset + width]);
            let bits = u64::from_le_bytes(raw);
            let expected = if width == 8 { ki64(rec, bits as i64)? } else { ir_ok(rec.ir().k32(ty, bits as u32))? };
            rec.guard(IrOp::EQ, got, expected)?;
            offset += width;
        }
    } else {
        calls::guard_identity(rec, live, physical_key)?;
    }
    let word = ki64(rec, value_word as i64)?;
    let at = aref(rec, entries, word)?;
    dict_entry_load(rec, at, observed).map(Some)
}

/// A `JavaScript` own-property read of the exact dict in slot `slot` (`dict`) at the key `key`
/// (an exact `str`, present at recording): the constant `key`, or slot `key_slot` guarded
/// `str` (a key of another type would be converted to a string by the runtime). Constant-key
/// reads guard the shape or keys version to read the entry directly without probing; dynamic keys
/// probe inline (`DPROBE` + `ALOAD`), else the `dict_get` helper guarded not `MISSING`.
pub(super) fn dict_own_get(
    rec: &mut Recorder,
    slot: usize,
    dict: Gc<Dict>,
    key: Value,
    key_slot: Option<usize>,
) -> RecResult<IrRef> {
    if key_slot.is_none()
        && let Some(value) = super::fixed_dict::private_value(rec, slot, key)
    {
        return Ok(value);
    }
    let receiver = guard_dict(rec, slot, dict)?;
    dict_own_get_at(rec, receiver, dict, key, key_slot)
}

/// The same fast own-property read on a previously guarded or constant dict.
pub(super) fn dict_own_get_at(
    rec: &mut Recorder,
    receiver: IrRef,
    dict: Gc<Dict>,
    key: Value,
    key_slot: Option<usize>,
) -> RecResult<IrRef> {
    if let Some(key_slot) = key_slot {
        rec.get(key_slot)?;
    } else if specialize_dict_layout(rec, receiver, dict)
        && let Some((at, _, observed)) = guarded_str_entry(rec, dict, receiver, key)?
    {
        return dict_entry_load(rec, at, observed);
    }
    // A constant prototype with descriptor metadata reaches here only once the caller
    // guarded that it has no accessor (`chain_property`).
    if dict::metadata(dict).is_none() {
        guard_plain_js_dict(rec, receiver)?;
    }
    if let Some((at, _, observed)) = js_own_probe(rec, dict, receiver, key, key_slot, false)? {
        return dict_entry_load(rec, at, observed);
    }
    let key = match key_slot {
        Some(key_slot) => value_ref(rec, key_slot)?,
        None => rec.constant(key)?,
    };
    let value = helpers::call(rec, helpers::DICT_GET, &[receiver, key])?;
    let missing = kval(rec, Value::MISSING)?;
    rec.guard(IrOp::NE, value, missing)?;
    Ok(value)
}

/// Guards that `receiver` has no JavaScript descriptor metadata. Shape and keys-version
/// guards already prove this (attaching metadata clears both); dynamic probes and the
/// generic dict helpers do not.
pub(super) fn guard_plain_js_dict(rec: &mut Recorder, receiver: IrRef) -> RecResult<()> {
    let mode = rec.emit(IrOp::FLOAD, IrType::U8, receiver.0, Field::DictMode as u16)?;
    let mode = rec.emit(IrOp::CONV, IrType::I64, mode.0, conv_mode(IrType::U8, IrType::I64))?;
    let mask = ki64(rec, i64::from(dict::MODE_METADATA))?;
    let metadata = rec.emit(IrOp::BAND, IrType::I64, mode.0, mask.0)?;
    let zero = ki64(rec, 0)?;
    rec.guard(IrOp::EQ, metadata, zero)
}

/// Pins constant JS storage `dict` (`receiver`) whose descriptor metadata
/// (`js_runtime::descriptor_table`) proved the recorded facts: an explicit guard of its
/// keys version, which every metadata change changes (attributes, a `[[Prototype]]`
/// override, non-extensibility; installing an accessor makes it permanently uncacheable),
/// so the override recorded is the one in force.
/// The guard exits rather than invalidating the trace, as a plain prototype's does.
/// `false`, emitting nothing, when `dict` is uncacheable.
pub(super) fn guard_descriptor_table(rec: &mut Recorder, receiver: IrRef, dict: Gc<Dict>) -> RecResult<bool> {
    let version = dict::keys_version(runtime_mut(rec), dict);
    if version == 0 {
        return Ok(false);
    }
    guard_keys_version(rec, receiver, None, version)?;
    Ok(true)
}

/// A constant-key read of descriptor-bearing storage pinned by
/// [`guard_descriptor_table`]: its keys version fixes the entry and excludes accessors, so
/// no metadata-free guard applies. `None`, emitting nothing, without a fixed entry slot.
pub(super) fn dict_versioned_get(
    rec: &mut Recorder,
    receiver: IrRef,
    dict: Gc<Dict>,
    key: Value,
) -> RecResult<Option<IrRef>> {
    let Some((at, _, observed)) = guarded_str_entry(rec, dict, receiver, key)? else {
        return Ok(None);
    };
    dict_entry_load(rec, at, observed).map(Some)
}

/// Pins the prototype `proto` of a descriptor-free receiver so that none of its properties
/// intercepts adding the own property `key` (slot `key_slot` when dynamic). Attaching
/// metadata changes its keys version. `false` when the prototype is not cacheable.
fn guard_plain_proto(rec: &mut Recorder, proto: Value, key: Value, key_slot: Option<usize>) -> RecResult<bool> {
    let Some(map) = Gc::<Dict>::exact(proto) else { return Ok(false); };
    let version = dict::keys_version(runtime_mut(rec), map);
    if version == 0 { return Ok(false); }
    // This is the default Object.prototype, the end of the prototype chain.
    // Writable inherited data does not intercept a store. Only exceptional
    // descriptor names matter, and only strings can equal this guarded key.
    let exception = if key_slot.is_some() {
        vm::js_runtime::named_write_exception(map)
    } else if dict::metadata(map).is_none()
        || vm::js_runtime::descriptor_table(runtime(rec), map, Some(key)).is_some()
    {
        Some(None)
    } else {
        return Ok(false);
    };
    let constant = rec.kobj(proto)?;
    guard_keys_version(rec, constant, Some(map), version)?;
    if let Some(slot) = key_slot {
        let name = rec.get(slot)?;
        match exception {
            Some(None) => {}
            Some(Some(exception)) => {
                let text = Gc::<Str>::exact(key).expect("exact string store");
                if objects::string::eq(text, exception) { return Ok(false); }
                if let Some(bytes) = objects::string::narrow_units(&exception)
                    && (1..=16.min(Str::DATA_OFFSET)).contains(&bytes.len())
                {
                    let bytes = bytes.to_vec();
                    guard_not_narrow_spelling(rec, name, &bytes)?;
                } else {
                    let spelling = exception.value(runtime(rec));
                    let other = rec.kobj(spelling)?;
                    let [lhs, rhs] = str_equal(rec, (name, key), (other, spelling))?;
                    rec.guard(IrOp::NE, lhs, rhs)?;
                }
            }
            None => {
                if dict::lookup_fast(runtime(rec), map, key) != Some(None) { return Ok(false); }
                let found = helpers::call(rec, helpers::DICT_LOOKUP, &[constant, name])?;
                let missing = kval(rec, Value::MISSING)?;
                rec.guard(IrOp::EQ, found, missing)?;
            }
        }
    }
    Ok(true)
}

/// Guard the typed `str` `name` is not the one-byte spelling `bytes` (1 to 16 units, at most
/// `Str::DATA_OFFSET`), without a call or a side exit for other keys of that length:
/// `(length ^ n) | (state & 6) | Σ(word ^ expected)` must be nonzero. The words are read at
/// `data + min(length - n, 0)`: inside the data when `length >= n`, else ending at the
/// string's last unit and starting no earlier than its fixed prefix, so every read stays in
/// the object. Only strings of at least 64 units carry `PREFIX_FLAG`, so an `n`-unit string's
/// units are inline; a shorter string fails the length term whatever bytes were read.
fn guard_not_narrow_spelling(rec: &mut Recorder, name: IrRef, bytes: &[u8]) -> RecResult<()> {
    let n = bytes.len() as i64;
    let len = rec.emit(IrOp::FLOAD, IrType::I64, name.0, Field::StrLength as u16)?;
    let expected_len = ki64(rec, n)?;
    let mut diff = rec.emit(IrOp::BXOR, IrType::I64, len.0, expected_len.0)?;
    let state = rec.emit(IrOp::FLOAD, IrType::U32, name.0, Field::StrState as u16)?;
    let state = rec.emit(IrOp::CONV, IrType::I64, state.0, conv_mode(IrType::U32, IrType::I64))?;
    let wide_mask = ki64(rec, 6)?;
    let wide = rec.emit(IrOp::BAND, IrType::I64, state.0, wide_mask.0)?;
    diff = rec.emit(IrOp::BOR, IrType::I64, diff.0, wide.0)?;
    let short = rec.emit(IrOp::SUB, IrType::I64, len.0, expected_len.0)?;
    let sign_shift = ki64(rec, 63)?;
    let sign = rec.emit(IrOp::BSAR, IrType::I64, short.0, sign_shift.0)?;
    let back = rec.emit(IrOp::BAND, IrType::I64, short.0, sign.0)?;
    let data = rec.emit(IrOp::FREF, IrType::PTR, name.0, Field::StrData as u16)?;
    let base = rec.emit(IrOp::ADD, IrType::PTR, data.0, back.0)?;
    let mut offset = 0;
    while offset < bytes.len() {
        let (width, ty, mode) = match bytes.len() - offset {
            8.. => (8, IrType::I64, 3),
            4..=7 => (4, IrType::U32, 2),
            2..=3 => (2, IrType::U16, 1),
            _ => (1, IrType::U8, 0),
        };
        let at = js_probe_address(rec, base, offset as i64)?;
        let mut got = rec.emit(IrOp::XLOAD, ty, at.0, mode | XLOAD_READONLY)?;
        if width != 8 {
            got = rec.emit(IrOp::CONV, IrType::I64, got.0, conv_mode(ty, IrType::I64))?;
        }
        let mut raw = [0u8; 8];
        raw[..width].copy_from_slice(&bytes[offset..offset + width]);
        let expected = ki64(rec, u64::from_le_bytes(raw) as i64)?;
        let term = rec.emit(IrOp::BXOR, IrType::I64, got.0, expected.0)?;
        diff = rec.emit(IrOp::BOR, IrType::I64, diff.0, term.0)?;
        offset += width;
    }
    let zero = ki64(rec, 0)?;
    rec.guard(IrOp::NE, diff, zero)
}

/// A `JavaScript` own-property store of register A of `insn` into the exact dict in slot
/// `slot` (`dict`) at the key `key` (an exact `str`): the constant `key`, or slot `key_slot`
/// guarded `str`. An existing entry is overwritten inline (via shape or keys version for
/// constant keys, or `DPROBE` for dynamic keys, plus `ASTORE` and the barrier); otherwise
/// the `js_dict_set` helper, guarded not `MISSING`. Paths that may add a key first pin
/// `inherited` (the receiver's default prototype, if not already walked) descriptor-free.
pub(super) fn dict_own_set(
    rec: &mut Recorder,
    insn: &Insn,
    slot: usize,
    dict: Gc<Dict>,
    key: Value,
    key_slot: Option<usize>,
    inherited: Option<Value>,
) -> RecResult<()> {
    let receiver = guard_dict(rec, slot, dict)?;
    if let Some(key_slot) = key_slot {
        rec.get(key_slot)?;
    }
    let value = value_ref(rec, insn.a)?;
    if key_slot.is_none() && store_named_entry(rec, dict, receiver, key, insn.a, value)? {
        return Ok(());
    }
    if key_slot.is_none()
        && let Some(template) = dict::lookup_js_transition(runtime(rec), dict, key)
    {
        if let Some(proto) = inherited
            && !guard_plain_proto(rec, proto, key, None)?
        {
            return generic::callg(rec, insn);
        }
        return add_dict_key(rec, receiver, template, value);
    }
    guard_plain_js_dict(rec, receiver)?;
    if !runtime(rec).is_lazy_import(rec.value(insn.a))
        && let Some(found) = js_own_probe(rec, dict, receiver, key, key_slot, true)?
        && let Some(typed) = plain_store_value(rec, insn.a, value)?
    {
        return store_entry(rec, receiver, found, typed);
    }
    if let Some(proto) = inherited
        && !guard_plain_proto(rec, proto, key, key_slot)?
    {
        return generic::callg(rec, insn);
    }
    let key = match key_slot {
        Some(key_slot) => value_ref(rec, key_slot)?,
        None => rec.constant(key)?,
    };
    let result = helpers::call(rec, helpers::shapes::JS_DICT_SET, &[receiver, key, value])?;
    let missing = kval(rec, Value::MISSING)?;
    rec.guard(IrOp::NE, result, missing)
}

/// The sealed transition proves the added key; the leaf checks spare capacity,
/// source shape and the identities of all previously inserted keys before writing.
fn add_dict_key(rec: &mut Recorder, receiver: IrRef, template: Gc<dict::FrozenDict>, value: IrRef) -> RecResult<()> {
    let template = rec.kobj(template.value(runtime(rec)))?;
    let added = helpers::call(rec, helpers::shapes::DICT_SHAPE_ADD, &[receiver, template, value])?;
    let zero = ki64(rec, 0)?;
    rec.guard(IrOp::NE, added, zero)
}

/// Stores `value` (a plain ref: never a lazy import) into the live, unwatched dict entry
/// `entry` of `receiver` whose value word is at `at`, followed by the indexed write barrier.
///
/// In-place value overwrites do not change `dict.keys_version` or `dict.mutations`
/// (`objects::dict::locate` checks the entry's value bits directly after reentrant equality).
/// Keeping `value` unboxed preserves typed store-to-load forwarding and avoids boxed PHIs.
fn store_entry(
    rec: &mut Recorder,
    receiver: IrRef,
    (at, entry, _previous): (IrRef, IrRef, Value),
    value: IrRef,
) -> RecResult<()> {
    rec.emit(IrOp::ASTORE, IrType::NIL, at.0, value.0)?;
    item_barrier(rec, receiver, entry, value)
}

/// `UNPACK A, B, C`: an exact tuple or list of exactly C items (length guard, `ALOAD`s into
/// A..A+C); anything else through `CALLG`.
pub(super) fn unpack(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let source = rec.value(insn.b);
    let Some((seq, len)) = sequence(source).filter(|&(_, len)| len == insn.c) else {
        return generic::callg(rec, insn);
    };
    let receiver = rec.get(insn.b)?;
    if let Some(items) = tuple_items(rec, receiver) {
        for (slot, value) in (insn.a..).zip(items) {
            rec.set(slot, value);
        }
        return Ok(());
    }
    let loaded_len = seq_len(rec, seq, receiver)?;
    let count = i64::try_from(len).map_err(|_| Abort("unpack too wide"))?;
    let expected = ki64(rec, count)?;
    rec.guard(IrOp::EQ, loaded_len, expected)?;
    let items = seq_items(rec, seq, receiver)?;
    // The loads read the source ref taken above, so each target can be renamed at once.
    for (index, target) in (0..count).zip(insn.a..) {
        let offset = ki64(rec, index)?;
        let at = aref(rec, items, offset)?;
        let value = rec.emit(IrOp::ALOAD, IrType::VAL, at.0, 0)?;
        rec.set(target, value);
    }
    Ok(())
}

/// The most middle items [`unpack_ex`] copies from a tuple into an inline `NEWLIST`.
const UNPACK_EX_INLINE: usize = 12;

/// `UNPACK_EX A, B, C + X` (`a, *b, c = seq`) of an exact tuple or list with at least C + X
/// items: the C leading and X trailing items into their targets and the middle a fresh list.
/// A tuple's length is guarded exactly (a fresh one's items are taken as they are) and its
/// middle of at most [`UNPACK_EX_INLINE`] items is a sinkable `NEWLIST`; a list's length only
/// from below (lists vary), its trailing items loaded from its end and its middle the
/// `slice_get` helper. Anything else through `CALLG`.
pub(super) fn unpack_ex(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let (before, after) = (insn.c, insn.x as usize);
    let Some((seq, len)) = sequence(rec.value(insn.b)).filter(|&(_, len)| len >= before + after)
    else {
        return generic::callg(rec, insn);
    };
    if seq == Seq::Tuple && len - before - after > UNPACK_EX_INLINE {
        return generic::callg(rec, insn);
    }
    let wide = |n: usize| i64::try_from(n).map_err(|_| Abort("unpack too wide"));
    let receiver = rec.get(insn.b)?;
    let (leading, rest, trailing) = if seq == Seq::Tuple {
        let items = match tuple_items(rec, receiver) {
            Some(items) => items,
            None => {
                let loaded_len = seq_len(rec, seq, receiver)?;
                let expected = ki64(rec, wide(len)?)?;
                rec.guard(IrOp::EQ, loaded_len, expected)?;
                let first = seq_items(rec, seq, receiver)?;
                let mut items = Vec::with_capacity(len);
                for index in 0..len {
                    let offset = ki64(rec, wide(index)?)?;
                    let at = aref(rec, first, offset)?;
                    items.push(rec.emit(IrOp::ALOAD, IrType::VAL, at.0, 0)?);
                }
                items
            }
        };
        let rest = new_list(rec, &items[before..len - after])?;
        (items[..before].to_vec(), rest, items[len - after..].to_vec())
    } else {
        let loaded_len = seq_len(rec, seq, receiver)?;
        let least = ki64(rec, wide(before + after)?)?;
        rec.guard(IrOp::GE, loaded_len, least)?;
        let first = seq_items(rec, seq, receiver)?;
        let load = |rec: &mut Recorder, offset: IrRef| -> RecResult<IrRef> {
            let at = aref(rec, first, offset)?;
            rec.emit(IrOp::ALOAD, IrType::VAL, at.0, 0)
        };
        let mut leading = Vec::with_capacity(before);
        for index in 0..before {
            let offset = ki64(rec, wide(index)?)?;
            leading.push(load(rec, offset)?);
        }
        let mut trailing = Vec::with_capacity(after);
        for back in (1..=after).rev() {
            let back = ki64(rec, wide(back)?)?;
            let offset = rec.emit(IrOp::SUB, IrType::I64, loaded_len.0, back.0)?;
            trailing.push(load(rec, offset)?);
        }
        let start = rec.kint(wide(before)?)?;
        let stop = if after == 0 {
            kval(rec, Value::NONE)?
        } else {
            rec.kint(-wide(after)?)?
        };
        let none = kval(rec, Value::NONE)?;
        let rest = helpers::call(rec, helpers::SLICE_GET, &[receiver, start, stop, none])?;
        let unbound = kval(rec, Value::UNBOUND)?;
        rec.guard(IrOp::NE, rest, unbound)?;
        (leading, rest, trailing)
    };
    let targets = leading.into_iter().chain([rest]).chain(trailing);
    for (slot, value) in (insn.a..).zip(targets) {
        rec.set(slot, value);
    }
    Ok(())
}

// ── cells ───────────────────────────────────────────────────────────────────────────────

/// The cell of cell descriptor `index` of the running code: a frame slot's cell (typed
/// `obj`), or entry `n` of the frame function's closure tuple; with its runtime value.
fn cell_ref(rec: &mut Recorder, index: usize, load: bool) -> RecResult<Option<(IrRef, Value)>> {
    let code = rec.code();
    let Some(desc) = code.cells().get(index).copied() else {
        return Ok(None);
    };
    match desc.source {
        // No cell: the entry is the value ([`captured_value`]).
        CellSource::Value(_) => Ok(None),
        CellSource::Slot(slot) => {
            let slot = slot as usize;
            let cell = rec.value(slot);
            Ok(heap_ref(rec, slot)?.map(|r| (r, cell)))
        }
        CellSource::LazySlot(slot) => {
            let (r, boxed) = lazy_binding(rec, slot as usize)?;
            Ok(boxed.then(|| (r, rec.value(slot as usize))))
        }
        CellSource::Closure(entry) => {
            // SAFETY: every running frame's header holds an exact function.
            let function = unsafe { frame_function(frame_function_value(rec)) };
            let Some(closure) = Gc::<Tuple>::exact(function.closure()) else {
                return Ok(None);
            };
            let Some(cell) = tuple::item_at(closure, entry as usize) else {
                return Ok(None);
            };
            let func = frame_function_ref(rec)?;
            // A function this trace made over its frame's shared environment reads that
            // tuple: what the trace stored in the entry, else the entry itself.
            let env = if rec.generator().is_none() {
                super::fresh_function::Recipe::of(rec.ir(), func).and_then(|recipe| recipe.env())
            } else {
                None
            };
            if rec.generator().is_none()
                && let Some(capture) = match env {
                    Some(env) => super::fresh_function::env_entry(rec.ir(), env, entry as usize),
                    None => super::fresh_function::Recipe::of(rec.ir(), func)
                        .and_then(|recipe| recipe.cell(entry as usize))
                        .filter(|_| super::fresh_function::private(rec.ir(), func)),
                }
            {
                let capture = if rec.ir().ty(capture).base() == IrType::VAL {
                    rec.emit(IrOp::UNBOX, IrType::OBJ.guarded(), capture.0, 0)?
                } else {
                    capture
                };
                return Ok(Some((capture, cell)));
            }
            // The closure tuple and its entries are immutable; only the contents
            // of the cells can change. A code-guarded callee supplies its live tuple.
            // Specialize a JS trace root frame of a top-level function (made once per
            // evaluation of its module), or for observed self recursion or captured classes
            // (e.g. `static` methods referencing their own class), avoiding a 4-load
            // `frame -> func -> closure -> cell` chain on every call.
            let specialize_root = load
                && code.has_flags(CodeFlags::JS)
                && rec.inlined_function().is_none()
                && rec.generator().is_none()
                && (!function.code().has_flags(CodeFlags::NESTED)
                    || cell_contents(cell).is_some_and(|val| {
                        val == frame_function_value(rec) || Gc::<Type>::downcast(val).is_some()
                    }));
            if func.is_const() || specialize_root {
                if !func.is_const() {
                    calls::guard_identity(rec, func, frame_function_value(rec))?;
                }
                return Ok(Some((rec.kobj(cell)?, cell)));
            }
            // A Python C extension can replace __closure__ independently of the code.
            // Do not derive the live tuple's layout or its cells from the recording instance.
            let python = !code.has_flags(CodeFlags::JS);
            let checked = |ty: IrType| if python { ty.guarded() } else { ty };
            let closure_ref = match env {
                Some(env) => env,
                None => rec.emit(IrOp::FLOAD, checked(IrType::TUPLE), func.0, Field::FuncClosure as u16)?,
            };
            let offset = ki64(rec, i64::from(entry))?;
            if python {
                let len = rec.emit(IrOp::FLOAD, IrType::I64, closure_ref.0, Field::TupleLen as u16)?;
                rec.guard(IrOp::ABC, len, offset)?;
            }
            let first = rec.emit(IrOp::FREF, IrType::PTR, closure_ref.0, Field::TupleItem0 as u16)?;
            let at = aref(rec, first, offset)?;
            let r = rec.emit(IrOp::ALOAD, checked(IrType::OBJ), at.0, 0)?;
            if python {
                guard_type_is(rec, r, runtime(rec).ty(BuiltinType::Cell))?;
            }
            // Different tuple entries need not denote different cells (Python can
            // construct a closure with duplicate captures). Guard the observed
            // distinction, without pinning a trace to one function or closure. In a loop
            // the guards are invariant and cover every pair; elsewhere each one runs on
            // every call, so only the pairs a read needs are guarded (below).
            if !r.is_const() && rec.start.kind == AnchorKind::Loop {
                // An inlined callee may have written a capture from a different
                // closure. Neither cell need be constant: guard their actual
                // addresses apart rather than specializing on either function.
                let mut store = rec.ir().chain(IrOp::FSTORE);
                while store.0 != 0 {
                    let ins = rec.ir().ins(store);
                    if let Some(crate::opt::mem::Loc::Field { obj, field: Field::CellContents }) =
                        crate::opt::mem::store_loc(rec.ir(), ins)
                        && obj != r
                        // Not a cell this trace made after the function: the optimiser
                        // already knows the capture is older (`opt::mem::obj_alias`).
                        && crate::opt::mem::obj_alias(rec.ir(), r, obj) != crate::opt::mem::Alias::No
                        && rec.object_address(obj).is_some_and(|address| address != cell.addr())
                    {
                        rec.guard(IrOp::NE, r, obj)?;
                    }
                    store = IrRef(ins.prev);
                }
                let mut prior = rec.ir().chain(IrOp::ALOAD);
                while prior > first {
                    let ins = rec.ir().ins(prior);
                    let next = IrRef(ins.prev);
                    if prior != r && ins.t.base() == IrType::OBJ
                        && let Some(crate::opt::mem::Loc::Item { base, index, .. }) =
                            crate::opt::mem::load_loc(rec.ir(), ins)
                        && base == first && rec.ir().op(index) == IrOp::KI64
                        && let Some(other) = tuple::item_at(closure, rec.ir().payload(index) as usize)
                        && other != cell
                    {
                        rec.guard(IrOp::NE, r, prior)?;
                    }
                    prior = next;
                }
            } else if !r.is_const() {
                // The cells whose stores keep a read of this capture from forwarding
                // (`opt::mem::alias_blockers`), when all of them were seen to differ.
                rec.note_object(r, cell);
                let read = crate::ir::IrIns::new(IrOp::FLOAD, IrType::VAL, r.0, Field::CellContents as u16);
                let pairs = crate::opt::mem::alias_blockers(rec.ir(), crate::helpers::table(), read);
                let other = |&(a, b): &(IrRef, IrRef)| if a == r { b } else { a };
                let differ = pairs
                    .iter()
                    .all(|pair| rec.object_address(other(pair)).is_some_and(|address| address != cell.addr()));
                if differ {
                    for pair in &pairs {
                        rec.guard(IrOp::NE, r, other(pair))?;
                    }
                }
            }
            Ok(Some((r, cell)))
        }
    }
}

/// The value cell descriptor `index` of the running code captures (`CellSource::Value`), or
/// `None` for a cell: the window value a closure the trace made was given, a constant for
/// a constant frame function (its closure never changes), else the frame function's closure
/// entry, read without a guard (JS code, whose closures hold what their code expects).
fn captured_value(rec: &mut Recorder, index: usize) -> RecResult<Option<IrRef>> {
    let Some(CellSource::Value(entry)) = rec.code().cells().get(index).map(|desc| desc.source) else {
        return Ok(None);
    };
    // SAFETY: every running frame's header holds an exact function.
    let function = unsafe { frame_function(frame_function_value(rec)) };
    let value = Gc::<Tuple>::exact(function.closure())
        .and_then(|closure| tuple::item_at(closure, entry as usize))
        .ok_or(Abort("captured value outside its closure"))?;
    let func = frame_function_ref(rec)?;
    // As [`cell_ref`]: the shared environment of a function this trace made.
    let env = if rec.generator().is_none() {
        super::fresh_function::Recipe::of(rec.ir(), func).and_then(|recipe| recipe.env())
    } else {
        None
    };
    if rec.generator().is_none()
        && let Some(window) = match env {
            Some(env) => super::fresh_function::env_entry(rec.ir(), env, entry as usize),
            None => super::fresh_function::Recipe::of(rec.ir(), func)
                .and_then(|recipe| recipe.cell(entry as usize))
                .filter(|_| super::fresh_function::private(rec.ir(), func)),
        }
    {
        return Ok(Some(window));
    }
    if func.is_const() {
        return rec.constant(value).map(Some);
    }
    let closure = match env {
        Some(env) => env,
        None => rec.emit(IrOp::FLOAD, IrType::TUPLE, func.0, Field::FuncClosure as u16)?,
    };
    let first = rec.emit(IrOp::FREF, IrType::PTR, closure.0, Field::TupleItem0 as u16)?;
    let offset = ki64(rec, i64::from(entry))?;
    let at = aref(rec, first, offset)?;
    rec.emit(IrOp::ALOAD, IrType::VAL, at.0, 0).map(Some)
}

/// A cell read participating in a fused group. Do not stage the LOAD_CELL
/// destination: all guards still resume before the original producer.
pub(super) fn captured_operand(rec: &mut Recorder, index: usize, ty: IrType) -> RecResult<IrRef> {
    if let Some(value) = captured_value(rec, index)? {
        // A captured value is the operand, checked as `ty` when it is still boxed.
        return match rec.ty(value).base() {
            base if base == ty.base() => Ok(value),
            IrType::VAL => rec.emit(IrOp::UNBOX, ty.guarded(), value.0, 0),
            _ => Err(Abort("captured value of another type")),
        };
    }
    let Some((cell, _)) = cell_ref(rec, index, true)? else {
        return Err(Abort("fused operation lost its capture"));
    };
    rec.emit(IrOp::FLOAD, ty.guarded(), cell.0, Field::CellContents as u16)
}

fn lazy_slot(rec: &Recorder, index: usize) -> Option<usize> {
    match rec.code().cells().get(index)?.source {
        CellSource::LazySlot(slot) => Some(slot as usize),
        _ => None,
    }
}

/// A lazy binding holds either a cell or its unwrapped initial value. `OBJ` alone
/// cannot distinguish those cases. Special values are exact-value guarded by `get`.
fn lazy_binding(rec: &mut Recorder, slot: usize) -> RecResult<(IrRef, bool)> {
    let value = rec.value(slot);
    let r = rec.get(slot)?;
    if rec.ty(r).base() == IrType::OBJ {
        guard_type_is(rec, r, runtime(rec).type_of(value))?;
    }
    Ok((r, Gc::<vm::cell::ClosureCell>::downcast(value).is_some()))
}

fn new_cell(rec: &mut Recorder, contents: IrRef) -> RecResult<IrRef> {
    helpers::guard_unobserved_allocs(rec)?;
    let rt = runtime(rec);
    let class = rt.ty(BuiltinType::Cell).value(rt);
    let class = rec.kobj(class)?;
    let cell = rec.emit(IrOp::NEWCELL, IrType::OBJ.guarded(), class.0, 0)?;
    if rec.ir().const_bits(contents) != Some(Value::UNBOUND.to_bits()) {
        let field = rec.emit(IrOp::FREF, IrType::PTR, cell.0, Field::CellContents as u16)?;
        // No GC point between a fresh allocation and its first store.
        rec.emit(IrOp::FSTORE, IrType::NIL, field.0, contents.0)?;
    }
    Ok(cell)
}

/// Ordinary cells are allocated now; iteration-local lazy cells stay raw until captured.
pub(super) fn make_cell(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    use compiler::opflags::{MAKE_CELL_LAZY_EMPTY, MAKE_CELL_LAZY_NEXT};
    let contents = match insn.d {
        MAKE_CELL_LAZY_EMPTY => {
            let empty = kval(rec, Value::UNBOUND)?;
            rec.set(insn.a, empty);
            return Ok(());
        }
        MAKE_CELL_LAZY_NEXT => {
            let (r, boxed) = lazy_binding(rec, insn.a)?;
            if !boxed { return Ok(()); }
            // A cell stored as a user value needs an outer cell. Leave that case to
            // the interpreter rather than confusing a value with its binding.
            let Some(value) = cell_contents(rec.value(insn.a)) else { return generic::callg(rec, insn); };
            if value.is_obj() { return generic::callg(rec, insn); }
            let live = rec.emit(IrOp::FLOAD, IrType::VAL, r.0, Field::CellContents as u16)?;
            let ty = super::value_type(value);
            let raw = if ty == IrType::VAL || super::is_kpri(ty) {
                let expected = kval(rec, value)?;
                rec.guard(IrOp::EQ, live, expected)?;
                expected
            } else {
                rec.emit(IrOp::UNBOX, ty.guarded(), live.0, 0)?
            };
            rec.set(insn.a, raw);
            return Ok(());
        }
        0 => kval(rec, Value::UNBOUND)?,
        _ => value_ref(rec, insn.a)?,
    };
    if runtime(rec).heap().alloc_observed() { return generic::callg(rec, insn); }
    let cell = new_cell(rec, contents)?;
    rec.set(insn.a, cell);
    Ok(())
}

/// `CELL_REF A, D`: the cell itself (a frame slot's cell, or the frame function's closure
/// entry) to A; anything else through `CALLG`.
pub(super) fn cell_reference(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    if let Some(slot) = lazy_slot(rec, insn.d as usize) {
        let (contents, boxed) = lazy_binding(rec, slot)?;
        let cell = if boxed {
            contents
        } else {
            if runtime(rec).heap().alloc_observed() { return generic::callg(rec, insn); }
            let cell = new_cell(rec, contents)?;
            rec.set(slot, cell);
            cell
        };
        rec.set(insn.a, cell);
        return Ok(());
    }
    if let Some(value) = captured_value(rec, insn.d as usize)? {
        rec.set(insn.a, value);
        return Ok(());
    }
    let Some((cell, _)) = cell_ref(rec, insn.d as usize, false)? else {
        return generic::callg(rec, insn);
    };
    rec.set(insn.a, cell);
    Ok(())
}

/// `MAKE_FUNCTION A, B, C`: a small window can sink as `NEWFUNC`; a wider
/// capture-only window builds its closure tuple once and shares it with the function.
pub(super) fn make_function(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let code = rec.code();
    let (Some(&code_k), Some(&spec_k)) = (code.consts().get(insn.b), code.consts().get(insn.c))
    else {
        return generic::callg(rec, insn);
    };
    let spec = vm::code::function_spec(spec_k);
    let inputs = [
        FunctionInputs::DEFAULTS,
        FunctionInputs::KWDEFAULTS,
        FunctionInputs::ANNOTATE,
        FunctionInputs::TYPE_PARAMS,
    ]
    .into_iter()
    .filter(|&flag| spec.inputs.contains(flag))
    .count();
    // A shared environment is the one window word: the closure itself.
    let count = if spec.env.is_some() { 1 } else { inputs + spec.cells as usize };
    if Gc::<vm::code::Code>::downcast(code_k).is_none()
        || runtime(rec).heap().alloc_observed()
    {
        return generic::callg(rec, insn);
    }
    if count > 2 {
        if inputs != 0 { return generic::callg(rec, insn); }
        helpers::guard_unobserved_allocs(rec)?;
        let cells = (0..count)
            .map(|index| value_ref(rec, spec.base as usize + index))
            .collect::<RecResult<Vec<_>>>()?;
        let closure = new_tuple(rec, &cells)?;
        let code = rec.kobj(code_k)?;
        let parent = frame_function_ref(rec)?;
        let value = helpers::call(rec, helpers::CAPTURE_FUNCTION, &[code, parent, closure])?;
        let function = rec.emit(IrOp::UNBOX, IrType::FUNC.guarded(), value.0, 0)?;
        rec.set(insn.a, function);
        return Ok(());
    }
    let none = kval(rec, Value::NONE)?;
    let mut window = [none; 2];
    let updates = match &spec.env {
        Some(env) => {
            let Some((tuple, staged)) = environment(rec, spec.base, env)? else {
                return generic::callg(rec, insn);
            };
            window[0] = tuple;
            Some((tuple, staged, &env.targets))
        }
        None => {
            for (index, entry) in window.iter_mut().enumerate().take(count) {
                *entry = value_ref(rec, spec.base as usize + index)?;
            }
            None
        }
    };
    helpers::guard_unobserved_allocs(rec)?;
    let code_ref = rec.kobj(code_k)?;
    let spec_ref = ki64(rec, if spec.env.is_some() { vm::code::CLOSURE_SPEC } else { spec_k.as_int() })?;
    let mut parent = frame_function_ref(rec)?;
    // MAKE_FUNCTION reads only its parent's immutable globals and builtins. For a nested
    // construction the original parent supplies both; merely nesting two functions must
    // not make the outer allocation escape as a constructor argument.
    while rec.ir().op(parent) == IrOp::NEWFUNC {
        let chain = rec.ir().ins(parent).ref1();
        let [_, _, origin, _, _] = crate::ir::sunk::format_args(rec.ir(), chain)
            .ok_or(Abort("bad NEWFUNC arguments"))?;
        parent = origin;
    }
    // A frame function read from its header (a closure made anew per instance) is not a
    // constant, and the inline lowering builds the function from its parent's namespaces.
    // The function the recording ran rides in the second window word, free below two
    // captures (the helper reads no window word past them), as their witness: the inline
    // path checks the parent's globals and builtins against it (`asm::inline_func_plan`).
    // With two captures no window word is free: the parent's namespaces are guarded here,
    // once for every closure of the trace, and the function the recording ran is the parent.
    if !parent.is_const() && rec.ir().ty(parent).base() == IrType::FUNC {
        let recorded = frame_function_value(rec);
        if count < 2 {
            window[1] = rec.kobj(recorded)?;
        } else if inputs == 0 {
            // SAFETY: every running frame's header holds an exact function.
            let function = unsafe { frame_function(recorded) };
            for (field, namespace) in [
                (Field::FuncGlobals, function.globals()),
                (Field::FuncBuiltins, function.builtins()),
            ] {
                let loaded = rec.emit(IrOp::FLOAD, IrType::VAL, parent.0, field as u16)?;
                let expected = kval(rec, namespace)?;
                rec.guard(IrOp::EQ, loaded, expected)?;
            }
            parent = rec.kobj(recorded)?;
        }
    }
    // A sinkable allocation (jit-ir.md §3, `NEWFUNC`): an inlined generator expression's
    // function that nothing but snapshots and its forwarded readonly fields use is made only
    // by an exit that needs it.
    let mut chain = code_ref;
    for arg in [spec_ref, parent, window[0], window[1]] {
        chain = rec.emit(IrOp::CARG, IrType::NIL, chain.0, arg.0)?;
    }
    let function = rec.emit(IrOp::NEWFUNC, IrType::FUNC.guarded(), chain.0, 0)?;
    // NEWFUNC only attaches the tuple; it never reads its entries. Its exit replays
    // MAKE_FUNCTION, so commit writes to an existing environment only after it succeeds.
    if let Some((tuple, staged, targets)) = updates && !staged.is_empty() {
        let first = rec.emit(IrOp::FREF, IrType::PTR, tuple.0, Field::TupleItem0 as u16)?;
        for (value, &target) in staged.into_iter().zip(targets) {
            let offset = ki64(rec, i64::from(target))?;
            let at = aref(rec, first, offset)?;
            rec.emit(IrOp::ASTORE, IrType::NIL, at.0, value.0)?;
        }
        // The tuple may be old: one barrier for the stores.
        rec.emit(IrOp::OBAR, IrType::NIL, tuple.0, 0)?;
    }
    rec.set(insn.a, function);
    Ok(())
}

/// The largest shared environment a trace makes inline.
const MAX_INLINE_ENV: u32 = 64;

/// The shared environment and the entries still to store after `NEWFUNC`. Only a
/// fresh tuple can be initialized before the allocation. `None`: use the interpreter.
fn environment(rec: &mut Recorder, base: u32, env: &compiler::EnvSpec) -> RecResult<Option<(IrRef, Vec<IrRef>)>> {
    let slot = env.slot as usize;
    let live = rec.value(slot);
    let current = rec.get_val(slot)?;
    if Gc::<Tuple>::exact(live).is_some() {
        let staged = (base as usize..).take(env.targets.len())
            .map(|slot| value_ref(rec, slot))
            .collect::<RecResult<Vec<_>>>()?;
        let tuple = match rec.ir().ty(current).base() {
            IrType::TUPLE => current,
            IrType::VAL => {
                let tuple = rec.emit(IrOp::UNBOX, IrType::TUPLE.guarded(), current.0, 0)?;
                rec.set(slot, tuple);
                tuple
            }
            _ => return Ok(None),
        };
        return Ok(Some((tuple, staged)));
    }
    if !live.is_unbound() || env.len > MAX_INLINE_ENV {
        return Ok(None);
    }
    let unbound = kval(rec, Value::UNBOUND)?;
    if current != unbound {
        if rec.ir().ty(current).base() != IrType::VAL {
            return Ok(None);
        }
        rec.guard(IrOp::EQ, current, unbound)?;
    }
    helpers::guard_unobserved_allocs(rec)?;
    let undefined = kval(rec, Value::UNDEFINED)?;
    let mut values = vec![undefined; env.len as usize];
    for (slot, &target) in (base as usize..).zip(&env.targets) {
        values[target as usize] = value_ref(rec, slot)?;
    }
    let tuple = new_tuple(rec, &values)?;
    rec.set(slot, tuple);
    Ok(Some((tuple, Vec::new())))
}

/// The current contents of the cell `cell`.
fn cell_contents(cell: Value) -> Option<Value> {
    Gc::<vm::cell::ClosureCell>::downcast(cell).map(|cell| cell.get())
}

/// `LOAD_CELL A, D`: load the live cell contents and guard against an empty cell, or
/// guard the loaded identity for self recursion; the contents of an initialized `const`
/// binding's constant cell as a constant. An observed empty cell runs through `CALLG`.
pub(super) fn load_cell(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    if let Some(slot) = lazy_slot(rec, insn.d as usize) {
        let (value, boxed) = lazy_binding(rec, slot)?;
        if !boxed {
            if rec.value(slot).is_unbound() { return generic::callg(rec, insn); }
            rec.set(insn.a, value);
            return Ok(());
        }
    }
    if let Some(value) = captured_value(rec, insn.d as usize)? {
        rec.set(insn.a, value);
        return Ok(());
    }
    let Some((cell, cell_object)) = cell_ref(rec, insn.d as usize, true)? else {
        return generic::callg(rec, insn);
    };
    let Some(value) = cell_contents(cell_object).filter(|value| !value.is_unbound()) else {
        return generic::callg(rec, insn);
    };
    if cell.is_const()
        && rec.code().cells().get(insn.d as usize).is_some_and(|desc| desc.constant)
        && crate::deps::depend(rec, cell_object)?
    {
        // An initialized `const` binding is never stored again by bytecode: the contents of
        // this very cell are a constant of the trace, without a load or a guard. A store from
        // outside the bytecode (`cell_contents`, the C API) invalidates the trace.
        rec.note_pinned_cell(cell, value);
        let constant = rec.constant(value)?;
        rec.set(insn.a, constant);
        return Ok(());
    }
    let contents = rec.emit(IrOp::FLOAD, IrType::VAL, cell.0, Field::CellContents as u16)?;
    let top_level = Gc::<vm::function::Function>::downcast(value)
        .is_some_and(|function| !function.code().has_flags(CodeFlags::NESTED));
    let result = if cell.is_const()
        && rec.code().has_flags(CodeFlags::JS)
        && (value == frame_function_value(rec) || Gc::<Type>::downcast(value).is_some() || top_level)
    {
        // Guard the boxed identity once, rather than "not UNBOUND", an object
        // tag and another identity check at a class member, constructor or call of a
        // top-level function (`calls::inline_js` pins those).
        // Rebinding and deleting the cell both exit at LOAD_CELL. Method and
        // constructor lookup still guard their own versions.
        calls::guard_identity(rec, contents, value)?;
        rec.kobj(value)?
    } else {
        let unbound = kval(rec, Value::UNBOUND)?;
        rec.guard(IrOp::NE, contents, unbound)?;
        contents
    };
    rec.set(insn.a, result);
    Ok(())
}

/// `STORE_CELL A, D`: `FSTORE cell.contents` + `OBAR cell`.
pub(super) fn store_cell(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    if let Some(slot) = lazy_slot(rec, insn.a) {
        let (_, boxed) = lazy_binding(rec, slot)?;
        if !boxed {
            let (value, is_cell) = lazy_binding(rec, insn.d as usize)?;
            if is_cell { return generic::callg(rec, insn); }
            rec.set(slot, value);
            return Ok(());
        }
    }
    let Some((cell, value)) = cell_ref(rec, insn.a, false)? else {
        return generic::callg(rec, insn);
    };
    if cell_contents(value).is_none() {
        return generic::callg(rec, insn);
    }
    rec.note_object(cell, value);
    let stored = value_ref(rec, insn.d as usize)?;
    let field = rec.emit(IrOp::FREF, IrType::PTR, cell.0, Field::CellContents as u16)?;
    rec.emit(IrOp::FSTORE, IrType::NIL, field.0, stored.0)?;
    rec.emit(IrOp::OBAR, IrType::NIL, cell.0, 0)?;
    Ok(())
}

// ── container mutations, membership and strings ─────────────────────────────────────────

/// `LIST_APPEND A, D`: append to the exact list in A (the compiler built it).
pub(super) fn list_append(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    if !rec.value(insn.a).is_kind(Kind::List) {
        return generic::callg(rec, insn);
    }
    let items = rec.get(insn.a)?;
    let item = value_ref(rec, insn.d as usize)?;
    append(rec, rec.value(insn.a), items, item)
}

/// Append to an exact list. Specialize both ways: a trace recorded when the list is full
/// calls the growing helper, but exits before it if the list has room on a later execution.
/// Sparse bitmap bits past the logical length are always clear (present), so publishing
/// the next slot, unlike overwriting an existing slot, requires no bitmap update.
pub(super) fn append(rec: &mut Recorder, list: Value, items: IrRef, item: IrRef) -> RecResult<()> {
    let room = Gc::<List>::exact(list).is_some_and(|list| list::len(list) < list::capacity(list));
    if !room {
        let length = seq_len(rec, Seq::List, items)?;
        let capacity = rec.emit(IrOp::FLOAD, IrType::I64, items.0, Field::ListCap as u16)?;
        rec.guard(IrOp::EQ, length, capacity)?;
        helpers::call(rec, helpers::LIST_APPEND, &[items, item])?;
        return Ok(());
    }
    append_with_room(rec, items, item)
}

/// Guard and consume one spare slot, before any mutation on a capacity miss.
pub(super) fn append_with_room(rec: &mut Recorder, items: IrRef, item: IrRef) -> RecResult<()> {
    let length = seq_len(rec, Seq::List, items)?;
    let capacity = rec.emit(IrOp::FLOAD, IrType::I64, items.0, Field::ListCap as u16)?;
    rec.guard(IrOp::ULT, length, capacity)?;
    let storage = seq_items(rec, Seq::List, items)?;
    let at = aref(rec, storage, length)?;
    rec.emit(IrOp::ASTORE, IrType::NIL, at.0, item.0)?;
    let one = ki64(rec, 1)?;
    let longer = rec.emit(IrOp::ADD, IrType::I64, length.0, one.0)?;
    set_list_len(rec, items, longer)?;
    item_barrier(rec, items, length, item)
}

/// Append a short run to a private result. The only capacity guard precedes all
/// stores so a side exit resumes the complete append, never a partially copied run.
pub(super) fn append_many_with_room(rec: &mut Recorder, items: IrRef, values: &[IrRef]) -> RecResult<()> {
    if let [item] = values { return append_with_room(rec, items, *item); }
    let length = seq_len(rec, Seq::List, items)?;
    let capacity = rec.emit(IrOp::FLOAD, IrType::I64, items.0, Field::ListCap as u16)?;
    let count = ki64(rec, values.len() as i64)?;
    let longer = rec.emit(IrOp::ADD, IrType::I64, length.0, count.0)?;
    rec.guard(IrOp::ULE, longer, capacity)?;
    let storage = seq_items(rec, Seq::List, items)?;
    for (offset, &item) in values.iter().enumerate() {
        let index = if offset == 0 { length } else {
            let offset = ki64(rec, offset as i64)?;
            rec.emit(IrOp::ADD, IrType::I64, length.0, offset.0)?
        };
        let at = aref(rec, storage, index)?;
        rec.emit(IrOp::ASTORE, IrType::NIL, at.0, item.0)?;
        item_barrier(rec, items, index, item)?;
    }
    set_list_len(rec, items, longer)
}

/// `list.pop()` from an exact list: an empty list exits before the call so the interpreter
/// raises. With no index argument there is no tail to move and no write barrier is needed.
/// For both this and in-capacity append, if a sort is active, obtaining nonzero capacity
/// since the sort emptied the list already marked it modified (`objects::list::sort`).
pub(super) fn pop_last(rec: &mut Recorder, items: IrRef) -> RecResult<IrRef> {
    guard_dense_list(rec, items)?;
    let length = seq_len(rec, Seq::List, items)?;
    let zero = ki64(rec, 0)?;
    rec.guard(IrOp::NE, length, zero)?;
    let one = ki64(rec, 1)?;
    let last = rec.emit(IrOp::SUB, IrType::I64, length.0, one.0)?;
    let storage = seq_items(rec, Seq::List, items)?;
    let at = aref(rec, storage, last)?;
    let value = rec.emit(IrOp::ALOAD, IrType::VAL, at.0, 0)?;
    rec.emit(IrOp::ASTORE, IrType::NIL, at.0, IrRef::NONE.0)?;
    set_list_len(rec, items, last)?;
    Ok(value)
}

pub(super) fn set_list_len(rec: &mut Recorder, items: IrRef, length: IrRef) -> RecResult<()> {
    let field = rec.emit(IrOp::FREF, IrType::PTR, items.0, Field::ListLen as u16)?;
    rec.emit(IrOp::FSTORE, IrType::NIL, field.0, length.0)?;
    Ok(())
}

/// `SET_ADD A, D`: a guarded insertion or the `set_add` helper on the exact set in A
/// when the item needs no Python to hash and compare; else `CALLG`.
pub(super) fn set_add(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let (target, item) = (rec.value(insn.a), rec.value(insn.d as usize));
    let rt = runtime(rec);
    if !rt.is_exact(target, BuiltinType::Set) || set::lookup_fast(rt, target, item).is_none() {
        return generic::callg(rec, insn);
    }
    super::set_probe::add(rec, insn.a, insn.d as usize)
}

/// `DICT_SET A, B, C` (a dict display or comprehension): R[C] stored under R[B] in the exact
/// dict R[A] by the `dict_set` helper when the key needs no Python to hash and compare
/// (`MISSING` guarded: nothing stored otherwise); else `CALLG`.
pub(super) fn dict_store(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let (target, key) = (rec.value(insn.a), rec.value(insn.b));
    let leaf = Gc::<Dict>::exact(target)
        .is_some_and(|mapping| dict::lookup_fast(runtime(rec), mapping, key).is_some());
    if !leaf {
        return generic::callg(rec, insn);
    }
    let receiver = rec.get(insn.a)?;
    let key = value_ref(rec, insn.b)?;
    let value = value_ref(rec, insn.c)?;
    let result = helpers::call(rec, helpers::DICT_SET, &[receiver, key, value])?;
    let missing = kval(rec, Value::MISSING)?;
    rec.guard(IrOp::NE, result, missing)
}

/// `DEL_ITEM A, B`: `del` of a key an exact dict holds. Watchers and unsupported
/// comparisons go through the helper or interpreter; a miss raises there too.
pub(super) fn del_item(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let (target, key) = (rec.value(insn.a), rec.value(insn.b));
    let rt = runtime(rec);
    let Some(dict) = Gc::<Dict>::exact(target)
        .filter(|&mapping| matches!(dict::lookup_fast(rt, mapping, key), Some(Some(_))))
    else {
        return generic::callg(rec, insn);
    };
    let receiver = rec.get(insn.a)?;
    if let Some(DictProbe {
        index: bucket,
        entries,
        indices,
        slots,
        mode,
        layout,
        ..
    }) = dict_probe(
        rec,
        dict,
        receiver,
        key,
        Some(insn.b),
        dict::MODE_WATCHED | dict::MODE_JIT,
        DictProbeKind::Bucket,
    )? {
        let width = ki64(rec, i64::from(layout.width()))?;
        let offset = rec.emit(IrOp::MUL, IrType::I64, bucket.0, width.0)?;
        let bucket_at = rec.emit(IrOp::ADD, IrType::PTR, indices.0, offset.0)?;
        let ty = layout.bucket_type();
        let entry = rec.emit(IrOp::XLOAD, ty, bucket_at.0, u16::from(layout.width_log))?;
        let entry = rec.emit(IrOp::CONV, IrType::I64, entry.0, conv_mode(ty, IrType::I64))?;
        let first = dict_entry_word(rec, entry, layout)?;
        let empty = layout.dummy() + 1;
        let replacement = if mode & dict::MODE_COLLISIONS == 0 {
            // The existing mode guard proves that no bucket needs a dummy.
            ir_ok(rec.ir().k32(ty, empty))?
        } else {
            let displacement = rec.emit(IrOp::SUB, IrType::I64, bucket.0, slots.0)?;
            let flag_at = rec.emit(IrOp::ADD, IrType::PTR, indices.0, displacement.0)?;
            let low = rec.emit(IrOp::XLOAD, IrType::U8, flag_at.0, 0)?;
            if layout.width_log == 0 {
                low
            } else {
                let low = rec.emit(
                    IrOp::CONV,
                    IrType::I64,
                    low.0,
                    conv_mode(IrType::U8, IrType::I64),
                )?;
                let high = ki64(rec, i64::from(empty & !0xff))?;
                let bits = rec.emit(IrOp::BOR, IrType::I64, high.0, low.0)?;
                rec.emit(IrOp::CONV, ty, bits.0, conv_mode(IrType::I64, ty))?
            }
        };
        let one = ki64(rec, 1)?;

        // As in remove_at: use a dummy only if another probe may need to pass this bucket.
        // In either case publish a hole without restoring append credits or moving entries.
        let key_index = if layout.general {
            let hash = aref(rec, entries, first)?;
            let zero = ki64(rec, 0)?;
            rec.emit(IrOp::XSTORE, IrType::NIL, hash.0, zero.0)?;
            rec.emit(IrOp::ADD, IrType::I64, first.0, one.0)?
        } else {
            first
        };
        let key_at = aref(rec, entries, key_index)?;
        let value_index = rec.emit(IrOp::ADD, IrType::I64, key_index.0, one.0)?;
        let value_at = aref(rec, entries, value_index)?;
        let hole = kval(rec, Value::MISSING)?;
        rec.emit(IrOp::ASTORE, IrType::NIL, key_at.0, hole.0)?;
        rec.emit(IrOp::ASTORE, IrType::NIL, value_at.0, hole.0)?;
        rec.emit(IrOp::XSTORE, IrType::NIL, bucket_at.0, replacement.0)?;
        adjust_dict_field(rec, receiver, Field::DictUsed, -1)?;
        let unversioned = k32(rec, 0)?;
        store_dict_field(rec, receiver, Field::DictKeysVersion, unversioned)?;
        let unshaped = ir_ok(rec.ir().k32(IrType::U16, 0))?;
        store_dict_field(rec, receiver, Field::DictShape, unshaped)?;
        return adjust_dict_field(rec, receiver, Field::DictMutations, 1);
    }
    let key = value_ref(rec, insn.b)?;
    let result = helpers::call(rec, helpers::DICT_DEL, &[receiver, key])?;
    let missing = kval(rec, Value::MISSING)?;
    rec.guard(IrOp::NE, result, missing)
}

/// The outcome of `item in container` at record time when no Python decides it
/// ([`helpers::contains_leaf`]); `None` sends the instruction to `CALLG`.
pub(super) fn membership_outcome(rec: &Recorder, item: Value, container: Value) -> Option<bool> {
    helpers::contains_leaf(runtime(rec), item, container)
}

/// Emits `item in container` guarded to the recorded outcome `found` (a `MISSING` result,
/// decided by Python, fails the guard too). Exact sets and frozensets use a guarded inline
/// probe when it decides membership, else `set_contains`; other containers use `contains`.
pub(super) fn membership(
    rec: &mut Recorder,
    (item, key): (IrRef, Value),
    (container, value): (IrRef, Value),
    found: bool,
) -> RecResult<()> {
    let rt = runtime(rec);
    // An exact dict, or a subclass (an `OrderedDict`) whose `__contains__` is dict's: an
    // int, str or inline heap int key probes the table in IR ([`emit_dict_probe`]).
    // The probe hashes an int or str key typed; a heap int keeps its boxed word.
    let typed = if key.is_int() { IrType::INT } else if key.is_str() { IrType::STR } else { IrType::VAL };
    let item_type = rec.ir().ty(item).base();
    if rec.ir().ty(container).is_heap()
        && (key.is_bigint() || item_type == typed || item_type == IrType::VAL)
        && let Some(dict) = dict_slot(rt, value, Slot::Contains)
        && dict::identity_probe_layout(dict, key).is_some()
    {
        if value.kind() != Kind::Dict {
            guard_type_version(rec, container, dict.ty().version.get())?;
        }
        let kind = if found { DictProbeKind::Entry } else { DictProbeKind::Absent };
        let key_ref = |rec: &mut Recorder| {
            if key.is_bigint() || item_type == typed {
                Ok(item)
            } else {
                rec.emit(IrOp::UNBOX, typed.guarded(), item.0, 0)
            }
        };
        if emit_dict_probe(rec, dict, container, key, 0, kind, false, key_ref)?.is_some() {
            return Ok(());
        }
    }
    let set_type = [BuiltinType::Set, BuiltinType::FrozenSet]
        .into_iter()
        .find(|&ty| rt.is_exact(value, ty))
        .map(|ty| rt.ty(ty));
    let result = match set_type {
        Some(ty) if rec.ir().ty(container).is_heap() => {
            if !container.is_const() {
                guard_type_is(rec, container, ty)?;
            }
            if super::set_probe::membership(rec, container, value, item, key, found)? {
                return Ok(());
            }
            let container = rec.boxed(container)?;
            let item = rec.boxed(item)?;
            helpers::call(rec, helpers::SET_CONTAINS, &[container, item])?
        }
        _ => {
            let container = rec.boxed(container)?;
            let item = rec.boxed(item)?;
            helpers::call(rec, helpers::CONTAINS, &[item, container])?
        }
    };
    let expected = kval(rec, if found { Value::TRUE } else { Value::FALSE })?;
    rec.guard(IrOp::EQ, result, expected)
}


/// `FORMAT_VALUE` flags: a format spec is in C.
const FORMAT_HAS_SPEC: u32 = 4;

/// `FORMAT_VALUE A, B, C + X`: an exact str without conversion (or with `!s`) or spec is
/// itself; an int, float or exact str with a constant spec (or none) the compact formatter
/// takes goes through `format_spec` with the spec parsed now; another value that formats
/// without Python (with an exact-str spec, if any) through the `format` helper; anything
/// else through `CALLG`.
pub(super) fn format_value(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    if vm::tracemalloc::is_tracing() {
        // Let the observer see the individual field allocations at their interpreter PCs.
        return generic::callg(rec, insn);
    }
    let value = rec.value(insn.b);
    let flags = insn.x;
    if (flags == 0 || flags == 1) && value.is_str() {
        let text = rec.get(insn.b)?;
        rec.set(insn.a, text);
        return Ok(());
    }
    if let Some(word) = compact_spec(rec, insn, value)? {
        // A `BUILD_STR` in the same pure run may lay the field out in its own string.
        rec.begin_run()?;
        // The typed read guards the kind the word was made for.
        let operand = rec.get(insn.b)?;
        let word = ki64(rec, word as i64)?;
        let formatted = helpers::call(rec, helpers::FORMAT_SPEC, &[operand, word])?;
        let text = rec.emit(IrOp::UNBOX, IrType::STR.guarded(), formatted.0, 0)?;
        rec.set(insn.a, text);
        return Ok(());
    }
    let has_spec = flags & FORMAT_HAS_SPEC != 0;
    let spec_ok = !has_spec || rec.value(insn.c).is_str();
    if !helpers::formats_natively(value) || !spec_ok {
        return generic::callg(rec, insn);
    }
    // The typed read guards the kind the helper's contract needs.
    let operand = rec.get(insn.b)?;
    let spec = if has_spec {
        rec.get(insn.c)?
    } else {
        kval(rec, Value::UNBOUND)?
    };
    let conversion = ir_ok(rec.ir().k32(IrType::I32, flags & 3))?;
    let result = helpers::call(rec, helpers::FORMAT, &[operand, spec, conversion])?;
    rec.set(insn.a, result);
    Ok(())
}

/// The compact spec word of a `FORMAT_VALUE` of an int, float or exact str whose spec is
/// absent or a constant of the trace, when the compact formatter takes it.
fn compact_spec(rec: &mut Recorder, insn: &Insn, value: Value) -> RecResult<Option<u64>> {
    if !matches!(value.kind(), Kind::Int | Kind::Float | Kind::Str) {
        return Ok(None);
    }
    let spec = if insn.x & FORMAT_HAS_SPEC == 0 {
        runtime(rec).shared().consts.empty_str
    } else {
        let spec = rec.value(insn.c);
        if !spec.is_str() || !rec.get(insn.c)?.is_const() {
            return Ok(None);
        }
        spec
    };
    Ok(Gc::<Str>::exact(spec)
        .and_then(|spec| objects::format::compact_spec(value, spec, insn.x & 3)))
}

/// `BUILD_STR A, B, C`: `''` for no part, the part itself for one; parts that `format_spec`
/// made in the pure run going on are formatted in place by a `str_plan`, as are more than
/// four parts some constant; else the exact-str parts joined by `str_build`, up to four per
/// allocation; a non-str part (which raises) through `CALLG`. The pure run ends here.
pub(super) fn build_str(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    if vm::tracemalloc::is_tracing() {
        return generic::callg(rec, insn);
    }
    let built = build_str_parts(rec, insn);
    rec.end_run();
    built
}

/// [`build_str`] but for ending the pure run.
fn build_str_parts(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    if insn.c == 0 {
        let empty = rec.kobj(runtime(rec).shared().consts.empty_str)?;
        rec.set(insn.a, empty);
        return Ok(());
    }
    if !(0..insn.c).all(|index| rec.value(insn.b + index).is_str()) {
        return generic::callg(rec, insn);
    }
    // A constant `""` part (a defaulted `${x ?? ""}`) adds nothing to the text.
    let mut parts = Vec::with_capacity(insn.c);
    let mut slots = Vec::with_capacity(insn.c);
    for slot in insn.b..insn.b + insn.c {
        let part = rec.get(slot)?;
        if part.is_const() && Gc::<Str>::exact(rec.value(slot)).is_some_and(|text| objects::string::len(text) == 0) {
            continue;
        }
        parts.push(part);
        slots.push(slot);
    }
    let js = rec.code().has_flags(CodeFlags::JS);
    if parts.is_empty() {
        if js {
            rec.end_run();
        }
        let empty = rec.kobj(runtime(rec).shared().consts.empty_str)?;
        rec.set(insn.a, empty);
        return Ok(());
    }
    if let [only] = parts[..] {
        if js {
            rec.end_run();
        }
        rec.set(insn.a, only);
        return Ok(());
    }
    if js && let Some(joined) = js_plain_number_join(rec, insn, &parts, &slots)? {
        rec.end_run();
        rec.set(insn.a, joined);
        return Ok(());
    }
    let short = if js && parts.len() <= SHORT_JOIN_PARTS {
        let mut observed = [Value::NONE; SHORT_JOIN_PARTS];
        for (value, &slot) in observed.iter_mut().zip(&slots) {
            *value = rec.value(slot);
        }
        short_str_join(rec, parts.iter().copied().zip(observed))?
    } else {
        None
    };
    if short.is_none() {
        let plan = plan_parts(rec, insn, (&parts, &slots), js)?;
        let formats = plan.iter().any(|part| matches!(part, PlanPart::Format(..)));
        if formats || parts.len() > 4 && parts.iter().any(|part| part.is_const()) {
            let text = build_planned(rec, &plan, js)?;
            if js {
                rec.end_run();
            }
            rec.set(insn.a, text);
            return Ok(());
        }
    }
    // Up to four parts per `str_build` (one allocation each): the text so far, then three
    // more parts per further step.
    let split = if short.is_some() { parts.len() } else { parts.len().min(4) };
    let (first, mut rest) = parts.split_at(split);
    let mut text = match short {
        Some(text) => text,
        None => str_build(rec, first)?,
    };
    while !rest.is_empty() {
        let (next, tail) = rest.split_at(rest.len().min(3));
        let mut step = Vec::with_capacity(4);
        step.push(text);
        step.extend_from_slice(next);
        text = str_build(rec, &step)?;
        rest = tail;
    }
    if js {
        rec.end_run();
        if parts.len() <= 4 {
            let mut sources = [ConcatPart::Ref(IrRef::NONE); 4];
            for (index, &part) in parts.iter().enumerate() {
                sources[index] = if part.is_const() {
                    ConcatPart::Ref(part)
                } else {
                    ConcatPart::Reg(slots[index])
                };
            }
            rec.set_fresh(text, insn.a, FreshKind::Concat { parts: sources, len: parts.len() as u8 });
        }
    }
    rec.set(insn.a, text);
    Ok(())
}

/// A part of a `BUILD_STR` joined by `str_plan`.
#[derive(Clone, Copy)]
enum PlanPart {
    /// A constant str.
    Const(Value),
    /// A typed `str` ref.
    Arg(IrRef),
    /// A typed int, float or str ref formatted in place by a compact spec word.
    Format(IrRef, u64),
}

/// A field produced in the current pure run and used only by this template becomes its
/// operand and format word. The run's snapshots predate any producer we drop.
fn plan_parts(
    rec: &mut Recorder,
    insn: &Insn,
    (parts, slots): (&[IrRef], &[usize]),
    js: bool,
) -> RecResult<Vec<PlanPart>> {
    let start = rec.run_start();
    let mut plan = Vec::with_capacity(parts.len());
    for (&part, &slot) in parts.iter().zip(slots) {
        if part.is_const() {
            plan.push(PlanPart::Const(rec.value(slot)));
            continue;
        }
        if js {
            let fused = start.and_then(|start| fuse_js_field(rec, insn, parts, &plan, part, start));
            plan.push(fused.unwrap_or(PlanPart::Arg(part)));
            continue;
        }
        let fused = start.and_then(|start| fusible_format(rec, part, start));
        let Some((operand, word, dropped)) = fused else {
            plan.push(PlanPart::Arg(part));
            continue;
        };
        for r in dropped {
            rec.ir().nop(r);
        }
        let none = kval(rec, Value::NONE)?;
        rec.set(slot, none);
        plan.push(PlanPart::Format(operand, word));
    }
    Ok(plan)
}

/// The operand and word of `part` when it is the `UNBOX` of a `format_spec` call made since
/// `start` that only its `ERRCHK` and that `UNBOX` use and only one slot holds, with the
/// instructions to drop for it (the `ERRCHK`, the `UNBOX`, the call and its argument).
fn fusible_format(
    rec: &mut Recorder,
    part: IrRef,
    start: IrRef,
) -> Option<(IrRef, u64, [IrRef; 4])> {
    if part < start || rec.slots_holding(part) != 1 {
        return None;
    }
    let ir = rec.ir();
    let unbox = ir.ins(part);
    if unbox.op() != IrOp::UNBOX {
        return None;
    }
    let call = IrRef(unbox.op1);
    let called = ir.ins(call);
    if call < start || called.op() != IrOp::CALLA || called.op2 != helpers::FORMAT_SPEC.0 {
        return None;
    }
    let carg = IrRef(called.op1);
    let args = ir.ins(carg);
    if args.op() != IrOp::CARG {
        return None;
    }
    let word = ir.const_raw(IrRef(args.op2))?;
    let mut errchk = None;
    for index in call.0 + 1..ir.nins().0 {
        let r = IrRef(index);
        let ins = ir.ins(r);
        let info = ins.op().info();
        let uses = |kind: Operand, operand: u16| {
            kind == Operand::Ref && (operand == call.0 || operand == part.0)
        };
        if !uses(info.op1, ins.op1) && !uses(info.op2, ins.op2) {
            continue;
        }
        match ins.op() {
            IrOp::ERRCHK if ins.op1 == call.0 && errchk.is_none() => errchk = Some(r),
            IrOp::UNBOX if r == part => {}
            _ => return None,
        }
    }
    Some((IrRef(args.op1), word, [errchk?, part, call, carg]))
}

/// Match an exact JS conversion and, optionally, a constant-width pad on top of it.
/// Do not remove a producer if another field, a live slot, an instruction or a snapshot
/// still needs it. The property and callee guards are deliberately not part of the chain.
fn fuse_js_field(
    rec: &mut Recorder,
    insn: &Insn,
    parts: &[IrRef],
    previous: &[PlanPart],
    part: IrRef,
    start: IrRef,
) -> Option<PlanPart> {
    if parts.iter().filter(|&&r| r == part).count() != 1 {
        return None;
    }
    let private = |refs: &[IrRef]| {
        !previous.iter().any(|p| match *p {
            PlanPart::Arg(r) | PlanPart::Format(r, _) => refs.contains(&r),
            PlanPart::Const(_) => false,
        }) && js_field_private(rec, insn, parts, part, start, refs)
    };
    let mut dropped = [IrRef::NONE_OPERAND; 11];
    let (operand, word, n) = {
        let ir = &rec.ir;
        let (call, called) = js_string_call(ir, part, start)?;
        let (operand, word, n) = if called.op2 == helpers::natives::JS_LEAF.0 {
            let tail = called.ref1();
            let fill = ir.ins(tail);
            let width = ir.ins(fill.ref1());
            let recv = ir.ins(width.ref1());
            if [fill, width, recv].iter().any(|cell| cell.op() != IrOp::CARG) {
                return None;
            }
            let selector = ir.const_raw(recv.ref1())?;
            let at_start = match selector {
                k if k == JsLeaf::StringPadStart as u64 => true,
                k if k == JsLeaf::StringPadEnd as u64 => false,
                _ => return None,
            };
            let width_value = Value::from_bits(ir.const_bits(width.ref2())?);
            if !width_value.is_int() {
                return None;
            }
            let target = usize::try_from(width_value.as_int()).ok()?;
            let fill_value = Value::from_bits(ir.const_bits(fill.ref2())?);
            let point = if fill_value.is_undefined() {
                u32::from(b' ')
            } else {
                let text = Gc::<Str>::exact(fill_value)?;
                objects::string::single_code_point(text)?
            };
            let refusal = IrRef(call.0 + 2);
            let guard = ir.ins(refusal);
            if guard.op() != IrOp::NE
                || guard.ref1() != call
                || ir.const_bits(guard.ref2()) != Some(Value::UNBOUND.to_bits())
            {
                return None;
            }

            let receiver = recv.ref2();
            dropped[..7].copy_from_slice(&[
                part, call, IrRef(call.0 + 1), refusal, tail, fill.ref1(), width.ref1(),
            ]);
            if let Some((number, conversion, count)) = js_int_conversion(ir, receiver, start) {
                dropped[7..7 + count].copy_from_slice(&conversion[..count]);
                if private(&dropped[..7 + count]) {
                    let word = format::js_template_word(true, target, point, at_start)?;
                    (number, word, 7 + count)
                } else {
                    let word = format::js_template_word(false, target, point, at_start)?;
                    (receiver, word, 7)
                }
            } else {
                let word = format::js_template_word(false, target, point, at_start)?;
                (receiver, word, 7)
            }
        } else {
            let (number, conversion, count) = js_int_conversion(ir, part, start)?;
            dropped[..count].copy_from_slice(&conversion[..count]);
            let word = format::js_template_word(true, 0, u32::from(b' '), false)?;
            (number, word, count)
        };
        if n == 7 && ir.ty(operand).base() != IrType::STR {
            return None;
        }
        (operand, word, n)
    };
    let dropped = &dropped[..n];
    if !private(dropped) {
        return None;
    }
    for &r in dropped {
        rec.ir().nop(r);
    }
    for slot in &mut rec.slots {
        if dropped.contains(slot) {
            *slot = IrRef::NONE_OPERAND;
        }
    }
    Some(PlanPart::Format(operand, word))
}

fn js_string_call(ir: &IrBuf, part: IrRef, start: IrRef) -> Option<(IrRef, crate::ir::IrIns)> {
    if part < start || ir.op(part) != IrOp::UNBOX || ir.ty(part).base() != IrType::STR {
        return None;
    }
    let call = ir.ins(part).ref1();
    let called = ir.ins(call);
    let check = IrRef(call.0 + 1);
    (call >= start
        && called.op() == IrOp::CALLA
        && ir.op(check) == IrOp::ERRCHK
        && ir.ins(check).ref1() == call)
        .then_some((call, called))
}

/// The int `ToString` converted for the template part `part` in the run from `start`, with
/// the refs to drop for it and their count: the part, the call and its check, and the `BOX`
/// that made its argument. A boxed value the int was unboxed from (a typed argument whose
/// box `Recorder::boxed` reused) stays, and the run's own `UNBOX` of it is the int.
fn js_int_conversion(ir: &IrBuf, part: IrRef, start: IrRef) -> Option<(IrRef, [IrRef; 4], usize)> {
    js_number_conversion(ir, part, start).filter(|&(number, _, _)| ir.ty(number).base() == IrType::INT)
}

fn js_number_conversion(ir: &IrBuf, part: IrRef, start: IrRef) -> Option<(IrRef, [IrRef; 4], usize)> {
    let numeric = |r| matches!(ir.ty(r).base(), IrType::INT | IrType::FLT);
    let (call, called) = js_string_call(ir, part, start)?;
    let boxed = called.ref1();
    if called.op2 != helpers::JS_TO_STRING.0 {
        return None;
    }
    let check = IrRef(call.0 + 1);
    if boxed >= start && ir.op(boxed) == IrOp::BOX {
        let number = ir.ins(boxed).ref1();
        return numeric(number).then_some((number, [part, call, check, boxed], 4));
    }
    let number = (start.0..call.0).map(IrRef).find(|&r| {
        ir.op(r) == IrOp::UNBOX && ir.ins(r).ref1() == boxed && numeric(r)
    })?;
    Some((number, [part, call, check, check], 3))
}

fn js_field_private(
    rec: &Recorder,
    insn: &Insn,
    parts: &[IrRef],
    part: IrRef,
    start: IrRef,
    dropped: &[IrRef],
) -> bool {
    let ir = &rec.ir;
    let live = rec.live.index_of(insn.next);
    !parts.iter().any(|r| *r != part && dropped.contains(r))
        && !rec.slots[rec.baseslot..].iter().enumerate().any(|(slot, r)| {
            slot != insn.a
                && dropped.contains(r)
                && live.map_or(slot < rec.code().live_top(insn.next), |row| {
                    rec.live.contains(row, slot as u32)
                })
        })
        && !ir.inst_refs().filter(|&r| r >= start && !dropped.contains(&r)).any(|r| {
            let i = ir.ins(r);
            let info = i.op().info();
            (info.op1 == Operand::Ref && dropped.contains(&i.ref1()))
                || (info.op2 == Operand::Ref && dropped.contains(&i.ref2()))
        })
        && !(0..ir.snaps().len() as u32).any(|n| {
            ir.snap_values(n).any(|entry| dropped.contains(&entry.value()))
        })
}

/// A short join's recorded values, in the same order as its surviving parts.
fn short_join_values(rec: &Recorder, slots: &[usize]) -> [Value; 4] {
    let mut observed = [Value::NONE; 4];
    for (value, &slot) in observed.iter_mut().zip(slots) {
        *value = rec.value(slot);
    }
    observed
}

/// Replace private primitive conversions with raw numeric operands to a typed join.
fn js_plain_number_join(
    rec: &mut Recorder,
    insn: &Insn,
    parts: &[IrRef],
    slots: &[usize],
) -> RecResult<Option<IrRef>> {
    use string::template::PartKind;
    let Some(start) = rec.run_start() else { return Ok(None) };
    let mut operands = [IrRef::NONE; 4];
    let mut dropped = [[IrRef::NONE; 4]; 4];
    if parts.len() > operands.len() {
        return Ok(None);
    }
    let mut layout = 0_i64;
    let mut has_number = false;
    for (i, &text) in parts.iter().enumerate() {
        // Keep the existing padded-field plan, including its nonescaping length rewrite.
        if js_string_call(&rec.ir, text, start).is_some_and(|(_, call)| call.op2 == helpers::natives::JS_LEAF.0) {
            return Ok(None);
        }
        let (operand, kind) = if let Some((number, conversion, count)) = js_number_conversion(&rec.ir, text, start)
            && js_field_private(rec, insn, parts, text, start, &conversion[..count])
        {
            dropped[i][..count].copy_from_slice(&conversion[..count]);
            has_number = true;
            (number, if rec.ty(number).base() == IrType::INT { PartKind::Integer } else { PartKind::Double })
        } else {
            (text, PartKind::Text)
        };
        operands[i] = operand;
        layout |= i64::from(kind as u8) << (2 * i);
    }
    if !has_number {
        return Ok(None);
    }
    for r in dropped.into_iter().flatten().filter(|r| *r != IrRef::NONE) {
        rec.ir().nop(r);
        for slot in &mut rec.slots {
            if *slot == r {
                *slot = IrRef::NONE_OPERAND;
            }
        }
    }
    let observed = short_join_values(rec, slots);
    if let Some(joined) = short_str_join(rec, operands[..parts.len()].iter().copied().zip(observed))? {
        return Ok(Some(joined));
    }
    helpers::guard_unobserved_allocs(rec)?;
    let layout = rec.ki64(layout)?;
    let none = kval(rec, Value::NONE)?;
    for arg in &mut operands {
        if *arg == IrRef::NONE {
            *arg = none;
        }
    }
    let [a, b, c, d] = operands;
    let joined = helpers::call(rec, helpers::natives::JS_TEMPLATE_NUMBER, &[layout, a, b, c, d])?;
    rec.emit(IrOp::UNBOX, IrType::STR.guarded(), joined.0, 0).map(Some)
}

/// `BUILD_STR` by `str_plan` steps over `parts`, each taking up to four refs (the text so
/// far first) and the constant strs and words among them, one allocation each.
fn build_planned(rec: &mut Recorder, parts: &[PlanPart], js: bool) -> RecResult<IrRef> {
    let half = |bits: u64| Value::int((bits & 0xffff_ffff) as i64).ok_or(Abort("format word"));
    let mut text = None;
    let mut index = 0;
    while index < parts.len() {
        let mut items = Vec::with_capacity(helpers::STR_PLAN_ITEMS);
        let mut args = Vec::with_capacity(4);
        if js {
            items.push(Value::UNDEFINED);
        }
        if let Some(prefix) = text {
            items.push(Value::NONE);
            args.push(prefix);
        }
        while let Some(&part) = parts.get(index) {
            let room = helpers::STR_PLAN_ITEMS - items.len();
            match part {
                PlanPart::Const(value) if room >= 1 => items.push(value),
                PlanPart::Arg(r) if room >= 1 && args.len() < 4 => {
                    items.push(Value::NONE);
                    args.push(r);
                }
                PlanPart::Format(operand, word) if room >= 2 && args.len() < 4 => {
                    items.push(half(word >> 32)?);
                    items.push(half(word)?);
                    args.push(operand);
                }
                _ => break,
            }
            index += 1;
        }
        text = Some(str_plan(rec, &items, &args)?);
    }
    text.ok_or(Abort("empty string plan"))
}

/// `str_plan` of the plan `items` (constant strs, `None` for each of `args` in order), its
/// `UNBOUND` guard and the result typed `str`.
fn str_plan(rec: &mut Recorder, items: &[Value], args: &[IrRef]) -> RecResult<IrRef> {
    // SAFETY: the recording's thread is stopped between two instructions; no other borrow
    // of its runtime is live here. The constant strs are rooted by the code that loads them.
    let rt = unsafe { &mut vm::VmThread::from_thread(rec.st().th).rt };
    let plan = tuple::from_slice(rt, items).map_err(|_| {
        rt.clear_exception();
        Abort("string plan allocation")
    })?;
    let plan = rec.kobj(plan)?;
    let none = kval(rec, Value::NONE)?;
    let mut refs = [none; 4];
    for (target, &arg) in refs.iter_mut().zip(args) {
        *target = arg;
    }
    let [p0, p1, p2, p3] = refs;
    let built = helpers::call(rec, helpers::STR_PLAN, &[plan, p0, p1, p2, p3])?;
    let unbound = kval(rec, Value::UNBOUND)?;
    rec.guard(IrOp::NE, built, unbound)?;
    rec.emit(IrOp::UNBOX, IrType::STR.guarded(), built.0, 0)
}

const SHORT_JOIN_PARTS: usize = 8;

/// A source for the short Latin-1 join: an exact text or a plain single decimal digit.
#[derive(Clone, Copy)]
enum ShortStrPart {
    Text(IrRef, Gc<Str>),
    Digit(IrRef),
}

/// Bump-allocate a short Latin-1 result and initialize its packed payload in IR.
fn short_str_join(
    rec: &mut Recorder,
    parts: impl ExactSizeIterator<Item = (IrRef, Value)>,
) -> RecResult<Option<IrRef>> {
    let mut sources = [None; SHORT_JOIN_PARTS];
    if parts.len() > sources.len() {
        return Ok(None);
    }
    let mut total = 0;
    let mut ascii = true;
    for (slot, (part, value)) in sources.iter_mut().zip(parts) {
        let Some(text) = Gc::<Str>::exact(value) else { return Ok(None) };
        if !text.has_inline_units() {
            return Ok(None);
        }
        let Some(bytes) = string::narrow_units(&text) else { return Ok(None) };
        if bytes.len() > string::INLINE_JOIN_LIMIT {
            return Ok(None);
        }
        total += bytes.len();
        ascii &= string::is_ascii(text);
        *slot = Some(match rec.ty(part).base() {
            IrType::STR => ShortStrPart::Text(part, text),
            IrType::INT if matches!(bytes, [b'0'..=b'9']) => ShortStrPart::Digit(part),
            _ => return Ok(None),
        });
    }
    if sources.iter().flatten().any(|source| matches!(source, ShortStrPart::Text(r, _) if !r.is_const())) {
        let Some(spec) = string::inline_join_variable_spec(total) else { return Ok(None) };
        if sources.iter().flatten().any(|source| matches!(source, ShortStrPart::Text(_, text) if string::len(*text) > 7)) {
            return Ok(None);
        }
        return variable_str_join(rec, sources, spec).map(Some);
    }
    let Some(spec) = string::inline_join_spec(total, ascii) else { return Ok(None) };
    helpers::guard_unobserved_allocs(rec)?;
    let zero = rec.ki64(0)?;
    let mut words = [zero; 5];
    let mut dst = 0;
    for source in sources.into_iter().flatten() {
        let text = match source {
            ShortStrPart::Text(_, text) => text,
            ShortStrPart::Digit(part) => {
                let byte = short_join_digit(rec, part)?;
                let word = &mut words[dst / 8];
                *word = append_str_bits(rec, *word, byte, dst % 8)?;
                dst += 1;
                continue;
            }
        };
        let bytes = string::narrow_units(&text).expect("checked Latin-1");
        let mut src = 0;
        while src < bytes.len() {
            let n = (8 - dst % 8).min(bytes.len() - src);
            let mut word = [0; 8];
            word[..n].copy_from_slice(&bytes[src..src + n]);
            let word = rec.ki64(i64::from_le_bytes(word))?;
            let entry = &mut words[dst / 8];
            *entry = append_str_bits(rec, *entry, word, dst % 8)?;
            src += n;
            dst += n;
        }
    }
    let ty = runtime(rec).ty(BuiltinType::Str);
    let class = rec.kobj(ty.value(runtime(rec)))?;
    let joined = rec.emit(IrOp::NEWSTRJOIN, IrType::STR.guarded(), class.0, spec)?;
    for (i, &word) in words[..(total + 1).div_ceil(8)].iter().enumerate() {
        let field = Field::StrJoinWord0 as u16 + i as u16;
        let at = rec.emit(IrOp::FREF, IrType::PTR, joined.0, field)?;
        rec.emit(IrOp::FSTORE, IrType::NIL, at.0, word.0)?;
    }
    Ok(Some(joined))
}

/// A plain decimal digit, guarded when the trace has no constant-mask proof.
fn short_join_digit(rec: &mut Recorder, part: IrRef) -> RecResult<IrRef> {
    let digit = if let Some((digit, 0..=9)) = masked_int(rec, part) {
        digit
    } else {
        let digit = widen(rec, part)?;
        let nine = rec.ki64(9)?;
        rec.guard(IrOp::ULE, digit, nine)?;
        digit
    };
    let ascii_zero = rec.ki64(i64::from(b'0'))?;
    rec.emit(IrOp::BOR, IrType::I64, digit.0, ascii_zero.0)
}

/// Pack flat Latin-1 pieces into the observed size class, with runtime byte offsets.
fn variable_str_join(
    rec: &mut Recorder,
    sources: [Option<ShortStrPart>; SHORT_JOIN_PARTS],
    spec: u16,
) -> RecResult<IrRef> {
    helpers::guard_unobserved_allocs(rec)?;
    let zero = rec.ki64(0)?;
    let one = rec.ki64(1)?;
    let ascii = rec.ki64(i64::from(Str::ASCII_FLAG))?;
    let mut state = ascii;
    let mut total = zero;
    let capacity = i64::from(spec as u8);
    let nwords = (capacity as usize + 1) / 8;
    let mut fields = [None; SHORT_JOIN_PARTS];
    for (field, source) in fields.iter_mut().zip(sources.into_iter().flatten()) {
        let (word, length, dynamic) = match source {
            ShortStrPart::Text(r, _) if !r.is_const() => {
                let tag = rec.emit(IrOp::FLOAD, IrType::U32, r.0, Field::StrState as u16)?;
                let tag = rec.emit(IrOp::CONV, IrType::I64, tag.0, conv_mode(IrType::U32, IrType::I64))?;
                let mask = rec.ki64(i64::from(Str::FIELDS_PIN_MASK))?;
                let layout = rec.emit(IrOp::BAND, IrType::I64, tag.0, mask.0)?;
                rec.guard(IrOp::EQ, layout, one)?;
                state = rec.emit(IrOp::BAND, IrType::I64, state.0, tag.0)?;
                let length = rec.emit(IrOp::FLOAD, IrType::I64, r.0, Field::StrLength as u16)?;
                if nwords != 1 {
                    let seven = rec.ki64(7)?;
                    rec.guard(IrOp::ULE, length, seven)?;
                }
                // A flat str owns the first eight bytes of its padded slot, even if
                // fewer than eight are initialized. Mask out padding before using it.
                let data = rec.emit(IrOp::FREF, IrType::PTR, r.0, Field::StrData as u16)?;
                let word = rec.emit(IrOp::XLOAD, IrType::I64, data.0, XLOAD_READONLY | 3)?;
                (word, length, true)
            }
            ShortStrPart::Text(_, text) => {
                if !string::is_ascii(text) {
                    state = zero;
                }
                let bytes = string::narrow_units(&text).expect("checked Latin-1");
                let mut word = [0; 8];
                word[..bytes.len()].copy_from_slice(bytes);
                (rec.ki64(i64::from_le_bytes(word))?, rec.ki64(bytes.len() as i64)?, false)
            }
            ShortStrPart::Digit(r) => (short_join_digit(rec, r)?, one, false),
        };
        *field = Some((word, length, dynamic, total));
        total = rec.emit(IrOp::ADD, IrType::I64, total.0, length.0)?;
    }
    let limit = rec.ki64(capacity)?;
    rec.guard(IrOp::ULE, total, limit)?;
    if nwords != 1 {
        let seven = rec.ki64(7)?;
        rec.guard(IrOp::UGT, total, seven)?;
    }
    let three = rec.ki64(3)?;
    let all = rec.ki64(-1)?;
    let mut payload = [zero; 3];
    let mut max_suffix = 0_usize;
    for (mut word, length, dynamic, offset) in fields.into_iter().flatten().rev() {
        let bits = rec.emit(IrOp::BSHL, IrType::I64, length.0, three.0)?;
        if dynamic {
            let high = rec.emit(IrOp::BSHL, IrType::I64, all.0, bits.0)?;
            let low = rec.emit(IrOp::BNOT, IrType::I64, high.0, 0)?;
            word = rec.emit(IrOp::BAND, IrType::I64, word.0, low.0)?;
        }
        if nwords == 1 {
            let offset = rec.emit(IrOp::BSHL, IrType::I64, offset.0, three.0)?;
            let word = rec.emit(IrOp::BSHL, IrType::I64, word.0, offset.0)?;
            payload[0] = rec.emit(IrOp::BOR, IrType::I64, payload[0].0, word.0)?;
            continue;
        }
        // g << (8*n) across words. For n=0 two right shifts totalling 64,
        // rather than one wrapping shift, make the incoming high bits zero.
        let prior = max_suffix;
        max_suffix += if dynamic { 7 } else { rec.ir().const_raw(length).expect("fixed length") as usize };
        if prior != 0 {
            let eight = rec.ki64(8)?;
            let last = rec.ki64(56)?;
            let down = rec.emit(IrOp::SUB, IrType::I64, last.0, bits.0)?;
            for i in (1..max_suffix.div_ceil(8).min(nwords)).rev() {
                let hi = rec.emit(IrOp::BSHR, IrType::I64, payload[i - 1].0, eight.0)?;
                let hi = rec.emit(IrOp::BSHR, IrType::I64, hi.0, down.0)?;
                let lo = rec.emit(IrOp::BSHL, IrType::I64, payload[i].0, bits.0)?;
                payload[i] = rec.emit(IrOp::BOR, IrType::I64, hi.0, lo.0)?;
            }
        }
        let lower = rec.emit(IrOp::BSHL, IrType::I64, payload[0].0, bits.0)?;
        payload[0] = rec.emit(IrOp::BOR, IrType::I64, lower.0, word.0)?;
    }
    let state = rec.emit(IrOp::BOR, IrType::I64, state.0, one.0)?;
    let state = rec.emit(IrOp::CONV, IrType::U32, state.0, conv_mode(IrType::I64, IrType::U32))?;
    let class = runtime(rec).ty(BuiltinType::Str);
    let class = rec.kobj(class.value(runtime(rec)))?;
    let joined = rec.emit(IrOp::NEWSTRJOIN, IrType::STR.guarded(), class.0, spec)?;
    let metadata = [(Field::StrLength as u16, total), (Field::StrState as u16, state)];
    let payload = payload.into_iter().take(nwords).enumerate()
        .map(|(i, word)| (Field::StrJoinWord0 as u16 + i as u16, word));
    for (field, value) in metadata.into_iter().chain(payload) {
        let at = rec.emit(IrOp::FREF, IrType::PTR, joined.0, field)?;
        rec.emit(IrOp::FSTORE, IrType::NIL, at.0, value.0)?;
    }
    Ok(joined)
}

/// Add the low bytes of `high` at byte `pos` of a packed word.
fn append_str_bits(rec: &mut Recorder, low: IrRef, mut high: IrRef, pos: usize) -> RecResult<IrRef> {
    if pos != 0 {
        let shift = rec.ki64((8 * pos) as i64)?;
        high = rec.emit(IrOp::BSHL, IrType::I64, high.0, shift.0)?;
    }
    rec.emit(IrOp::BOR, IrType::I64, low.0, high.0)
}

/// `str_build` of the 2 to 4 typed `str` refs `parts`, its `UNBOUND` guard and the result
/// typed `str`.
fn str_build(rec: &mut Recorder, parts: &[IrRef]) -> RecResult<IrRef> {
    if rec.code().has_flags(CodeFlags::JS) && parts.iter().all(|&r| rec.ty(r).base() == IrType::STR) {
        let helper = match parts.len() {
            2 => helpers::natives::JS_CONCAT2,
            3 => helpers::natives::JS_CONCAT3,
            4 => helpers::natives::JS_CONCAT4,
            _ => return Err(Abort("invalid string build arity")),
        };
        let result = helpers::call(rec, helper, parts)?;
        return rec.emit(IrOp::UNBOX, IrType::STR.guarded(), result.0, 0);
    }
    let none = kval(rec, Value::NONE)?;
    let mut refs = [none; 4];
    for (target, &part) in refs.iter_mut().zip(parts) {
        *target = part;
    }
    let flag = if rec.code().has_flags(CodeFlags::JS) {
        helpers::STR_BUILD_JS
    } else {
        0
    };
    let count = ki64(rec, i64::try_from(parts.len()).unwrap_or(0) | flag)?;
    let [p0, p1, p2, p3] = refs;
    let built = helpers::call(rec, helpers::STR_BUILD, &[count, p0, p1, p2, p3])?;
    let unbound = kval(rec, Value::UNBOUND)?;
    rec.guard(IrOp::NE, built, unbound)?;
    rec.emit(IrOp::UNBOX, IrType::STR.guarded(), built.0, 0)
}

/// Two refs whose equality is the equality of the exact strs `a` and `b` (typed `str` refs,
/// or `val` refs of exact strs the caller guarded; `va`, `vb` their values at recording).
/// For two Latin-1 table loads, compare their indices directly. The original string refs
/// remain in the slot map for other consumers and for exits between the two producers.
///
/// Against the constant empty str and a typed `str`: compare its length with zero.
/// Against a constant one-character str below U+0100 (`c`) and a typed `str`: no call, compare
/// `(length ^ 1) | (state & 6) | (unit0 ^ c)` with zero:
/// a canonical str of one code point below U+0100 has width 1 (`state & 6 == 0`), and its
/// first unit is that code point (`str.data` is readable for every str; a longer str fails
/// the length term whatever byte it holds there).
/// Against a constant Latin-1 str of 2 to 8 units and a typed inline `str` (no
/// [`Str::PREFIX_FLAG`], guarded): compare `(length ^ n) | (state & 6) | ((word0 & mask) ^ k)`
/// with zero, where `word0` is the first 8 data bytes ([`latin1_word_equal`]).
/// Two strs whose lengths differed at recording: guard the lengths apart ([`unequal_lengths`])
/// and compare two constants that never match.
/// Otherwise compare the pure `str_eq` helper's result with `True`.
pub(super) fn str_equal(
    rec: &mut Recorder,
    (a, va): (IrRef, Value),
    (b, vb): (IrRef, Value),
) -> RecResult<[IrRef; 2]> {
    let ua = crate::opt::mem::table_char(rec.ir(), a);
    let ub = crate::opt::mem::table_char(rec.ir(), b);
    if let (Some(x), Some(y)) = (ua, ub) {
        return Ok([x, y]);
    }
    let constant = |rec: &mut Recorder, r: IrRef, value: Value| {
        if !r.is_const() || rec.ir().op(r) != IrOp::KOBJ {
            return None;
        }
        Gc::<Str>::exact(value)
            .and_then(objects::string::single_code_point)
            .filter(|&point| point < 256)
    };
    // `s === ""`: the empty string is the only one of length 0.
    let empty = |rec: &mut Recorder, r: IrRef, value: Value| {
        r.is_const() && rec.ir().op(r) == IrOp::KOBJ && Gc::<Str>::exact(value).is_some_and(|text| objects::string::len(text) == 0)
    };
    let other = if empty(rec, b, vb) { Some(a) } else if empty(rec, a, va) { Some(b) } else { None };
    if let Some(other) = other
        && rec.ir().ty(other).base() == IrType::STR
    {
        let len = rec.emit(IrOp::FLOAD, IrType::I64, other.0, Field::StrLength as u16)?;
        return Ok([len, ki64(rec, 0)?]);
    }
    let single = match (constant(rec, b, vb), constant(rec, a, va)) {
        (Some(point), _) => Some((a, ua, point)),
        (None, Some(point)) => Some((b, ub, point)),
        (None, None) => None,
    };
    if let Some((other, unit, point)) = single
        && rec.ir().ty(other).base() == IrType::STR
    {
        let expected = ki64(rec, i64::from(point))?;
        if let Some(unit) = unit {
            return Ok([unit, expected]);
        }
        let one = ki64(rec, 1)?;
        let zero = ki64(rec, 0)?;
        let len = rec.emit(IrOp::FLOAD, IrType::I64, other.0, Field::StrLength as u16)?;
        let state = rec.emit(IrOp::FLOAD, IrType::U32, other.0, Field::StrState as u16)?;
        let state = rec.emit(
            IrOp::CONV,
            IrType::I64,
            state.0,
            conv_mode(IrType::U32, IrType::I64),
        )?;
        let unit = rec.emit(IrOp::FLOAD, IrType::U8, other.0, Field::StrData as u16)?;
        let unit = rec.emit(
            IrOp::CONV,
            IrType::I64,
            unit.0,
            conv_mode(IrType::U8, IrType::I64),
        )?;
        let length_bits = rec.emit(IrOp::BXOR, IrType::I64, len.0, one.0)?;
        let wide_mask = ki64(rec, 6)?;
        let wide_bits = rec.emit(IrOp::BAND, IrType::I64, state.0, wide_mask.0)?;
        let unit_bits = rec.emit(IrOp::BXOR, IrType::I64, unit.0, expected.0)?;
        let shape = rec.emit(IrOp::BOR, IrType::I64, length_bits.0, wide_bits.0)?;
        let key = rec.emit(IrOp::BOR, IrType::I64, shape.0, unit_bits.0)?;
        return Ok([key, zero]);
    }
    if let Some(key) = latin1_word_equal(rec, (a, va), (b, vb))? {
        let zero = ki64(rec, 0)?;
        return Ok([key, zero]);
    }
    if let Some(key) = latin1_pair_equal(rec, (a, va), (b, vb))? {
        let zero = ki64(rec, 0)?;
        return Ok([key, zero]);
    }
    if let Some(unequal) = unequal_lengths(rec, (a, va), (b, vb))? {
        return Ok(unequal);
    }
    let outcome = helpers::call(rec, helpers::STR_EQ, &[a, b])?;
    Ok([outcome, rec.kval(Value::TRUE)?])
}

/// [`str_equal`] of two strs (typed `str` refs or constants) whose lengths differ at
/// recording: the lengths are guarded apart, which proves the strs unequal (equal strs are
/// stored alike), and the answer is two constants that never compare equal. A `switch` over
/// string tags rejects most of its cases this way without a call. `None` for other operands
/// or equal lengths; the exit of the guard runs the comparison again.
fn unequal_lengths(
    rec: &mut Recorder,
    (a, va): (IrRef, Value),
    (b, vb): (IrRef, Value),
) -> RecResult<Option<[IrRef; 2]>> {
    let (Some(x), Some(y)) = (Gc::<Str>::exact(va), Gc::<Str>::exact(vb)) else {
        return Ok(None);
    };
    if string::len(x) == string::len(y) {
        return Ok(None);
    }
    let sized = |rec: &mut Recorder, r: IrRef| {
        (r.is_const() && rec.ir().op(r) == IrOp::KOBJ) || rec.ir().ty(r).base() == IrType::STR
    };
    if !sized(rec, a) || !sized(rec, b) {
        return Ok(None);
    }
    let length = |rec: &mut Recorder, r: IrRef, text: Gc<Str>| {
        if r.is_const() {
            ki64(rec, i64::try_from(string::len(text)).unwrap_or(i64::MAX))
        } else {
            rec.emit(IrOp::FLOAD, IrType::I64, r.0, Field::StrLength as u16)
        }
    };
    let (first, second) = (length(rec, a, x)?, length(rec, b, y)?);
    rec.guard(IrOp::NE, first, second)?;
    Ok(Some([ki64(rec, 0)?, ki64(rec, 1)?]))
}

/// [`str_equal`] of two typed `str`s that were inline Latin-1 strs at recording, the first of
/// at most 16 units: an `i64` that is zero exactly when they are equal, or `None` for other
/// operands. Both are guarded inline and narrow (`state & (PREFIX_FLAG | 6) == 0`), the
/// first at most 16 units long; then `(len_a ^ len_b) | ((w0_a ^ w0_b) & m0) | ((w1_a ^ w1_b) &
/// m1)`, where `w0` and `w1` are a str's first two data words and the masks keep the first's
/// units. A str of at most 8 units reads its first word again as its second: only from 9
/// units on (a 64-byte allocation, [`latin1_word_equal`]) does the second word lie inside it.
fn latin1_pair_equal(
    rec: &mut Recorder,
    (a, va): (IrRef, Value),
    (b, vb): (IrRef, Value),
) -> RecResult<Option<IrRef>> {
    let fits = |rec: &mut Recorder, r: IrRef, value: Value, most: usize| {
        !r.is_const()
            && rec.ir().ty(r).base() == IrType::STR
            && Gc::<Str>::exact(value).is_some_and(|text| {
                text.has_inline_units()
                    && objects::string::narrow_units(&text).is_some_and(|units| units.len() <= most)
            })
    };
    if !fits(rec, a, va, 16) || !fits(rec, b, vb, usize::MAX) {
        return Ok(None);
    }
    let eight = ki64(rec, 8)?;
    let operand = |rec: &mut Recorder, text: IrRef| -> RecResult<[IrRef; 3]> {
        let state = rec.emit(IrOp::FLOAD, IrType::U32, text.0, Field::StrState as u16)?;
        let state = rec.emit(IrOp::CONV, IrType::I64, state.0, conv_mode(IrType::U32, IrType::I64))?;
        let unusual = ki64(rec, i64::from(Str::PREFIX_FLAG) | 6)?;
        let unusual = rec.emit(IrOp::BAND, IrType::I64, state.0, unusual.0)?;
        let zero = ki64(rec, 0)?;
        rec.guard(IrOp::EQ, unusual, zero)?;
        let len = rec.emit(IrOp::FLOAD, IrType::I64, text.0, Field::StrLength as u16)?;
        let data = rec.emit(IrOp::FREF, IrType::PTR, text.0, Field::StrData as u16)?;
        let first = rec.emit(IrOp::XLOAD, IrType::I64, data.0, XLOAD_WORD | XLOAD_READONLY)?;
        let next = rec.emit(IrOp::ADD, IrType::PTR, data.0, eight.0)?;
        let long = rec.emit(IrOp::CMPLT, IrType::BOOL, eight.0, len.0)?;
        let pair = rec.emit(IrOp::CARG, IrType::NIL, next.0, data.0)?;
        let at = rec.emit(IrOp::SELECT, IrType::PTR, long.0, pair.0)?;
        let second = rec.emit(IrOp::XLOAD, IrType::I64, at.0, XLOAD_WORD | XLOAD_READONLY)?;
        Ok([len, first, second])
    };
    let [len, a0, a1] = operand(rec, a)?;
    let [other, b0, b1] = operand(rec, b)?;
    let sixteen = ki64(rec, 16)?;
    rec.guard(IrOp::LE, len, sixteen)?;
    // The masks of the first str's units in each word: shift counts kept below 64, the
    // full and empty words chosen.
    let one = ki64(rec, 1)?;
    let ones = ki64(rec, -1)?;
    let none = ki64(rec, 0)?;
    let three = ki64(rec, 3)?;
    let low = ki64(rec, 63)?;
    let bits = rec.emit(IrOp::BSHL, IrType::I64, len.0, three.0)?;
    let units = |rec: &mut Recorder, count: IrRef| -> RecResult<IrRef> {
        let count = rec.emit(IrOp::BAND, IrType::I64, count.0, low.0)?;
        let top = rec.emit(IrOp::BSHL, IrType::I64, one.0, count.0)?;
        rec.emit(IrOp::SUB, IrType::I64, top.0, one.0)
    };
    let select = |rec: &mut Recorder, cond: IrRef, yes: IrRef, no: IrRef| -> RecResult<IrRef> {
        let pair = rec.emit(IrOp::CARG, IrType::NIL, yes.0, no.0)?;
        rec.emit(IrOp::SELECT, IrType::I64, cond.0, pair.0)
    };
    let short = rec.emit(IrOp::CMPLT, IrType::BOOL, len.0, eight.0)?;
    let part = units(rec, bits)?;
    let m0 = select(rec, short, part, ones)?;
    let sixty_four = ki64(rec, 64)?;
    let rest = rec.emit(IrOp::SUB, IrType::I64, bits.0, sixty_four.0)?;
    let part = units(rec, rest)?;
    let partial = rec.emit(IrOp::CMPLT, IrType::BOOL, len.0, sixteen.0)?;
    let m1 = select(rec, partial, part, ones)?;
    let long = rec.emit(IrOp::CMPLT, IrType::BOOL, eight.0, len.0)?;
    let m1 = select(rec, long, m1, none)?;
    let x0 = rec.emit(IrOp::BXOR, IrType::I64, a0.0, b0.0)?;
    let x0 = rec.emit(IrOp::BAND, IrType::I64, x0.0, m0.0)?;
    let x1 = rec.emit(IrOp::BXOR, IrType::I64, a1.0, b1.0)?;
    let x1 = rec.emit(IrOp::BAND, IrType::I64, x1.0, m1.0)?;
    let lengths = rec.emit(IrOp::BXOR, IrType::I64, len.0, other.0)?;
    let words = rec.emit(IrOp::BOR, IrType::I64, x0.0, x1.0)?;
    rec.emit(IrOp::BOR, IrType::I64, words.0, lengths.0).map(Some)
}

/// [`str_equal`] of a typed `str` against a constant Latin-1 str of 2 to 8 units: an `i64`
/// that is zero exactly when they are equal, or `None` for other operands.
///
/// Every str allocation spans at least 48 bytes (a 40-byte header plus a terminated tail in
/// 16-byte size classes), so the 8-byte load at `str.data` stays inside the object whatever
/// its length; the length term decides for every other length. A canonical str equal to a
/// Latin-1 constant has width 1 (`state & 6 == 0`). An append-buffer str keeps a pointer
/// after its first byte: the guard on [`Str::PREFIX_FLAG`] exits for it (a recording that
/// sees one keeps `str_eq`).
fn latin1_word_equal(
    rec: &mut Recorder,
    (a, va): (IrRef, Value),
    (b, vb): (IrRef, Value),
) -> RecResult<Option<IrRef>> {
    let constant = |rec: &mut Recorder, r: IrRef, value: Value| {
        if !r.is_const() || rec.ir().op(r) != IrOp::KOBJ {
            return None;
        }
        Gc::<Str>::exact(value)
            .and_then(|text| objects::string::narrow_units(&text).map(<[u8]>::to_vec))
            .filter(|bytes| (2..=8).contains(&bytes.len()))
    };
    let (other, observed, bytes) = match (constant(rec, b, vb), constant(rec, a, va)) {
        (Some(bytes), _) => (a, va, bytes),
        (None, Some(bytes)) => (b, vb, bytes),
        (None, None) => return Ok(None),
    };
    let inline = Gc::<Str>::exact(observed).is_some_and(|text| text.has_inline_units());
    if other.is_const() || rec.ir().ty(other).base() != IrType::STR || !inline {
        return Ok(None);
    }
    let mut raw = [0_u8; 8];
    raw[..bytes.len()].copy_from_slice(&bytes);
    let expected = ki64(rec, i64::from_le_bytes(raw))?;
    let mask = ki64(rec, if bytes.len() == 8 { -1 } else { (1_i64 << (8 * bytes.len())) - 1 })?;
    let count = ki64(rec, bytes.len() as i64)?;
    let state = rec.emit(IrOp::FLOAD, IrType::U32, other.0, Field::StrState as u16)?;
    let state = rec.emit(IrOp::CONV, IrType::I64, state.0, conv_mode(IrType::U32, IrType::I64))?;
    let prefix = ki64(rec, i64::from(Str::PREFIX_FLAG))?;
    let indirect = rec.emit(IrOp::BAND, IrType::I64, state.0, prefix.0)?;
    let zero = ki64(rec, 0)?;
    rec.guard(IrOp::EQ, indirect, zero)?;
    let len = rec.emit(IrOp::FLOAD, IrType::I64, other.0, Field::StrLength as u16)?;
    let data = rec.emit(IrOp::FREF, IrType::PTR, other.0, Field::StrData as u16)?;
    let word = rec.emit(IrOp::XLOAD, IrType::I64, data.0, XLOAD_WORD | XLOAD_READONLY)?;
    let word = rec.emit(IrOp::BAND, IrType::I64, word.0, mask.0)?;
    let unit_bits = rec.emit(IrOp::BXOR, IrType::I64, word.0, expected.0)?;
    let length_bits = rec.emit(IrOp::BXOR, IrType::I64, len.0, count.0)?;
    let wide_mask = ki64(rec, 6)?;
    let wide_bits = rec.emit(IrOp::BAND, IrType::I64, state.0, wide_mask.0)?;
    let shape = rec.emit(IrOp::BOR, IrType::I64, length_bits.0, wide_bits.0)?;
    rec.emit(IrOp::BOR, IrType::I64, shape.0, unit_bits.0).map(Some)
}

/// `A = x + y` of exact strs (`insn` an `ADD` form; `x` the left operand's typed ref, `a`,
/// `b` the operands as (constant, register) pairs): the result typed `str`. A left operand
/// that is a dying fresh concatenation of fewer than four parts (`a + ":"` just before) is
/// fused with it ([`Recorder::fuse_previous`]): one `str_build` of every part, one
/// allocation; the result is itself a fresh concatenation, so `a + ":" + b + "!"` is one
/// string built once. Read the other operand only after the fusion check, so a new load
/// or unbox guard does not break adjacency to the producer.
pub(super) fn str_concat_at(
    rec: &mut Recorder,
    insn: &Insn,
    x: IrRef,
    a: (Option<Value>, usize),
    b: (Option<Value>, usize),
) -> RecResult<IrRef> {
    if let Some(value) = fuse_concat(rec, insn, x, b, false)? {
        return Ok(value);
    }
    let y = match b.0 {
        Some(value) => rec.constant(value)?,
        None => rec.get(b.1)?,
    };
    // JS `+` joins a surrogate pair split across the operands: `str_build` with its JS flag.
    let value = if rec.code().has_flags(CodeFlags::JS) {
        let refs = [x, y];
        let observed = [a, b].map(|(value, slot)| value.unwrap_or_else(|| rec.value(slot)));
        match short_str_join(rec, refs.into_iter().zip(observed))? {
            Some(joined) => joined,
            None => str_build(rec, &refs)?,
        }
    } else {
        let joined = helpers::call(rec, helpers::STR_CONCAT, &[x, y])?;
        rec.emit(IrOp::UNBOX, IrType::STR.guarded(), joined.0, 0)?
    };
    let part = |(constant, slot): (Option<Value>, usize), r: IrRef| {
        if constant.is_some() {
            ConcatPart::Ref(r)
        } else {
            ConcatPart::Reg(slot)
        }
    };
    let mut parts = [ConcatPart::Ref(IrRef::NONE); 4];
    parts[0] = part(a, x);
    parts[1] = part(b, y);
    rec.set_fresh(value, insn.a, FreshKind::Concat { parts, len: 2 });
    Ok(value)
}

/// Add the other operand to a dying, adjacent concatenation. Its value must already
/// be available at the start of the joined group (or in an untouched register).
pub(super) fn fuse_concat(
    rec: &mut Recorder,
    insn: &Insn,
    value: IrRef,
    other: (Option<Value>, usize),
    prepend: bool,
) -> RecResult<Option<IrRef>> {
    let Some(FreshKind::Concat { mut parts, len }) = rec.take_fresh(value, insn.next, Some(insn.a)) else {
        return Ok(None);
    };
    let n = usize::from(len);
    if n == parts.len() {
        return Ok(None);
    }
    let part = if let Some(value) = other.0 {
        ConcatPart::Ref(rec.constant(value)?)
    } else {
        match rec.peek(other.1) {
            None => ConcatPart::Reg(other.1),
            Some(r) if r.is_const() || rec.fresh_start().is_some_and(|start| r < start) => ConcatPart::Ref(r),
            Some(_) => return Ok(None),
        }
    };
    if prepend {
        parts.copy_within(..n, 1);
    }
    parts[if prepend { 0 } else { n }] = part;
    if rec.code().has_flags(CodeFlags::JS) && !concat_can_regroup(rec, &parts[..=n]) {
        return Ok(None);
    }
    let mut observed = [Value::NONE; 4];
    if rec.code().has_flags(CodeFlags::JS) {
        for (index, (&part, out)) in parts[..=n].iter().zip(&mut observed).enumerate() {
            *out = if index == if prepend { 0 } else { n } {
                other.0.unwrap_or_else(|| rec.value(other.1))
            } else {
                observed_concat_part(rec, part).map_or(Value::NONE, |text| text.value(runtime(rec)))
            };
        }
    }
    let value = rec.fuse_previous(|rec| build_concat(rec, &parts[..=n], observed))?;
    rec.set_fresh(value, insn.a, FreshKind::Concat { parts, len: len + 1 });
    Ok(Some(value))
}

/// Re-read the exact string parts at the start of the joined group and build once.
fn build_concat(rec: &mut Recorder, parts: &[ConcatPart], observed: [Value; 4]) -> RecResult<IrRef> {
    let mut refs = [IrRef::NONE; 4];
    for (out, &part) in refs.iter_mut().zip(parts) {
        *out = concat_part(rec, part)?;
    }
    let refs = &refs[..parts.len()];
    let js = rec.code().has_flags(CodeFlags::JS);
    if js && let Some(joined) = short_str_join(rec, refs.iter().copied().zip(observed))? {
        return Ok(joined);
    }
    helpers::guard_unobserved_allocs(rec)?;
    if js {
        for (&part, &r) in parts.iter().zip(refs) {
            guard_concat_decoded(rec, part, r)?;
        }
    }
    str_build(rec, refs)
}

/// The observed input of a concatenation, when it has a bytecode slot or constant.
fn observed_concat_part(rec: &Recorder, part: ConcatPart) -> Option<Gc<Str>> {
    match part {
        ConcatPart::Reg(slot) => Gc::<Str>::exact(rec.value(slot)),
        ConcatPart::Ref(r) if r.is_const() => {
            rec.ir.const_bits(r).and_then(|bits| Gc::<Str>::exact(Value::from_bits(bits)))
        }
        // An operand already in a register at the start of the joined group can be
        // a Ref too (for example the second use of `w` in `"key-" + w + ":" + w`).
        ConcatPart::Ref(r) => rec.slots[rec.baseslot..].iter().position(|&slot| slot == r)
            .and_then(|slot| Gc::<Str>::exact(rec.value(slot))),
    }
}

/// Do not regroup observed strings that keep Python's separate surrogate halves.
pub(super) fn concat_can_regroup(rec: &Recorder, parts: &[ConcatPart]) -> bool {
    parts.iter().all(|&part| observed_concat_part(rec, part).is_none_or(string::utf16_decoded))
}

/// Regrouping UTF-16 joins is associative except for Python's separately stored halves,
/// which a particular binary seam can normalize earlier or later in the expression.
pub(super) fn guard_concat_decoded(rec: &mut Recorder, part: ConcatPart, text: IrRef) -> RecResult<()> {
    if super::join::known_text(rec, text).is_some_and(string::utf16_decoded) {
        return Ok(());
    }
    if observed_concat_part(rec, part).is_some_and(|text| string::unit_width(text) == 1) {
        let state = rec.emit(IrOp::FLOAD, IrType::U32, text.0, Field::StrState as u16)?;
        let state = rec.emit(IrOp::CONV, IrType::I64, state.0, conv_mode(IrType::U32, IrType::I64))?;
        let mask = rec.ki64(6)?;
        let wide = rec.emit(IrOp::BAND, IrType::I64, state.0, mask.0)?;
        let zero = rec.ki64(0)?;
        return rec.guard(IrOp::EQ, wide, zero);
    }
    let canonical = helpers::call(rec, helpers::natives::JS_UTF16_DECODED, &[text])?;
    let one = rec.ki64(1)?;
    rec.guard(IrOp::EQ, canonical, one)
}

/// Recover the exact string argument of a rolled-back concatenation.
pub(super) fn concat_part(rec: &mut Recorder, part: ConcatPart) -> RecResult<IrRef> {
    let r = match part {
        ConcatPart::Reg(slot) => rec.get(slot)?,
        ConcatPart::Ref(r) => r,
    };
    if rec.ty(r).base() == IrType::STR {
        Ok(r)
    } else {
        rec.emit(IrOp::UNBOX, IrType::STR.guarded(), r.0, 0)
    }
}

/// `BUILD_TUPLE A, B, C`: the shared empty tuple for C = 0, else a `NEWTUPLE` of `R[B..B+C]`
/// (initialising `ASTORE`s; sunk when the tuple does not escape).
pub(super) fn build_tuple(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let mut values = Vec::with_capacity(insn.c);
    for slot in insn.b..insn.b + insn.c {
        values.push(value_ref(rec, slot)?);
    }
    let tuple = new_tuple(rec, &values)?;
    rec.set(insn.a, tuple);
    Ok(())
}

/// A tuple of `values` (refs of a `val` kind, never a wide int): the empty tuple's constant,
/// or a guarded `NEWTUPLE` initialised by `ASTORE`s through `tuple.item0` (sunk when the
/// tuple does not escape; [`tuple_items`] reads the values back).
pub(super) fn new_tuple(rec: &mut Recorder, values: &[IrRef]) -> RecResult<IrRef> {
    if values.is_empty() {
        return rec.kobj(runtime(rec).shared().consts.empty_tuple);
    }
    let width = u16::try_from(values.len()).map_err(|_| Abort("tuple too wide"))?;
    let tuple = rec.emit(IrOp::NEWTUPLE, IrType::TUPLE.guarded(), width, 0)?;
    let first = rec.emit(IrOp::FREF, IrType::PTR, tuple.0, Field::TupleItem0 as u16)?;
    for (index, value) in (0_i64..).zip(values) {
        let offset = ki64(rec, index)?;
        let at = aref(rec, first, offset)?;
        rec.emit(IrOp::ASTORE, IrType::NIL, at.0, value.0)?;
    }
    Ok(tuple)
}

/// `LIST_EXTEND A, D` (`R[A].extend(R[D])`: a list display or a `*` pack being built): an
/// exact list extended by an exact list or tuple (no Python runs), both kinds guarded, through
/// the `list_extend` helper; anything else through `CALLG`. A list this trace made and nothing
/// touched since, extended by a list or tuple of this trace's whose items it knows, becomes a
/// new list of both their items in every slot holding it ([`fresh_list_items`]), so both may
/// sink.
pub(super) fn list_extend(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let source_slot = insn.d as usize;
    let source = rec.value(source_slot);
    let plain = rec.value(insn.a).is_kind(Kind::List)
        && (source.is_kind(Kind::List) || source.is_kind(Kind::Tuple));
    if !plain || (source.is_list() && rec.code().has_flags(CodeFlags::JS)) {
        return generic::callg(rec, insn);
    }
    let target = rec.get(insn.a)?;
    let items = rec.get(source_slot)?;
    if let Some(mut head) = fresh_list_items(rec, target)
        && let Some(tail) = tuple_items(rec, items).or_else(|| fresh_list_items(rec, items))
        && head.len() + tail.len() <= usize::from(u16::MAX)
    {
        head.extend(tail);
        let joined = new_list(rec, &head)?;
        rec.replace_held(target, joined);
        return Ok(());
    }
    let done = helpers::call(rec, helpers::LIST_EXTEND, &[target, items])?;
    let missing = kval(rec, Value::MISSING)?;
    rec.guard(IrOp::NE, done, missing)
}

/// `DICT_MERGE A, D` (`**R[D]` merged into the `**` pack `R[A]` being built): an exact dict
/// of exact-str keys none of which the pack holds yet, both kinds guarded, through the
/// `dict_merge_str` helper, whose `MISSING` (a repeated or non-str key) exits so the
/// interpreter raises; anything else (or a merge that raises now) through `CALLG`.
pub(super) fn dict_merge(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    if super::fixed_dict::merge(rec, insn)? {
        return Ok(());
    }
    let source_slot = insn.d as usize;
    let pair = Gc::<Dict>::exact(rec.value(insn.a)).zip(Gc::<Dict>::exact(rec.value(source_slot)));
    let Some((pack, source)) = pair else {
        return generic::callg(rec, insn);
    };
    let mut cursor = 0;
    while let Some((key, _)) = dict::next_item(source, &mut cursor) {
        let fresh = Gc::<Str>::exact(key).is_some_and(|key| dict::get_str(pack, key).is_none());
        if !fresh {
            return generic::callg(rec, insn);
        }
    }
    let target = rec.get(insn.a)?;
    let mapping = rec.get(source_slot)?;
    let done = helpers::call(rec, helpers::DICT_MERGE_STR, &[target, mapping])?;
    let missing = kval(rec, Value::MISSING)?;
    rec.guard(IrOp::NE, done, missing)
}

/// The items of the `*` pack in slot `slot` (`CALL_EX`), at most `max`, as the trace reads
/// them: a tuple this trace built gives the values it stored (no load, the tuple may sink);
/// any other exact list or tuple is guarded to its recorded length and its items loaded.
/// `None`, with nothing emitted, for any other value or a longer sequence.
///
/// # Errors
/// As [`Recorder::emit`].
pub(super) fn pack_items(
    rec: &mut Recorder,
    slot: usize,
    max: usize,
) -> RecResult<Option<Vec<IrRef>>> {
    let Some((seq, len)) = sequence(rec.value(slot)).filter(|&(_, len)| len <= max) else {
        return Ok(None);
    };
    let receiver = rec.get(slot)?;
    if let Some(items) = tuple_items(rec, receiver) {
        return Ok(Some(items));
    }
    // A list this trace made and nothing touched since (a spread call's argument list).
    if let Some(items) = fresh_list_items(rec, receiver) {
        return Ok(Some(items));
    }
    let loaded_len = seq_len(rec, seq, receiver)?;
    let count = i64::try_from(len).map_err(|_| Abort("pack too long"))?;
    let expected = ki64(rec, count)?;
    rec.guard(IrOp::EQ, loaded_len, expected)?;
    let items = seq_items(rec, seq, receiver)?;
    let mut values = Vec::with_capacity(len);
    for index in 0..count {
        let offset = ki64(rec, index)?;
        let at = aref(rec, items, offset)?;
        values.push(rec.emit(IrOp::ALOAD, IrType::VAL, at.0, 0)?);
    }
    Ok(Some(values))
}

/// The keys and values of the `**` pack in slot `slot` (`CALL_EX`): an exact dict of at most
/// `max` exact-str keys, its keys as recorded (in its order) and its values as the trace reads
/// them. Its size is guarded and each recorded key's value looked up (`dict_lookup`, guarded
/// present), so the guards fix its key set exactly (not its order). `None`, with nothing
/// emitted, for any other value.
///
/// # Errors
/// As [`Recorder::emit`].
pub(super) fn dict_pack(
    rec: &mut Recorder,
    slot: usize,
    max: usize,
) -> RecResult<Option<(Vec<Value>, Vec<IrRef>)>> {
    let Some(mapping) = Gc::<Dict>::exact(rec.value(slot)).filter(|&d| dict::len(d) <= max) else {
        return Ok(None);
    };
    let mut names = Vec::with_capacity(dict::len(mapping));
    let mut cursor = 0;
    while let Some((key, _)) = dict::next_item(mapping, &mut cursor) {
        if Gc::<Str>::exact(key).is_none() {
            return Ok(None);
        }
        names.push(key);
    }
    let receiver = rec.get(slot)?;
    let used = dict_len(rec, receiver, mapping)?;
    let count = i64::try_from(names.len()).map_err(|_| Abort("pack too long"))?;
    let expected = ki64(rec, count)?;
    rec.guard(IrOp::EQ, used, expected)?;
    let missing = kval(rec, Value::MISSING)?;
    let unbound = kval(rec, Value::UNBOUND)?;
    let mut values = Vec::with_capacity(names.len());
    for &name in &names {
        let key = rec.kobj(name)?;
        let value = helpers::call(rec, helpers::DICT_LOOKUP, &[receiver, key])?;
        rec.guard(IrOp::NE, value, missing)?;
        rec.guard(IrOp::NE, value, unbound)?;
        values.push(value);
    }
    Ok(Some((names, values)))
}

/// The live value of entry `index` of the dict `mapping` (a constant of the trace) behind the
/// guard that its keys version is still `version` (nonzero, from `dict::keys_version`): the
/// entry is then the one `index` was recorded at, and the load reads its current value.
///
/// # Errors
/// As [`Recorder::emit`].
pub(super) fn versioned_entry(
    rec: &mut Recorder,
    mapping: Gc<Dict>,
    version: u32,
    index: u32,
) -> RecResult<IrRef> {
    let dict = rec.kobj(mapping.value(runtime(rec)))?;
    guard_keys_version(rec, dict, Some(mapping), version)?;
    versioned_slot(rec, mapping, dict, index)
}

/// Loads a guarded entry index without interpreting external metadata as object fields: in
/// place for an embedded table, inline values or a detached table's entry buffer
/// ([`dict::detached_value_word`]), else through `dict_entry_at`.
fn versioned_slot(rec: &mut Recorder, mapping: Gc<Dict>, object: IrRef, index: u32) -> RecResult<IrRef> {
    if !mapping.has_embedded_table() && dict::inline_key_owner(mapping).is_none() {
        // SAFETY: the keys version just matched the one `index` was taken at.
        let slot = unsafe { dict::value_slot(mapping, index) };
        if let Some(word) = dict::detached_value_word(mapping, slot) {
            let table = rec.emit(IrOp::FLOAD, IrType::PTR, object.0, Field::DictTable as u16)?;
            let word = ki64(rec, i64::try_from(word).map_err(|_| Abort("entry index"))?)?;
            let at = aref(rec, table, word)?;
            return rec.emit(IrOp::ALOAD, IrType::VAL, at.0, 0);
        }
        let index = ki64(rec, i64::from(index))?;
        return helpers::call(rec, helpers::shapes::DICT_ENTRY_AT, &[object, index]);
    }
    // SAFETY: the keys version just matched the one `index` was taken at, so it is a live
    // entry of the dict's current storage.
    let slot = unsafe { dict::value_slot(mapping, index) };
    slot_value(rec, mapping, slot)
}

/// The items of `tuple` when it is a `NEWTUPLE` of this trace (`build_tuple`): the values
/// its initialising `ASTORE`s wrote, in order; `None` for any other ref.
pub(super) fn tuple_items(rec: &mut Recorder, tuple: IrRef) -> Option<Vec<IrRef>> {
    let ir = rec.ir();
    if tuple.is_const() || ir.op(tuple) != IrOp::NEWTUPLE {
        return None;
    }
    let width = usize::from(ir.ins(tuple).op1);
    let mut items = vec![None; width];
    for r in ir.inst_refs().filter(|&r| r > tuple) {
        let store = ir.ins(r);
        if ir.op(r) != IrOp::ASTORE || ir.op(IrRef(store.op1)) != IrOp::AREF {
            continue;
        }
        let address = ir.ins(IrRef(store.op1));
        let base = IrRef(address.op1);
        let first = ir.op(base) == IrOp::FREF
            && ir.ins(base).op1 == tuple.0
            && ir.ins(base).op2 == Field::TupleItem0 as u16;
        let index = IrRef(address.op2);
        let slot = (first && index.is_const())
            .then(|| ir.const_raw(index))
            .flatten()
            .and_then(|raw| usize::try_from(raw).ok());
        if let Some(slot) = slot.filter(|&slot| slot < width) {
            items[slot] = Some(IrRef(store.op2));
        }
    }
    items.into_iter().collect()
}

/// The items of `list` when it is a `NEWLIST` of this trace that no instruction has used
/// since but its initialising stores ([`new_list`]): the values they wrote, in order; `None`
/// for any other ref, or one read, written, passed or stored since (an operand that only
/// looks like the ref counts as a use), or after a step that may run guest code over the
/// frame (`CALLG`, a helper that runs Python), which reaches it through the frame's slots.
pub(super) fn fresh_list_items(rec: &mut Recorder, list: IrRef) -> Option<Vec<IrRef>> {
    let ir = rec.ir();
    if list.is_const() || ir.op(list) != IrOp::NEWLIST {
        return None;
    }
    let width = usize::from(ir.ins(list).op1);
    let mut items = vec![None; width];
    let mut buffers: Vec<u16> = Vec::new();
    let mut addresses: Vec<(u16, usize)> = Vec::new();
    for r in ir.inst_refs().filter(|&r| r > list) {
        let ins = ir.ins(r);
        let op = ir.op(r);
        if op == IrOp::CALLG
            || (op.is_call() && helpers::info(crate::ir::CallId(ins.op2)).effects.contains(crate::ir::Effects::PYTHON))
        {
            return None;
        }
        if op == IrOp::FLOAD && ins.op1 == list.0 && ins.op2 == Field::ListItems as u16 {
            buffers.push(r.0);
            continue;
        }
        if op == IrOp::AREF && buffers.contains(&ins.op1) {
            let index = IrRef(ins.op2);
            let slot = index
                .is_const()
                .then(|| ir.const_raw(index))
                .flatten()
                .and_then(|raw| usize::try_from(raw).ok())
                .filter(|&slot| slot < width)?;
            addresses.push((r.0, slot));
            continue;
        }
        if op == IrOp::ASTORE
            && let Some(&(_, slot)) = addresses.iter().find(|&&(address, _)| address == ins.op1)
            && ins.op2 != list.0
        {
            items[slot] = Some(IrRef(ins.op2));
            continue;
        }
        let uses = |r: u16| ins.op1 == r || ins.op2 == r;
        if uses(list.0) || buffers.iter().any(|&b| uses(b)) || addresses.iter().any(|&(a, _)| uses(a)) {
            return None;
        }
    }
    items.into_iter().collect()
}

/// `BUILD_LIST A, B, C`: a guarded `NEWLIST` of C items, each stored through its item
/// buffer (`FLOAD list.items`, `AREF KI64 i`, initialising `ASTORE`s; sunk when the list
/// does not escape).
pub(super) fn build_list(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let mut values = Vec::with_capacity(insn.c);
    for slot in insn.b..insn.b + insn.c {
        values.push(value_ref(rec, slot)?);
    }
    let list = new_list(rec, &values)?;
    rec.set(insn.a, list);
    Ok(())
}

/// A list of `values` (refs of a `val` kind, never a wide int): a guarded `NEWLIST`
/// initialised by `ASTORE`s through `list.items` (sunk when the list does not escape).
pub(super) fn new_list(rec: &mut Recorder, values: &[IrRef]) -> RecResult<IrRef> {
    let width = u16::try_from(values.len()).map_err(|_| Abort("list too long"))?;
    let list = rec.emit(IrOp::NEWLIST, IrType::LIST.guarded(), width, 0)?;
    if !values.is_empty() {
        let items = rec.emit(IrOp::FLOAD, IrType::PTR, list.0, Field::ListItems as u16)?;
        for (index, &value) in (0_i64..).zip(values) {
            let offset = ki64(rec, index)?;
            let at = aref(rec, items, offset)?;
            rec.emit(IrOp::ASTORE, IrType::NIL, at.0, value.0)?;
        }
    }
    Ok(list)
}

/// A slice step that selects a contiguous forward range.
const fn is_unit_step(step: Value) -> bool {
    step.is_none() || (step.is_int() && step.as_int() == 1)
}

/// The general slice-object subscript: any refusal resumes the interpreter before it acts.
fn item_slice(rec: &mut Recorder, sequence: IrRef, key: IrRef) -> RecResult<IrRef> {
    let value = helpers::call(rec, helpers::ITEM_SLICE, &[sequence, key])?;
    let unbound = kval(rec, Value::UNBOUND)?;
    rec.guard(IrOp::NE, value, unbound)?;
    Ok(value)
}

/// Enforces the recorded exact kind of an operand that may only have been loaded as a `val`.
pub(super) fn slice_typed(rec: &mut Recorder, r: IrRef, ty: IrType) -> RecResult<IrRef> {
    if rec.ir().ty(r).base() == ty {
        return Ok(r);
    }
    let boxed = rec.boxed(r)?;
    rec.emit(IrOp::UNBOX, ty.guarded(), boxed.0, 0)
}

/// A normalized, clamped unit-slice bound, specialized on the observed sign and range.
pub(super) fn unit_bound(
    rec: &mut Recorder,
    (part, observed): (IrRef, Value),
    len: IrRef,
    len_now: usize,
    default: IrRef,
) -> RecResult<IrRef> {
    if observed.is_none() {
        if rec.ir().ty(part).base() != IrType::NONE {
            let boxed = rec.boxed(part)?;
            let none = kval(rec, Value::NONE)?;
            rec.guard(IrOp::EQ, boxed, none)?;
        }
        return Ok(default);
    }
    let int = slice_typed(rec, part, IrType::INT)?;
    let index = widen(rec, int)?;
    let zero = ki64(rec, 0)?;
    let observed = observed.as_int();
    if observed < 0 {
        rec.guard(IrOp::LT, index, zero)?;
        let adjusted = rec.emit(IrOp::ADD, IrType::I64, len.0, index.0)?;
        rec.emit(IrOp::MAX, IrType::I64, adjusted.0, zero.0)
    } else if observed as u64 <= len_now as u64 {
        // One unsigned check guards the sign as well as the unclamped bound.
        rec.guard(IrOp::ULE, index, len)?;
        Ok(index)
    } else {
        rec.guard(IrOp::GE, index, zero)?;
        rec.emit(IrOp::MIN, IrType::I64, index.0, len.0)
    }
}

/// The word indices of the two bounds; an inverted interval selects no items.
fn unit_slice_bounds(
    rec: &mut Recorder,
    [(start, a), (stop, b)]: [(IrRef, Value); 2],
    len: IrRef,
    len_now: usize,
) -> RecResult<[IrRef; 2]> {
    let zero = ki64(rec, 0)?;
    Ok([
        unit_bound(rec, (start, a), len, len_now, zero)?,
        unit_bound(rec, (stop, b), len, len_now, len)?,
    ])
}

/// The observed count of a unit slice small enough to unroll.
fn small_slice_count(start: Value, stop: Value, len: usize) -> Option<u16> {
    let (_, count) = list::unit_bounds(start, stop, len);
    (count <= 12).then_some(count as u16)
}

/// Copies a short unit slice with a guarded count into a fresh, sinkable list or tuple.
fn copy_unit_slice(
    rec: &mut Recorder,
    seq: Seq,
    source: IrRef,
    len_now: usize,
    count: u16,
    bounds: [(IrRef, Value); 2],
) -> RecResult<IrRef> {
    let (ty, op) = match seq {
        Seq::List => (IrType::LIST, IrOp::NEWLIST),
        Seq::Tuple => (IrType::TUPLE, IrOp::NEWTUPLE),
    };
    let source = slice_typed(rec, source, ty)?;
    let len = seq_len(rec, seq, source)?;
    let [lo, hi] = unit_slice_bounds(rec, bounds, len, len_now)?;
    if count == 0 {
        rec.guard(IrOp::LE, hi, lo)?;
        return match seq {
            Seq::List => new_list(rec, &[]),
            Seq::Tuple => new_tuple(rec, &[]),
        };
    }
    let width = ki64(rec, i64::from(count))?;
    let from_zero = lo == ki64(rec, 0)?;
    if from_zero {
        rec.guard(IrOp::EQ, hi, width)?;
    } else {
        let n = rec.emit(IrOp::SUB, IrType::I64, hi.0, lo.0)?;
        rec.guard(IrOp::EQ, n, width)?;
    }
    if seq == Seq::Tuple {
        // A nonempty full slice of an exact tuple returns the original; partial slices
        // remain distinct even if a different tuple length hits the same count guard.
        if usize::from(count) == len_now {
            rec.guard(IrOp::EQ, len, width)?;
            return Ok(source);
        }
        rec.guard(IrOp::NE, len, width)?;
    }
    let dest = rec.emit(op, ty.guarded(), count, 0)?;
    // No store below can collect or run Python, so the result is young.
    let source_items = seq_items(rec, seq, source)?;
    let first = if from_zero {
        source_items
    } else {
        aref(rec, source_items, lo)?
    };
    let dest_items = seq_items(rec, seq, dest)?;
    for i in 0..i64::from(count) {
        let offset = ki64(rec, i)?;
        let src = aref(rec, first, offset)?;
        let value = rec.emit(IrOp::ALOAD, IrType::VAL, src.0, 0)?;
        let dst = aref(rec, dest_items, offset)?;
        rec.emit(IrOp::ASTORE, IrType::NIL, dst.0, value.0)?;
    }
    // The optimizer can reuse an earlier interior pointer. The owner, not the buffer
    // alone, roots its contents across the allocation.
    rec.emit(IrOp::USE, IrType::NIL, source.0, 0)?;
    Ok(dest)
}

/// Reverses a unit slice in place after rolling back its two unobservable copies.
fn fuse_reverse_store(
    rec: &mut Recorder,
    target: IrRef,
    value: IrRef,
    after: u32,
    [(start, a), (stop, b)]: [(IrRef, Value); 2],
    len_now: usize,
) -> RecResult<bool> {
    let Some(FreshKind::Reversed(source)) = rec.take_fresh(value, after, None) else {
        return Ok(false);
    };
    let same = |rec: &mut Recorder, a, b| {
        a == b
            || rec
                .ir()
                .const_bits(a)
                .is_some_and(|bits| rec.ir().const_bits(b) == Some(bits))
    };
    if source.seq.1 != target
        || !same(rec, source.start.1, start)
        || !same(rec, source.stop.1, stop)
    {
        return Ok(false);
    }
    rec.fuse_previous(|rec| {
        let [seq, start, stop] = source_refs(rec, &source)?;
        let seq = slice_typed(rec, seq, IrType::LIST)?;
        guard_dense_list(rec, seq)?;
        let sorting = rec.emit(IrOp::FLOAD, IrType::U8, seq.0, Field::ListSorting as u16)?;
        let zero = ir_ok(rec.ir().k32(IrType::U8, 0))?;
        rec.guard(IrOp::EQ, sorting, zero)?;
        // Larger lists retain the runtime's range-based remembered-card barrier.
        const INLINE_REVERSE_MAX: usize = 32;
        if len_now > INLINE_REVERSE_MAX {
            let done = helpers::call(rec, helpers::LIST_REVERSE_RANGE, &[seq, start, stop])?;
            let unbound = kval(rec, Value::UNBOUND)?;
            return rec.guard(IrOp::NE, done, unbound);
        }
        let len = seq_len(rec, Seq::List, seq)?;
        let limit = ki64(rec, INLINE_REVERSE_MAX as i64)?;
        rec.guard(IrOp::ULE, len, limit)?;
        let [lo, hi] = unit_slice_bounds(rec, [(start, a), (stop, b)], len, len_now)?;
        let items = seq_items(rec, Seq::List, seq)?;
        let first = if lo == ki64(rec, 0)? {
            items
        } else {
            aref(rec, items, lo)?
        };
        let end = aref(rec, items, hi)?;
        rec.emit(IrOp::LREV, IrType::NIL, first.0, end.0)?;
        // Swapping can move young edges to clean cards even though it does not add edges.
        rec.emit(IrOp::OBAR, IrType::NIL, seq.0, 0)?;
        Ok(())
    })?;
    Ok(true)
}

/// The subscript a narrow `BUILD_SLICE` fuses with in the interpreter (`BUILD_SLICE` in
/// `vm::ops::data::containers`): the next instruction's (`GET_ITEM` or `SET_ITEM`) A, B and
/// whether it stores, and the word offset after it. `None` when it does not fuse, `Err`
/// when the site has not decided yet (the instruction decides while it runs).
fn slice_fusion(rec: &Recorder, insn: &Insn) -> Result<Option<(usize, usize, bool, u32)>, ()> {
    let key = insn.a;
    let code = rec.code();
    let words = code.canon();
    let at = insn.next as usize;
    let (Some(&next), Some(&x)) = (words.get(at), words.get(at + 1)) else {
        return Ok(None);
    };
    let store = match next.op() {
        Some(Op::GET_ITEM) => false,
        Some(Op::SET_ITEM) => true,
        _ => return Ok(None),
    };
    let narrow = insn.next - insn.pc == 1;
    let keyed = next.c() == key && next.b() != key && !(store && next.a() == key);
    if !narrow || !keyed {
        return Ok(None);
    }
    let target = rec.value(next.b());
    if Gc::<List>::exact(target).is_none()
        && (store
            || objects::bytes::exact_type(runtime(rec), target) != Some(objects::BuiltinType::Bytes))
    {
        return Ok(None);
    }
    match code
        .item_sites()
        .get(x.bits() as usize)
        .map(|site| site.aux)
    {
        Some(SLICE_DEAD) => Ok(Some((next.a(), next.b(), store, insn.next + 2))),
        Some(SLICE_UNDECIDED) => Err(()),
        _ => Ok(None),
    }
}

/// `ItemCache::aux` of a subscript after a narrow `BUILD_SLICE` before its fusion verdict.
const SLICE_UNDECIDED: u32 = 0;
/// `ItemCache::aux` once the slice register is known dead after the subscript (it fuses).
const SLICE_DEAD: u32 = 1;

/// Where the interpreter continues after `insn`, a `BUILD_SLICE`, when it fuses with its
/// subscript (the word after the subscript); `None` when the next instruction runs next.
pub(super) fn fused_slice(rec: &Recorder, insn: &Insn) -> Option<u32> {
    slice_fusion(rec, insn)
        .ok()
        .flatten()
        .map(|(.., after)| after)
}

/// `BUILD_SLICE A, B, C` of int or `None` parts: fused with its subscript as the
/// interpreter fuses it ([`fused_slice`]), `slice_get` (result to the subscript's A) or
/// `list_set_slice`, an `UNBOUND` guard (anything else exits before acting); otherwise the
/// `new_slice` helper to A. Other parts, or a site whose verdict is undecided, through
/// `CALLG`.
pub(super) fn build_slice(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let count = insn.c;
    let parts = insn.b..insn.b + count;
    let plain = parts.clone().all(|slot| {
        let part = rec.value(slot);
        part.is_int() || part.is_none()
    });
    let Ok(fusion) = slice_fusion(rec, insn) else {
        return generic::callg(rec, insn);
    };
    if !plain || !(2..=3).contains(&count) {
        return generic::callg(rec, insn);
    }
    super::slice_use::python_slice(rec, insn)?;
    let mut refs = [IrRef::NONE; 3];
    for (index, slot) in parts.enumerate() {
        refs[index] = value_ref(rec, slot)?;
    }
    if count == 2 {
        refs[2] = kval(rec, Value::NONE)?;
    }
    let [start, stop, step] = refs;
    let unbound = kval(rec, Value::UNBOUND)?;
    match fusion {
        Some((value_slot, list_slot, true, after)) => {
            let target = value_ref(rec, list_slot)?;
            let value = value_ref(rec, value_slot)?;
            // `l[a:b] = l[a:b][::-1]` with the reversed copy dying here: one in-place reversal.
            if count == 2
                && let Some(list) = Gc::<List>::exact(rec.value(list_slot))
                && !list::has_holes(list)
                && fuse_reverse_store(
                    rec,
                    target,
                    value,
                    after,
                    [(start, rec.value(insn.b)), (stop, rec.value(insn.b + 1))],
                    list::len(list),
                )?
            {
                return Ok(());
            }
            let done = helpers::call(
                rec,
                helpers::LIST_SET_SLICE,
                &[target, start, stop, step, value],
            )?;
            rec.guard(IrOp::NE, done, unbound)?;
        }
        Some((result_slot, list_slot, false, after)) => {
            let sequence = value_ref(rec, list_slot)?;
            // `v[::-1]` of a slice copy `v` dying here: the reversed copy made at once.
            let reversal = match rec.take_fresh(sequence, after, Some(result_slot)) {
                Some(FreshKind::Slice(source)) if reverses(rec, [start, stop, step]) => {
                    Some(source)
                }
                _ => None,
            };
            if let Some(source) = reversal {
                let value = rec.fuse_previous(|rec| {
                    let [seq, a, b] = source_refs(rec, &source)?;
                    let value = helpers::call(rec, helpers::SLICE_REV, &[seq, a, b])?;
                    let unbound = kval(rec, Value::UNBOUND)?;
                    rec.guard(IrOp::NE, value, unbound)?;
                    Ok(value)
                })?;
                rec.set(result_slot, value);
                rec.set_fresh(value, result_slot, FreshKind::Reversed(source));
                return Ok(());
            }
            let (a, b) = (rec.value(insn.b), rec.value(insn.b + 1));
            let value = if (count == 2
                || rec
                    .ir()
                    .const_bits(step)
                    .is_some_and(|bits| is_unit_step(Value::from_bits(bits))))
                && let Some(list) = Gc::<List>::exact(rec.value(list_slot))
                && let Some(width) = small_slice_count(a, b, list::len(list))
            {
                copy_unit_slice(
                    rec,
                    Seq::List,
                    sequence,
                    list::len(list),
                    width,
                    [(start, a), (stop, b)],
                )?
            } else {
                let value = helpers::call(rec, helpers::SLICE_GET, &[sequence, start, stop, step])?;
                rec.guard(IrOp::NE, value, unbound)?;
                value
            };
            rec.set(result_slot, value);
            if count == 2 {
                let source = SliceSource {
                    seq: (list_slot, sequence),
                    start: (Some(insn.b), start),
                    stop: (Some(insn.b + 1), stop),
                };
                rec.set_fresh(value, result_slot, FreshKind::Slice(source));
            }
        }
        None => {
            // `[::-1]` of a fresh copy the next instruction reverses (the interpreter not
            // fusing): the slice object never escapes, so one made now serves every
            // iteration and the instruction emits nothing (the fresh copy stays fusable).
            // Any other slice is a new object per execution, as in the interpreter: a
            // constant would hand one object to every iteration's consumer.
            let constant_parts = refs.map(|part| rec.ir().const_bits(part).map(Value::from_bits));
            if let [Some(a), Some(b), Some(c)] = constant_parts
                && reverses(rec, refs)
                && feeds_fresh_reversal(rec, insn)
            {
                let slice = objects::slice::new(runtime_mut(rec), a, b, c)
                    .map_err(|_| Abort("slice constant"))?;
                let slice = rec.kobj(slice)?;
                rec.set(insn.a, slice);
                return Ok(());
            }
            let slice = helpers::call(rec, helpers::NEW_SLICE, &[start, stop, step])?;
            rec.set(insn.a, slice);
        }
    }
    Ok(())
}

/// True when the next instruction is a `GET_ITEM` taking `insn`'s slice (a `BUILD_SLICE`
/// result) as its key and a fresh slice copy that dies there as its receiver
/// ([`reversed_fresh_copy`] fuses them), with the slice's register dead after it: nothing
/// but that fusion sees the slice object.
fn feeds_fresh_reversal(rec: &Recorder, insn: &Insn) -> bool {
    let Some(next) = super::decode(rec.code(), insn.next) else {
        return false;
    };
    if next.op != Op::GET_ITEM || next.c != insn.a || next.b == insn.a {
        return false;
    }
    let Some(&receiver) = rec.slots.get(rec.baseslot + next.b) else {
        return false;
    };
    let slice_dead = next.a == insn.a
        || u32::try_from(insn.a).is_ok_and(|reg| {
            rec.live
                .index_of(next.next)
                .is_some_and(|row| !rec.live.contains(row, reg))
        });
    slice_dead
        && matches!(
            rec.take_fresh(receiver, next.next, Some(next.a)),
            Some(FreshKind::Slice(_) | FreshKind::SliceBy { .. })
        )
}

/// True when the slice parts `[start, stop, step]` are the constants `None`, `None`, `-1`
/// (`[::-1]`): fixed by the IR, so a fused reversal needs no guard on them.
fn reverses(rec: &mut Recorder, parts: [IrRef; 3]) -> bool {
    let expected = [Some(Value::NONE), Some(Value::NONE), Value::int(-1)];
    parts.iter().zip(expected).all(|(&part, expected)| {
        expected.is_some_and(|value| rec.ir().const_bits(part) == Some(value.to_bits()))
    })
}

/// `GET_ITEM A, B, C` of `v[::-1]` (a constant `slice(None, None, -1)` key) where `v` is a
/// fresh slice copy that dies here: the copy and its reversal recorded as one `slice_rev`
/// (`slice_rev_by` for a copy through a slice object), the result to A, itself fresh.
/// `Ok(false)` when it does not fuse (nothing emitted).
fn reversed_fresh_copy(
    rec: &mut Recorder,
    insn: &Insn,
    receiver: IrRef,
    key: IrRef,
) -> RecResult<bool> {
    let reversing = rec
        .ir()
        .const_bits(key)
        .map(Value::from_bits)
        .and_then(Gc::<objects::slice::Slice>::downcast)
        .is_some_and(|slice| {
            let backwards = Value::int(-1);
            match objects::slice::parts(slice) {
                (start, stop, step) if start.is_none() && stop.is_none() => backwards == Some(step),
                _ => false,
            }
        });
    if !reversing {
        return Ok(false);
    }
    match rec.take_fresh(receiver, insn.next, Some(insn.a)) {
        Some(FreshKind::Slice(source)) => {
            let value = rec.fuse_previous(|rec| {
                let [seq, a, b] = source_refs(rec, &source)?;
                let value = helpers::call(rec, helpers::SLICE_REV, &[seq, a, b])?;
                let unbound = kval(rec, Value::UNBOUND)?;
                rec.guard(IrOp::NE, value, unbound)?;
                Ok(value)
            })?;
            rec.set(insn.a, value);
            rec.set_fresh(value, insn.a, FreshKind::Reversed(source));
            Ok(true)
        }
        Some(FreshKind::SliceBy { seq, slice }) => {
            let value = rec.fuse_previous(|rec| {
                let sequence = value_ref(rec, seq.0)?;
                let slice = value_ref(rec, slice.0)?;
                let value = helpers::call(rec, helpers::SLICE_REV_BY, &[sequence, slice])?;
                let unbound = kval(rec, Value::UNBOUND)?;
                rec.guard(IrOp::NE, value, unbound)?;
                Ok(value)
            })?;
            rec.set(insn.a, value);
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// The refs of a slice copy's operands read again from their registers (inside
/// [`Recorder::fuse_previous`]: the slot map at the start of the fused run).
pub(super) fn source_refs(rec: &mut Recorder, source: &SliceSource) -> RecResult<[IrRef; 3]> {
    let part = |rec: &mut Recorder, (slot, reference): (Option<usize>, IrRef)| {
        slot.map_or(Ok(reference), |slot| value_ref(rec, slot))
    };
    Ok([
        value_ref(rec, source.seq.0)?,
        part(rec, source.start)?,
        part(rec, source.stop)?,
    ])
}

/// `A = B op C` (`insn` an int arithmetic opcode, any form) on exact ints at least one of
/// which, or the result, left the immediate range: the operator's integer helper
/// ([`int_helper`], else `num_arith`) on the boxed operands `x`, `y` (in the operator's
/// order), its `UNBOUND` guard (an operand that is not an exact number exits before anything
/// happened) and `ERRCHK` (`ZeroDivisionError`, a negative shift count, `MemoryError`); the
/// result a `val` (an immediate or a big int).
pub(super) fn int_binary(rec: &mut Recorder, insn: &Insn, x: IrRef, y: IrRef) -> RecResult<IrRef> {
    let byte = insn.op as u8;
    if !super::is_arith_byte(byte) {
        return Err(Abort("not an arithmetic opcode"));
    }
    let index = usize::from(byte & 0x0f);
    let op = objects::BinOp::ALL
        .get(index)
        .copied()
        .ok_or(Abort("not an arithmetic opcode"))?;
    if op == objects::BinOp::MatMul {
        return Err(Abort("big-int operator without a lowering"));
    }
    let x = boxed_int(rec, x)?;
    let y = boxed_int(rec, y)?;
    arith_call(rec, op, x, y)
}

/// The helper of `x op y` on boxed exact numbers and its `UNBOUND` guard.
fn arith_call(rec: &mut Recorder, op: objects::BinOp, x: IrRef, y: IrRef) -> RecResult<IrRef> {
    let value = if let Some(helper) = int_helper(op) {
        helpers::call(rec, helper, &[x, y])?
    } else {
        let op = binop_index(rec, op)?;
        helpers::call(rec, helpers::NUM_ARITH, &[x, y, op])?
    };
    let unbound = kval(rec, Value::UNBOUND)?;
    rec.guard(IrOp::NE, value, unbound)?;
    Ok(value)
}

/// The `num_arith` specialization with `op` fixed, for an operator whose int kernel needs no
/// float or power dispatch.
fn int_helper(op: objects::BinOp) -> Option<crate::ir::CallId> {
    use helpers::bigint as int;
    use objects::BinOp;
    Some(match op {
        BinOp::Add => int::INT_ADD,
        BinOp::Sub => int::INT_SUB,
        BinOp::Mul => int::INT_MUL,
        BinOp::FloorDiv => int::INT_FLOORDIV,
        BinOp::Mod => int::INT_MOD,
        BinOp::LShift => int::INT_LSHIFT,
        BinOp::RShift => int::INT_RSHIFT,
        BinOp::And => int::INT_AND,
        BinOp::Xor => int::INT_XOR,
        BinOp::Or => int::INT_OR,
        BinOp::MatMul | BinOp::TrueDiv | BinOp::Pow | BinOp::DivMod => return None,
    })
}

/// `A = B op C` (`insn` an int arithmetic opcode) on wide ints (jit-ir.md §2.1): when the
/// result the interpreter produced (`result`) fits 64 bits, the operands are `int` or `i64`
/// refs, and the operator has an `i64` form, the operands are widened (`CONV int.i64`) and
/// the operation emitted on `i64` with its 64-bit guards. Results stay wide unless the
/// operands guarantee an immediate result. `Ok(None)` selects the boxed path ([`int_binary`]).
pub(super) fn wide_binary(
    rec: &mut Recorder,
    insn: &Insn,
    x: IrRef,
    y: IrRef,
    result: Value,
) -> RecResult<Option<IrRef>> {
    let byte = insn.op as u8;
    let op = super::is_arith_byte(byte)
        .then(|| objects::BinOp::ALL.get(usize::from(byte & 0x0f)).copied())
        .flatten();
    let wide = IrType::I64.guarded();
    let ir = match op {
        Some(objects::BinOp::Add) => (IrOp::ADDOV, wide),
        Some(objects::BinOp::Sub) => (IrOp::SUBOV, wide),
        Some(objects::BinOp::Mul) => (IrOp::MULOV, wide),
        Some(objects::BinOp::FloorDiv) => (IrOp::FLOORDIV, wide),
        Some(objects::BinOp::Mod) => (IrOp::MOD, wide),
        Some(objects::BinOp::LShift) => (IrOp::PSHL, wide),
        Some(objects::BinOp::RShift) => (IrOp::PSAR, wide),
        Some(objects::BinOp::And) => (IrOp::BAND, IrType::I64),
        Some(objects::BinOp::Or) => (IrOp::BOR, IrType::I64),
        Some(objects::BinOp::Xor) => (IrOp::BXOR, IrType::I64),
        _ => return Ok(None),
    };
    let integral = |t: IrType| t == IrType::INT || t == IrType::I64;
    let (tx, ty) = (rec.ir().ty(x).base(), rec.ir().ty(y).base());
    if objects::int::to_i64(result).is_none() || !integral(tx) || !integral(ty) {
        return Ok(None);
    }
    let x = widen(rec, x)?;
    let y = widen(rec, y)?;
    let mut small_mask = |r| {
        rec.ir()
            .const_raw(r)
            .is_some_and(|bits| bits <= Value::INT_MAX.cast_unsigned())
    };
    let immediate = match ir.0 {
        // The remainder has the divisor's sign and a strictly smaller magnitude.
        IrOp::MOD => ty == IrType::INT,
        IrOp::BAND => small_mask(x) || small_mask(y),
        _ => false,
    };
    let r = rec.emit(ir.0, ir.1, x.0, y.0)?;
    // Publish the bounded result as an INT so the back edge can feed an INT SLOAD.
    if immediate {
        narrow(rec, r).map(Some)
    } else {
        Ok(Some(r))
    }
}

/// The underlying `i64` and unsigned upper bound of a masked immediate integer.
fn masked_int(rec: &Recorder, int: IrRef) -> Option<(IrRef, u64)> {
    let ir = &rec.ir;
    let narrow = ir.get(int)?;
    if narrow.op() != IrOp::CONV || narrow.op2 != conv_mode(IrType::I64, IrType::INT) {
        return None;
    }
    let number = narrow.ref1();
    let mask = ir.get(number)?;
    if mask.op() != IrOp::BAND || mask.t.base() != IrType::I64 {
        return None;
    }
    let bound = [mask.ref1(), mask.ref2()].into_iter()
        .filter_map(|r| ir.const_raw(r)).min()?;
    Some((number, bound))
}

/// Read the rooted decimal cache for a proven in-range int; a miss replays the conversion.
pub(super) fn cached_masked_int_str(rec: &mut Recorder, int: IrRef) -> RecResult<Option<IrRef>> {
    let Some((index, bound)) = masked_int(rec, int) else { return Ok(None) };
    if bound >= string::SMALL_INT_STRS as u64 {
        return Ok(None);
    }
    // Shared runtime storage never moves. An entry can only change from UNBOUND to an
    // exact immutable str and stays rooted for the lifetime of this trace's interpreter.
    let address = runtime(rec).shared().consts.small_int_strs.as_ptr().addr();
    let table = kptr(rec, address)?;
    let at = aref(rec, table, index)?;
    let text = rec.emit(IrOp::ALOAD, IrType::VAL, at.0, 0)?;
    let missing = rec.kval(Value::UNBOUND)?;
    rec.guard(IrOp::NE, text, missing)?;
    rec.emit(IrOp::UNBOX, IrType::STR.guarded(), text.0, 0).map(Some)
}

/// `r` (an `int` or `i64` ref) as an `i64`: itself, or `CONV int.i64`.
pub(super) fn widen(rec: &mut Recorder, r: IrRef) -> RecResult<IrRef> {
    if rec.ir().ty(r).base() == IrType::I64 {
        return Ok(r);
    }
    rec.emit(
        IrOp::CONV,
        IrType::I64,
        r.0,
        conv_mode(IrType::INT, IrType::I64),
    )
}

/// The wide int `r` (an `i64`) as an immediate `int`: `CONV i64.int`, guarded (it exits when
/// the value is outside the immediate range), for a consumer that needs an immediate.
pub(super) fn narrow(rec: &mut Recorder, r: IrRef) -> RecResult<IrRef> {
    rec.emit(
        IrOp::CONV,
        IrType::INT.guarded(),
        r.0,
        conv_mode(IrType::I64, IrType::INT),
    )
}

/// The wide int `r` (an `i64`) as a `val` (`box_wide`: the immediate, or a new big int), for
/// `Value` memory, a `val` argument or a slot at a `CALLG`; a failed allocation exits.
pub(super) fn box_wide(rec: &mut Recorder, r: IrRef) -> RecResult<IrRef> {
    let boxed = helpers::call(rec, helpers::BOX_WIDE, &[r])?;
    rec.guard_accepted(boxed)?;
    Ok(boxed)
}

// ---------------------------------------------------------------------------------------
// Wide loads (WideInt).

/// The signed 128-bit payload of a typed exact Python BigInt, guarded to its inline
/// representation. Reading the fields keeps the original box available to identity probes
/// and lets a fresh integer's initializing stores forward without materialization.
pub(super) fn inline_int_words(rec: &mut Recorder, object: IrRef) -> RecResult<[IrRef; 2]> {
    let aux = rec.emit(IrOp::FLOAD, IrType::U32, object.0, Field::HdrAux as u16)?;
    let inline = k32(rec, 0)?;
    rec.guard(IrOp::EQ, aux, inline)?;
    Ok([
        rec.emit(IrOp::FLOAD, IrType::I64, object.0, Field::IntLow as u16)?,
        rec.emit(IrOp::FLOAD, IrType::I64, object.0, Field::IntHigh as u16)?,
    ])
}

/// The exact signed 64-bit integer in `r`, without changing the original slot.
pub(super) fn as_wide(rec: &mut Recorder, r: IrRef) -> RecResult<IrRef> {
    let t = rec.ir().ty(r).base();
    if t == IrType::I64 || t == IrType::INT {
        return widen(rec, r);
    }
    let boxed = rec.boxed(r)?;
    let unboxed = helpers::call(rec, helpers::UNBOX_WIDE, &[boxed])?;
    let refused = ki64(rec, i64::MIN)?;
    rec.guard(IrOp::NE, unboxed, refused)?;
    Ok(unboxed)
}

/// Whether `value` (an operand's value at record time) is an exact int that [`as_wide`]
/// takes: an immediate int (not a bool) or an exact big int within 64 bits, other than -2**63.
pub(super) fn wide_loadable(value: Value) -> bool {
    (value.is_int() || value.is_bigint())
        && objects::int::to_i64(value).is_some_and(|v| v != i64::MIN)
}

/// `NEG`/`INVERT`/`POS` (`insn`) of an exact int that is, or whose result is, beyond the
/// immediate range (`x` its ref, any type): `-x` as `0 - x`, `~x` as `x ^ -1` through
/// the operator's helper (its guards as in [`int_binary`]), `+x` as `x`; a `val`.
pub(super) fn int_unary(rec: &mut Recorder, insn: &Insn, x: IrRef) -> RecResult<IrRef> {
    let (op, left, right) = match insn.op {
        Op::POS => return boxed_int(rec, x),
        Op::NEG => (
            objects::BinOp::Sub,
            kval(rec, Value::int(0).ok_or(Abort("zero"))?)?,
            x,
        ),
        Op::INVERT => (
            objects::BinOp::Xor,
            x,
            kval(rec, Value::int(-1).ok_or(Abort("-1"))?)?,
        ),
        _ => return Err(Abort("not a unary operator")),
    };
    let left = boxed_int(rec, left)?;
    let right = boxed_int(rec, right)?;
    arith_call(rec, op, left, right)
}

/// A successful `int_mod(a, k)` or `int_mulmod(a, b, k)` cannot compare strictly across zero
/// from the exact integer divisor `k`. Use only strict comparisons: `a` could be a float NaN.
fn impossible_remainder_order(
    ir: &IrBuf,
    x: IrRef,
    y: IrRef,
    op: objects::compare::RichOp,
) -> bool {
    use objects::compare::RichOp;

    if !matches!(op, RichOp::Lt | RichOp::Gt) {
        return false;
    }
    let (remainder, zero, tests_negative) = if y.is_const() {
        (x, y, op == RichOp::Lt)
    } else {
        (y, x, op == RichOp::Gt)
    };
    if ir.const_bits(zero) != Some(const { Value::int(0).unwrap().to_bits() }) {
        return false;
    }
    let call = ir.ins(remainder);
    let remainders = [helpers::bigint::INT_MOD.0, helpers::bigint::INT_MULMOD.0];
    if call.op() != IrOp::CALLA || !remainders.contains(&call.op2) {
        return false;
    }
    // The divisor is the last argument of either call.
    let args = ir.ins(call.ref1());
    let Some(divisor) = ir.const_bits(args.ref2()).map(Value::from_bits) else {
        return false;
    };
    // This is live recorder IR: boxed heap constants refer to rooted operands. The
    // arithmetic call's guards (ERRCHK and UNBOUND, or MISSING) remain ahead of this
    // comparison.
    (divisor.is_int() || divisor.is_bigint())
        && objects::int::is_negative(divisor) != tests_negative
}

/// `x op y` of exact numbers where one may be a big int: the pure `num_compare` helper on the
/// boxed operands and its `UNBOUND` guard (an operand that is not an exact number exits); a
/// `val` holding `True` or `False`, for the caller to guard to the observed outcome.
pub(super) fn num_compare(
    rec: &mut Recorder,
    x: IrRef,
    y: IrRef,
    op: objects::compare::RichOp,
) -> RecResult<IrRef> {
    if impossible_remainder_order(rec.ir(), x, y, op) {
        return rec.kval(Value::FALSE);
    }
    let index = helpers::RICH_OPS
        .iter()
        .position(|&candidate| candidate == op)
        .ok_or(Abort("comparison without a helper index"))?;
    let x = boxed_int(rec, x)?;
    let y = boxed_int(rec, y)?;
    let op = helper_index(rec, index)?;
    let holds = helpers::call(rec, helpers::NUM_COMPARE, &[x, y, op])?;
    let unbound = kval(rec, Value::UNBOUND)?;
    rec.guard(IrOp::NE, holds, unbound)?;
    Ok(holds)
}

/// `r` as a `val` for a helper argument: a wide int (`i64`) through [`box_wide`], anything
/// else [`Recorder::boxed`].
fn boxed_int(rec: &mut Recorder, r: IrRef) -> RecResult<IrRef> {
    if rec.ir().ty(r).base() == IrType::I64 {
        return box_wide(rec, r);
    }
    rec.boxed(r)
}

/// The `I32` constant of a helper's operator index.
fn helper_index(rec: &mut Recorder, index: usize) -> RecResult<IrRef> {
    let bits = u32::try_from(index).map_err(|_| Abort("operator index out of range"))?;
    ir_ok(rec.ir().k32(IrType::I32, bits))
}

/// The `I32` constant of `op`'s index in `BinOp::ALL`, the operator argument of `num_arith`
/// and `js_bigint_binary`.
pub(super) fn binop_index(rec: &mut Recorder, op: objects::BinOp) -> RecResult<IrRef> {
    let index = objects::BinOp::ALL
        .iter()
        .position(|&candidate| candidate == op)
        .ok_or(Abort("operator without a helper index"))?;
    helper_index(rec, index)
}

/// `raised_by`'s operation: `a[b]`.
pub(super) const RAISED_BY_ITEM: i64 = 0;
/// `raised_by`'s operation: `a(b)` of a native callee.
pub(super) const RAISED_BY_CALL: i64 = 1;

/// The exception the operation `kind` on `a` and `b` raises (`raised_by`), the guards having
/// proved it raises: the instance as a `val`, an `UNBOUND` result (it did not raise) exiting.
pub(super) fn raised_by(rec: &mut Recorder, kind: i64, a: IrRef, b: IrRef) -> RecResult<IrRef> {
    if rec.eliding() {
        // An elided raise (jit.md §11): nothing builds the exception.
        return Ok(IrRef::NONE);
    }
    let kind = ki64(rec, kind)?;
    let a = rec.boxed(a)?;
    let b = rec.boxed(b)?;
    let exception = helpers::call(rec, helpers::RAISED_BY, &[kind, a, b])?;
    let unbound = kval(rec, Value::UNBOUND)?;
    rec.guard(IrOp::NE, exception, unbound)?;
    Ok(exception)
}

/// The loop-frame instruction `insn` raised at recording where a handler of the loop frame
/// takes it; called with its IR rolled back. Records the instruction raising natively when it
/// can: the guards that make it raise this way, then the exception built as the interpreter
/// builds it (no `__context__`: `raise_caught` chains it), a `val`.
///
/// Covered: `GET_ITEM`/`GET_ITEM_K` of an exact dict whose key is absent and probes without
/// Python (`KeyError(key)`), and `next(it)` of an exhausted exact list, tuple or small range
/// iterator (`StopIteration()`). `Ok(None)` otherwise: the caller steps it (`CALLG`).
pub(super) fn raise_natively(rec: &mut Recorder, insn: &Insn) -> RecResult<Option<IrRef>> {
    match insn.op {
        Op::GET_ITEM | Op::GET_ITEM_K => missing_key(rec, insn),
        Op::CALL => calls::next_raising(rec, insn),
        _ => Ok(None),
    }
}

/// `R[B][key]` of an exact dict without the key (decided without Python): the dict typed, the
/// `dict_lookup` helper guarded `MISSING`, then the `KeyError` the lookup raises.
fn missing_key(rec: &mut Recorder, insn: &Insn) -> RecResult<Option<IrRef>> {
    let object = rec.value(insn.b);
    let Some((key, constant)) = item_key(rec, insn) else {
        return Ok(None);
    };
    let absent = Gc::<Dict>::exact(object)
        .is_some_and(|dict| dict::lookup_fast(runtime(rec), dict, key) == Some(None));
    if !absent {
        return Ok(None);
    }
    let receiver = rec.get(insn.b)?;
    let key = key_operand(rec, insn, key, constant)?;
    let found = helpers::call(rec, helpers::DICT_LOOKUP, &[receiver, key])?;
    let missing = kval(rec, Value::MISSING)?;
    rec.guard(IrOp::EQ, found, missing)?;
    raised_by(rec, RAISED_BY_ITEM, receiver, key).map(Some)
}

/// `template % args` for exact values that format without Python. Prefer a constant
/// template's plan, else call `str_mod` with its normal error and `MISSING` checks.
pub(super) fn percent(
    rec: &mut Recorder,
    template: IrRef,
    args: IrRef,
    text: Value,
    values: Value,
) -> RecResult<IrRef> {
    if template.is_const()
        && !vm::tracemalloc::is_tracing()
        && let Some(result) = percent_planned(rec, args, text, values)?
    {
        return Ok(result);
    }
    let boxed = rec.boxed(args)?;
    let result = helpers::call(rec, helpers::STR_MOD, &[template, boxed])?;
    rec.guard_accepted(result)?;
    Ok(result)
}

/// Uses the initialising stores of a trace tuple or the items of a constant tuple.
fn percent_planned(
    rec: &mut Recorder,
    args: IrRef,
    text: Value,
    values: Value,
) -> RecResult<Option<IrRef>> {
    use objects::format::PercentPart;
    let Some(template) = Gc::<Str>::exact(text) else {
        return Ok(None);
    };
    let items = Gc::<Tuple>::exact(values);
    let values = items
        .as_ref()
        .map_or_else(|| core::slice::from_ref(&values), tuple::as_slice);
    let Some(parts) =
        objects::format::percent_plan(template, values, runtime(rec).shared().int_max_str_digits)
    else {
        return Ok(None);
    };
    let refs = if items.is_none() {
        vec![args]
    } else if args.is_const() {
        values
            .iter()
            .map(|&value| rec.constant(value))
            .collect::<RecResult<Vec<_>>>()?
    } else if let Some(refs) = tuple_items(rec, args) {
        refs
    } else {
        return Ok(None);
    };
    if refs.len() != values.len() {
        return Ok(None);
    }
    let mut typed = Vec::with_capacity(refs.len());
    for (r, &value) in refs.into_iter().zip(values) {
        let expected = match value.kind() {
            Kind::Int => IrType::INT,
            Kind::BigInt => IrType::BIGINT,
            Kind::Float => IrType::FLT,
            Kind::Str => IrType::STR,
            _ => return Ok(None),
        };
        let ty = rec.ir().ty(r).base();
        let r = if ty == expected {
            r
        } else if ty == IrType::VAL {
            rec.emit(IrOp::UNBOX, expected.guarded(), r.0, 0)?
        } else {
            return Ok(None);
        };
        typed.push(r);
    }
    let mut args = typed.into_iter();
    let mut plan = Vec::with_capacity(parts.len());
    for part in parts {
        plan.push(match part {
            PercentPart::Literal(points) => {
                // SAFETY: recording is between instructions and holds no borrow of `rt`.
                let rt = unsafe { &mut vm::VmThread::from_thread(rec.st().th).rt };
                let text = objects::string::from_code_points(rt, &points).map_err(|_| {
                    rt.clear_exception();
                    Abort("percent plan literal allocation")
                })?;
                // The next literal or the plan tuple can collect.
                rec.kobj(text)?;
                PlanPart::Const(text)
            }
            PercentPart::Text => PlanPart::Arg(args.next().expect("plan arity")),
            PercentPart::Format(word) => PlanPart::Format(args.next().expect("plan arity"), word),
        });
    }
    build_planned(rec, &plan, false).map(Some)
}

// ── generator frames (jit.md §11 "Generator frames: guards and fields") ─────────────────

/// The guards that let the trace run the body of the generator `g` (a heap ref) from `pc`.
///
/// Its exact `generator` type, its state `state` (suspended at a `YIELD`, or created and not
/// started), the code of its function (every evaluation of a generator expression makes a
/// new function of the same code), its resume word offset `pc` of `code` and the absence of
/// a `gi_frame` object.
pub(super) fn gen_frame_guards(
    rec: &mut Recorder,
    g: IrRef,
    code: Gc<vm::code::Code>,
    pc: u32,
    state: GenState,
) -> RecResult<()> {
    let rt = runtime(rec);
    // The family the code makes (an exact generator or coroutine).
    let family = vm::generator::GenKind::of(&code)
        .map_or(BuiltinType::Generator, vm::generator::GenKind::builtin);
    guard_type_is(rec, g, rt.ty(family))?;
    let loaded = rec.emit(IrOp::FLOAD, IrType::U8, g.0, Field::GenState as u16)?;
    let expected = ir_ok(rec.ir().k32(IrType::U8, state as u32))?;
    rec.guard(IrOp::EQ, loaded, expected)?;
    let func = rec.emit(
        IrOp::FLOAD,
        IrType::FUNC.guarded(),
        g.0,
        Field::GenFunc as u16,
    )?;
    let loaded = rec.emit(IrOp::FLOAD, IrType::PTR, func.0, Field::FuncCode as u16)?;
    // The code object is rooted by the trace: its address is compared.
    rec.kobj(code.value(rt))?;
    let expected = kptr(rec, code.as_ptr() as usize)?;
    rec.guard(IrOp::EQ, loaded, expected)?;
    let resume = rec.emit(IrOp::FLOAD, IrType::U32, g.0, Field::GenPc as u16)?;
    let at = k32(rec, pc)?;
    rec.guard(IrOp::EQ, resume, at)?;
    // No `gi_frame` object: with one, `suspend` also clears the stale slots above the live
    // ones, which the trace's suspension does not.
    let frame = rec.emit(IrOp::FLOAD, IrType::VAL, g.0, Field::GenFrame as u16)?;
    let none = kval(rec, Value::NONE)?;
    rec.guard(IrOp::EQ, frame, none)
}

/// The address of image slot `slot` of the generator `g` (`FREF gen.image`, `AREF KI64`):
/// what the inlined body's slot `slot` loads from and stores to.
pub(super) fn gen_slot(rec: &mut Recorder, g: IrRef, slot: usize) -> RecResult<IrRef> {
    let image = rec.emit(IrOp::FREF, IrType::PTR, g.0, Field::GenImage as u16)?;
    let index = ki64(
        rec,
        i64::try_from(slot).map_err(|_| Abort("slot out of range"))?,
    )?;
    aref(rec, image, index)
}

/// Leaves the generator `g` exactly as the interpreter's `suspend` does at a `YIELD`: the
/// live slots `live` (slot, value) stored into the image, the resume and yield word offsets,
/// the send slot (the `YIELD`'s B, where the next resume writes the sent value), the image
/// top and the suspended state, then the write barrier on `g`.
pub(super) fn gen_suspend(
    rec: &mut Recorder,
    g: IrRef,
    resume_pc: u32,
    yield_pc: u32,
    send_slot: u32,
    image_top: u32,
    live: &[(usize, IrRef)],
) -> RecResult<()> {
    for &(slot, value) in live {
        let at = gen_slot(rec, g, slot)?;
        rec.emit(IrOp::ASTORE, IrType::NIL, at.0, value.0)?;
    }
    let fields = [
        (Field::GenPc, IrType::U32, resume_pc),
        (Field::GenYieldPc, IrType::U32, yield_pc),
        (Field::GenSendSlot, IrType::U32, send_slot),
        (Field::GenImageTop, IrType::U32, image_top),
        (Field::GenState, IrType::U8, GenState::Suspended as u32),
    ];
    for (field, t, bits) in fields {
        let value = ir_ok(rec.ir().k32(t, bits))?;
        let at = rec.emit(IrOp::FREF, IrType::PTR, g.0, field as u16)?;
        rec.emit(IrOp::FSTORE, IrType::NIL, at.0, value.0)?;
    }
    rec.emit(IrOp::OBAR, IrType::NIL, g.0, 0)?;
    Ok(())
}

// ── `super()` method loads ──────────────────────────────────────────────────────────────

/// `LOAD_SUPER_METHOD A, B, C + X` (`super().m(...)`): `R[B]` the builtin `super`, `R[B+1]` the
/// class, `R[B+2]` an instance of it. When the first class after `R[B+1]` in the instance
/// type's MRO with the site's name holds a method descriptor (a Python function), the
/// interpreter stages it unbound with the instance (A = the function, A+2 = the instance);
/// the trace guards `R[B]` and `R[B+1]` by identity and the instance's type version (which
/// fixes its MRO and every class in it), then stages the same. With `SUPER_JS` (a
/// `JavaScript` `super.m(…)`) that applies only to the class body method
/// `js_runtime::super_method` finds, which the JS lookup would find too. Anything else (a
/// descriptor to bind, a class-level `super`, a name no later class has) through `CALLG`.
pub(super) fn load_super_method(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let rt = runtime(rec);
    let (sup, class_value, object) = (
        rec.value(insn.b),
        rec.value(insn.b + 1),
        rec.value(insn.b + 2),
    );
    let code = rec.code();
    let name = code
        .attr_sites()
        .get(insn.c)
        .and_then(|site| Gc::<Str>::exact(site.name));
    let class = Gc::<Type>::downcast(class_value);
    let obj_type = rt.type_of(object);
    let plain = sup == rt.ty(BuiltinType::Super).value(rt)
        && Gc::<Type>::downcast(object).is_none()
        && obj_type.version.get() != 0
        && class.is_some_and(|class| {
            objects::mro::is_subtype(obj_type, class) && !vm::js_runtime::constructor_reparented(rt, class)
        });
    let found = match (name, class) {
        (Some(name), Some(class)) if plain && insn.x & SUPER_JS != 0 => {
            vm::js_runtime::super_method(rt, class, obj_type, name)
        }
        (Some(name), Some(class)) if plain => objects::mro::mro_types(obj_type)
            .skip_while(|ty| *ty != class)
            .skip(1)
            .find_map(|ty| objects::mro::own_attribute(ty, name)),
        _ => None,
    };
    let Some(function) =
        found.filter(|found| rt.has_type_flags(*found, TypeFlags::METHOD_DESCRIPTOR))
    else {
        return generic::callg(rec, insn);
    };
    let Some(receiver) = heap_ref(rec, insn.b + 2)? else {
        return generic::callg(rec, insn);
    };
    let sup_ref = value_ref(rec, insn.b)?;
    super::calls::guard_identity(rec, sup_ref, sup)?;
    let class_ref = value_ref(rec, insn.b + 1)?;
    super::calls::guard_identity(rec, class_ref, class_value)?;
    guard_type_version(rec, receiver, obj_type.version.get())?;
    let callable = rec.constant(function)?;
    rec.set(insn.a, callable);
    rec.set(insn.a + 2, receiver);
    Ok(())
}
