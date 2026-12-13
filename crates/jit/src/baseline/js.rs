//! Leaves shared by the two JS baseline backends. A miss has not executed any user code or
//! changed any output slot, so the interpreter can run the original instruction.

use core::cell::Cell;
use abi::{Thread, Value};
use objects::dict::{self, Dict};
use objects::{Gc, Rt};

use super::MISS;
use vm::code::{AttrCache, ItemCache};
use vm::jit_api::{js_cache, js_fast_binop, js_fast_unary};

/// Private to one installed baseline record. The interpreter owns and may retrain its
/// JS PIC independently. The addresses remain stable through every recompile. Nothing
/// here roots a receiver: only a still-current globally unique keys version admits `ptr`.
#[repr(C)]
#[derive(Debug)]
pub(super) struct Site {
    pub(super) interpreter: *const AttrCache,
    pub(super) shape: Cell<u32>,
    pub(super) index: Cell<u32>,
    pub(super) version: Cell<u32>,
    /// Physical entry index paired with `version`, not with the projected shape.
    pub(super) entry: Cell<u32>,
    pub(super) ptr: Cell<*const Value>,
    /// The shared layout (`dict::shared_layout_owner`, by address) on which the site's name
    /// was last resolved, 0 before that. The runtime keeps every such layout, so the
    /// address names it for good.
    pub(super) layout: Cell<usize>,
    /// The name's entry on `layout`.
    pub(super) layout_index: Cell<u32>,
    /// Whether the name is an accessor on `layout` (1) or data (0).
    pub(super) layout_accessor: Cell<u32>,
}

impl Site {
    pub(super) const fn new(site: &AttrCache) -> Self {
        Self {
            interpreter: site,
            shape: Cell::new(0),
            index: Cell::new(0),
            version: Cell::new(0),
            entry: Cell::new(0),
            ptr: Cell::new(core::ptr::null()),
            layout: Cell::new(0),
            layout_index: Cell::new(0),
            layout_accessor: Cell::new(0),
        }
    }

    fn cache(&self) -> &AttrCache {
        // SAFETY: the enclosing record owns a root for the code containing this site.
        unsafe { &*self.interpreter }
    }
}

/// The shared native leaf to call. The order indexes the runtime area's stub addresses.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Slot { GetProp, SetProp, GetElem, SetElem, LoadMethod }

impl Slot {
    pub(super) const ALL: [Self; 5] = [Self::GetProp, Self::SetProp, Self::GetElem, Self::SetElem, Self::LoadMethod];

    pub(super) const fn of(op: abi::Op) -> Option<Self> {
        Some(match op {
            abi::Op::JS_GET_PROP => Self::GetProp,
            abi::Op::JS_SET_PROP => Self::SetProp,
            abi::Op::JS_GET_ELEM => Self::GetElem,
            abi::Op::JS_SET_ELEM => Self::SetElem,
            abi::Op::JS_LOAD_METHOD => Self::LoadMethod,
            _ => return None,
        })
    }

    pub(super) const fn helper(self) -> *const () {
        match self {
            #[cfg(target_arch = "aarch64")]
            Self::GetProp => get_prop_above as *const (),
            #[cfg(not(target_arch = "aarch64"))]
            Self::GetProp => get_prop as *const (),
            Self::SetProp => set_prop as *const (),
            Self::GetElem => get_elem as *const (),
            Self::SetElem => set_elem as *const (),
            Self::LoadMethod => load_method as *const (),
        }
    }
}

