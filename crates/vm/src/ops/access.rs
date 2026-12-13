//! Globals, namespace mappings, attributes, subscripts, iteration and import handlers.
#![expect(
    non_snake_case,
    reason = "handler bodies are named after their opcodes"
)]
use core::hint::cold_path;

use super::attrs_cached;
use super::globals_cached::specialise_global;
use super::items_cached::{
    constant_dict_hit, constant_key_hit, constant_slot, indexed_store, watched_store,
};
use crate::cell::ClosureCell;
use crate::code::{self, attr_site, global_site, running_code};
use crate::frame::{self, AfterCall, header};
use crate::function::{Function, frame_function};
use crate::operand::Operands;
use crate::quicken;
use crate::slow::{generic, slow};
use crate::state::{NAME_SLOTS, NameSlot};
use crate::{VmThread, dunder, import};
use abi::{Ctl, FUNC_SLOT, St, Thread, Value};
use compiler::{CellSource, CodeFlags, IterSite, NameIdx};
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::slice::Slice;
use objects::string::Str;
use objects::tuple::{self, Tuple};
use objects::{
    BuiltinType, Exc, Gc, PyResult, Rt, Slot, TypeFlags, attribute, attrs, container, intern,
    slots, to_abi, unit_to_abi,
};

// The frame and its function are live for the entire instruction and its slow path.
const unsafe fn function_at<'a>(base: *mut Value) -> &'a Function {
    // SAFETY: live frame header contains its exact Python function.
    unsafe { frame_function(header(base, FUNC_SLOT)) }
}
unsafe fn frame_locals(base: *mut Value) -> Value {
    // SAFETY: namespace opcodes run only in code with a reserved locals slot.
    let slot = unsafe { function_at(base) }
        .code()
        .locals_slot()
        .expect("namespace frame");
    // SAFETY: the compiler reserves the locals slot inside this live frame.
    unsafe { *base.add(slot) }
}
fn mapping_lookup(rt: &mut Rt, mapping: Value, name: Value) -> PyResult<Option<Value>> {
    if let Some(mapping) = Gc::<Dict>::exact(mapping) {
        return dict::lookup(rt, mapping, name);
    }
    match container::getitem(rt, mapping, name) {
        Ok(value) => Ok(Some(value)),
        Err(_) if rt.catch(Exc::KeyError) => Ok(None),
        Err(raised) => Err(raised),
    }
}
fn missing_name(rt: &mut Rt, name: Value) -> objects::Raised {
    let _ = rt.raise(
        Exc::NameError,
        format_args!(
            "name '{}' is not defined",
            *Gc::<Str>::downcast(name).expect("name")
        ),
    );
    let exception = rt.take_exception();
    let result = intern::intern_static(rt, "name")
        .and_then(|key| attribute::setattr(rt, exception, key, name));
    match result {
        Ok(()) => rt.raise_value(exception),
        Err(raised) => raised,
    }
}
/// The error for reading the undeclared global `name` from `function`: JS code's
/// `ReferenceError: name is not defined`, Python's `NameError` otherwise.
fn missing_global(rt: &mut Rt, function: &Function, name: Value) -> objects::Raised {
    if !function.code().has_flags(CodeFlags::JS) {
        return missing_name(rt, name);
    }
    crate::js_runtime::throw(
        rt,
        &crate::js_runtime::JS_REFERENCE_ERROR_TYPE,
        Exc::NameError,
        format_args!("{} is not defined", *Gc::<Str>::downcast(name).expect("name")),
    )
}
/// `value`, found under `name` in `namespace`; a PEP 810 lazy-import placeholder is reified
/// (imported and replaced in `namespace`).
fn resolved(rt: &mut Rt, value: Value, name: Value, namespace: Value) -> PyResult<Value> {
    if import::is_lazy(value) {
        // SAFETY: namespace loads run in the published slow path of a VmThread.
        import::reify(unsafe { VmThread::from_rt(rt) }, value, name, namespace)
    } else {
        Ok(value)
    }
}

fn global_lookup(rt: &mut Rt, function: &Function, name: Value) -> PyResult<Value> {
    // A node:vm Script carries its context's environment Proxy instead of a module
    // dictionary. Its get trap resolves lexical bindings and global object properties
    // (or raises ReferenceError); it must not fall back to the host's builtins.
    let globals = function.globals();
    if function.code().has_flags(CodeFlags::JS) && crate::js_runtime::proxy::is_proxy(rt, globals) {
        return crate::js_runtime::proxy::get(rt, globals, name, globals);
    }
    for namespace in [function.globals(), function.builtins()] {
        let found = if let Some(map) = Gc::<Dict>::exact(namespace)
            && dict::has_accessors(map)
            && function.code().has_flags(CodeFlags::JS)
        {
            crate::js_runtime::global_property(rt, map, name)?
        } else {
            mapping_lookup(rt, namespace, name)?
        };
        if let Some(value) = found {
            return resolved(rt, value, name, namespace);
        }
    }
    if function.code().has_flags(CodeFlags::JS)
        && let Some(value) = crate::js_runtime::lazy_globals::resolve(rt, function.builtins(), name)?
    {
        return Ok(value);
    }
    Err(missing_global(rt, function, name))
}

fn name_fallback(rt: &mut Rt, function: &Function, name: Value) -> PyResult<Value> {
    let globals = globals_table(function.globals());
    if let Some(value) = dict::lookup(rt, globals, name)? {
        return resolved(rt, value, name, function.globals());
    }
    builtin_lookup(rt, function, name)
}

