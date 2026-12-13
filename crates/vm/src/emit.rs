//! `EventEmitter.prototype.emit` at the bytecode level (ADR 0200, decision 6).
//!
//! A JS call site (`CALL_METHOD`, or its `CALL_METHOD_NATIVE` plan marked `AUX_EMIT`) whose
//! callee is the built-in `emit`, called on a receiver whose
//! `_events` is a plain null-prototype table, with a string event other than `'error'`,
//! runs the event's listener as a `CONT_EMIT` frame of the caller's driver instead of
//! calling the native body, which would run it in a nested driver:
//!
//! - **One listener** that is a plain JS function ([`Listener::of`]): the frame runs it with
//!   `this` the receiver and the call's arguments; its continuation ([`resume`]) answers
//!   `true` to the call's destination.
//! - **An array of listeners** (an exact array): the array goes on `node:events`' emitting
//!   stack, as the native `emit` puts it there (copy-on-write for listeners added or removed
//!   while it runs), and the frame keeps the array and the listener's index in its two saved
//!   words. Each continuation calls the next listener, re-reading the array as Node re-reads
//!   `handler.length`: a plain function as the next `CONT_EMIT` frame, anything else natively
//!   (`call_this`). The last one pops the array and answers `true`; an exception leaving a
//!   listener pops it too ([`unwound`], from the unwinder).
//!
//! Every listener reads the receiver, the event and the arguments from the caller's call
//! window again (the instruction ending at the frame's return PC, whose window the caller's
//! live top keeps), so nothing but the frame survives an instruction boundary. A listener's
//! non-nullish result goes to `node:events`' `addCatch`, which acts when the receiver's
//! `Symbol(kCapture)` is on, as the native body does. Everything else (no `_events`, an
//! `'error'` event, a missing or non-function listener, a proxy, an accessor, tracing) runs
//! the native body unchanged.
//!
//! **Inline cache.** A `CALL_METHOD_NATIVE` emit plan guards the receiver's exact type
//! version; under it, the receiver's `_events` own slot is a fixed inline index, which the
//! site keeps in its spare bytes ([`site_init`]), probed on the first hit.

use abi::{Ctl, FrameInfo, FrameRet, Ins, St, Value, Wide};
use compiler::CodeFlags;
use objects::attrs::{self, LoadPlan};
use objects::list::{self, List};
use objects::{Gc, Rt, dict, instance};

use crate::code::CallCache;
use crate::frame::{self, CONT_EMIT, CONT_EMIT_LISTENERS, CONT_EMIT_WIDE, MAX_SAVED_SLOTS};
use crate::function::Function;
use crate::js_runtime::node::{events, is_nullish, str_is};
use crate::js_runtime::{self, call_this};
use crate::operand::{Narrow, Operands, WideOps};
use crate::state::VmThread;

/// Most parameters (`this` included) a listener run as a frame takes.
pub const MAX_PARAMS: usize = 8;

/// The site's `_events` slot has not been probed yet.
const EVENTS_UNPROBED: u32 = u32::MAX;
/// The receiver's `_events` is not an inline value: an own entry of plain storage, if any.
const EVENTS_UNCACHED: u32 = u32::MAX - 1;
/// The receiver's `_events` is an entry of its instance dict, which no class attribute
/// overrides.
const EVENTS_NAMESPACE: u32 = u32::MAX - 2;
/// The bytes of [`CallCache::perm`] holding the `_events` slot (byte 0 is the native ABI).
const EVENTS_BYTES: core::ops::Range<usize> = 4..8;

/// A listener that runs as a frame: an exact JS function with plain positional parameters
/// (no generator or async function, no `arguments`, no rest parameter).
#[derive(Clone, Copy, Debug)]
pub struct Listener {
    /// The function.
    pub function: Gc<Function>,
    /// Its slot 0 is `this` (`JS_THIS` code, a class method).
    pub this: bool,
    /// Its parameter count, `this` included.
    pub arity: usize,
}