/// [`push_call`] of `JavaScript` code whose only binding beyond its positional parameters is
/// the `JS_ARGC` count slot after them: binds as `vm::call::bind` does (a missing `this`
/// inserted as `undefined`, extras dropped, missing parameters `undefined`) and stores the
/// count of explicit arguments; null on a miss, with nothing changed.
///
/// # Safety
/// As [`push_call`]'s; `function` is the exact callee in the window and `base` the window
/// start `push_call` chose.
#[allow(clippy::too_many_arguments, reason = "push_call's state, handed over")]
unsafe fn push_argc_call<const METHOD: bool>(
    th: *mut Thread,
    caller: *mut Value,
    resume: *const abi::Ins,
    ins: abi::Ins,
    function: Gc<vm::function::Function>,
    callee: Value,
    window: *mut Value,
    mut base: *mut Value,
    receiver: bool,
) -> *mut Value {
    use abi::{CallerBase, FrameInfo, FrameKind, FrameRet};
    use compiler::CodeFlags;
    // A fast arity implies prepared code; without one, the entry must be checked: an
    // unprepared function is entered through the runtime.
    if function.entry().is_null() || function.version() == 0 {
        return core::ptr::null_mut();
    }
    let code = function.code();
    let params = code.argcount();
    let this_slot = usize::from(code.has_flags(CodeFlags::JS_THIS) || code.has_flags(CodeFlags::METHOD));
    let insert_this = !receiver && code.has_flags(CodeFlags::JS_THIS);
    let mut total = ins.c() + usize::from(receiver);
    if insert_this {
        if params == 0 {
            return core::ptr::null_mut();
        }
        base = window;
        total += 1;
    }
    // SAFETY: live driver thread; no state change before both guards.
    let th = unsafe { &mut *th };
    if base.wrapping_add(params + 1).addr() > th.stack_end.addr() || !vm::frame::push_depth(th) {
        return core::ptr::null_mut();
    }
    // SAFETY: room for the parameters and the count checked; the layout is push_call's.
    unsafe {
        if insert_this {
            if !METHOD {
                core::ptr::copy(base, base.add(1), ins.c().min(params - 1));
            }
            base.write(Value::UNDEFINED);
        }
        for index in total..params {
            base.add(index).write(Value::UNDEFINED);
        }
        base.add(params).write(vm::call::argc_value(total.saturating_sub(this_slot)));
        base.offset(abi::CALLER_BASE_SLOT).write(CallerBase::new_unchecked(caller).to_value());
        base.offset(abi::RET_SLOT).write(FrameRet::new_unchecked(resume, FrameKind::Py).to_value());
        base.offset(abi::FUNC_SLOT).write(callee);
        base.offset(abi::INFO_SLOT).write(FrameInfo::new_unchecked(ins.a() as u16, 0, (params + 1) as u16).to_value());
    }
    base
}

/// Pushes a prepared exact function's ordinary positional call frame, without publishing
/// the thread or calling guest code. Null means the original instruction must run, with
/// the window and depth still untouched. Only JS callers use this entry.
pub(super) unsafe extern "C" fn push_call<const METHOD: bool>(
    th: *mut Thread,
    caller: *mut Value,
    resume: *const abi::Ins,
    ins: abi::Ins,
) -> *mut Value {
    use abi::{CallerBase, FrameInfo, FrameKind, FrameRet};
    use compiler::CodeFlags;
    use vm::function::{Function, NO_FAST_ARITY};
    let miss = core::ptr::null_mut();
    // SAFETY: the call template checked the verifier's narrow positional window.
    let window = unsafe { caller.add(ins.b()) };
    let callee = unsafe { window.sub(2).read() };
    let Some(function) = Gc::<Function>::exact(callee) else { return miss };
    let receiver = METHOD && !unsafe { window.read() }.is_no_self();
    let mut total = ins.c() + usize::from(receiver);
    let mut arity = if receiver { function.receiver_arity() } else { function.fast_arity() };
    let mut base = window.wrapping_add(usize::from(METHOD && !receiver));
    if arity == NO_FAST_ARITY && vm::call::binds_argc_only(&function.code()) {
        // SAFETY: the caller's contract, as for the positional push below.
        return unsafe { push_argc_call::<METHOD>(th, caller, resume, ins, function, callee, window, base, receiver) };
    }
    let mut insert_this = false;
    if usize::from(arity) != total {
        if !function.code().has_flags(CodeFlags::JS) {
            return miss;
        }
        if arity == NO_FAST_ARITY {
            // FAST_ARITY deliberately rejects a plain call of JS_THIS code. Only the
            // prepared, simple receiver arity accepts an inserted `undefined`. It also
            // excludes arguments objects, rest parameters, resumables and full binders.
            arity = function.receiver_arity();
            if receiver || arity == NO_FAST_ARITY || arity == 0
                || !function.code().has_flags(CodeFlags::JS_THIS) {
                return miss;
            }
            insert_this = true;
            base = window;
            total += 1;
        }
    }
    let arity = usize::from(arity);
    // SAFETY: live driver thread; no state change before both guards.
    let th = unsafe { &mut *th };
    if base.wrapping_add(arity).addr() > th.stack_end.addr() || !vm::frame::push_depth(th) {
        return miss;
    }
    // SAFETY: room for all `arity` parameters checked. A no-self method window already
    // has a free slot for `this`; in a plain window the existing arguments overlap the
    // destination. Drop extras and fill missing params exactly as bind_js_params.
    unsafe {
        if insert_this {
            if !METHOD {
                core::ptr::copy(base, base.add(1), ins.c().min(arity - 1));
            }
            base.write(Value::UNDEFINED);
        }
        for index in total..arity {
            base.add(index).write(Value::UNDEFINED);
        }
        base.offset(abi::CALLER_BASE_SLOT).write(CallerBase::new_unchecked(caller).to_value());
        base.offset(abi::RET_SLOT).write(FrameRet::new_unchecked(resume, FrameKind::Py).to_value());
        base.offset(abi::FUNC_SLOT).write(callee);
        base.offset(abi::INFO_SLOT).write(FrameInfo::new_unchecked(ins.a() as u16, 0, arity as u16).to_value());
    }
    base
}