/// The table of a function's globals: a dict (or dict subclass), or the frozendict `exec` and
/// `eval` run read-only code with (ADR 0045).
fn globals_table(globals: Value) -> Gc<Dict> {
    Gc::<Dict>::downcast(globals)
        .or_else(|| dict::frozen_storage(globals))
        .expect("globals dict family")
}

fn builtin_lookup(rt: &mut Rt, function: &Function, name: Value) -> PyResult<Value> {
    let value =
        mapping_lookup(rt, function.builtins(), name)?.ok_or_else(|| missing_global(rt, function, name))?;
    resolved(rt, value, name, function.builtins())
}

/// Loads a global, falling back to the frame's captured builtins mapping.
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn LOAD_GLOBAL(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified site and live frame.
    let (name, function) = unsafe { ((*global_site(st, o.d())).name, function_at(st.base)) };
    let found = Gc::<Dict>::exact(function.globals())
        .filter(|&globals| !dict::has_accessors(globals))
        .and_then(|globals| {
            let text = Gc::<Str>::exact(name)?;
            dict::get_str(globals, text).or_else(|| {
                let builtins = Gc::<Dict>::exact(function.builtins())?;
                if dict::has_accessors(builtins) {
                    return None;
                }
                dict::get_str(builtins, text)
            })
        })
    .filter(|&value| !import::is_lazy(value));
    let value = if let Some(value) = found {
        // caches.md §4: an inline hit may specialise to `LOAD_GLOBAL_CACHED`.
        // SAFETY: verified site; `o.start()` is this instruction.
        unsafe {
            let site = global_site(st, o.d());
            if quicken::due(&raw mut (*site).state) {
                specialise_global(
                    st.th,
                    o.start(),
                    site,
                    function.globals(),
                    function.builtins(),
                );
            }
        }
        value
    } else {
        slow!(st, o, load_global(st.th, name))
    };
    // SAFETY: verified destination.
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}

macro_rules! namespace_store {
    ($op:ident, $helper:ident, $name:expr) => {
        #[doc = concat!("Implements `", stringify!($op), "` with the namespace mapping protocol.")]
        /// # Safety
        /// Handler-body contract.
        #[inline(always)]
        pub unsafe fn $op(st: &mut St, o: impl Operands) -> Ctl {
            // SAFETY: all operands are verified before this instruction is run.
            let (name, value) = unsafe { ($name(st, o), st.r(o.a())) };
            let _ = slow!(st, o, $helper(st.th, name, value));
            Ctl::Next
        }
    };
}
#[inline(always)]
unsafe fn global_name(st: &St, o: impl Operands) -> Value {
    // SAFETY: verified global site.
    unsafe { (*global_site(st, o.d())).name }
}
#[inline(always)]
unsafe fn local_name(st: &St, o: impl Operands) -> Value {
    // SAFETY: verified name index.
    unsafe { running_code(st).name_at(NameIdx::new(o.d() as u32)) }
}
namespace_store!(STORE_GLOBAL, store_global, global_name);

/// Stores a module/class name through the locals mapping. An exact dict locals mapping that
/// holds the name (its first probe slot, or the name cache) is overwritten in place when no
/// write barrier is due.
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn STORE_NAME(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: all operands are verified before this instruction is run; namespace code
    // reserves the locals slot.
    let (name, value, locals) = unsafe { (local_name(st, o), st.r(o.a()), frame_locals(st.base)) };
    // SAFETY: `Rt` (whose first field is the thread) is the first field of the `#[repr(C)]`
    // `VmThread` the driver runs; only shared references are made while the store runs, and
    // it neither allocates nor runs Python.
    let vm = unsafe { VmThread::from_thread_ref(st.th) };
    if let Some(locals) = Gc::<Dict>::exact(locals)
        && store_name_fast(vm, locals, name, value)
    {
        return Ctl::Next;
    }
    let _ = slow!(st, o, store_name(st.th, name, value));
    Ctl::Next
}

/// Overwrites the value of `name`, already a key of the unwatched dict `locals`, when no
/// write barrier is due and the name cache or the first probe slot locates it; `false`
/// (nothing changed) otherwise, an insertion included.
#[inline(always)]
fn store_name_fast(vm: &VmThread, locals: Gc<Dict>, name: Value, value: Value) -> bool {
    if watched_store(locals.header_ptr(), value) || import::is_lazy(value) {
        cold_path();
        return false;
    }
    if let Some(index) = cached_name(vm, locals, name) {
        if index == ABSENT || dict::watchers(locals) != 0 {
            cold_path();
            return false;
        }
        // SAFETY: the cache entry's keys version is the dict's current one, so `index` is
        // the live entry of `name`; the value is immediate or the barrier is unarmed.
        unsafe { dict::set_value_at(&vm.rt, locals, index, value) };
        return true;
    }
    // SAFETY: the value is immediate or the owner's barrier is unarmed; nothing ran since.
    unsafe { dict::store_first_unwatched(locals, name, value) }
}

/// [`NameSlot::index`] of an absent name.
pub(super) const ABSENT: u32 = u32::MAX;
/// [`NameSlot::index`] of a name missed once in the dict at [`NameSlot::epoch`] (an address):
/// a second miss records it, so a dict used once (an `exec` namespace) is never versioned.
const CANDIDATE: u32 = u32::MAX - 1;

/// The first of the two cache slots (a set) for `name` in a dict with keys version `version`
/// (or, for a [`CANDIDATE`], the dict's address).
#[inline(always)]
const fn name_set(name: Value, version: u64) -> usize {
    ((name.to_bits() >> 4) ^ version.wrapping_mul(0x9e37_79b9)) as usize & (NAME_SLOTS - 2)
}