impl Listener {
    /// The listener `value` when it runs as a frame.
    pub fn of(value: Value) -> Option<Self> {
        let function = Gc::<Function>::exact(value)?;
        let code = function.code();
        let plain = code.has_flags(CodeFlags::JS)
            && !code.is_resumable()
            && !code.has_flags(CodeFlags::JS_ARGUMENTS)
            && !code.has_flags(CodeFlags::JS_ARGC)
            && !code.has_flags(CodeFlags::VARARGS)
            && !code.has_flags(CodeFlags::VARKEYWORDS)
            && code.kwonly() == 0
            && code.param_base() == 0
            && code.argcount() <= MAX_PARAMS;
        plain.then(|| Self {
            function,
            this: code.has_flags(CodeFlags::JS_THIS) || code.has_flags(CodeFlags::METHOD),
            arity: code.argcount(),
        })
    }

    /// The frame's arguments for receiver `this` and the call's `args`: `this` first when
    /// slot 0 takes it, then `args` cut or padded with `undefined` to the arity.
    pub fn arguments(self, this: Value, args: &[Value]) -> [Value; MAX_PARAMS] {
        let mut out = [Value::UNDEFINED; MAX_PARAMS];
        let first = usize::from(self.this);
        if self.this {
            out[0] = this;
        }
        let count = args.len().min(self.arity - first);
        out[first..first + count].copy_from_slice(&args[..count]);
        out
    }
}

/// Whether `callee` is the built-in `EventEmitter.prototype.emit`.
#[inline]
pub fn is_emit(callee: Value) -> bool {
    objects::descr::native_def(callee).is_some_and(|def| core::ptr::eq(def, events::emit_def()))
}

/// Marks a new `CALL_METHOD_NATIVE` emit plan's `_events` slot unprobed.
pub(crate) fn site_init(perm: &mut [u8; 8]) {
    perm[EVENTS_BYTES].copy_from_slice(&EVENTS_UNPROBED.to_le_bytes());
}

/// The `_events` slot a site keeps.
///
/// # Safety
/// `site` is a live call record.
unsafe fn site_slot(site: *const CallCache) -> u32 {
    // SAFETY: caller contract.
    let perm = unsafe { (*site).perm };
    u32::from_le_bytes(perm[EVENTS_BYTES].try_into().expect("four bytes"))
}

/// Records the `_events` slot of a site's receivers.
///
/// # Safety
/// `site` is a live call record.
unsafe fn set_site_slot(site: *mut CallCache, slot: u32) {
    // SAFETY: caller contract; plain bytes, no barrier.
    let perm = unsafe { &mut (*site).perm };
    perm[EVENTS_BYTES].copy_from_slice(&slot.to_le_bytes());
}