/// Returns the value of a live guarded attribute, or [`MISS`].
#[cfg(not(target_arch = "aarch64"))]
pub(super) unsafe extern "C" fn get_prop(
    th: *mut Thread,
    slot: *const Site,
    object: Value,
) -> u64 {
    // SAFETY: live, exclusive VM and verified attribute site. No guest callbacks here.
    let (rt, slot) = unsafe { (Rt::from_thread(th), &*slot) };
    if let Some((accessor, word)) = shared_word(rt, slot, object) {
        // An accessor's getter is the interpreter's to run.
        return if accessor { MISS } else { word.to_bits() };
    }
    cached_read(rt, slot, object)
}

/// What [`get_prop_above`] answers, in the two result registers: the attribute's value, or
/// [`MISS`] with `getter` 1 when the site is to call the getter prepared in its window. The
/// site tests for exactly 1: a return that did not come through the leaf leaves another
/// word in the second register.
#[cfg(target_arch = "aarch64")]
#[repr(C)]
pub(super) struct Read {
    value: u64,
    getter: u64,
}

/// As `get_prop` of the other backend, for a site that passes the first window above its
/// frame at `base` by its code's frame size (null when out of a call word's reach). When
/// the attribute is an own accessor of an object sharing its layout's descriptors whose
/// getter (the value word, or the first of a `(getter, setter)` pair) is a JS function a
/// frame can run (`js_runtime::frame_getter`), writes the function and `this` (`NO_SELF`
/// for a getter that takes none) as a method call's window there for the site to call. A
/// plain [`MISS`] leaves everything the frame can see unchanged.
#[cfg(target_arch = "aarch64")]
pub(super) unsafe extern "C" fn get_prop_above(
    th: *mut Thread,
    slot: *const Site,
    object: Value,
    window: *mut Value,
    base: *mut Value,
) -> Read {
    const DECLINED: Read = Read { value: MISS, getter: 0 };
    // SAFETY: verified attribute site.
    let site = unsafe { &*slot };
    let Some((accessor, word)) = resolved_word(site, object) else {
        // SAFETY: as the caller's.
        return Read { value: unsafe { unresolved_read(th, slot, object) }, getter: 0 };
    };
    if !accessor {
        return Read { value: word.to_bits(), getter: 0 };
    }
    let getter = match Gc::<objects::tuple::Tuple>::exact(word) {
        Some(pair) if objects::tuple::len(pair) == 2 => objects::tuple::item(pair, 0),
        _ => word,
    };
    let Some(function) = vm::js_runtime::frame_getter(getter) else { return DECLINED };
    // SAFETY: `base` is the running frame, whose header holds its argument count; the
    // stack's end bounds the words written here and the frame header the call stub writes
    // below them (a `NO_SELF` window's frame starts one slot higher).
    unsafe {
        // The window is above the frame's registers; arguments past them would reach it.
        let passed = abi::FrameInfo::from_value(base.offset(abi::INFO_SLOT).read()).nargs();
        if window.is_null()
            || base.wrapping_add(passed + abi::FRAME_HEADER_SLOTS).addr() > window.addr()
            || window.wrapping_add(2).addr() > (*th).stack_end.addr()
        {
            return DECLINED;
        }
        window.sub(2).write(getter);
        window.write(if function.code().argcount() == 0 { Value::NO_SELF } else { object });
    }
    Read { value: MISS, getter: 1 }
}