/// The entry index (or [`ABSENT`]) the name cache holds for `name` in `dict`, valid while the
/// dict's keys version and the heap's collection count are those recorded. JS `key in
/// object` (`js_cache::has_property`) also asks it about `Object.prototype`.
#[inline(always)]
pub(super) fn cached_name(vm: &VmThread, dict: Gc<Dict>, name: Value) -> Option<u32> {
    let version = dict.keys_version.get();
    let set = name_set(name, u64::from(version));
    let hit = |slot: NameSlot| {
        slot.name == name.to_bits()
            && slot.version == version
            && slot.version != 0
            && slot.epoch == vm.rt.heap().collection_count()
    };
    let first = vm.interpreter().name_cache[set].get();
    if hit(first) {
        return Some(first.index);
    }
    let second = vm.interpreter().name_cache[set + 1].get();
    hit(second).then_some(second.index)
}

/// Puts `entry` into its set: over the way that holds the same name and version (or
/// candidate address), else in front, the older way dropping out.
fn insert_name(rt: &Rt, set: usize, entry: NameSlot) {
    // SAFETY: slow paths run on the runtime of a live `VmThread`; only its cache is touched.
    let cache = &unsafe { VmThread::from_rt_ref(rt) }
        .interpreter()
        .name_cache;
    let same = |slot: NameSlot| {
        slot.name == entry.name
            && slot.version == entry.version
            && (entry.version != 0 || slot.epoch == entry.epoch)
    };
    if same(cache[set + 1].get()) {
        cache[set + 1].set(entry);
    } else {
        if !same(cache[set].get()) {
            cache[set + 1].set(cache[set].get());
        }
        cache[set].set(entry);
    }
}

/// Records `index`, where a probe that ran nothing found `name` in `dict` (`None`: absent),
/// for [`cached_name`] when the dict already has a keys version. JS `key in object`
/// (`js_cache::has_property`) remembers its `Object.prototype` lookups here.
pub(super) fn remember_name(rt: &Rt, dict: Gc<Dict>, name: Value, index: Option<usize>) {
    let version = dict.keys_version.get();
    if version == 0 || version == dict::KEYS_UNCACHEABLE {
        return;
    }
    let index = match index {
        None => ABSENT,
        Some(index) => match u32::try_from(index) {
            Ok(index) if index < CANDIDATE => index,
            _ => return,
        },
    };
    let entry = NameSlot {
        name: name.to_bits(),
        epoch: rt.heap().collection_count(),
        version,
        index,
    };
    insert_name(rt, name_set(name, u64::from(version)), entry);
}

/// Records where `name` is in `dict` (or that it is absent) for [`cached_name`], on the second
/// miss for the same dict. A probe that needs Python, or a dict that cannot be versioned,
/// records nothing.
fn record_name(rt: &mut Rt, dict: Gc<Dict>, name: Value) {
    let address = dict.header_ptr().as_ptr().addr() as u64;
    let set = name_set(name, address >> 4);
    let marked = |slot: NameSlot| {
        slot.name == name.to_bits() && slot.index == CANDIDATE && slot.epoch == address
    };
    // SAFETY: slow paths run on the runtime of a live `VmThread`; only its cache is read.
    let cache = &unsafe { VmThread::from_rt_ref(rt) }
        .interpreter()
        .name_cache;
    if !(marked(cache[set].get()) || marked(cache[set + 1].get())) {
        let mark = NameSlot {
            name: name.to_bits(),
            epoch: address,
            version: 0,
            index: CANDIDATE,
        };
        insert_name(rt, set, mark);
        return;
    }
    let version = dict::keys_version(rt, dict);
    if version == 0 {
        return;
    }
    let index = match dict::find_fast(rt, dict, name) {
        Some(Some(index)) => match u32::try_from(index) {
            Ok(index) if index < CANDIDATE => index,
            _ => return,
        },
        Some(None) => ABSENT,
        None => return,
    };
    let entry = NameSlot {
        name: name.to_bits(),
        epoch: rt.heap().collection_count(),
        version,
        index,
    };
    insert_name(rt, name_set(name, u64::from(version)), entry);
}

/// `name` in `dict`, decided without Python: the name cache, else the first probe slot.
/// `None` sends the instruction to its slow path, which records the name.
#[inline(always)]
#[expect(
    clippy::option_option,
    reason = "three outcomes: found, known absent, undecided"
)]
fn name_probe(vm: &VmThread, dict: Gc<Dict>, name: Value) -> Option<Option<Value>> {
    if let Some(index) = cached_name(vm, dict, name) {
        return Some(if index == ABSENT {
            None
        } else {
            // SAFETY: the cache entry's keys version is the dict's current one.
            Some(unsafe { dict::value_at(dict, index) })
        });
    }
    dict::probe_first(&vm.rt, dict, name)
}