/// The receiver's own `_events` when it is an inline value or an own entry of plain
/// storage, found without running code; `None` otherwise (the native body decides).
///
/// `site` is the `CALL_METHOD_NATIVE` record whose version guard the receiver's exact type
/// passed, or `None` for the canonical `CALL_METHOD` (no cache).
///
/// # Safety
/// `site`, when given, is the live record whose type-version guard `receiver` passed.
pub unsafe fn events_of(rt: &mut Rt, receiver: Value, site: Option<*mut CallCache>) -> Option<Value> {
    let slot = site.map_or(EVENTS_UNPROBED, |site| {
        // SAFETY: caller contract.
        unsafe { site_slot(site) }
    });
    if slot < EVENTS_NAMESPACE {
        // SAFETY: the site's type-version guard pins the receiver's family and its index.
        return unsafe { instance::inline_value_unchecked(receiver, slot) };
    }
    let key = events_key(rt)?;
    match slot {
        EVENTS_UNCACHED => return own_entry(rt, receiver, key),
        EVENTS_NAMESPACE => return namespace_entry(rt, receiver, key),
        _ => {}
    }
    let plan = if js_runtime::uses_instance_descriptors(rt, receiver) {
        LoadPlan::Generic
    } else {
        match attrs::probe_load(rt, receiver, key) {
            Ok(plan) => plan,
            Err(_) => {
                rt.clear_exception();
                return None;
            }
        }
    };
    match plan {
        LoadPlan::InlineValue { type_version, index } => {
            if let Some(site) = site
                // SAFETY: caller contract.
                && unsafe { (*site).version } == type_version
                && index < EVENTS_NAMESPACE
            {
                // SAFETY: caller contract.
                unsafe { set_site_slot(site, index) };
            }
            // SAFETY: the plan was just made for this receiver.
            unsafe { instance::inline_value_unchecked(receiver, index) }
        }
        LoadPlan::DictValue { type_version, .. } => {
            if let Some(site) = site
                // SAFETY: caller contract.
                && unsafe { (*site).version } == type_version
            {
                // SAFETY: caller contract.
                unsafe { set_site_slot(site, EVENTS_NAMESPACE) };
            }
            namespace_entry(rt, receiver, key)
        }
        _ => {
            if let Some(site) = site {
                // SAFETY: caller contract.
                unsafe { set_site_slot(site, EVENTS_UNCACHED) };
            }
            own_entry(rt, receiver, key)
        }
    }
}

/// `receiver[key]` as an entry of the instance dict of `receiver`, whose type defines no
/// descriptor for `key` (its load plan said so), when the dict has no descriptor metadata.
fn namespace_entry(rt: &Rt, receiver: Value, key: Value) -> Option<Value> {
    let namespace = attrs::existing_dict(rt, receiver)?;
    if dict::metadata(namespace).is_some() {
        return None;
    }
    dict::lookup_fast(rt, namespace, key)?
}

/// The interned `_events` key (`None`, the exception cleared, when it cannot be made).
pub fn events_key(rt: &mut Rt) -> Option<Value> {
    match events::events_key(rt) {
        Ok(key) => Some(key),
        Err(_) => {
            rt.clear_exception();
            None
        }
    }
}

/// `receiver[key]` when `receiver` is plain JS storage with that own entry.
fn own_entry(rt: &Rt, receiver: Value, key: Value) -> Option<Value> {
    let table = js_runtime::exact_property_dict(rt, receiver)?;
    dict::lookup_fast(rt, table, key)?
}

/// What a call site's `emit` runs: the receiver's `_events`, the event's handler, and the
/// handler as a frame's listener (`None`: an exact array of listeners).
#[derive(Clone, Copy, Debug)]
pub struct Found {
    /// The receiver's `_events` (a plain null-prototype table).
    pub events: Value,
    /// The event's handler in it.
    pub handler: Value,
    /// The handler when it runs as a frame; `None` for an exact array.
    pub listener: Option<Listener>,
}

/// Whether `emit(event, ...)` on `receiver` runs its listeners at the bytecode level, and
/// how; `None` when the native body runs (the module docs). Runs no code and allocates
/// nothing but the interned `_events` key; changes nothing but the site's `_events` slot.
///
/// # Safety
/// `rt` is a live interpreter's runtime with the caller's frame published; `site` as for
/// [`events_of`].
pub unsafe fn find(rt: &mut Rt, receiver: Value, event: Value, site: Option<*mut CallCache>) -> Option<Found> {
    if receiver.is_no_self() || !event.is_str() || str_is(event, "error") {
        return None;
    }
    // SAFETY: caller contract.
    if unsafe { VmThread::from_rt_ref(rt) }.tracing_active() {
        return None;
    }
    // SAFETY: caller contract.
    let events = unsafe { events_of(rt, receiver, site) }?;
    let handler = events::plain_handler(rt, events, event)?;
    let listener = Listener::of(handler);
    if listener.is_none() {
        Gc::<List>::exact(handler)?;
    }
    Some(Found { events, handler, listener })
}