/// [`get_prop_above`] for a receiver the site has no layout for: any other object, or a
/// shared layout met for the first time, whose data entry is read here (an accessor's
/// getter runs in the interpreter this once).
#[cfg(target_arch = "aarch64")]
#[inline(never)]
unsafe fn unresolved_read(th: *mut Thread, slot: *const Site, object: Value) -> u64 {
    // SAFETY: live, exclusive VM and verified attribute site. No guest callbacks here.
    let (rt, slot) = unsafe { (Rt::from_thread(th), &*slot) };
    match shared_word(rt, slot, object) {
        Some((false, word)) => word.to_bits(),
        Some((true, _)) => MISS,
        None => cached_read(rt, slot, object),
    }
}

/// The value of a live guarded attribute by the interpreter's caches and the site's own
/// slot, or [`MISS`].
fn cached_read(rt: &mut Rt, slot: &Site, object: Value) -> u64 {
    let site = slot.cache();
    let specialised = site.state.counter == vm::quicken::SPECIALISED;
    let mirrored = site.type_version != 0 || site.aux_version != 0;
    if specialised && mirrored {
        if let Some(value) = js_cache::get_prop_hit(rt, site, object) {
            return value.to_bits();
        }
        if slot.shape.get() == 0 && slot.version.get() == 0
            && let Some(map) = Gc::<Dict>::exact(object)
            && let Some(value) = train_slot(rt, slot, map)
        {
            return value.to_bits();
        }
    }
    // Sites without a mirrored way include ordinary absent-field sites. Do not scan
    // their receiver-specific PIC ways or probe the receiver once to train a slot that
    // does not exist and then once again to resolve the name.
    if (specialised || site.state.counter == vm::quicken::DISABLED)
        && let Some(value) = vm::js_runtime::named_property(rt, object, site.name)
    {
        return value.to_bits();
    }
    if specialised && !mirrored {
        js_cache::get_prop_hit(rt, site, object).map_or(MISS, Value::to_bits)
    } else {
        MISS
    }
}

/// The value word `object` holds for the site's name and whether the name is an accessor
/// there, when `object` shares its layout's descriptors (an accessor literal, an object
/// given accessors by `Object.defineProperty`): the layout fixes the entry, which the site
/// remembers, and no such word is a lazy import. `None` for any other object, a name the
/// layout lacks, or an accessor without a getter function when first met.
fn shared_word(rt: &Rt, slot: &Site, object: Value) -> Option<(bool, Value)> {
    if let Some(resolved) = resolved_word(slot, object) {
        return Some(resolved);
    }
    let owner = dict::shared_layout_owner(Gc::<Dict>::exact(object)?)?;
    let shared = vm::js_runtime::shared_slot(rt, object, slot.cache().name)?;
    // The entry first: compiled code reads the site once the layout matches.
    slot.layout_index.set(shared.index);
    slot.layout_accessor.set(u32::from(shared.word != vm::js_runtime::SharedWord::Data));
    slot.layout.set(owner.addr());
    resolved_word(slot, object)
}

/// [`shared_word`] when the site remembers `object`'s layout.
#[inline(always)]
fn resolved_word(slot: &Site, object: Value) -> Option<(bool, Value)> {
    let map = Gc::<Dict>::exact(object)?;
    let owner = dict::shared_layout_owner(map)?;
    if slot.layout.get() != owner.addr() {
        return None;
    }
    // SAFETY: `owner` names the layout the entry was resolved on.
    Some((slot.layout_accessor.get() != 0, unsafe { dict::shared_layout_value(map, slot.layout_index.get()) }))
}