/// `LOAD_NAME`'s lookups when the locals, the globals and the builtins are dicts it can probe
/// without Python (exact dicts; the globals may be a subclass, read bypassing overrides as
/// the slow path does). `None` leaves the name to the slow path, a lazy-import placeholder
/// included.
///
/// # Safety
/// Handler-body contract: `st.base` is a namespace frame.
#[inline(always)]
unsafe fn load_name_fast(st: &St, name: Value) -> Option<Value> {
    // SAFETY: `Rt` (whose first field is the thread) is the first field of the `#[repr(C)]`
    // `VmThread` the driver runs; only shared references are made, and nothing below
    // allocates or runs Python.
    let vm = unsafe { VmThread::from_thread_ref(st.th) };
    // SAFETY: namespace code reserves the locals slot; the frame header is live.
    let (locals, function) = unsafe { (frame_locals(st.base), function_at(st.base)) };
    let locals = Gc::<Dict>::exact(locals)?;
    let mut found = name_probe(vm, locals, name)?;
    if found.is_none() {
        let globals = Gc::<Dict>::downcast(function.globals())?;
        if globals != locals {
            found = name_probe(vm, globals, name)?;
        }
    }
    if found.is_none() {
        found = name_probe(vm, Gc::<Dict>::exact(function.builtins())?, name)?;
    }
    found.filter(|&value| !import::is_lazy(value))
}
macro_rules! namespace_delete {
    ($op:ident, $helper:ident, $name:expr) => {
        #[doc = concat!("Deletes a namespace binding for `", stringify!($op), "`.")]
        /// # Safety
        /// Handler-body contract.
        #[inline(always)]
        pub unsafe fn $op(st: &mut St, o: impl Operands) -> Ctl {
            // SAFETY: verified name/site operand.
            let name = unsafe { $name(st, o) };
            let _ = slow!(st, o, $helper(st.th, name));
            Ctl::Next
        }
    };
}
namespace_delete!(DELETE_GLOBAL, delete_global, global_name);
namespace_delete!(DELETE_NAME, delete_name, local_name);

/// Loads a module/class name through locals, globals, then builtins.
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn LOAD_NAME(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified name operand.
    let name = unsafe { local_name(st, o) };
    // SAFETY: LOAD_NAME runs only in namespace code.
    let value = if let Some(value) = unsafe { load_name_fast(st, name) } {
        value
    } else {
        slow!(st, o, load_name(st.th, name))
    };
    // SAFETY: verified destination.
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}
/// Exposes the locals mapping of module and class frames.
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn LOAD_LOCALS(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: nonoptimized code reserves a locals mapping slot.
    let value = unsafe { frame_locals(st.base) };
    let value = if value.is_none() {
        slow!(st, o, no_locals(st.th))
    } else {
        value
    };
    // SAFETY: verified destination.
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}
/// Loads a class-visible annotation name before falling back to globals.
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn LOAD_FROM_DICT_OR_GLOBALS(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified source and name operands.
    let (mapping, name) = unsafe {
        (
            st.r(o.b()),
            running_code(st).name_at(NameIdx::new(o.c() as u32)),
        )
    };
    let value = slow!(st, o, dict_or_globals(st.th, mapping, name));
    // SAFETY: verified destination.
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}
/// Loads a class-visible name before falling back to its closure cell.
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn LOAD_FROM_DICT_OR_DEREF(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified X name, source mapping, and cell descriptor.
    let (mapping, name) = unsafe {
        let name = st.fetch().bits();
        (st.r(o.b()), running_code(st).name_at(NameIdx::new(name)))
    };
    let value = slow!(st, o, dict_or_deref(st.th, mapping, name, o.c()));
    // SAFETY: verified destination.
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}