/// Starts `emit` at a call site: the window `R[B]` (the receiver), `R[B+1]` (the event),
/// `R[B+2..B+1+C]` (the arguments), the result to `R[A]`. `None` when the native body must
/// run (the module docs), with nothing changed but the site's `_events` slot.
///
/// # Safety
/// Handler-body contract, generic variant, the call's X word fetched; the callee is the
/// built-in `emit`; `site` as for [`events_of`].
pub(crate) unsafe fn start<O: Operands>(st: &mut St, o: O, site: Option<*mut CallCache>) -> Option<Ctl> {
    if o.c() == 0 {
        return None;
    }
    // SAFETY: the verified method window holds the receiver and at least the event; the
    // call is published before anything that may allocate.
    let found = unsafe {
        let (receiver, event) = (st.r(o.b()), st.r(o.b() + 1));
        crate::slow::publish(st, o);
        find(Rt::from_thread(st.th), receiver, event, site)
    }?;
    if let Some(listener) = found.listener {
        // SAFETY: caller contract.
        return Some(unsafe { push(st, o, listener, &[], CONT_EMIT | wide_bit::<O>()) });
    }
    // SAFETY: `st.th` is the running thread, published.
    if events::emitting_push(unsafe { Rt::from_thread(st.th) }, found.handler).is_err() {
        return Some(Ctl::Raise);
    }
    // SAFETY: caller contract; the array is on the emitting stack.
    Some(unsafe { walk(st, o, found.handler, 0) })
}

/// The `CONT_EMIT` flag of a `WIDE`-prefixed call.
const fn wide_bit<O: Operands>() -> u16 {
    if O::WIDE { CONT_EMIT_WIDE } else { 0 }
}

/// The receiver, the event and the arguments of the call window.
///
/// # Safety
/// `o` is a verified `CALL_METHOD` with a receiver and C ≥ 1 in the running frame `st`.
unsafe fn window<'a, O: Operands>(st: &St, o: O) -> (Value, Value, &'a [Value]) {
    // SAFETY: caller contract; value-stack storage never moves.
    unsafe {
        (
            st.r(o.b()),
            st.r(o.b() + 1),
            core::slice::from_raw_parts(st.base.add(o.b() + 2), o.c() - 1),
        )
    }
}

/// Pushes `listener` as a `CONT_EMIT` frame with `flags`, keeping `saved`.
///
/// # Safety
/// As [`start`]; `saved` matches `flags`.
unsafe fn push<O: Operands>(st: &mut St, o: O, listener: Listener, saved: &[Value], flags: u16) -> Ctl {
    // SAFETY: caller contract.
    let (this, _, args) = unsafe { window(st, o) };
    let args = listener.arguments(this, args);
    // SAFETY: caller contract; the function takes exactly `arity` positional values.
    let ctl = unsafe {
        frame::enter_cont(st, o, listener.function, &args[..listener.arity], saved, flags, o.a())
    };
    if ctl == Ctl::Raise && flags & CONT_EMIT_LISTENERS != 0 {
        // Past the recursion limit no frame exists to pop the array when it unwinds.
        // SAFETY: `st.th` is the running thread.
        events::emitting_pop(unsafe { Rt::from_thread_ref(st.th) });
    }
    ctl
}