/// Train the native shortcut for a live own data slot.
fn train_slot(rt: &mut Rt, slot: &Site, map: Gc<Dict>) -> Option<Value> {
    let site = slot.cache();
    let index = u32::try_from(dict::find_fast(rt, map, site.name)??).ok()?;
    // SAFETY: this is the physical entry returned by a just-completed non-calling probe.
    let key = unsafe { dict::key_at(map, index) };
    let shape = map.shape.strings();
    if !key.is_str() || (shape == 0 && vm::js_runtime::is_accessor(rt, map, site.name)) {
        return None;
    }
    let value = unsafe { dict::value_at(map, index) };
    if objects::runtime::is_lazy_import(value) {
        return None;
    }
    if shape != 0 {
        slot.shape.set(u32::from(shape));
        slot.index.set(index);
    } else if let version @ 1.. = dict::keys_version(rt, map) {
        slot.version.set(version);
        slot.entry.set(index);
        // SAFETY: a just-probed live slot in this version's storage.
        slot.ptr.set(unsafe { dict::value_slot(map, index) });
    }
    Some(value)
}

/// Overwrites a live guarded attribute, or declines without a store.
pub(super) unsafe extern "C" fn set_prop(
    th: *mut Thread,
    slot: *const Site,
    object: Value,
    value: Value,
) -> u64 {
    // SAFETY: As in get_prop. The guarded store includes the write barrier.
    let (rt, slot) = unsafe { (Rt::from_thread(th), &*slot) };
    let site = slot.cache();
    if !js_cache::set_prop_hit(rt, site, object, value) {
        return MISS;
    }
    if let Some(map) = Gc::<Dict>::exact(object)
        && (map.shape.strings() != 0 || dict::metadata(map).is_none())
    {
        train_slot(rt, slot, map);
    }
    Value::NONE.to_bits()
}

/// Loads a guarded callable and writes its receiver to the method window.
pub(super) unsafe extern "C" fn load_method(
    th: *mut Thread,
    slot: *const Site,
    object: Value,
    receiver: *mut Value,
) -> u64 {
    // SAFETY: As in get_prop. The caller passes the verified R[A+2] for the receiver.
    let (rt, slot) = unsafe { (Rt::from_thread(th), &*slot) };
    let site = slot.cache();
    let result = match site.state.counter {
        vm::quicken::DISABLED => js_cache::load_named_method(rt, object, site.name),
        vm::quicken::SPECIALISED => js_cache::load_method_tiered(rt, site, object)
            .or_else(|| js_cache::load_named_method(rt, object, site.name)),
        _ => None,
    };
    let Some((callable, self_value)) = result else { return MISS };
    if site.state.counter == vm::quicken::SPECIALISED
        && slot.shape.get() == 0 && slot.version.get() == 0
        && callable.is_func() && let Some(map) = Gc::<Dict>::exact(object)
    {
        // Only install an actual own slot, never the result of a prototype lookup.
        train_slot(rt, slot, map);
    }
    // SAFETY: No allocation or callbacks have run; write only on success, before R[A].
    unsafe { receiver.write(self_value) };
    callable.to_bits()
}