/// Loads an attribute through descriptors and __getattr__.
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn LOAD_ATTR(st: &mut St, o: impl Operands) -> Ctl {
    // Every path calls out after a warm-up counter update: generic variant only (D8).
    generic!(st, o);
    // SAFETY: verified object and attribute site.
    let (object, site) = unsafe { (st.r(o.b()), attr_site(st, o.c())) };
    // SAFETY: site is this verified instruction's live attribute record.
    let value = if unsafe { quicken::due(&raw mut (*site).state) } {
        slow!(
            st,
            o,
            attrs_cached::load_and_specialise(st.th, running_code(st), o.start(), site, object)
        )
    } else {
        // SAFETY: the site's name is immutable and rooted by the running code.
        let name = unsafe { (*site).name };
        // A plain Python `__getattr__` fallback runs as a frame of this driver.
        // SAFETY: handler-body contract; the instruction has no X word.
        if let Some(ctl) = unsafe { dunder::start_getattr(st, o, object, name, o.a(), false) } {
            return ctl;
        }
        slow!(st, o, load_attr(st.th, object, name))
    };
    // SAFETY: verified destination.
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}
/// Sets an attribute through its descriptor protocol.
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn STORE_ATTR(st: &mut St, o: impl Operands) -> Ctl {
    // Every path calls out after a warm-up counter update: generic variant only (D8).
    generic!(st, o);
    // SAFETY: verified inputs, all read before calling Python.
    let (object, value, site) = unsafe { (st.r(o.b()), st.r(o.a()), attr_site(st, o.c())) };
    // SAFETY: site is this verified instruction's live attribute record.
    if unsafe { quicken::due(&raw mut (*site).state) } {
        let _ = slow!(
            st,
            o,
            attrs_cached::store_and_specialise(
                st.th,
                running_code(st),
                o.start(),
                site,
                object,
                value
            )
        );
    } else {
        // SAFETY: immutable name of the running code's site.
        let name = unsafe { (*site).name };
        // A plain Python `__setattr__` runs as a frame of this driver.
        // SAFETY: handler-body contract; the instruction has no X word.
        if let Some(ctl) = unsafe { dunder::start_setattr(st, o, object, name, Some(value)) } {
            return ctl;
        }
        let _ = slow!(st, o, store_attr(st.th, object, name, value));
    }
    Ctl::Next
}
/// Deletes an attribute through its descriptor protocol.
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn DELETE_ATTR(st: &mut St, o: impl Operands) -> Ctl {
    // Every path calls out: generic variant only (D8).
    generic!(st, o);
    // SAFETY: verified inputs.
    let (object, name) = unsafe { (st.r(o.a()), (*attr_site(st, o.c())).name) };
    // A plain Python `__delattr__` runs as a frame of this driver.
    // SAFETY: handler-body contract; the instruction has no X word.
    if let Some(ctl) = unsafe { dunder::start_setattr(st, o, object, name, None) } {
        return ctl;
    }
    let _ = slow!(st, o, delete_attr(st.th, object, name));
    Ctl::Next
}
/// Stages a method and receiver, without allocating bound methods on the descriptor path.
/// # Safety
/// Handler-body contract, including the three-slot method window.
#[inline(always)]
pub unsafe fn LOAD_METHOD(st: &mut St, o: impl Operands) -> Ctl {
    // Every path calls out after a warm-up counter update: generic variant only (D8).
    generic!(st, o);
    // SAFETY: verified inputs and output window.
    let (object, site) = unsafe { (st.r(o.b()), attr_site(st, o.c())) };
    let receiver = st.base.wrapping_add(o.a() + 2);
    // SAFETY: site is this verified instruction's live method record.
    let value = if unsafe { quicken::due(&raw mut (*site).state) } {
        slow!(
            st,
            o,
            attrs_cached::method_and_specialise(
                st.th,
                running_code(st),
                o.start(),
                site,
                object,
                receiver
            )
        )
    } else {
        // SAFETY: immutable site name.
        let name = unsafe { (*site).name };
        // A plain Python `__getattr__` fallback runs as a frame of this driver; its
        // continuation writes the value to A and `NO_SELF` to A+2.
        // SAFETY: handler-body contract; the instruction has no X word.
        if let Some(ctl) = unsafe { dunder::start_getattr(st, o, object, name, o.a(), true) } {
            return ctl;
        }
        slow!(st, o, load_method(st.th, object, name, receiver))
    };
    // SAFETY: verified destination; the slow path wrote only the receiver on success.
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}
/// The exact Python function in `slot` of `object`'s type (a plain `def __getitem__` and the
/// like), when it takes exactly `arity` positional arguments: the item protocols then run it
/// as a frame of this driver ([`frame::enter_py_above`]) instead of through a nested driver.
///
/// # Safety
/// `st.th` is the running runtime.
#[inline(always)]
pub(super) unsafe fn python_dunder(
    st: &St,
    object: Value,
    slot: Slot,
    arity: usize,
) -> Option<Gc<Function>> {
    // SAFETY: caller contract; the probe reads type slots only.
    let rt = unsafe { Rt::from_thread_ref(st.th) };
    let plan = slots::python_slot(rt, rt.type_of(object), slot)?;
    let function = Gc::<Function>::exact(plan.function)?;
    (usize::from(function.positional_arity()) == arity).then_some(function)
}