/// Calls the listeners of the array `handler` from `index` on: natively until one runs as a
/// frame (pushed, `Ctl::Next` at its `ENTER`), then the rest from its continuation. At the
/// end the array leaves the emitting stack and the call answers `true`.
///
/// # Safety
/// As [`start`], with `st.pc` after the call; `handler` is an exact list, the top of the
/// emitting stack.
unsafe fn walk<O: Operands>(st: &mut St, o: O, handler: Value, mut index: usize) -> Ctl {
    let items = Gc::<List>::exact(handler).expect("an exact listener array");
    loop {
        let Some(listener) = list::item_at(items, index) else {
            // SAFETY: `st.th` is the running thread; A is the call's destination.
            unsafe {
                events::emitting_pop(Rt::from_thread_ref(st.th));
                st.w(o.a(), Value::TRUE);
            }
            return Ctl::Next;
        };
        if let Some(listener) = Listener::of(listener) {
            let saved = [handler, i64::try_from(index).ok().and_then(Value::int).expect("a list index")];
            let flags = CONT_EMIT | CONT_EMIT_LISTENERS | wide_bit::<O>();
            // SAFETY: caller contract.
            return unsafe { push(st, o, listener, &saved, flags) };
        }
        // SAFETY: caller contract; the window roots the receiver and the arguments.
        let called = unsafe {
            crate::slow::publish(st, o);
            let (this, event, args) = window(st, o);
            let rt = Rt::from_thread(st.th);
            call_this(rt, listener, this, args).and_then(|result| {
                if is_nullish(result) { Ok(()) } else { events::add_catch(rt, this, result, event, args) }
            })
        };
        if called.is_err() {
            // SAFETY: `st.th` is the running thread.
            events::emitting_pop(unsafe { Rt::from_thread_ref(st.th) });
            return Ctl::Raise;
        }
        index += 1;
    }
}

/// The continuation of a returning `CONT_EMIT` frame: `addCatch` for a non-nullish
/// `result`, then the next listener of an array, or `true` to the call's destination.
///
/// # Safety
/// Called by `frame::return_cont` only: the frame is popped and uncounted, `st` is the
/// caller's, published at the call; `saved` holds the frame's saved words.
pub(crate) unsafe fn resume(
    st: &mut St,
    ret: FrameRet,
    info: FrameInfo,
    saved: [Value; MAX_SAVED_SLOTS],
    result: Value,
) -> Ctl {
    st.pc = ret.pc();
    let flags = info.flags();
    // The call's X word ends at `ret`; its core word is before it, a prefix before that.
    let core: *const Ins = ret.pc().wrapping_sub(2);
    // SAFETY: a `CONT_EMIT` frame's return PC follows its verified call instruction.
    unsafe {
        if flags & CONT_EMIT_WIDE != 0 {
            let start = core.sub(1);
            finish(st, WideOps::new(Wide::new(*start, *core), start), flags, saved, result)
        } else {
            finish(st, Narrow::at(core), flags, saved, result)
        }
    }
}

/// [`resume`] with the call's operands.
///
/// # Safety
/// As [`resume`]; `o` is the call's.
unsafe fn finish<O: Operands>(
    st: &mut St,
    o: O,
    flags: u16,
    saved: [Value; MAX_SAVED_SLOTS],
    result: Value,
) -> Ctl {
    let listeners = flags & CONT_EMIT_LISTENERS != 0;
    if !is_nullish(result) {
        // SAFETY: the caller is published at the call; the window roots its values.
        let caught = unsafe {
            let (this, event, args) = window(st, o);
            events::add_catch(Rt::from_thread(st.th), this, result, event, args)
        };
        if caught.is_err() {
            if listeners {
                // SAFETY: `st.th` is the running thread.
                events::emitting_pop(unsafe { Rt::from_thread_ref(st.th) });
            }
            return Ctl::Raise;
        }
    }
    if !listeners {
        // SAFETY: A is the call's destination.
        unsafe { st.w(o.a(), Value::TRUE) };
        return Ctl::Next;
    }
    let [handler, index] = saved;
    let next = usize::try_from(index.as_int()).expect("a list index") + 1;
    // SAFETY: caller contract; the array is still the top of the emitting stack.
    unsafe { walk(st, o, handler, next) }
}

/// The unwinder's step for a `CONT_EMIT` frame walking an array: the array leaves the
/// emitting stack.
pub(crate) fn unwound(vm: &VmThread) {
    events::emitting_pop(&vm.rt);
}