/// Returns the current value of a guarded index, or [`MISS`].
pub(super) unsafe extern "C" fn get_elem(
    th: *mut Thread,
    site: *const ItemCache,
    object: Value,
    key: Value,
) -> u64 {
    // SAFETY: the site is owned by the running code and neither probe can re-enter.
    let (rt, site) = unsafe { (Rt::from_thread_ref(th), &*site) };
    if let Some(value) = js_cache::get_elem_hit(rt, site, object, key) {
        return value.to_bits();
    }
    if !key.is_str() || !matches!(site.state.counter, vm::quicken::SPECIALISED | vm::quicken::DISABLED) {
        return MISS;
    }
    let Some(map) = vm::js_runtime::exact_js_dict(rt, object) else { return MISS };
    if vm::js_runtime::is_accessor(rt, map, key) {
        return MISS;
    }
    match dict::probe_first(rt, map, key).or_else(|| dict::lookup_fast(rt, map, key)) {
        Some(Some(value)) if !objects::runtime::is_lazy_import(value) => value.to_bits(),
        Some(None) if dict::metadata(map).is_none() => {
            if !object.is_dict() {
                return if vm::js_runtime::proto_dict_proto(rt, object).is_none() {
                    Value::UNDEFINED.to_bits()
                } else { MISS };
            }
            // Neither a missing receiver key nor an empty first bucket proves absence
            // from the prototype. Also exclude virtual globals not yet materialized.
            let vm = unsafe { vm::VmThread::from_thread_ref(th) };
            if vm::js_runtime::is_builtins_dict(vm, object) {
                return MISS;
            }
            let Some(proto) = Gc::<Dict>::exact(vm::js_runtime::object_proto(vm)) else { return MISS };
            if dict::metadata(proto).is_some()
                && !matches!(vm::js_runtime::descriptor_table(rt, proto, None), Some((_, None))) {
                return MISS;
            }
            match dict::probe_first(rt, proto, key).or_else(|| dict::lookup_fast(rt, proto, key)) {
                Some(None) => Value::UNDEFINED.to_bits(),
                _ => MISS,
            }
        }
        _ => MISS,
    }
}

/// Overwrites a guarded index with the required GC barrier, or declines without a store.
pub(super) unsafe extern "C" fn set_elem(
    th: *mut Thread,
    site: *const ItemCache,
    object: Value,
    key: Value,
    value: Value,
) -> u64 {
    // SAFETY: As in set_prop.
    let (rt, site) = unsafe { (Rt::from_thread_ref(th), &*site) };
    if js_cache::set_elem_hit(rt, site, object, key, value) {
        Value::NONE.to_bits()
    } else {
        MISS
    }
}

/// `key in object` on an exact dict the template's probes did not settle
/// ([`js_cache::has_property_hit`]): a boolean, or [`MISS`] for the generic step. Publishes
/// `Object.prototype` and the global object for the template ([`super::Shared::js_in_words`]).
pub(super) unsafe extern "C" fn has_in(
    th: *mut Thread,
    key: Value,
    object: Value,
    shared: *const super::Shared,
) -> u64 {
    // SAFETY: the running thread's VM and the tier's shared block; the probes only read
    // the runtime and call nothing.
    let (vm, words) = unsafe { (vm::VmThread::from_thread_ref(th), &(*shared).js_in_words) };
    if words[0].get() == 0 && let Some(proto) = Gc::<Dict>::exact(vm::js_runtime::object_proto(vm)) {
        words[1].set(vm.state(&vm::js_runtime::JS_BUILTINS_KEY).to_bits());
        words[0].set(proto.as_ptr().addr() as u64);
    }
    js_cache::has_property_hit(&vm.rt, key, object).map_or(MISS, |found| Value::from_bool(found).to_bits())
}

/// A warm typeof spelling is rooted in the runtime's static intern table. Before the
/// first use of a spelling the original instruction interns it at a published safepoint.
pub(super) unsafe extern "C" fn typeof_value(value: Value, th: *mut Thread, shared: *const super::Shared) -> u64 {
    // SAFETY: the shared tier data and thread are live; neither read can allocate.
    let rt = unsafe { Rt::from_thread_ref(th) };
    let Some(word) = objects::intern::static_value(rt, vm::js_runtime::typeof_spelling(rt, value)) else {
        return MISS;
    };
    // Only uniform tags can train a bucket. Obj includes symbols, JS BigInts, and
    // callable/non-callable objects; their result cannot be predicted from the tag.
    if !value.is_heap() || value.is_str() || value.is_func() || value.is_bigint() {
        let bucket = if value.is_float() { 0 } else { (value.to_bits() >> 47) as usize & 15 };
        unsafe { (*shared).typeof_words[bucket].set(word.to_bits()) };
    }
    word.to_bits()
}