/// Subscript lookup with exact-container specialization after success.
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn GET_ITEM(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: handler-body contract; the implementation consumes the verified X word.
    unsafe { super::items_cached::canonical(st, o) }
}
/// Constant-key subscription, with a guarded dictionary slot or an exact-container leaf.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn GET_ITEM_K(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified X site and input operands.
    let (object, key, site) = unsafe {
        let site = st.fetch().bits() as usize;
        (st.r(o.b()), st.k(o.c()), site)
    };
    if let Some(map) = Gc::<Dict>::exact(object)
        && key.is_str()
    {
        // SAFETY: this verified site has one immutable constant key; the guard
        // identifies its live entry in map, not in the dict that populated the cache.
        if let Some(index) = unsafe { constant_slot(st, site, map, key, o.fast()) } {
            // SAFETY: the guard just pinned this live entry; A is the verified destination.
            unsafe { st.w(o.a(), dict::value_at(map, index)) };
            return Ctl::Next;
        }
        // Train a cold string site before the first-probe leaf can bypass it.
        generic!(st, o);
    }
    // SAFETY: `st.th` is the running thread, linked to its runtime; the probes run
    // no Python and mutate nothing.
    let rt = unsafe { Rt::from_thread_ref(st.th) };
    if let Some(value) = constant_key_hit(rt, object, key) {
        // SAFETY: verified destination.
        unsafe { st.w(o.a(), value) };
        return Ctl::Next;
    }
    // Everything below calls out: the fast variant is the leaf hit above (D8).
    generic!(st, o);
    // SAFETY: `st.th` is the running thread, linked to its runtime; the probe runs
    // no Python and mutates nothing.
    let rt = unsafe { Rt::from_thread_ref(st.th) };
    if let Some(value) = constant_dict_hit(rt, object, key) {
        // SAFETY: verified destination.
        unsafe { st.w(o.a(), value) };
        return Ctl::Next;
    }
    // A constant slice of an exact list (`a[:]`, `a[::-1]`): straight to the list's
    // slice copy, without the subscript protocol.
    if let Some(list) = Gc::<List>::exact(object)
        && Gc::<Slice>::downcast(key).is_some()
    {
        let value = slow!(st, o, list_get_item(st.th, list, key));
        // SAFETY: verified destination.
        unsafe { st.w(o.a(), value) };
        return Ctl::Next;
    }
    // SAFETY: `st.th` is the running runtime.
    if let Some(getter) = unsafe { python_dunder(st, object, Slot::GetItem, 2) } {
        // SAFETY: exact arity 2; the X word is fetched.
        return unsafe {
            frame::enter_py_above(st, o, getter, &[object, key], AfterCall::Write(o.a()))
        };
    }
    let value = slow!(st, o, get_item(st.th, object, key));
    // SAFETY: verified destination.
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}
/// Subscript assignment with exact-container specialization after success.
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn SET_ITEM(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: handler-body contract; the implementation consumes the verified X word.
    unsafe { super::items_cached::set_canonical(st, o) }
}
/// Subscript assignment with a constant key: `a[0] = v` on an exact list stores inline (a
/// leaf, as `SET_ITEM_LIST_INT`); a constant slice of an exact list goes straight to the
/// list's slice assignment.
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn SET_ITEM_K(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified X site and all input operands; fetching X only moves `st.pc`.
    let (object, key, value, site) = unsafe {
        let site = st.fetch().bits() as usize;
        (st.r(o.b()), st.k(o.c()), st.r(o.a()), site)
    };
    if let Some(map) = Gc::<Dict>::exact(object)
        && key.is_str()
    {
        // SAFETY: the verified constant-key site pins a live entry on a hit. No mutation
        // or safepoint intervenes; indexed_store handles the GC and lazy-import barriers.
        if unsafe {
            constant_slot(st, site, map, key, o.fast()).is_some_and(|index| {
                indexed_store(Rt::from_thread_ref(st.th), map, index, value, o.fast())
            })
        } {
            return Ctl::Next;
        }
        generic!(st, o);
    }
    if let Some(list) = Gc::<List>::exact(object) {
        if let Some(index) = list::index_for(list, key) {
            // An owner the barrier must remember stores in the generic variant (D8).
            let watched = watched_store(list.header_ptr(), value);
            if watched {
                generic!(st, o);
            }
            // SAFETY: `index` is in range and nothing ran since it was computed; the driver
            // exclusively owns the thread's runtime, and an unwatched store needs no barrier
            // (tested just above).
            unsafe {
                if watched {
                    list::set_item_unchecked(Rt::from_thread_ref(st.th), list, index, value);
                } else {
                    list::set_item_unwatched(list, index, value);
                }
            }
            return Ctl::Next;
        }
        if Gc::<Slice>::downcast(key).is_some() {
            let _ = slow!(st, o, list_set_item(st.th, list, key, value));
            return Ctl::Next;
        }
    }
    // SAFETY: the driver owns the runtime; a hit writes only an in-bounds raw byte.
    if objects::bytes::set_smallint(unsafe { Rt::from_thread_ref(st.th) }, object, key, value) {
        return Ctl::Next;
    }
    // SAFETY: `st.th` is the running runtime.
    if let Some(setter) = unsafe { python_dunder(st, object, Slot::SetItem, 3) } {
        // SAFETY: exact arity 3; the X word is fetched; the result is discarded.
        return unsafe {
            frame::enter_py_above(st, o, setter, &[object, key, value], AfterCall::Discard)
        };
    }
    let _ = slow!(st, o, set_item(st.th, object, key, value));
    Ctl::Next
}
/// Deletes a subscript, reading object from A and key from B.
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn DEL_ITEM(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified X site and inputs.
    let (object, key) = unsafe {
        let _ = st.fetch();
        (st.r(o.a()), st.r(o.b()))
    };
    if let Some(map) = Gc::<Dict>::exact(object)
        // SAFETY: `st.th` is the running runtime; `remove_fast` neither allocates nor runs Python.
        && dict::remove_fast(unsafe { Rt::from_thread(st.th) }, map, key) == Some(true)
    {
        return Ctl::Next;
    }
    let _ = slow!(st, o, del_item(st.th, object, key));
    Ctl::Next
}
/// Obtains an iterator, applying yield-from's coroutine restriction.
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn GET_ITER(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified X iterator site and input register.
    let (value, site) = unsafe {
        let site = st.fetch().bits() as usize;
        (st.r(o.d()), site)
    };
    // A native iterator with a `Type::iternext` body (`enumerate`, `zip`, `map`, …) is its own
    // iterator (`container::iter` returns it unchanged): no call, so the fast variant does it.
    // SAFETY: `st.th` is the running runtime; reading a type's field allocates nothing.
    if unsafe { Rt::from_thread_ref(st.th) }
        .type_of(value)
        .iternext
        .get()
        .is_some()
        && !unsafe { running_code(st) }.has_flags(CodeFlags::JS)
    {
        // SAFETY: verified destination.
        unsafe { st.w(o.a(), value) };
        return Ctl::Next;
    }
    generic!(st, o);
    // A plain Python `__iter__` runs as a frame of this driver. Only a class defined in
    // Python (a heap type) can have one, so builtin iterables skip the slot probe.
    // SAFETY: `st.th` is the running runtime; the borrow ends before the probe.
    let python_class = unsafe { Rt::from_thread_ref(st.th) }
        .type_of(value)
        .has_flags(TypeFlags::HEAP_TYPE);
    // SAFETY: handler-body contract; the X word is fetched.
    if python_class
        && !unsafe { running_code(st) }.has_flags(CodeFlags::JS)
        && let Some(ctl) = unsafe { dunder::start_iter(st, o, value, o.a()) }
    {
        return ctl;
    }
    let value = slow!(st, o, get_iter(st.th, value, site));
    // SAFETY: verified destination.
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}
/// Advances an iterator and takes the polling loop back edge only on an item.
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn ITER_NEXT(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: handler-body contract; generic exhaustion and the back edge are preserved.
    unsafe { super::iter_cached::canonical(st, o) }
}
/// Imports through the frame's `__import__` (user replacements preserved), or binds a PEP 810
/// lazy-import placeholder; C is `level << 2 | mode`.
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn IMPORT_NAME(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified X name and fromlist register.
    let (name, fromlist) = unsafe {
        let index = st.fetch().bits();
        (running_code(st).name_at(NameIdx::new(index)), st.r(o.b()))
    };
    let value = slow!(st, o, import_name(st.th, name, fromlist, o.c()));
    // SAFETY: verified destination.
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}
/// Loads one from-import binding from the module staged at A+1.
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn IMPORT_FROM(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified import window and name index.
    let (module, name) = unsafe { (st.r(o.a() + 1), local_name(st, o)) };
    let value = slow!(st, o, import_from(st.th, module, name));
    // SAFETY: verified destination.
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}
/// Imports all exported names into the current module's locals mapping.
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn IMPORT_STAR(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified source and module locals slot.
    let (module, locals) = unsafe { (st.r(o.a()), frame_locals(st.base)) };
    let _ = slow!(st, o, import_star(st.th, module, locals));
    Ctl::Next
}

macro_rules! rt_path {
    ($name:ident($($arg:ident: $ty:ty),*) $rt:ident => $body:expr) => {
        #[doc = concat!("Published slow path for `", stringify!($name), "`.")]
        /// # Safety
        /// The running thread has its frame and faulting PC published.
        #[cold]
        #[inline(never)]
        pub unsafe extern "C" fn $name(th: *mut Thread, $($arg: $ty),*) -> u64 {
            // SAFETY: the handler published the active interpreter state.
            let $rt = unsafe { Rt::from_thread(th) };
            $body
        }
    };
}
rt_path!(load_attr(object: Value, name: Value) rt => to_abi(attribute::getattr(rt, object, name)));
rt_path!(store_attr(object: Value, name: Value, value: Value) rt => unit_to_abi(attribute::setattr(rt, object, name, value)));
rt_path!(delete_attr(object: Value, name: Value) rt => unit_to_abi(attribute::delattr(rt, object, name)));
rt_path!(get_item(object: Value, key: Value) rt => to_abi(container::getitem(rt, object, key)));
// SAFETY (both): the published frame roots the operands; the slow path holds nothing else.
rt_path!(set_item(object: Value, key: Value, value: Value) rt => unit_to_abi(unsafe { container::setitem_from_frame(rt, object, key, value) }));
rt_path!(del_item(object: Value, key: Value) rt => unit_to_abi(unsafe { container::delitem_from_frame(rt, object, key) }));
rt_path!(list_get_item(list: Gc<List>, key: Value) rt => to_abi(list::getitem(rt, list, key)));
rt_path!(list_set_item(list: Gc<List>, key: Value, value: Value) rt => unit_to_abi(list::setitem(rt, list, key, value)));
rt_path!(no_locals() rt => to_abi(Err(rt.raise(Exc::SystemError, "no locals found"))));
rt_path!(load_global(name: Value) rt => {
    // SAFETY: the published base has a live function header.
    let function = unsafe { function_at(rt.th.base) };
    to_abi(global_lookup(rt, function, name))
});
rt_path!(store_global(name: Value, value: Value) rt => {
    // SAFETY: the published base has a live function header.
    let globals = unsafe { function_at(rt.th.base) }.globals();
    let Some(globals) = Gc::<Dict>::downcast(globals) else {
        if crate::js_runtime::proxy::is_proxy(rt, globals) {
            return unit_to_abi(crate::js_runtime::proxy::set(rt, globals, name, value, globals).map(|_| ()));
        }
        return unit_to_abi(Err(read_only_globals(rt, "assignment")));
    };
    unit_to_abi(dict::setitem(rt, globals, name, value))
});
rt_path!(delete_global(name: Value) rt => {
    // SAFETY: the published base has a live function header.
    let globals = unsafe { function_at(rt.th.base) }.globals();
    let Some(globals) = Gc::<Dict>::downcast(globals) else {
        return unit_to_abi(Err(read_only_globals(rt, "deletion")));
    };
    let result = dict::delitem(rt, globals, name);
    unit_to_abi(match result { Err(_) if rt.catch(Exc::KeyError) => Err(missing_name(rt, name)), other => other })
});
/// CPython's error for a `global` store or delete through frozendict globals (ADR 0045).
fn read_only_globals(rt: &mut Rt, what: &str) -> objects::Raised {
    rt.raise(
        Exc::TypeError,
        format_args!("frozendict object does not support item {what}"),
    )
}
fn locals_mapping(rt: &mut Rt, operation: &str, name: Value) -> PyResult<Value> {
    // SAFETY: module/class code reserves a locals mapping slot.
    let locals = unsafe { frame_locals(rt.th.base) };
    if locals.is_none() {
        return Err(rt.raise(
            Exc::SystemError,
            format_args!(
                "no locals found when {operation} '{}'",
                *Gc::<Str>::downcast(name).expect("name")
            ),
        ));
    }
    Ok(locals)
}
rt_path!(load_name(name: Value) rt => {
    let result = (|| {
        let locals = locals_mapping(rt, "loading", name)?;
        if let Some(value) = mapping_lookup(rt, locals, name)? { return resolved(rt, value, name, locals); }
        // SAFETY: live frame header. LOAD_NAME bypasses overrides on the globals dict.
        name_fallback(rt, unsafe { function_at(rt.th.base) }, name)
    })();
    if result.is_ok() {
        record_load(rt, name);
    }
    to_abi(result)
});
rt_path!(store_name(name: Value, value: Value) rt => {
    let result = locals_mapping(rt, "storing", name).and_then(|locals| container::setitem(rt, locals, name, value));
    if result.is_ok()
        // SAFETY: namespace code reserves the locals slot.
        && let Some(locals) = Gc::<Dict>::exact(unsafe { frame_locals(rt.th.base) })
    {
        record_name(rt, locals, name);
    }
    unit_to_abi(result)
});
/// Records the dicts [`load_name_fast`] probes for `name` after the slow path loaded it.
fn record_load(rt: &mut Rt, name: Value) {
    // SAFETY: namespace code reserves the locals slot; the frame header is live.
    let (locals, function) = unsafe { (frame_locals(rt.th.base), function_at(rt.th.base)) };
    let Some(locals) = Gc::<Dict>::exact(locals) else {
        return;
    };
    record_name(rt, locals, name);
    if let Some(globals) = Gc::<Dict>::downcast(function.globals())
        && globals != locals
    {
        record_name(rt, globals, name);
    }
    if let Some(builtins) = Gc::<Dict>::exact(function.builtins()) {
        record_name(rt, builtins, name);
    }
}
rt_path!(delete_name(name: Value) rt => {
    let locals = match locals_mapping(rt, "deleting", name) {
        Ok(locals) => locals,
        Err(error) => return unit_to_abi(Err(error)),
    };
    // CPython's `DELETE_NAME` reports any failure of the mapping's delete as `NameError`
    // (a frozendict's `TypeError` included).
    let result = container::delitem(rt, locals, name);
    unit_to_abi(match result {
        Err(_) => {
            rt.clear_exception();
            Err(missing_name(rt, name))
        }
        ok => ok,
    })
});
rt_path!(dict_or_globals(mapping: Value, name: Value) rt => {
    let result = (|| {
        if let Some(value) = mapping_lookup(rt, mapping, name)? { return resolved(rt, value, name, mapping); }
        // SAFETY: live frame header.
        global_lookup(rt, unsafe { function_at(rt.th.base) }, name)
    })(); to_abi(result)
});
rt_path!(dict_or_deref(mapping: Value, name: Value, cell_index: usize) rt => {
    let result = (|| {
        if let Some(value) = mapping_lookup(rt, mapping, name)? { return resolved(rt, value, name, mapping); }
        // SAFETY: published frame has an exact function and verified cell descriptor.
        let function = unsafe { function_at(rt.th.base) };
        let desc = function.code().cells()[cell_index];
        let cell = match desc.source {
            // SAFETY: descriptor's slot is inside the frame.
            CellSource::Slot(slot) | CellSource::LazySlot(slot) => unsafe { *rt.th.base.add(slot as usize) },
            CellSource::Closure(index) => tuple::item(Gc::<Tuple>::downcast(function.closure()).expect("closure"), index as usize),
            // A captured value is the binding's value itself.
            CellSource::Value(index) => return Ok(tuple::item(Gc::<Tuple>::downcast(function.closure()).expect("closure"), index as usize)),
        };
        let value = Gc::<ClosureCell>::downcast(cell).map_or(cell, |boxed| boxed.get());
        if value.is_unbound() { return Err(rt.raise(Exc::NameError, format_args!("cannot access free variable '{}' where it is not associated with a value in enclosing scope", *Gc::<Str>::downcast(name).expect("name")))); }
        Ok(value)
    })(); to_abi(result)
});
rt_path!(load_method(object: Value, name: Value, receiver: *mut Value) rt => {
    let result = attrs::method_lookup(rt, object, name).map(|(function, self_value)| {
        // SAFETY: verified F6 output slot, committed only after successful lookup.
        unsafe { receiver.write(self_value) };
        function
    });
    to_abi(result)
});