/// A preselected primitive unary leaf; unsupported operators do not need a template.
pub(super) fn unary(op: u32) -> Option<*const ()> {
    use compiler::opflags as f;
    let leaf: extern "C" fn(Value) -> u64 = match op {
        f::JS_UNARY_POS => unary_value::<{ f::JS_UNARY_POS }>,
        f::JS_UNARY_NEG => unary_value::<{ f::JS_UNARY_NEG }>,
        f::JS_UNARY_BITNOT => unary_value::<{ f::JS_UNARY_BITNOT }>,
        f::JS_UNARY_TONUMERIC => unary_value::<{ f::JS_UNARY_TONUMERIC }>,
        f::JS_UNARY_INC => unary_value::<{ f::JS_UNARY_INC }>,
        f::JS_UNARY_DEC => unary_value::<{ f::JS_UNARY_DEC }>,
        _ => return None,
    };
    Some(leaf as *const ())
}

extern "C" fn unary_value<const OP: u32>(operand: Value) -> u64 {
    js_fast_unary(OP, operand).map_or(MISS, Value::to_bits)
}

/// Neither backend has a floating remainder instruction with JS semantics, including when
/// the quotient would overflow or the dividend's remainder is `-0`.
pub(super) extern "C" fn remainder(left: Value, right: Value) -> u64 {
    js_fast_binop(compiler::opflags::JS_OP_MOD, left, right).map_or(MISS, Value::to_bits)
}

/// The slow path of JS `+` with a string operand: a string joined with a string or another
/// primitive ([`vm::js_runtime::js_concat_primitive`]: no user code, one allocation), or
/// `MISSING` before anything ran for an operand that needs `ToPrimitive`; `ERR` when the
/// allocation raised. The caller has the instruction published.
///
/// # Safety
/// `th` is the running thread; the operands are live values.
pub(super) unsafe extern "C" fn concat(th: *mut Thread, left: Value, right: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { Rt::from_thread(th) };
    vm::js_runtime::js_concat_primitive(rt, left, right).map_or(Value::MISSING.to_bits(), objects::to_abi)
}

/// `ToString` of an immediate int (`JS_UNARY` with `TOSTRING`: a template literal's `${i}`):
/// its digits written straight into a new string; `ERR` when the allocation raised. The
/// caller has the instruction published.
///
/// # Safety
/// `th` is the running thread; `value` is an immediate int.
pub(super) unsafe extern "C" fn int_to_string(th: *mut Thread, value: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { Rt::from_thread(th) };
    objects::to_abi(objects::string::from_i64(rt, value.as_int()))
}

/// The shared primitive case of boxed JS `ToBoolean`, including floats and `0n`.
pub(super) extern "C" fn truthy(value: Value) -> u64 {
    u64::from(vm::js_runtime::js_truthy(value))
}

/// Boxed strict equality; compare identity and string data before numeric dispatch.
pub(super) extern "C" fn strict_eq(left: Value, right: Value) -> u64 {
    if left == right {
        return u64::from(!left.is_float() || !left.as_f64().is_nan());
    }
    if let Some(left) = Gc::<objects::string::Str>::exact(left) {
        return u64::from(Gc::<objects::string::Str>::exact(right).is_some_and(|right| objects::string::eq(left, right)));
    }
    u64::from(vm::js_runtime::js_strict_eq(left, right))
}

/// `a <op> b` (`op` a `JS_OP_*` arithmetic, bitwise or shift operator) of two JS `BigInt`s,
/// as the interpreter's slow path runs it (`vm::js_runtime::js_bigint_operator`); `MISSING`
/// (nothing ran) when either operand is no JS BigInt or the operator has no BigInt kernel,
/// `ERR` when it raised ([`MISS`] has `ERR`'s bits, so it cannot mean a decline here).
/// Allocates: the instruction is published.
///
/// # Safety
/// `th` is the running thread with the instruction published; `a` and `b` are rooted by
/// the frame.
pub(super) unsafe extern "C" fn bigint_binop(th: *mut Thread, a: Value, b: Value, op: u32) -> u64 {
    if vm::js_runtime::js_bigint_binop(op).is_none() {
        return Value::MISSING.to_bits();
    }
    // SAFETY: caller contract.
    let rt = unsafe { Rt::from_thread(th) };
    vm::js_runtime::js_bigint_operator(rt, op, a, b).map_or(Value::MISSING.to_bits(), objects::to_abi)
}