macro_rules! vm_path {
    ($name:ident($($arg:ident: $ty:ty),*) $vm:ident => $body:expr) => {
        #[doc = concat!("Published interpreter slow path for `", stringify!($name), "`.")]
        /// # Safety
        /// The current interpreter frame and PC are published.
        #[cold]
        #[inline(never)]
        pub unsafe extern "C" fn $name(th: *mut Thread, $($arg: $ty),*) -> u64 {
            // SAFETY: handler published this interpreter's active state.
            let $vm = unsafe { VmThread::from_thread(th) };
            $body
        }
    };
}
vm_path!(get_iter(value: Value, site: usize) vm => {
    // SAFETY: published live frame.
    let function = unsafe { function_at(vm.rt.th.base) };
    let code = function.code();
    let result = if code.iter_sites()[site].site == IterSite::YieldFrom && vm.rt.is_exact(value, BuiltinType::Coroutine) {
        if code.flags() & code::CO_ITERABLE_COROUTINE != 0 { Ok(value) } else { Err(vm.rt.raise(Exc::TypeError, "cannot 'yield from' a coroutine object in a non-coroutine generator")) }
    } else if code.has_flags(CodeFlags::JS) {
        crate::js_runtime::iterators::get_iter(&mut vm.rt, value)
    } else {
        container::iter(&mut vm.rt, value)
    };
    to_abi(result)
});
vm_path!(import_name(name: Value, fromlist: Value, flags: usize) vm => to_abi(import::import_name_flags(vm, name, fromlist, flags)));
vm_path!(import_from(module: Value, name: Value) vm => to_abi(import::import_from(vm, module, name)));
vm_path!(import_star(module: Value, locals: Value) vm => unit_to_abi(import::import_star(vm, module, locals)));
