//! Calls, function creation, closure-cell references and keyword-pack merging.
#![expect(
    non_snake_case,
    reason = "handler bodies are named after their opcodes"
)]

use core::hint::{cold_path, likely};
use core::slice;

use abi::{
    CALLER_BASE_SLOT, CallerBase, Ctl, FUNC_SLOT, FrameInfo, FrameKind, FrameRet, INFO_SLOT, Ins,
    Op, RET_SLOT, St, Thread, Value,
};
use compiler::{CellSource, CodeFlags, FunctionInputs};
use objects::descr::{self, BoundMethod, NativeEntry, NativeFunction};
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::tuple::{self, Tuple};
use objects::typeops::DirectConstruct;
use objects::{
    BuiltinType, Exc, Gc, Intrinsic, MethodDef, MethodKind, Name, NativeFn, PyResult, Rt, Slot,
    Type, TypeFlags, attribute, container, lookup_to_abi, repr, to_abi, typeops, unit_to_abi,
};

use super::items_cached::watched_store;
use crate::call;
use crate::cell::{self, ClosureCell};
use compiler::opflags::{MAKE_CELL_LAZY_EMPTY, MAKE_CELL_LAZY_NEXT};
use crate::code::{self, CallCache, Code, call_site, global_site, running_code};
use crate::frame::{self, AfterCall};
use crate::function::{self, Function, FunctionField, NO_FAST_ARITY, frame_function};
use crate::generator::{self, AnyGen, GenKind, GenState};
use crate::js_runtime::{self, JsNewPlan, CollectionMethod, MathLeaf, MethodLeaf};
use crate::operand::Operands;
use crate::quicken;
use crate::slow::{branch, generic, recursion_error, slow, slow_opt};
use crate::state::VmThread;

/// `TRY_COUNT_RANGE_BIT`: only an actual builtin `len` and an exact, bounded range can bypass
/// list construction. Under tracing/profiling the ordinary bytecodes and native call must run.
///
/// # Safety
/// Handler-body contract ([`crate::ops`]).
#[inline(always)]
pub unsafe fn TRY_COUNT_RANGE_BIT(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: verified registers, flag bits and jump target, and the driver's live thread.
    let (callee, iterable, jump, vm) = unsafe {
        (
            st.r(o.a()),
            st.r(o.b()),
            st.fetch().x_displacement(),
            VmThread::from_thread(st.th),
        )
    };
    let flags = o.c() as u32;
    if !vm.tracing_active()
        && !vm.rt.heap().alloc_observed()
        && vm.rt.th.pending_poll() == 0
        && vm.rt.is_exact(iterable, BuiltinType::Range)
        && matches!(descr::native_entry(callee), Some(NativeEntry::Bound { def, .. }) if def.intrinsic == Some(Intrinsic::Len))
        && let Some(range) = Gc::downcast(iterable)
        && let Some(count) = objects::range::count_bit(range, flags & 63, 46 - (flags >> 6))
    {
        // SAFETY: A is a verified register. On a miss it retains the actual callable.
        unsafe { st.w(o.a(), count) };
        branch!(st, o, jump);
    }
    Ctl::Next
}

/// `CALL`: positional call through the shared frame-call path.
///
/// # Safety
/// Handler-body contract ([`crate::ops`]).
#[inline(always)]
pub unsafe fn CALL(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: every call has a verified X word and call window.
    let (site, owner, callee) = unsafe {
        let index = st.fetch().bits() as usize;
        (call_site(st, index), running_code(st), st.r(o.b() - 2))
    };
    if o.c() >= 2 && owner.has_flags(CodeFlags::JS)
        && callee == unsafe { VmThread::from_thread_ref(st.th) }.intrinsic(compiler::Intrinsic::JsReferenceCall)
    {
        // R[B] is the resolved target, B+1 its receiver, then the arguments.
        // Enter a JS function directly in those slots: no bound method or nested
        // native driver. Its usual ENTER/RETURN and trace anchors stay visible.
        if let Some(ctl) = unsafe { enter_js_reference(st, o, o.c()) } {
            return ctl;
        }
        // SAFETY: the X word is fetched and the window verified.
        if let Some(function) = Gc::<Function>::exact(unsafe { st.r(o.b()) })
            && o.b() >= abi::FRAME_HEADER_SLOTS
            && call::is_js_coroutine(&function.code())
        {
            generic!(st, o);
            // As `js_runtime::call_this` binds: `this` for `JS_THIS` code, first for code
            // that is a method only, dropped otherwise.
            let code = function.code();
            let (receiver, first) = if code.has_flags(CodeFlags::JS_THIS) {
                // SAFETY: C >= 2: the receiver follows the target.
                (Some(unsafe { st.r(o.b() + 1) }), o.b() + 2)
            } else if code.has_flags(CodeFlags::METHOD) {
                (None, o.b() + 1)
            } else {
                (None, o.b() + 2)
            };
            let nargs = o.b() + o.c() - first;
            // SAFETY: a generic call with X fetched whose window holds these values.
            if let Some(ctl) = unsafe { call::start_js_coroutine(st, o, function, receiver, first, nargs) } {
                return ctl;
            }
        }
        // Keep this intrinsic recognizable even at a site with varying call targets.
        return unsafe { call::call_from_frame(st, o, o.a(), o.b(), o.c(), Value::NONE) };
    }
    if owner.has_flags(CodeFlags::JS)
        && o.c() != 0
        // SAFETY: the thread is live; only read the installed runtime intrinsic.
        && callee == unsafe { VmThread::from_thread_ref(st.th) }.intrinsic(compiler::Intrinsic::JsNew)
    {
        generic!(st, o);
        // SAFETY: callee is the exact runtime intrinsic and the X word is fetched.
        return unsafe { js_new_call(st, o, owner, site) };
    }
    if owner.has_flags(CodeFlags::JS)
        // SAFETY: the X word is fetched and the window verified.
        && let Some(ctl) = unsafe { enter_function_adapter(st, o, callee, false) }
    {
        return ctl;
    }
    if owner.has_flags(CodeFlags::JS)
        // SAFETY: the X word is fetched and the window verified.
        && let Some(ctl) = unsafe { enter_js_loose(st, o, callee) }
    {
        return ctl;
    }
    if owner.has_flags(CodeFlags::JS)
        // SAFETY: the X word is fetched and the window verified.
        && let Some(ctl) = unsafe { enter_bound_js(st, o, callee) }
    {
        return ctl;
    }
    // SAFETY: the verified window contains the callee and positional arguments.
    let result = unsafe { call::call_from_frame(st, o, o.a(), o.b(), o.c(), Value::NONE) };
    // Specialisation does not allocate or run Python. It uses the saved caller code
    // and instruction, even when the call has already entered a new Python frame.
    if result == Ctl::Next {
        // SAFETY: the owner keeps this site live, including across a native call.
        unsafe {
            sample_call(
                st.th,
                owner,
                o.start(),
                site,
                callee,
                o.c(),
                Window::Plain,
                None,
            );
        }
    }
    result
}

/// Enter a linked simple JS function directly in a window `[target, this, ...args]`.
/// `count` includes the target; a missing `this` or formal parameter binds undefined.
///
/// # Safety
/// The verified call has fetched its X word, and its B window contains `count` values.
#[inline]
unsafe fn enter_js_reference(st: &mut St, o: impl Operands, count: usize) -> Option<Ctl> {
    let target = unsafe { st.r(o.b()) };
    let function = Gc::<Function>::exact(target)?;
    let (shift, params) = function.reference_window()?;
    let shift = shift.min(count);
    let window = o.b() + shift;
    if unsafe { VmThread::from_thread_ref(st.th) }.tracing_active()
        || st.base.wrapping_add(window + params) > unsafe { (*st.th).stack_end }
    {
        return None;
    }
    let ctl = unsafe { frame::enter_py(st, o, o.a(), window, params, target) };
    if ctl == Ctl::Next {
        for i in count - shift..params {
            unsafe { st.base.add(i).write(Value::UNDEFINED) };
        }
    }
    Some(ctl)
}

/// A plain call of a function `bind` made whose target is a simple JS function: the window
/// becomes a reference call's, `[target, this, *bound_args, *args]` (the arguments moved up
/// past the bound state), and the target is entered there ([`enter_js_reference`]), with no
/// nested native driver. `None` before any effect.
///
/// # Safety
/// Handler-body contract; the X word is fetched and the call window verified.
#[inline]
unsafe fn enter_bound_js(st: &mut St, o: impl Operands, callee: Value) -> Option<Ctl> {
    let state = js_runtime::bound_parts(callee)?;
    let saved = objects::tuple::as_slice(&state);
    let (shift, params) = Gc::<Function>::exact(saved[0])?.reference_window()?;
    let bound = saved.len() - 2;
    let count = 2 + bound + o.c();
    // The conditions `enter_js_reference` checks, before the window changes.
    if unsafe { VmThread::from_thread_ref(st.th) }.tracing_active()
        || st.base.wrapping_add(o.b() + count.max(shift.min(count) + params)) > unsafe { (*st.th).stack_end }
    {
        return None;
    }
    // SAFETY: the stack has room for the widened window (checked above); the slots past the
    // call's arguments are the callee frame's to be.
    unsafe {
        for index in (0..o.c()).rev() {
            st.w(o.b() + 2 + bound + index, st.r(o.b() + index));
        }
        for (index, &value) in saved.iter().enumerate() {
            st.w(o.b() + index, value);
        }
        enter_js_reference(st, o, count)
    }
}

/// A plain call from JS code, `f(a, b, c)`, of a JS function with simple parameters and no
/// `this` (an arrow, or a function that never reads `this`: its fast arity is
/// [`NO_FAST_ARITY`] otherwise) that declares another count: binds as the JS binder does,
/// extra arguments dropped and missing ones `undefined`, and enters the function in the
/// call window. An exact count takes the specialised call instead; `None` before any
/// effect.
///
/// # Safety
/// Handler-body contract; the X word is fetched and the call window verified.
#[inline]
unsafe fn enter_js_loose(st: &mut St, o: impl Operands, callee: Value) -> Option<Ctl> {
    let function = Gc::<Function>::exact(callee)?;
    let params = function.fast_arity();
    if params == NO_FAST_ARITY || usize::from(params) == o.c() || !function.code().has_flags(CodeFlags::JS) {
        return None;
    }
    let params = usize::from(params);
    let window = o.b();
    // SAFETY: handler-body contract; as in `enter_js_reference`.
    if unsafe { VmThread::from_thread_ref(st.th) }.tracing_active()
        || st.base.wrapping_add(window + params) > unsafe { (*st.th).stack_end }
    {
        return None;
    }
    for i in o.c()..params {
        // SAFETY: the stack has room for the parameters (checked above).
        unsafe { st.base.add(window + i).write(Value::UNDEFINED) };
    }
    // SAFETY: the window holds `params` arguments after the frame header's room.
    Some(unsafe { frame::enter_py(st, o, o.a(), window, params, callee) })
}


/// Enter a simple JS target reached through an exact call or apply adapter.
/// Apply's guard picks sources with no observable reads, as the recorder does.
///
/// # Safety
/// The X word is fetched. `method` tells whether B is the `receiver/NO_SELF` slot.
#[inline(always)]
unsafe fn enter_function_adapter(st: &mut St, o: impl Operands, callee: Value, method: bool) -> Option<Ctl> {
    // Every other callee, which is nearly all of them, is told apart by its definition
    // alone, so a native call site pays neither a call nor the window decoding.
    if !descr::native_def(callee)
        .is_some_and(|def| matches!(def.intrinsic, Some(Intrinsic::JsFunctionCall | Intrinsic::JsFunctionApply)))
    {
        return None;
    }
    // SAFETY: forwarded caller contract.
    unsafe { enter_adapted_function(st, o, callee, method) }
}

/// [`enter_function_adapter`] for a callee whose definition is one of the two adapters.
///
/// # Safety
/// As [`enter_function_adapter`].
#[inline(never)]
unsafe fn enter_adapted_function(st: &mut St, o: impl Operands, callee: Value, method: bool) -> Option<Ctl> {
    // SAFETY: B is in a verified method window, or holds the first plain argument.
    let staged = if method || o.c() != 0 { unsafe { st.r(o.b()) } } else { return None; };
    let has_self = method && !staged.is_no_self();
    let skip = usize::from(method && !has_self);
    let count = o.c() + usize::from(has_self);
    if count == 0 { return None; }
    let first = o.b() + skip;
    // SAFETY: count > 0 proves the effective window begins with the target.
    let target = if skip == 0 { staged } else { unsafe { st.r(first) } };
    let function = Gc::<Function>::exact(target)?;
    let Some(NativeEntry::Bound { def, .. }) = descr::native_entry(callee) else { return None };
    if has_self && def.intrinsic == Some(Intrinsic::JsFunctionCall) {
        // SAFETY: this method adapter's window starts with its call target.
        return unsafe { enter_js_reference(st, o, count) };
    }
    if def.intrinsic != Some(Intrinsic::JsFunctionApply) {
        return None;
    }
    let (shift, params) = function.reference_window()?;
    // SAFETY: the running thread is live. Reads from the verified window happen before reuse.
    let vm = unsafe { VmThread::from_thread(st.th) };
    if vm.tracing_active() || st.base.wrapping_add(o.b() + params) > vm.rt.th.stack_end {
        return None;
    }
    // SAFETY: only the verified portion of the window is read.
    let arg = |i| if i < count { unsafe { st.r(first + i) } } else { Value::UNDEFINED };
    let this = arg(1);
    let source = js_runtime::apply::ApplySource::of(&mut vm.rt, arg(2), def.js_receiver)?;
    // SAFETY: the verified call reserves the header before B and room was checked above.
    let ctl = unsafe { frame::enter_py(st, o, o.a(), o.b(), params, target) };
    if ctl == Ctl::Next {
        let has_this = shift == 1;
        // SAFETY: `enter_py` established the frame with `params` slots. Direct source reads
        // do not invoke guest code, allocate, or move the argument storage.
        let rt = unsafe { Rt::from_thread(st.th) };
        for i in 0..params {
            let value = if has_this && i == 0 { this } else { source.get(rt, i - usize::from(has_this)) };
            // SAFETY: this parameter slot is in the entered frame.
            unsafe { st.w(i, value) };
        }
    }
    Some(ctl)
}

/// `CALL_KW`: the call site's immutable keyword tuple names the final arguments.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn CALL_KW(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: X indexes this code's call sites and the window is verified.
    let (site, owner, callee, names) = unsafe {
        let index = st.fetch().bits() as usize;
        let site = call_site(st, index);
        (site, running_code(st), st.r(o.b() - 2), (*site).kwnames)
    };
    // SAFETY: the verified window contains the callee, arguments and keyword values.
    let result = unsafe { call::call_from_frame(st, o, o.a(), o.b(), o.c(), names) };
    // SAFETY: the saved owner keeps the site live; sampling cannot allocate or run Python.
    if result == Ctl::Next && unsafe { (*site).state.counter } < quicken::SPECIALISED {
        // SAFETY: as above; `o.start()` is this call's instruction start.
        unsafe { specialise_keywords(st.th, owner, o.start(), site, callee, names, o.c()) };
    }
    result
}

/// The cold `CALL_KW` specialisation attempt ([`plan_keywords`]).
///
/// # Safety
/// As `sample_call`. No allocation or Python callback is permitted in this helper.
#[cold]
#[inline(never)]
unsafe fn specialise_keywords(
    th: *mut Thread,
    owner: Gc<Code>,
    at: *const Ins,
    site: *mut CallCache,
    callee: Value,
    kwnames: Value,
    nargs: usize,
) {
    // SAFETY: this site belongs to owner.
    if !unsafe { quicken::due(&raw mut (*site).state) } {
        return;
    }
    let plan = plan_keywords(callee, kwnames, nargs);
    // SAFETY: caller contract.
    unsafe { install_plan(th, owner, at, site, Op::CALL_KW, plan) };
}

/// `CALL_METHOD`: invokes the `receiver/NO_SELF` window prepared by `LOAD_METHOD`.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn CALL_METHOD(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: every call has a verified X word, receiver slot and method window.
    let (site, owner, callee, window, receiver_type) = unsafe {
        let index = st.fetch().bits() as usize;
        let site = call_site(st, index);
        let names = (*site).kwnames;
        if !names.is_none() {
            // The positional quickening plans and generator join shortcut don't bind names.
            return call::call_method_from_frame(st, o, o.a(), o.b(), o.c(), names);
        }
        let receiver = st.r(o.b());
        let (window, receiver_type) = if receiver.is_no_self() {
            (Window::NoSelf, None)
        } else {
            // The receiver stays in the window, so its type stays live, until sampling.
            (
                Window::SelfArg,
                Some(Rt::from_thread_ref(st.th).type_of(receiver)),
            )
        };
        (
            site,
            running_code(st),
            st.r(o.b() - 2),
            window,
            receiver_type,
        )
    };
    // SAFETY: the X word is fetched and the method window was verified.
    if let Some(ctl) = unsafe { enter_function_adapter(st, o, callee, true) } {
        return ctl;
    }
    if o.c() <= 1 && js_runtime::is_generator_next(callee)
        && let Some(object) = AnyGen::downcast(unsafe { st.r(o.b()) })
        && object.kind() == GenKind::Generator && object.func().code().has_flags(CodeFlags::JS)
        && object.func().code().exceptions().is_empty()
        && matches!(object.state(), GenState::Created | GenState::Suspended)
    {
        return unsafe { generator::resume_js_next(st, o, object) };
    }
    // `EventEmitter.prototype.emit`: its listener runs as a frame of this driver.
    let started = if window == Window::SelfArg && crate::emit::is_emit(callee) {
        generic!(st, o);
        // SAFETY: the X word is fetched and the window holds a receiver.
        unsafe { crate::emit::start(st, o, None) }
    } else {
        None
    };
    // SAFETY: the method window was prepared by LOAD_METHOD.
    let result = if let Some(result) = started {
        result
    } else if let Some(result) = unsafe { join_generator(st, o, callee) } {
        result
    } else {
        // SAFETY: the method window was prepared by LOAD_METHOD.
        unsafe { call::call_method_from_frame(st, o, o.a(), o.b(), o.c(), Value::NONE) }
    };
    if result == Ctl::Next {
        let nargs = o.c() + usize::from(window == Window::SelfArg);
        // SAFETY: the saved owner roots its site; sampling cannot allocate or run Python.
        unsafe {
            sample_call(
                st.th,
                owner,
                o.start(),
                site,
                callee,
                nargs,
                window,
                receiver_type,
            );
        };
    }
    result
}

/// The call-window layout; the method forms must guard `NO_SELF` before moving the callee.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
enum Window {
    Plain = 0,
    SelfArg = 1,
    NoSelf = 2,
}

/// `CALL_METHOD_NATIVE` `aux` flag beside the window: the descriptor is `list.append(x)`.
///
/// The cached descriptor is `list.append` called with one argument, so a receiver that is an exact list with spare capacity gets
/// the append inline (`list::append_unwatched`), a leaf with no call.
pub const AUX_LIST_APPEND: u32 = 1 << 10;

/// `CALL_METHOD_NATIVE` `aux` flag beside the window: the descriptor is `str.join(x)`, which
/// feeds an exact generator through the generator's driver with the JIT on
/// ([`join_generator`]); every other descriptor skips that test.
const AUX_STR_JOIN: u32 = 1 << 11;

/// `CALL_METHOD_NATIVE` `aux` flag beside the window: the descriptor is `generator.__next__`
/// called with no argument or `generator.send` with one (`g.__next__()`, `g.send(x)`), which
/// resume a Python generator in the caller's driver ([`generator_step`]) as `next(g)` does.
const AUX_GENERATOR_STEP: u32 = 1 << 12;

/// `CALL_METHOD_NATIVE` `aux` flag beside the window: the descriptor is a JS async
/// generator's `next(v?)`, whose request an idle generator serves in this driver
/// (`js_runtime::method_next_call`, ADR 0196). The baseline tier leaves such a site to the
/// interpreter.
pub const AUX_ASYNC_NEXT: u32 = 1 << 13;

/// `CALL_METHOD_NATIVE` stores the exact Map operation above the other leaf flags.
const MAP_METHOD_SHIFT: u32 = 14;
const AUX_MAP_GET: u32 = (CollectionMethod::Get as u32) << MAP_METHOD_SHIFT;
const AUX_MAP_SET: u32 = (CollectionMethod::Set as u32) << MAP_METHOD_SHIFT;
const AUX_MAP_HAS: u32 = (CollectionMethod::Has as u32) << MAP_METHOD_SHIFT;
const AUX_MAP_DELETE: u32 = (CollectionMethod::Delete as u32) << MAP_METHOD_SHIFT;
const AUX_MAP_ADD: u32 = (CollectionMethod::Add as u32) << MAP_METHOD_SHIFT;
const AUX_MAP_MASK: u32 = 7 << MAP_METHOD_SHIFT;

/// The Map/Set operation a `CALL_METHOD_NATIVE` site's `aux` names.
#[inline(always)]
const fn collection_method(aux: u32) -> Option<CollectionMethod> {
    match aux & AUX_MAP_MASK {
        AUX_MAP_GET => Some(CollectionMethod::Get),
        AUX_MAP_SET => Some(CollectionMethod::Set),
        AUX_MAP_HAS => Some(CollectionMethod::Has),
        AUX_MAP_DELETE => Some(CollectionMethod::Delete),
        AUX_MAP_ADD => Some(CollectionMethod::Add),
        _ => None,
    }
}

/// The site's canonical successor is the ordinary jump over a verified private await.
const AUX_PROJECTED_NEXT: u32 = 1 << 17;

/// `CALL_METHOD_NATIVE` `aux` flag beside the window: the callee is
/// `EventEmitter.prototype.emit`, whose listener runs as a frame of this driver
/// ([`crate::emit`]); the site's spare `perm` bytes keep the receivers' `_events` slot.
const AUX_EMIT: u32 = 1 << 18;

/// `CALL_METHOD_NATIVE` `aux` field beside the window: the site's leaf, 0 for none. Up to
/// [`LEAF_COLLECTION`] it is the id of a builtin JS method called on a receiver of the
/// exact builtin type ([`MethodLeaf`]); the Map/Set operations and `list.append` follow
/// without a gap. A site whose leaf calls nothing is a `CALL_METHOD_LEAF`, which runs it
/// in place of the call ([`call_method_leaf`]). The flags above stay what
/// `CALL_METHOD_NATIVE` and the compiled tiers read.
const LEAF_SHIFT: u32 = 19;
const LEAF_MASK: u32 = 0x3f << LEAF_SHIFT;
/// The leaf of a Map/Set operation is this plus its [`CollectionMethod`] number.
const LEAF_COLLECTION: u32 = MethodLeaf::END - 1;
const LEAF_MAP_GET: u32 = LEAF_COLLECTION + CollectionMethod::Get as u32;
const LEAF_MAP_SET: u32 = LEAF_COLLECTION + CollectionMethod::Set as u32;
const LEAF_MAP_HAS: u32 = LEAF_COLLECTION + CollectionMethod::Has as u32;
const LEAF_MAP_DELETE: u32 = LEAF_COLLECTION + CollectionMethod::Delete as u32;
const LEAF_SET_ADD: u32 = LEAF_COLLECTION + CollectionMethod::Add as u32;
/// The leaf of `list.append`.
const LEAF_LIST_APPEND: u32 = LEAF_SET_ADD + 1;
const _: () = assert!(LEAF_LIST_APPEND << LEAF_SHIFT <= LEAF_MASK);
/// The `perm` byte where a `NO_SELF` site (its `aux` exactly [`AUX_NO_SELF`]) keeps its
/// [`MathLeaf`] id, 0 for none; `perm[0]` is the native entry's ABI.
const MATH_LEAF_PERM: usize = 1;

/// The canonical positional call of the exact `JsNew` intrinsic. Samples the real constructor,
/// not the intrinsic; only its identity and version (and a class's metatype) validate that plan.
#[cold]
#[inline(never)]
unsafe fn js_new_call(
    st: &mut St,
    o: impl Operands,
    owner: Gc<Code>,
    site: *mut CallCache,
) -> Ctl {
    // SAFETY: verified/active window and thread. Tracing sees the native call as usual.
    let (tracing, ctor) = unsafe { (VmThread::from_thread_ref(st.th).tracing_active(), st.r(o.b())) };
    if !tracing && Gc::<Type>::downcast(ctor).is_some_and(|class| class.has_flags(TypeFlags::BASE_EXC_SUBCLASS)) {
        let (args, nargs) = (st.base.wrapping_add(o.b() + 1), o.c() - 1);
        if let Some(error) = slow_opt!(st, o, js_new_error(st.th, ctor, args, nargs)) {
            // SAFETY: A is a register; a declined or failed construction never writes it.
            unsafe { st.w(o.a(), error) };
            return Ctl::Next;
        }
    }
    // SAFETY: the running thread, borrowed after the construction above gave its runtime back.
    let vm = unsafe { VmThread::from_thread_ref(st.th) };
    // What `js_new`'s first hook constructs (the `Proxy` constructor, a proxy, a bound
    // function) has no plan, and the probes below would only look its class up to find
    // none: the hook runs here, as `js_new` would run it first.
    if !tracing && js_runtime::proxy::constructs(&vm.rt, ctor) {
        let (args, nargs) = (st.base.wrapping_add(o.b() + 1), o.c() - 1);
        let value = slow!(st, o, js_new_hooked(st.th, ctor, args, nargs));
        // SAFETY: A is a verified register, written only after the construction succeeded.
        unsafe { st.w(o.a(), value) };
        return Ctl::Next;
    }
    if !tracing {
        let plan = js_runtime::js_new_plan(&vm.rt, ctor);
        // A class whose initializer is a native taking `this` (an open class's).
        let native = Gc::<Type>::downcast(ctor)
            .filter(|class| plan.is_none() && class.version.get() != 0)
            .and_then(|class| Some((class, js_runtime::js_native_new_plan(&vm.rt, class)?)));
        // SAFETY: this is the live call site; publication only changes metadata.
        let due = unsafe {
            (*site).state.counter < quicken::SPECIALISED && quicken::due(&raw mut (*site).state)
        };
        if due {
            let cache = plan.map(|(plan, _)| match plan {
                JsNewPlan::Class(class, init) => Plan {
                    class_version: class.version.get(),
                    init: init.value(&vm.rt),
                    ..Plan::new(Op::CALL_NATIVE, class.ty().version.get(), NATIVE_JS_NEW_CLASS, ctor)
                },
                JsNewPlan::Function(func) => {
                    Plan::new(Op::CALL_NATIVE, func.version(), NATIVE_JS_NEW_FUNCTION, ctor)
                }
            });
            let cache = cache.or_else(|| {
                native.map(|(class, init)| Plan {
                    class_version: class.version.get(),
                    init,
                    ..Plan::new(Op::CALL_NATIVE, class.ty().version.get(), NATIVE_JS_NEW_NATIVE, ctor)
                })
            });
            let cache = cache.or_else(|| {
                let class = Gc::<Type>::downcast(ctor).filter(|class| class.version.get() != 0 && class.ty().version.get() != 0)?;
                let construct = js_runtime::js_builtin_new_plan(&vm.rt, ctor)?;
                Some(Plan {
                    class_version: class.version.get(),
                    construct: Some(construct),
                    ..Plan::new(Op::CALL_NATIVE, class.ty().version.get(), NATIVE_JS_NEW_BUILTIN, ctor)
                })
            });
            // SAFETY: the verified owner and site are live. Do not use `vm` after this
            // mutable access to its runtime until a fresh borrow is taken.
            unsafe { install_plan(st.th, owner, o.start(), site, Op::CALL, cache) };
        }
        // SAFETY: active thread, still before any effect of the call.
        let rt = unsafe { Rt::from_thread_ref(st.th) };
        if let Some((plan, arity)) = plan
            && let Some(proto) = js_new_prototype(rt, ctor, plan)
        {
            // SAFETY: the constructor, positional binding and prototype are current.
            return unsafe { call::js_new_from_frame(st, o, plan, arity, proto) };
        }
        if let Some((class, init)) = native {
            // SAFETY: the class and its initializer were just resolved.
            return unsafe { js_new_native_call(st, o, class, init) };
        }
    }
    // SAFETY: retain the ordinary native call and its tracing/profiling events.
    unsafe { call::call_from_frame(st, o, o.a(), o.b(), o.c(), Value::NONE) }
}

/// `new C(...)` of a class whose initializer is the native `init` taking `this`: the default
/// allocation, then `init` on the new object (`js_runtime::js_new_native`), the result to A.
///
/// # Safety
/// As `CALL`, generic variant, X fetched; B holds the constructor `class`, the `C - 1`
/// arguments follow it, and `init` is its current initializer.
/// `new ctor(...args)` for a constructor `proxy::constructs` answers for.
///
/// # Safety
/// `th` is published by `slow!` and `args` points at the verified, rooted argument window.
#[cold]
#[inline(never)]
unsafe extern "C" fn js_new_hooked(th: *mut Thread, ctor: Value, args: *const Value, nargs: usize) -> u64 {
    // SAFETY: caller contract.
    let (rt, args) = unsafe { (Rt::from_thread(th), slice::from_raw_parts(args, nargs)) };
    to_abi(js_runtime::proxy::new_hook(rt, ctor, args).map(|constructed| {
        constructed.expect("the hook constructs what `constructs` answers for")
    }))
}

unsafe fn js_new_native_call(st: &mut St, o: impl Operands, class: Gc<Type>, init: Value) -> Ctl {
    let args = st.base.wrapping_add(o.b() + 1);
    let nargs = o.c() - 1;
    let class = Value::heap(abi::Kind::Obj, class.as_ptr());
    let value = slow!(st, o, js_new_native(st.th, class, init, args, nargs));
    // SAFETY: A is a register; a failed construction never overwrites it.
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}

/// [`js_new_native_call`]'s construction.
///
/// # Safety
/// `th` is published by `slow!`; `args` points at `nargs` rooted values of the call window,
/// which also roots `class` and, through it, `init`.
#[cold]
#[inline(never)]
unsafe extern "C" fn js_new_native(
    th: *mut Thread,
    class: Value,
    init: Value,
    args: *const Value,
    nargs: usize,
) -> u64 {
    // SAFETY: caller contract.
    let (rt, args) = unsafe { (Rt::from_thread(th), slice::from_raw_parts(args, nargs)) };
    let class = Gc::<Type>::downcast(class).expect("a class plan");
    to_abi(js_runtime::js_new_native(rt, class, init, args))
}

/// [`js_new_call`]'s construction of an exact Error class from at most a primitive message
/// (`js_runtime::new_plain_error`), which captures the stack of the published frames.
/// `MISSING` leaves the call to the class, nothing done.
///
/// # Safety
/// `th` is published by `slow!`; `args` points at `nargs` rooted values of the call window,
/// which also roots the exception class `class`.
#[cold]
#[inline(never)]
unsafe extern "C" fn js_new_error(th: *mut Thread, class: Value, args: *const Value, nargs: usize) -> u64 {
    // SAFETY: caller contract.
    let (rt, args) = unsafe { (Rt::from_thread(th), slice::from_raw_parts(args, nargs)) };
    let class = Gc::<Type>::downcast(class).expect("an exception class");
    lookup_to_abi(js_runtime::new_plain_error(rt, class, args))
}

/// The live prototype for receiver allocation, or a pure decline.
fn js_new_prototype(rt: &Rt, ctor: Value, plan: JsNewPlan) -> Option<Value> {
    match plan {
        JsNewPlan::Class(..) => Some(Value::NONE),
        JsNewPlan::Function(_) => js_runtime::js_new_function_proto(rt, ctor),
    }
}

/// The `aux` window word of a `NO_SELF` method call site (`Window::NoSelf`).
pub const AUX_NO_SELF: u32 = Window::NoSelf as u32;

/// The `aux` word of a `CALL_NATIVE` site that calls a cached builtin function
/// ([`native_cached`] with this kind).
pub const NATIVE_FUNCTION: u32 = 0;
const NATIVE_CLASS: u32 = 1;
/// The `aux` word of a `CALL_NATIVE` site that constructs a class through `object.__new__`
/// and a Python `__init__` run as a `CONT_INIT` frame (`call::class_from_frame`).
pub const CLASS_PY_INIT: u32 = 2;
const CLASS_ALLOCATE_ONLY: u32 = 3;
/// A one-argument call of the builtin `len` ([`Intrinsic::Len`]): a `NATIVE_FUNCTION` plan
/// whose fast variant answers an exact str, list, tuple or dict inline (see [`intrinsic`]).
pub const NATIVE_LEN: u32 = 4;
/// A one-argument call of the builtin `ord` ([`Intrinsic::Ord`]): a `NATIVE_FUNCTION` plan
/// whose fast variant answers an exact one-character str inline.
pub const NATIVE_ORD: u32 = 5;
/// A one-argument call of the builtin `next` ([`Intrinsic::Next`]): a `NATIVE_FUNCTION` plan
/// whose hit on an exact generator that is not running resumes it in this driver
/// ([`generator::resume_from_call`]), as `ITER_NEXT_GEN` does.
const NATIVE_NEXT: u32 = 6;
/// A two-argument call of the builtin `isinstance` ([`Intrinsic::IsInstance`]): a
/// `NATIVE_FUNCTION` plan whose generic variant answers `typeops::isinstance_quick`'s cases
/// without the native call.
pub const NATIVE_ISINSTANCE: u32 = 7;

/// The inline answer of a `NATIVE_ISINSTANCE` hit for compiled tiers.
///
/// `TRUE`/`FALSE` bits from
/// `typeops::isinstance_quick`, or `MISSING` when only the native body can decide (it then
/// runs as for a `NATIVE_FUNCTION` plan). Allocates nothing and runs no Python.
///
/// # Safety
/// `th` is the running thread.
pub unsafe extern "C" fn isinstance_cached(th: *mut Thread, value: Value, class: Value) -> u64 {
    // SAFETY: caller contract; the check reads types only.
    let rt = unsafe { Rt::from_thread_ref(th) };
    match typeops::isinstance_quick(rt, value, class) {
        Some(true) => Value::TRUE.to_bits(),
        Some(false) => Value::FALSE.to_bits(),
        None => Value::MISSING.to_bits(),
    }
}
/// A call without arguments of a `method-wrapper` of `generator.__next__`
/// ([`Intrinsic::GeneratorNext`]; `step = g.__next__; step()`): the plan caches the slot
/// wrapper, not the per-generator callee, and its hit on a generator that is not running
/// resumes it in this driver as [`NATIVE_NEXT`] does. Anything else the wrapper is bound to,
/// and a generator that cannot be resumed, takes the generic call without a miss.
const NATIVE_GENERATOR_NEXT: u32 = 8;

/// The `JsNew` intrinsic with the class in `R[B]` and its version-guarded JS initializer.
pub const NATIVE_JS_NEW_CLASS: u32 = 9;
const NATIVE_JS_NEW_FUNCTION: u32 = 10;
/// `new C(...)` of a class allocated by default whose initializer is a native taking `this`
/// (`js_runtime::js_native_new_plan`): the class and metatype versions guard the cached
/// initializer, which the hit calls directly on the new object.
const NATIVE_JS_NEW_NATIVE: u32 = 12;
/// A call of the JavaScript control helper ([`Intrinsic::JsControl`]): a `NATIVE_FUNCTION`
/// plan whose hit answers `js_runtime::control_quick`'s operations (a destructured dense
/// array, the array-iteration check) without the native call.
pub const NATIVE_JS_CONTROL: u32 = 11;
/// A call of the JavaScript `catch` helper ([`Intrinsic::JsUnwrapExc`]).
///
/// A `NATIVE_FUNCTION` plan whose fast variant passes an exception of a type it has seen
/// caught through (`js_runtime::unwrap_quick`) without the native call.
pub const NATIVE_JS_UNWRAP: u32 = 13;
/// A call of the JavaScript constructor-result helper ([`Intrinsic::JsConstructorResult`]).
///
/// A `NATIVE_FUNCTION` plan whose fast variant picks the result of a `new` or `super(...)`
/// that cannot throw (`js_runtime::constructor_result_quick`) without the native call.
pub const NATIVE_JS_CONSTRUCTOR_RESULT: u32 = 14;
/// A call of the JavaScript private-name helper (`js_runtime::is_private_helper`) on a member.
///
/// A `NATIVE_FUNCTION` plan whose fast variant reads a private field or method, or checks
/// a brand (`js_runtime::private_quick`), without the native call; its generic variant
/// enters a private getter's frame (`js_runtime::private_getter`), and every other
/// operation calls the helper's body directly ([`native_cached`]).
pub const NATIVE_JS_PRIVATE: u32 = 15;
/// `new C(...)` of a builtin class `js_new` constructs natively
/// (`js_runtime::js_builtin_new_plan`): the class's identity and versions guarded, its
/// direct construction (`construct`) on the arguments after the class; no hook probing,
/// `type.__call__` or `__new__`/`__init__` lookup.
const NATIVE_JS_NEW_BUILTIN: u32 = 16;

/// The inline answer of a three-value [`NATIVE_JS_PRIVATE`] window `args` (selector,
/// receiver, brand) for compiled tiers: a lexical data read or brand check
/// (`js_runtime::private_quick`), or `MISSING` when the instruction must run (a getter's
/// frame, a failed check's `TypeError`). Allocates nothing and runs no JS.
///
/// # Safety
/// `args` points at three readable values.
pub unsafe extern "C" fn private_cached(args: *const Value) -> u64 {
    // SAFETY: caller contract.
    let args = unsafe { slice::from_raw_parts(args, 3) };
    js_runtime::private_quick(args).unwrap_or(Value::MISSING).to_bits()
}

/// The inline answer of a four-value [`NATIVE_JS_PRIVATE`] window `args` (selector,
/// receiver, brand, value) for compiled tiers, as the interpreter's fast variant gives it: a
/// field store or a field or method declaration that needs no native call
/// (`js_runtime::private_quick_write`), or `MISSING` when the helper must run. Allocates
/// nothing and runs no JS; a store into the receiver's own field passes its write barrier.
///
/// # Safety
/// `th` is the running thread and `args` points at four readable values.
pub unsafe extern "C" fn private_write_cached(th: *mut Thread, args: *const Value) -> u64 {
    // SAFETY: caller contract.
    let (rt, args) = unsafe { (Rt::from_thread(th), slice::from_raw_parts(args, 4)) };
    js_runtime::private_quick_write(rt, args).unwrap_or(Value::MISSING).to_bits()
}

/// The inline answer of a [`NATIVE_JS_UNWRAP`] or [`NATIVE_JS_CONSTRUCTOR_RESULT`] call on
/// `args`, or `None` when the helper must run. Reads only.
#[inline(always)]
fn js_helper_quick(rt: &Rt, kind: u32, args: &[Value]) -> Option<Value> {
    match (kind, args) {
        (NATIVE_JS_UNWRAP, &[exc]) => js_runtime::unwrap_quick(rt, exc),
        (NATIVE_JS_CONSTRUCTOR_RESULT, args) => js_runtime::constructor_result_quick(args),
        _ => None,
    }
}

// The `aux` word of the Python forms (`CALL_PY_EXACT`, `CALL_METHOD_PY_EXACT`): the window in
// the low byte, the callee's shape in two flags, the number of trailing defaults to fill
// from bit 16.
const WINDOW_MASK: u32 = 0xff;
/// The callee is an exact `method` whose `__func__` is the cached function; its `__self__`
/// becomes the first argument.
const PY_BOUND: u32 = 1 << 8;
/// The callee is an instance whose type (version in `class_version`) has the cached function
/// as `__call__`; the instance becomes the first argument.
const PY_CALLABLE: u32 = 1 << 9;
/// The callee is an exact resumable function taking the window's values positionally
/// (`call::takes_positionally`): the hit creates its generator directly. Generator
/// expressions make a new function per evaluation, so this guard checks no identity.
const PY_GENERATOR: u32 = 1 << 10;
const DEFAULTS_SHIFT: u32 = 16;

/// Most keyword arguments `CALL_KW_PY_EXACT` permutes (`CallCache::perm`'s length).
const MAX_KEYWORDS: usize = 8;

/// A monomorphic call plan, written to the record by [`install_plan`].
#[derive(Clone, Copy)]
struct Plan {
    form: Op,
    version: u32,
    aux: u32,
    class_version: u32,
    cached: Value,
    init: Value,
    construct: Option<DirectConstruct>,
    perm: [u8; MAX_KEYWORDS],
}

impl Plan {
    /// A plan with no class, `__init__`, constructor or keyword data.
    const fn new(form: Op, version: u32, aux: u32, cached: Value) -> Self {
        Self {
            form,
            version,
            aux,
            class_version: 0,
            cached,
            init: Value::NONE,
            construct: None,
            perm: [0; MAX_KEYWORDS],
        }
    }
}

// On a CALL_METHOD_NATIVE site, the constructor pointer slot carries the native entry
// and the first keyword-permutation byte carries its ABI. Neither slot is otherwise
// used by this opcode. `init` roots the bound receiver (NO_SELF marks an unbound entry).
const METHOD_NO_ARGS: u8 = 1;
const METHOD_ONE_ARG: u8 = 2;
const METHOD_ONE_ARG_FRAME: u8 = 3;
const METHOD_TWO_ARGS: u8 = 4;
const METHOD_POSITIONAL: u8 = 5;
const METHOD_KEYWORDS: u8 = 6;

// Both native forms reserve this ABI byte for the interpreter's stateless argument window.
// Leave `aux` as NATIVE_FUNCTION / AUX_NO_SELF: compiled tiers use those plans for NativeSig.
const NATIVE_TYPED_WINDOW: u8 = 7;
const METHOD_NO_ARGS_FRAME: u8 = 8;
const METHOD_POSITIONAL_FRAME: u8 = 9;

/// A standalone builtin has no defining type and no bound receiver beyond a module.
/// The marker is a hint, not a cached entry: `set_native_def` can replace the definition.
fn typed_window_plan(
    form: Op,
    aux: u32,
    callee: Value,
    def: &MethodDef,
    bound: Value,
) -> Option<Plan> {
    if def.typed_window.is_none()
        || def.js_receiver
        || (!bound.is_none() && Gc::<crate::module::Module>::downcast(bound).is_none())
        || Gc::<NativeFunction>::downcast(callee)?.owner().is_some()
    {
        return None;
    }
    let mut plan = Plan::new(form, 1, aux, callee);
    plan.perm[0] = NATIVE_TYPED_WINDOW;
    Some(plan)
}

fn native_method_plan(
    version: u32,
    aux: u32,
    callee: Value,
    def: &'static MethodDef,
    bound: Value,
    nargs: usize,
) -> Plan {
    let mut plan = Plan::new(Op::CALL_METHOD_NATIVE, version, aux, callee);
    let (MethodKind::Method(native) | MethodKind::ClassMethod(native) | MethodKind::StaticMethod(native)) =
        def.kind
    else {
        return plan;
    };
    // SAFETY: only function-pointer representations are converted here. The handler
    // converts the pointer back to the exact original signature before calling it.
    let (entry, abi) = unsafe {
        match native {
            NativeFn::JsNoArgs(f) => (core::mem::transmute::<_, DirectConstruct>(f), METHOD_NO_ARGS),
            NativeFn::NoArgs(f) if nargs == 0 => {
                (core::mem::transmute::<_, DirectConstruct>(f), METHOD_NO_ARGS)
            }
            NativeFn::NoArgsWithFrameOrigin(f) if nargs == 0 => {
                (core::mem::transmute::<_, DirectConstruct>(f), METHOD_NO_ARGS_FRAME)
            }
            NativeFn::JsOneArg(f) => (core::mem::transmute::<_, DirectConstruct>(f), METHOD_ONE_ARG),
            NativeFn::OneArg(f) if nargs == 1 => {
                (core::mem::transmute::<_, DirectConstruct>(f), METHOD_ONE_ARG)
            }
            NativeFn::OneArgWithFrameOrigin(f) if nargs == 1 => {
                (core::mem::transmute::<_, DirectConstruct>(f), METHOD_ONE_ARG_FRAME)
            }
            NativeFn::JsTwoArgs(f) => (core::mem::transmute::<_, DirectConstruct>(f), METHOD_TWO_ARGS),
            NativeFn::Positional { min, max, f }
                if nargs >= usize::from(min)
                    && (max == NativeFn::VARARGS || nargs <= usize::from(max)) =>
            {
                (core::mem::transmute::<_, DirectConstruct>(f), METHOD_POSITIONAL)
            }
            NativeFn::PositionalWithFrameOrigin { min, max, f }
                if nargs >= usize::from(min)
                    && (max == NativeFn::VARARGS || nargs <= usize::from(max)) =>
            {
                (core::mem::transmute::<_, DirectConstruct>(f), METHOD_POSITIONAL_FRAME)
            }
            NativeFn::Keywords(f) => (core::mem::transmute::<_, DirectConstruct>(f), METHOD_KEYWORDS),
            // Foreign entries take their definition as an additional argument. Arity
            // mismatches also need the existing dispatch to build the right exception.
            _ => return plan,
        }
    };
    plan.construct = Some(entry);
    plan.perm[0] = abi;
    plan.init = bound;
    plan
}

/// Only canonical, still-adaptive sites pay for the cold specialisation attempt.
/// `receiver_type` is the type of a method call's receiver (`Window::SelfArg`).
///
/// # Safety
/// The owner keeps `site` live and `at` is the original call instruction's start.
#[inline(always)]
#[expect(
    clippy::too_many_arguments,
    reason = "the call's sampled facts, passed by value"
)]
unsafe fn sample_call(
    th: *mut Thread,
    owner: Gc<Code>,
    at: *const Ins,
    site: *mut CallCache,
    callee: Value,
    nargs: usize,
    window: Window,
    receiver_type: Option<Gc<Type>>,
) {
    // SAFETY: the site belongs to the live saved caller code.
    if unsafe { (*site).state.counter } < quicken::SPECIALISED {
        // SAFETY: caller contract; this helper never allocates, raises or runs Python.
        unsafe { specialise_call(th, owner, at, site, callee, nargs, window, receiver_type) };
    }
}

/// Installs a monomorphic plan only after successful native completion or Python entry.
///
/// # Safety
/// As `sample_call`. No allocation or Python callback is permitted in this helper.
#[cold]
#[inline(never)]
#[expect(
    clippy::too_many_arguments,
    reason = "the call's sampled facts, passed by value"
)]
unsafe fn specialise_call(
    th: *mut Thread,
    owner: Gc<Code>,
    at: *const Ins,
    site: *mut CallCache,
    callee: Value,
    nargs: usize,
    window: Window,
    receiver_type: Option<Gc<Type>>,
) {
    // SAFETY: this site belongs to owner; no references survive an allocation.
    let state = unsafe { &raw mut (*site).state };
    // SAFETY: quickening metadata operations do not allocate or run Python.
    if !unsafe { quicken::due(state) } {
        return;
    }
    let canonical = if window == Window::Plain {
        Op::CALL
    } else {
        Op::CALL_METHOD
    };
    // SAFETY: th is the active VmThread's Rt prefix; planning only reads.
    let rt = unsafe { Rt::from_thread_ref(th) };
    let mut plan = plan_call(rt, callee, nargs, window, receiver_type);
    if let Some(plan) = &mut plan
        && plan.form == Op::CALL_METHOD_NATIVE
        && plan.aux & AUX_ASYNC_NEXT != 0
        && nargs == 1
    {
        // The verifier assigns each CALL its own cache. The canonical marker never
        // changes, even if a trace later patches the jump in the execution copy.
        // SAFETY: `at` is the first word of this call in the owner's execution copy.
        let pc = unsafe { owner.pc_of(at) };
        let words = owner.canon();
        let first = words[pc as usize];
        let (dst, next) = if first.op_byte() == Op::WIDE as u8 {
            (abi::Wide::new(first, words[pc as usize + 1]).a(), pc + 3)
        } else {
            (first.a(), pc + 2)
        };
        if projected_async_next_marker(&owner, next, dst).is_some() {
            plan.aux |= AUX_PROJECTED_NEXT;
        }
    }
    if let Some(plan) = &mut plan
        && plan.form == Op::CALL_METHOD_NATIVE
        && plan.perm[0] == METHOD_POSITIONAL
        && let Some(void) = descr::native_def(callee).and_then(|def| def.js_void)
        // SAFETY: `at` is the first word of this call in the owner's execution copy.
        && result_dead(&owner, unsafe { owner.pc_of(at) })
    {
        // Nothing reads this site's result: the definition's entry for such calls has the
        // body's signature and takes its place.
        // SAFETY: a function pointer, converted back to this signature by the handler.
        plan.construct = Some(unsafe { core::mem::transmute::<_, DirectConstruct>(void.call) });
    }
    // SAFETY: caller contract.
    unsafe { install_plan(th, owner, at, site, canonical, plan) };
}

/// Whether nothing reads the result of the call instruction at word offset `pc` of `code`:
/// its destination register is not live on entry to the next instruction. False when the
/// code has no liveness analysis.
fn result_dead(code: &Code, pc: u32) -> bool {
    let words = code.canon();
    let first = words[pc as usize];
    let (dst, next) = if first.op_byte() == Op::WIDE as u8 {
        (abi::Wide::new(first, words[pc as usize + 1]).a(), pc + 3)
    } else {
        (first.a(), pc + 2)
    };
    code.live_sets()
        .and_then(|sets| Some(!sets.contains(sets.index_of(next)?, dst as u32)))
        .unwrap_or(false)
}

/// Writes `plan` (poisoned under `--deopt-stress`) and installs its form, or records a
/// failed attempt.
///
/// # Safety
/// As `sample_call`, with the site's state already found `due`.
unsafe fn install_plan(
    th: *mut Thread,
    owner: Gc<Code>,
    at: *const Ins,
    site: *mut CallCache,
    canonical: Op,
    plan: Option<Plan>,
) {
    // SAFETY: the site belongs to the live owner.
    let state = unsafe { &raw mut (*site).state };
    let Some(plan) = plan else {
        // SAFETY: the state is live and the canonical family is unchanged.
        unsafe { quicken::failed(th, state, canonical) };
        return;
    };
    // Every form compares `version` on its hit (the native-function plan's constant 1
    // included), so poisoning it alone makes the installed plan miss.
    // SAFETY: stress poisoning does not allocate.
    let version = if unsafe { quicken::poisoned(th) } {
        quicken::POISON
    } else {
        plan.version
    };
    // SAFETY: the code owns the site; guards are published before the opcode byte.
    unsafe {
        (*site).version = version;
        (*site).aux = plan.aux;
        // Classes and Python functions are held weakly (`CallCache::weak`); natives strongly.
        (*site).weak = plan.class_version != 0 || Gc::<Function>::exact(plan.cached).is_some();
        (*site).cached = plan.cached;
        (*site).class_version = plan.class_version;
        (*site).init = plan.init;
        (*site).construct = plan.construct;
        (*site).perm = plan.perm;
        Rt::from_thread(th).barrier(owner);
        quicken::install(th, at, plan.form, state);
    }
    quicken::plans::installed(plan.form, variant(&plan));
}

/// The plan-statistics label of `plan`'s variant inside its form ([`quicken::plans`]).
fn variant(plan: &Plan) -> &'static str {
    match plan.form {
        Op::CALL_PY_EXACT | Op::CALL_METHOD_PY_EXACT => {
            if plan.aux & PY_GENERATOR != 0 {
                "generator"
            } else if plan.aux & PY_BOUND != 0 {
                "bound"
            } else if plan.aux & PY_CALLABLE != 0 {
                "callable"
            } else if plan.aux >> DEFAULTS_SHIFT != 0 {
                "defaults"
            } else {
                "exact"
            }
        }
        Op::CALL_NATIVE | Op::CALL_METHOD_NATIVE if plan.perm[0] == NATIVE_TYPED_WINDOW => {
            "typed_window"
        }
        Op::CALL_NATIVE => match plan.aux {
            NATIVE_FUNCTION => "function",
            NATIVE_CLASS => "class",
            CLASS_PY_INIT => "class_py_init",
            CLASS_ALLOCATE_ONLY => "class_allocate_only",
            NATIVE_LEN => "len",
            NATIVE_ORD => "ord",
            NATIVE_NEXT => "next",
            NATIVE_ISINSTANCE => "isinstance",
            NATIVE_GENERATOR_NEXT => "generator_next",
            NATIVE_JS_NEW_CLASS => "js_new_class",
            NATIVE_JS_NEW_FUNCTION => "js_new_function",
            NATIVE_JS_NEW_NATIVE => "js_new_native",
            NATIVE_JS_NEW_BUILTIN => "js_new_builtin",
            NATIVE_JS_CONTROL => "js_control",
            NATIVE_JS_UNWRAP => "js_unwrap",
            NATIVE_JS_CONSTRUCTOR_RESULT => "js_constructor_result",
            NATIVE_JS_PRIVATE => "js_private",
            _ => "?",
        },
        Op::CALL_METHOD_NATIVE | Op::CALL_METHOD_LEAF => {
            if plan.aux & AUX_LIST_APPEND != 0 {
                "list_append"
            } else if plan.aux & AUX_GENERATOR_STEP != 0 {
                "generator_step"
            } else if plan.aux & AUX_ASYNC_NEXT != 0 {
                "async_next"
            } else if plan.aux & AUX_MAP_MASK != 0 {
                "map_leaf"
            } else if plan.aux & LEAF_MASK != 0 {
                "js_leaf"
            } else if plan.aux & AUX_EMIT != 0 {
                "emit"
            } else if plan.aux == AUX_NO_SELF {
                "no_self"
            } else {
                "method"
            }
        }
        Op::CALL_BUILTIN_TYPE if plan.construct.is_some() => "construct",
        Op::CALL_BUILTIN_TYPE => "type_of",
        _ if plan.aux & PY_BOUND != 0 => "keywords_bound",
        _ => "keywords",
    }
}

/// The plan for `callee` called with `nargs` values in `window` (receiver included for
/// `Window::SelfArg`). Pure: no allocation, no Python.
fn plan_call(
    rt: &Rt,
    callee: Value,
    nargs: usize,
    window: Window,
    receiver_type: Option<Gc<Type>>,
) -> Option<Plan> {
    let python_form = if window == Window::Plain {
        Op::CALL_PY_EXACT
    } else {
        Op::CALL_METHOD_PY_EXACT
    };
    if let Some(function) = Gc::<Function>::exact(callee) {
        let code = function.code();
        // A class member's plain call takes its `this` from its caller (`call::call_slow`).
        if window == Window::Plain
            && code.is_resumable()
            && call::takes_positionally(&code, nargs)
            && !code.has_flags(CodeFlags::METHOD | CodeFlags::JS_THIS)
            && function.version() != 0
        {
            return Some(Plan::new(
                python_form,
                function.version(),
                PY_GENERATOR | window as u32,
                callee,
            ));
        }
        let arity = if window == Window::SelfArg {
            function.receiver_arity()
        } else {
            function.fast_arity()
        };
        let aux = python_aux(function, arity, nargs)? | window as u32;
        return Some(Plan::new(python_form, function.version(), aux, callee));
    }
    if window != Window::SelfArg
        && let Some((function, flag, class_version)) = python_target(rt, callee)
    {
        // The receiver (`__self__` or the instance) becomes the first argument.
        let aux = python_aux(function, function.receiver_arity(), nargs + 1)? | flag | window as u32;
        return Some(Plan {
            class_version,
            ..Plan::new(python_form, function.version(), aux, function.value(rt))
        });
    }
    match window {
        Window::Plain => plan_plain(rt, callee, nargs),
        Window::NoSelf => match descr::native_entry(callee) {
            // A builtin function reached through a module or class attribute (`math.sin(x)`):
            // a typed window reads the live definition; it must not cache a boxed body.
            Some(NativeEntry::Bound { def, bound }) if long_lived_receiver(bound) => {
                // `Math.floor(x)`: the leaf answers number arguments in place of the call, even
                // for a typed function (`Math.imul`), whose window would convert each call.
                if let Some(leaf) = MathLeaf::plan(def, nargs) {
                    let mut plan = native_method_plan(1, AUX_NO_SELF, callee, def, bound, nargs);
                    plan.perm[MATH_LEAF_PERM] = leaf as u8;
                    plan.form = Op::CALL_METHOD_LEAF;
                    return Some(plan);
                }
                if let Some(plan) = typed_window_plan(Op::CALL_METHOD_NATIVE, AUX_NO_SELF, callee, def, bound) {
                    return Some(plan);
                }
                Some(native_method_plan(1, AUX_NO_SELF, callee, def, bound, nargs))
            }
            _ => None,
        },
        Window::SelfArg => {
            let receiver_type = receiver_type?;
            let version = receiver_type.version.get();
            let (def, defining) = match descr::native_entry(callee) {
                Some(NativeEntry::Unbound { def, owner }) => (def, owner),
                // A JavaScript prototype method (`"a".padStart(8)`): a builtin function that
                // takes the receiver as its first argument and converts it itself. Its
                // identity and the receiver's exact type are the guards; the hit calls its
                // body directly with the window, receiver first.
                Some(NativeEntry::Bound { def, bound })
                    if long_lived_receiver(bound) && def.js_receiver =>
                {
                    return (version != 0).then(|| {
                        let mut plan = native_method_plan(version, window as u32, callee, def, bound, nargs);
                        if nargs >= 2 && crate::emit::is_emit(callee) {
                            plan.aux |= AUX_EMIT;
                            crate::emit::site_init(&mut plan.perm);
                        }
                        if let Some(leaf) = MethodLeaf::plan(rt, receiver_type, def, nargs) {
                            plan.aux |= (leaf as u32) << LEAF_SHIFT;
                            if leaf.calls_nothing() {
                                plan.form = Op::CALL_METHOD_LEAF;
                            }
                        }
                        plan
                    });
                }
                // A class-method descriptor called on a class (a JavaScript static,
                // `Promise.resolve(x)`): the hit checks the class against the owner and
                // calls the body ([`native_method_cached`]), so the plan has no direct entry.
                None if descr::class_method_entry(callee).is_some() => {
                    return (version != 0)
                        .then(|| Plan::new(Op::CALL_METHOD_NATIVE, version, window as u32, callee));
                }
                _ => return None,
            };
            // `list.append(x)` gets the leaf append of `CALL_METHOD_NATIVE` (see there); a
            // `SelfArg` window's `nargs` counts the receiver.
            let leaf = if list::is_append(def, defining) && nargs == 2 {
                AUX_LIST_APPEND | LEAF_LIST_APPEND << LEAF_SHIFT
            } else if nargs == 2
                && def.name == "join"
                && defining.builtin.get() == Some(BuiltinType::Str)
            {
                AUX_STR_JOIN
            } else if matches!(
                (def.intrinsic, nargs),
                (Some(Intrinsic::GeneratorNext), 1) | (Some(Intrinsic::GeneratorSend), 2)
            ) {
                AUX_GENERATOR_STEP
            } else if nargs <= 2 && js_runtime::is_async_generator_next(def) {
                AUX_ASYNC_NEXT
            } else if receiver_type == defining
                && let Some(method) = CollectionMethod::plan(rt, receiver_type, def)
            {
                (method as u32) << MAP_METHOD_SHIFT | (LEAF_COLLECTION + method as u32) << LEAF_SHIFT
            } else {
                0
            };
            // A method descriptor on a receiver of this exact type (its version is unique to
            // it): the hit calls the definition's body without receiver checks.
            (descr::receiver_fits(receiver_type, defining) && version != 0).then(|| {
                let mut plan =
                    native_method_plan(version, window as u32 | leaf, callee, def, Value::NO_SELF, nargs - 1);
                // `list.append` and the Map/Set operations that have a call-free form.
                if leaf & LEAF_MASK != 0 {
                    plan.form = Op::CALL_METHOD_LEAF;
                }
                plan
            })
        }
    }
}

/// The slot wrapper `generator.__next__` when `callee` is a bound method of it (what
/// `g.__next__` evaluates to): the long-lived half of such a callee, which a
/// [`NATIVE_GENERATOR_NEXT`] plan caches.
fn generator_next_wrapper(callee: Value) -> Option<Value> {
    let wrapper = Gc::<BoundMethod>::downcast(callee)?.function();
    matches!(
        descr::native_entry(wrapper),
        Some(NativeEntry::Unbound { def, .. }) if def.intrinsic == Some(Intrinsic::GeneratorNext)
    )
    .then_some(wrapper)
}

/// Whether a plan may hold a native callable bound to `bound` strongly: its receiver is
/// `None`, a module or a class, which live as long as such callables usually do. A method
/// bound to an instance (`getattr(obj, "m")()`, `m = obj.m; m()`) is made per lookup, so its
/// plan would rarely hit again and would keep the instance alive.
fn long_lived_receiver(bound: Value) -> bool {
    bound.is_none()
        || Gc::<crate::module::Module>::downcast(bound).is_some()
        || Gc::<Type>::downcast(bound).is_some()
}

/// The plan of a plain `CALL` of something that is not an exact Python function.
fn plan_plain(rt: &Rt, callee: Value, nargs: usize) -> Option<Plan> {
    if Gc::<NativeFunction>::downcast(callee).is_some() {
        // `len(x)` / `ord(c)`: the fast variant may answer them inline.
        let kind = match descr::native_entry(callee) {
            Some(NativeEntry::Bound { bound, .. }) if !long_lived_receiver(bound) => return None,
            Some(NativeEntry::Bound { def, bound }) => {
                if let Some(plan) =
                    typed_window_plan(Op::CALL_NATIVE, NATIVE_FUNCTION, callee, def, bound)
                {
                    return Some(plan);
                }
                match (def.intrinsic, nargs) {
                    (Some(Intrinsic::Len), 1) => NATIVE_LEN,
                    (Some(Intrinsic::Ord), 1) => NATIVE_ORD,
                    (Some(Intrinsic::Next), 1) => NATIVE_NEXT,
                    (Some(Intrinsic::IsInstance), 2) => NATIVE_ISINSTANCE,
                    (Some(Intrinsic::JsControl), 2 | 3) => NATIVE_JS_CONTROL,
                    (Some(Intrinsic::JsUnwrapExc), 1) => NATIVE_JS_UNWRAP,
                    (Some(Intrinsic::JsConstructorResult), 1..=3) => NATIVE_JS_CONSTRUCTOR_RESULT,
                    (None, 3 | 4) if js_runtime::is_private_helper(def) => NATIVE_JS_PRIVATE,
                    _ => NATIVE_FUNCTION,
                }
            }
            _ => NATIVE_FUNCTION,
        };
        // The nonzero validity word lets stress mode poison the native identity guard.
        return Some(Plan::new(Op::CALL_NATIVE, 1, kind, callee));
    }
    if nargs == 0
        && rt.is_exact(callee, BuiltinType::MethodWrapper)
        && let Some(wrapper) = generator_next_wrapper(callee)
    {
        return Some(Plan::new(
            Op::CALL_NATIVE,
            1,
            NATIVE_GENERATOR_NEXT,
            wrapper,
        ));
    }
    let class = Gc::<Type>::downcast(callee)?;
    let (aux, metatype_version, class_version, init) = match typeops::class_call_plan(rt, class) {
        typeops::ClassCallPlan::PythonInit {
            class_version,
            metatype_version,
            init,
        } => (CLASS_PY_INIT, metatype_version, class_version, init),
        typeops::ClassCallPlan::AllocateOnly {
            class_version,
            metatype_version,
        } => (
            CLASS_ALLOCATE_ONLY,
            metatype_version,
            class_version,
            Value::NONE,
        ),
        typeops::ClassCallPlan::Generic => {
            let metatype_version = class.ty().version.get();
            let class_version = class.version.get();
            if metatype_version == 0
                || class_version == 0
                || !typeops::uses_default_type_call(rt, class)
            {
                return None;
            }
            let construct = typeops::direct_construct(rt, class).map(|construct| {
                if js_runtime::builtin_string_conversion(rt, class) {
                    js_runtime::string_conversion as DirectConstruct
                } else {
                    construct
                }
            });
            // `type(x)` is answered inline (`construct` stays `None`); `type(name, bases,
            // ns)` and every other shape of `type` keep the generic class call.
            let type_of = class == rt.ty(BuiltinType::Type) && nargs == 1;
            if construct.is_some() || type_of {
                return Some(Plan {
                    class_version,
                    construct,
                    ..Plan::new(Op::CALL_BUILTIN_TYPE, metatype_version, 0, callee)
                });
            }
            (NATIVE_CLASS, metatype_version, class_version, Value::NONE)
        }
    };
    Some(Plan {
        class_version,
        init,
        ..Plan::new(Op::CALL_NATIVE, metatype_version, aux, callee)
    })
}

/// The plan-statistics label of a Python plan's receiver path (`PY_BOUND` or `PY_CALLABLE`).
const fn receiver_variant(aux: u32) -> &'static str {
    if aux & PY_BOUND != 0 {
        "bound"
    } else {
        "callable"
    }
}

/// The exact Python function a call of the non-function `callee` runs with a receiver
/// prepended, with the plan flag and the `class_version` guard: an exact `method` bound to
/// one (`f = obj.m; f(x)`), or an instance whose type's `__call__` is one (`obj(x)`).
fn python_target(rt: &Rt, callee: Value) -> Option<(Gc<Function>, u32, u32)> {
    if let Some(bound) = Gc::<BoundMethod>::downcast(callee) {
        // A `method-wrapper` shares the family; its `__func__` is never a Python function.
        return Gc::<Function>::exact(bound.function()).map(|function| (function, PY_BOUND, 0));
    }
    if Gc::<Type>::downcast(callee).is_some() {
        return None;
    }
    let ty = rt.type_of(callee);
    let version = ty.version.get();
    let function = Gc::<Function>::exact(ty.slot(Slot::Call)?)?;
    (version != 0).then_some((function, PY_CALLABLE, version))
}

/// The defaults part of a Python plan's `aux` for `function` receiving `given` positional
/// values, or `None` when the exact path cannot bind them: the function must take plain
/// positional parameters only (`arity`: its fast arity, or its receiver arity when the
/// first value is a receiver), and every parameter past `given` must have a default.
fn python_aux(function: Gc<Function>, arity: u16, given: usize) -> Option<u32> {
    if arity == NO_FAST_ARITY || function.version() == 0 {
        return None;
    }
    let fill = usize::from(arity).checked_sub(given)?;
    // `JavaScript` binds each missing parameter to `undefined` (its default parameters are
    // compiled into the body), never to `__defaults__`: [`enter_exact`] fills those.
    if fill != 0 && !function.code().has_flags(CodeFlags::JS) {
        let defaults = Gc::<Tuple>::downcast(function.defaults())?;
        if tuple::len(defaults) < fill {
            return None;
        }
    }
    Some((fill as u32) << DEFAULTS_SHIFT)
}

/// The `CALL_KW_PY_EXACT` plan: an exact Python function with plain positional parameters
/// whose keyword names (the site's immutable tuple) each name a distinct parameter past the
/// positional arguments, with defaults for every parameter left over. `None` whenever the
/// binder could raise or would collect anything (`*args`, `**kwargs`, keyword-only
/// parameters, positional-only names, unknown names, too many keywords).
fn plan_keywords(callee: Value, kwnames: Value, nargs: usize) -> Option<Plan> {
    // A bound `method` of such a function (`obj.m(k=v)`): its receiver is one more
    // positional argument (`PY_BOUND`).
    let (target, bound) = match Gc::<BoundMethod>::downcast(callee) {
        Some(method) => (method.function(), true),
        None => (callee, false),
    };
    let function = Gc::<Function>::exact(target)?;
    let nargs = nargs + usize::from(bound);
    let names = Gc::<Tuple>::exact(kwnames)?;
    let arity = function.fast_arity();
    let count = tuple::len(names);
    if arity == NO_FAST_ARITY || function.version() == 0 || count > MAX_KEYWORDS {
        return None;
    }
    let arity = usize::from(arity);
    let npos = nargs.checked_sub(count)?;
    // `covered` holds one bit per parameter.
    if npos > arity || arity > 64 {
        return None;
    }
    let code = function.code();
    let mut perm = [0; MAX_KEYWORDS];
    let mut covered = 0_u64;
    for (index, slot_out) in perm.iter_mut().enumerate().take(count) {
        let keyword = tuple::item(names, index);
        let key = Gc::<Str>::downcast(keyword)?;
        let slot = (code.posonly()..arity).find(|&slot| {
            let name = code.slot_name(slot);
            name == keyword || Gc::<Str>::downcast(name).is_some_and(|name| string::eq(name, key))
        })?;
        if slot < npos || covered & (1_u64 << slot) != 0 {
            return None;
        }
        covered |= 1_u64 << slot;
        *slot_out = slot as u8;
    }
    let defaults = Gc::<Tuple>::downcast(function.defaults()).map_or(0, tuple::len);
    let first_default = arity.saturating_sub(defaults);
    if (npos..first_default).any(|slot| covered & (1_u64 << slot) == 0) {
        return None;
    }
    let aux = count as u32 | if bound { PY_BOUND } else { 0 };
    Some(Plan {
        perm,
        ..Plan::new(Op::CALL_KW_PY_EXACT, function.version(), aux, target)
    })
}

// X was fetched to inspect the cache. Rewind only that payload before invoking the
// canonical body; it must consume the same X once and retain the original fault PC.
macro_rules! call_miss {
    ($st:ident, $o:ident, $site:ident, $tail:ident) => {{
        // A miss runs in the generic variant (D8); the X fetch above is local to `st`.
        generic!($st, $o);
        // SAFETY: the verified call has just fetched its X word; the site is live.
        unsafe { $tail($st, $o, $site) }
    }};
}

macro_rules! miss_tails {
    ($(($tail:ident, $canonical:ident)),* $(,)?) => {$(
        #[doc = concat!("A quickened call's miss: counts it, rewinds the X word and runs `", stringify!($canonical), "` once.")]
        ///
        /// Out of line: the canonical body is large and runs only on a miss, so the
        /// quickened forms' generic variants (the hot path of the native call forms) stay
        /// small.
        ///
        /// # Safety
        /// Handler-body contract, in the generic variant; the call's X word was just fetched
        /// and `site` is its live record.
        #[cold]
        #[inline(never)]
        unsafe fn $tail(st: &mut St, o: impl Operands, site: *mut CallCache) -> Ctl {
            // SAFETY: caller contract.
            unsafe {
                quicken::miss(st.th, o.start(), &raw mut (*site).state);
                st.pc = st.pc.sub(1);
                $canonical(st, o)
            }
        }
    )*};
}
miss_tails! {
    (miss_call, CALL),
    (miss_call_method, CALL_METHOD),
    (miss_call_kw, CALL_KW),
}

/// Where the receiver of a Python plan goes before the frame is pushed.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Receiver {
    /// None: the window already holds every argument.
    Absent,
    /// Into the frame's first slot, which is free (a `NO_SELF` method window).
    Slot(Value),
    /// Into the frame's first slot after moving the arguments up by one (a plain window).
    Shift(Value),
}

/// Pushes the `PY` frame of an exact Python function from a quickened call (F2, F7) with no
/// binder and no panic path.
///
/// Places the receiver, fills the `fill` trailing defaults from the function's tuple (with
/// `undefined` for `JavaScript` code, which never binds `__defaults__`), writes
/// the header with the unchecked constructors and continues at the callee's `ENTER` (which
/// checks and clears the rest of the frame). `given` counts the values the frame starts with
/// before the defaults, the receiver included. Past the recursion limit, or when the written
/// words would pass the stack's end: a stack overflow at the call, nothing written.
///
/// # Safety
/// Handler-body contract; X fetched; `func` is an exact Python function with plain
/// positional parameters (fast arity `given + fill`, or receiver arity when the first of the
/// `given` values is a receiver) whose guards hold, so its defaults are a
/// tuple of at least `fill` items unless it is `JavaScript` code; the window starts at
/// `window` in the caller and nothing
/// live sits at or above `window - 4`.
#[inline(always)]
unsafe fn enter_exact(
    st: &mut St,
    o: impl Operands,
    window: usize,
    given: usize,
    func: Value,
    receiver: Receiver,
    fill: usize,
) -> Ctl {
    let base = st.base.wrapping_add(window);
    let total = given + fill;
    // A plain window's arguments are the caller's own slots; anything else writes the
    // callee's first slots, which the callee's ENTER has not yet checked.
    let extra = receiver != Receiver::Absent || fill != 0;
    // SAFETY: `st.th` is the running thread. The existing plain window fits by construction.
    let fits = !extra || base.wrapping_add(total).addr() <= unsafe { (*st.th).stack_end }.addr();
    #[cfg(target_os = "emscripten")]
    // SAFETY: caller contract: an exact function and a complete call window.
    let fits = fits && unsafe {
        frame::entry_fits(st.th, base, frame_function(func).code().framesize().max(total))
    };
    // SAFETY: as above; the depth is counted only when the words fit.
    if !(fits && frame::push_depth(unsafe { &mut *st.th })) {
        let _ = slow!(st, o, recursion_error(st.th, func));
        return Ctl::Raise;
    }
    // SAFETY: caller contract: an exact function; every word written below lies before
    // `base + total`, inside the stack (checked) or the caller's window; nothing allocates
    // before the header is complete.
    unsafe {
        let function = frame_function(func);
        match receiver {
            Receiver::Absent => {}
            Receiver::Slot(value) => base.write(value),
            Receiver::Shift(value) => {
                // Source and destination overlap by all but one slot: move from the top
                // down. Volatile stores keep the few slots inline instead of becoming a
                // `memmove` call, whose stack frame every call handler would pay.
                for index in (1..given).rev() {
                    base.add(index).write_volatile(base.add(index - 1).read());
                }
                base.write(value);
            }
        }
        if fill != 0 && function.code().has_flags(CodeFlags::JS) {
            // `JavaScript`'s missing parameters are `undefined` (`call::bind_js_params`).
            for index in 0..fill {
                base.add(given + index).write_volatile(Value::UNDEFINED);
            }
        } else if fill != 0
            && let Some(defaults) = Gc::<Tuple>::downcast(function.defaults())
        {
            let defaults = tuple::as_slice(&defaults);
            let first = defaults.len() - fill;
            // As above: a handful of defaults, stored inline rather than through `memcpy`.
            for index in 0..fill {
                base.add(given + index)
                    .write_volatile(defaults.as_ptr().add(first + index).read());
            }
        }
        push_frame(st, base, func, function, o.a(), total);
    }
    Ctl::Next
}

/// Writes a `PY` frame header at `base` and makes it the running frame.
///
/// # Safety
/// The frame's parameters are in place, its depth counted; `func` is the exact function
/// `function`, `ret_dst` a caller register and `nargs` at most its fast arity.
#[inline(always)]
unsafe fn push_frame(
    st: &mut St,
    base: *mut Value,
    func: Value,
    function: &Function,
    ret_dst: usize,
    nargs: usize,
) {
    // SAFETY: caller contract; the header words lie in the caller's window (F2). Stack and
    // code addresses are below 2**63 and code words are 4-byte aligned.
    unsafe {
        base.offset(CALLER_BASE_SLOT)
            .write(CallerBase::new_unchecked(st.base).to_value());
        base.offset(RET_SLOT)
            .write(FrameRet::new_unchecked(st.pc, FrameKind::Py).to_value());
        base.offset(FUNC_SLOT).write(func);
        base.offset(INFO_SLOT)
            .write(FrameInfo::new_unchecked(ret_dst as u16, 0, nargs as u16).to_value());
    }
    st.base = base;
    st.kbase = function.kbase();
    st.pc = function.entry();
}

/// The receiver to prepend for a Python plan's other callee shapes (a bound `method` of the
/// cached function, or an instance whose type's `__call__` it is), when their guards hold.
///
/// # Safety
/// `th` is the running thread; `cached` is the plan's exact Python function.
#[inline(always)]
unsafe fn receiver_target(
    th: *mut Thread,
    callee: Value,
    aux: u32,
    cached: Value,
    class_version: u32,
) -> Option<Value> {
    if aux & PY_BOUND != 0 {
        let bound = Gc::<BoundMethod>::downcast(callee)?;
        (bound.function() == cached).then_some(bound.receiver())
    } else if aux & PY_CALLABLE != 0 {
        // SAFETY: the guard reads only the callee's type in the running thread.
        let ty = unsafe { Rt::type_of_thread(th, callee) };
        (ty.version.get() == class_version).then_some(callee)
    } else {
        None
    }
}

/// Whether the `CALL_PY_EXACT` at call site `index` of `owner`, calling the JS async function
/// `function` with `nargs` plain arguments, starts its coroutine in the driver
/// ([`CALL_PY_EXACT`]'s generator plan; a tool or a text recording still declines it). For
/// the JIT's recorder, which then follows the body.
pub fn plain_call_starts_coroutine(
    owner: &Code,
    index: usize,
    function: Gc<Function>,
    nargs: usize,
) -> bool {
    let Some(site) = owner.call_sites().get(index) else {
        return false;
    };
    let code = function.code();
    site.aux & PY_GENERATOR != 0
        && site.aux >> DEFAULTS_SHIFT == 0
        && site.version != quicken::POISON
        && function.fast_arity() == NO_FAST_ARITY
        && code.is_resumable()
        && call::takes_positionally(&code, nargs)
        && !code.has_flags(CodeFlags::METHOD)
        && !code.has_flags(CodeFlags::JS_THIS)
        && code.has_flags(CodeFlags::JS | CodeFlags::COROUTINE)
}

/// `CALL_PY_EXACT`: pushes the frame directly ([`enter_exact`]) for any exact Python
/// function whose fast arity is the argument count, or, under identity and function-version
/// guards, for the cached function filling trailing defaults, a bound `method` of it, or an
/// instance whose type's `__call__` it is.
///
/// The first shape is exactly what the canonical inline path accepts, so a site whose
/// callee varies (a `LOAD_METHOD_POLY` pair) keeps hitting.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn CALL_PY_EXACT(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: X and the callee slot belong to the verified call window.
    let (site, callee) = unsafe {
        let index = st.fetch().bits() as usize;
        (call_site(st, index), st.r(o.b() - 2))
    };
    // SAFETY: the live code owns this cache record; fields are read through the pointer.
    let (version, aux, cached) = unsafe { ((*site).version, (*site).aux, (*site).cached) };
    let nargs = o.c();
    if let Some(function) = Gc::<Function>::exact(callee) {
        let arity = function.fast_arity();
        if arity != NO_FAST_ARITY
            && usize::from(arity) == nargs
            && likely(version != quicken::POISON)
        {
            quicken::plans::taken(Op::CALL_PY_EXACT, "exact");
            // SAFETY: an exact function taking exactly these positional arguments (F7).
            return unsafe { enter_exact(st, o, o.b(), nargs, callee, Receiver::Absent, 0) };
        }
        let fill = (aux >> DEFAULTS_SHIFT) as usize;
        if fill != 0
            && aux & (PY_BOUND | PY_CALLABLE) == 0
            && callee == cached
            && function.version() == version
        {
            quicken::plans::taken(Op::CALL_PY_EXACT, "defaults");
            // SAFETY: identity and version prove the planned arity and defaults.
            return unsafe { enter_exact(st, o, o.b(), nargs, callee, Receiver::Absent, fill) };
        }
        if aux & PY_GENERATOR != 0 && version != quicken::POISON {
            let code = function.code();
            if code.is_resumable()
                && call::takes_positionally(&code, nargs)
                && !code.has_flags(CodeFlags::METHOD | CodeFlags::JS_THIS)
            {
                quicken::plans::taken(Op::CALL_PY_EXACT, "generator");
                if code.has_flags(CodeFlags::JS | CodeFlags::COROUTINE)
                    && o.b() >= abi::FRAME_HEADER_SLOTS
                {
                    generic!(st, o);
                    if let Some(ctl) = unsafe { call::start_js_coroutine(st, o, function, None, o.b(), nargs) } {
                        return ctl;
                    }
                }
                let args = st.base.wrapping_add(o.b());
                let value = slow!(
                    st,
                    o,
                    call::generator_from_window(st.th, callee, args, nargs)
                );
                // SAFETY: A is a register; a failed creation never overwrites it.
                unsafe { st.w(o.a(), value) };
                return Ctl::Next;
            }
        }
    } else if aux & (PY_BOUND | PY_CALLABLE) != 0 {
        // SAFETY: running thread; `cached` is that plan's function; the record is live.
        let receiver =
            unsafe { receiver_target(st.th, callee, aux, cached, (*site).class_version) };
        if let Some(receiver) = receiver
            // SAFETY: the shape guard proved `cached` live (the bound method's function, or
            // the live type's `__call__` while its version holds): the record holds it weakly.
            && likely(unsafe { frame_function(cached) }.version() == version)
        {
            quicken::plans::taken(Op::CALL_PY_EXACT, receiver_variant(aux));
            let fill = (aux >> DEFAULTS_SHIFT) as usize;
            // SAFETY: the guards prove the planned arity (receiver included) and defaults.
            return unsafe {
                enter_exact(
                    st,
                    o,
                    o.b(),
                    nargs + 1,
                    cached,
                    Receiver::Shift(receiver),
                    fill,
                )
            };
        }
    }
    call_miss!(st, o, site, miss_call)
}

/// `CALL_METHOD_PY_EXACT`: the window layout recorded at specialisation (`NO_SELF` or a
/// receiver), then as [`CALL_PY_EXACT`]: any exact function of the window's arity, the
/// cached one filling defaults, or (`NO_SELF` only) a bound `method` of it or an instance
/// whose type's `__call__` it is, its receiver written into the free `NO_SELF` slot.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn CALL_METHOD_PY_EXACT(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: the verified method window contains both callee and receiver slots.
    let (site, callee, no_self) = unsafe {
        let index = st.fetch().bits() as usize;
        (
            call_site(st, index),
            st.r(o.b() - 2),
            st.r(o.b()).is_no_self(),
        )
    };
    // SAFETY: the live code owns the record; fields are read through the pointer.
    let (version, aux, cached) = unsafe { ((*site).version, (*site).aux, (*site).cached) };
    if no_self == (aux & WINDOW_MASK == Window::NoSelf as u32) {
        let window = o.b() + usize::from(no_self);
        let nargs = o.c() + usize::from(!no_self);
        if let Some(function) = Gc::<Function>::exact(callee) {
            // A receiver in the window is the first parameter (`this` of `JS_THIS` code).
            let arity = if no_self { function.fast_arity() } else { function.receiver_arity() };
            if arity != NO_FAST_ARITY
                && usize::from(arity) == nargs
                && likely(version != quicken::POISON)
            {
                quicken::plans::taken(Op::CALL_METHOD_PY_EXACT, "exact");
                // SAFETY: an exact function taking exactly the window's values (F6, F7).
                return unsafe { enter_exact(st, o, window, nargs, callee, Receiver::Absent, 0) };
            }
            let fill = (aux >> DEFAULTS_SHIFT) as usize;
            if fill != 0
                && aux & (PY_BOUND | PY_CALLABLE) == 0
                && callee == cached
                && likely(function.version() == version)
            {
                quicken::plans::taken(Op::CALL_METHOD_PY_EXACT, "defaults");
                // SAFETY: identity and version prove the planned arity and defaults.
                return unsafe {
                    enter_exact(st, o, window, nargs, callee, Receiver::Absent, fill)
                };
            }
        } else if no_self && aux & (PY_BOUND | PY_CALLABLE) != 0 {
            // SAFETY: running thread; `cached` is that plan's function.
            let receiver =
                unsafe { receiver_target(st.th, callee, aux, cached, (*site).class_version) };
            if let Some(receiver) = receiver
                // SAFETY: the shape guard proved `cached` live (see `CALL_PY_EXACT`).
                && likely(unsafe { frame_function(cached) }.version() == version)
            {
                quicken::plans::taken(Op::CALL_METHOD_PY_EXACT, receiver_variant(aux));
                let fill = (aux >> DEFAULTS_SHIFT) as usize;
                // SAFETY: the receiver takes the free NO_SELF slot at B; the guards prove
                // the planned arity (receiver included) and defaults.
                return unsafe {
                    enter_exact(
                        st,
                        o,
                        o.b(),
                        o.c() + 1,
                        cached,
                        Receiver::Slot(receiver),
                        fill,
                    )
                };
            }
        }
    }
    call_miss!(st, o, site, miss_call_method)
}

/// `CALL_KW_PY_EXACT`: the cached Python function (identity and version guards; the
/// keyword names are the site's immutable tuple) entered without the binder: the keyword
/// values move to the parameter slots of the cached permutation, defaults fill the rest.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn CALL_KW_PY_EXACT(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: X and the callee slot belong to the verified call window.
    let (site, callee) = unsafe {
        let index = st.fetch().bits() as usize;
        (call_site(st, index), st.r(o.b() - 2))
    };
    // SAFETY: the live code owns the record; fields are read through the pointer.
    let (version, aux, cached) = unsafe { ((*site).version, (*site).aux, (*site).cached) };
    // `Some(receiver)`: the callee is the cached function (no receiver) or, for a `PY_BOUND`
    // plan, a bound `method` of it.
    let receiver = if aux & PY_BOUND == 0 {
        (callee == cached).then_some(None)
    } else {
        Gc::<BoundMethod>::downcast(callee)
            .filter(|bound| bound.function() == cached)
            .map(|bound| Some(bound.receiver()))
    };
    if let Some(receiver) = receiver {
        // SAFETY: a keyword plan caches an exact function, proven live by the identity
        // guard (the callee itself, or the bound method's `__func__`).
        let function = unsafe { frame_function(cached) };
        if function.version() == version {
            // SAFETY: the live record; the plan's permutation is immutable while installed.
            let perm = unsafe { (*site).perm };
            quicken::plans::taken(
                Op::CALL_KW_PY_EXACT,
                if receiver.is_some() {
                    "keywords_bound"
                } else {
                    "keywords"
                },
            );
            let count = (aux & WINDOW_MASK) as usize;
            // SAFETY: identity and version prove the planned signature and permutation.
            return unsafe { enter_keywords(st, o, cached, count, perm, receiver) };
        }
    }
    call_miss!(st, o, site, miss_call_kw)
}

/// The frame push of [`CALL_KW_PY_EXACT`]: copies the `count` keyword values aside, moves
/// the positional values up one slot behind a `receiver`, writes the defaults of the
/// parameters from the first keyword position on, then each keyword value into its
/// parameter slot.
///
/// # Safety
/// As [`enter_exact`]; `func` passed [`plan_keywords`] for this site (with a receiver
/// exactly when the plan is `PY_BOUND`) and is unchanged.
#[inline(always)]
unsafe fn enter_keywords(
    st: &mut St,
    o: impl Operands,
    func: Value,
    count: usize,
    perm: [u8; MAX_KEYWORDS],
    receiver: Option<Value>,
) -> Ctl {
    // SAFETY: caller contract: an exact function.
    let function = unsafe { frame_function(func) };
    let arity = usize::from(function.fast_arity());
    let given = o.c() - count;
    let base = st.base.wrapping_add(o.b());
    // SAFETY: `st.th` is the running thread.
    let stack_end = unsafe { (*st.th).stack_end };
    let fits = base.wrapping_add(arity).addr() <= stack_end.addr();
    #[cfg(target_os = "emscripten")]
    // SAFETY: `st.th` is the running thread, and the base is at the checked window.
    let fits = fits && unsafe {
        frame::entry_fits(st.th, base, function.code().framesize().max(arity))
    };
    // SAFETY: as above; the depth is counted only when the parameters fit.
    if !(fits && frame::push_depth(unsafe { &mut *st.th })) {
        let _ = slow!(st, o, recursion_error(st.th, func));
        return Ctl::Raise;
    }
    let mut values = [Value::NONE; MAX_KEYWORDS];
    // SAFETY: the window holds `npos + count` values; every slot written lies below
    // `base + arity` (checked); nothing allocates before the header is complete.
    unsafe {
        base.add(given)
            .copy_to_nonoverlapping(values.as_mut_ptr(), count);
        let npos = if let Some(receiver) = receiver {
            // Overlapping by all but one slot: moved from the top down, inline (no
            // `memmove` call), as `enter_exact` does.
            for index in (1..=given).rev() {
                base.add(index).write_volatile(base.add(index - 1).read());
            }
            base.write(receiver);
            given + 1
        } else {
            given
        };
        if let Some(defaults) = Gc::<Tuple>::downcast(function.defaults()) {
            let defaults = tuple::as_slice(&defaults);
            let start = npos.max(arity.saturating_sub(defaults.len()));
            base.add(start).copy_from_nonoverlapping(
                defaults.as_ptr().add(start + defaults.len() - arity),
                arity - start,
            );
        }
        for (&value, &slot) in values.iter().zip(&perm).take(count) {
            base.add(usize::from(slot)).write(value);
        }
        push_frame(st, base, func, function, o.a(), arity);
    }
    Ctl::Next
}

/// `CALL_NATIVE`: a builtin function by identity, or a class whose versions match the plan
/// (`CONT_INIT` plans, or the generic `type.__call__`).
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn CALL_NATIVE(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: X and the call window were verified.
    let (site, callee) = unsafe {
        let index = st.fetch().bits() as usize;
        (call_site(st, index), st.r(o.b() - 2))
    };
    // SAFETY: the code owns the record.
    let cache = unsafe { *site };
    // A private field, method or brand check read inline; a private getter runs as a frame.
    // First, and not cold: every `#field` read and write of JS class code is such a call.
    // The plan's callee is the private helper, which no adapter or other plan below takes.
    if cache.aux == NATIVE_JS_PRIVATE && callee == cache.cached && cache.version != quicken::POISON {
        // SAFETY: B..B+C is the verified argument window of this call; both answers only
        // read, and the runtime borrow ends with them.
        let args =
            unsafe { slice::from_raw_parts(st.base.wrapping_add(o.b()).cast_const(), o.c()) };
        let quick = js_runtime::private_quick(args).or_else(|| {
            // SAFETY: `st.th` is the running runtime; the stores allocate nothing.
            js_runtime::private_quick_write(unsafe { Rt::from_thread_ref(st.th) }, args)
        });
        if let Some(value) = quick {
            quicken::plans::taken(Op::CALL_NATIVE, "js_private");
            // SAFETY: A is a verified register.
            unsafe { st.w(o.a(), value) };
            return Ctl::Next;
        }
        generic!(st, o);
        if let Some((getter, takes_receiver)) = js_runtime::private_getter(args) {
            quicken::plans::taken(Op::CALL_NATIVE, "js_private_getter");
            let receiver = [args[1]];
            let inputs: &[Value] = if takes_receiver { &receiver } else { &[] };
            // SAFETY: the getter's exact arity is `inputs.len()`; the call is one
            // instruction whose X word was fetched.
            return unsafe {
                frame::enter_py_above(st, o, getter, inputs, AfterCall::Write(o.a()))
            };
        }
    }
    // SAFETY: the X word is fetched and the plain argument window was verified.
    if let Some(ctl) = unsafe { enter_function_adapter(st, o, callee, false) } {
        return ctl;
    }
    // The JS plans below are tested in their own `aux` branches, cold for Python's calls.
    if matches!(cache.aux, NATIVE_JS_NEW_CLASS | NATIVE_JS_NEW_FUNCTION | NATIVE_JS_NEW_NATIVE | NATIVE_JS_NEW_BUILTIN) {
        cold_path();
        if cache.aux == NATIVE_JS_NEW_CLASS
            // SAFETY: the X word was fetched; the window is verified.
            && let Some(ctl) = unsafe { js_new_class_quick(st, o, callee, &cache) }
        {
            return ctl;
        }
        generic!(st, o);
        // SAFETY: the X word was fetched and this call site is live.
        return unsafe { js_new_cached(st, o, site, callee, cache) };
    }
    // `len(x)` / `ord(c)` on an exact builtin argument: answer in the fast variant.
    if (cache.aux == NATIVE_LEN || cache.aux == NATIVE_ORD)
        && callee == cache.cached
        && cache.version != quicken::POISON
        // SAFETY: B is the verified first argument of the one-argument window.
        && let Some(value) = intrinsic(cache.aux, unsafe { st.r(o.b()) })
    {
        quicken::plans::taken(
            Op::CALL_NATIVE,
            if cache.aux == NATIVE_LEN {
                "len"
            } else {
                "ord"
            },
        );
        // SAFETY: A is a verified register.
        unsafe { st.w(o.a(), value) };
        return Ctl::Next;
    }
    // A JS `catch` entry receiving an exception of a type it saw caught as it is, or a
    // constructor result that cannot throw.
    if cache.aux == NATIVE_JS_UNWRAP || cache.aux == NATIVE_JS_CONSTRUCTOR_RESULT {
        cold_path();
        if callee == cache.cached
            && cache.version != quicken::POISON
            // SAFETY: B..B+C is the verified argument window of this call; the answer only
            // reads, and the runtime borrow ends with it.
            && let Some(value) = unsafe {
                let args = slice::from_raw_parts(st.base.wrapping_add(o.b()).cast_const(), o.c());
                js_helper_quick(Rt::from_thread_ref(st.th), cache.aux, args)
            }
        {
            quicken::plans::taken(Op::CALL_NATIVE, "js_helper");
            // SAFETY: A is a verified register.
            unsafe { st.w(o.a(), value) };
            return Ctl::Next;
        }
    }
    // A JS control call answered inline (`js_runtime::control_quick`: an array destructured
    // by direct indexing, the array-iteration check). Every other operation calls the helper.
    if cache.aux == NATIVE_JS_CONTROL {
        cold_path();
        if callee == cache.cached && cache.version != quicken::POISON {
            // SAFETY: B..B+C is the verified argument window of this call; the answer only
            // reads, and the runtime borrow ends with it.
            let quick = unsafe {
                let args = slice::from_raw_parts(st.base.wrapping_add(o.b()).cast_const(), o.c());
                js_runtime::control_quick(Rt::from_thread_ref(st.th), args)
            };
            if let Some(value) = quick {
                quicken::plans::taken(Op::CALL_NATIVE, "js_control");
                // SAFETY: A is a verified register.
                unsafe { st.w(o.a(), value) };
                return Ctl::Next;
            }
        }
    }
    // `next(g)` of an exact generator that can be resumed: its frame runs in this driver, a
    // yield writes A and falls through, a return raises `StopIteration` at this call. A
    // running generator takes the native body (`ValueError`), a finished one raises there.
    // Under tracing or monitoring the native body runs, so `c_call`/`c_return` pair up.
    // Each test sits in its own `aux` branch, laid out away from the bail every other plan
    // takes (without the hint the guards were evaluated branch-free on every native call).
    if cache.aux == NATIVE_NEXT {
        cold_path();
        if callee == cache.cached
            && cache.version != quicken::POISON
            // SAFETY: `st.th` is the running thread; only a plain field is read.
            && !unsafe { VmThread::from_thread(st.th) }.tracing_active()
            // SAFETY: B is the verified first argument of the one-argument window.
            && let Some(object) = AnyGen::downcast(unsafe { st.r(o.b()) })
            && object.kind() == GenKind::Generator
            && matches!(object.state(), GenState::Created | GenState::Suspended)
        {
            quicken::plans::taken(Op::CALL_NATIVE, "next");
            // SAFETY: the X word was fetched; the state allows a resume with `None`.
            return unsafe { generator::resume_from_call(st, o, object, Value::NONE, o.a()) };
        }
    }
    // `step()` with `step = g.__next__`: the same resume, the generator read from the
    // bound method (immutable, so the cached slot wrapper proves what the call runs).
    let stepped = if cache.aux == NATIVE_GENERATOR_NEXT {
        cold_path();
        let fits = cache.version != quicken::POISON
            && Gc::<BoundMethod>::downcast(callee)
                .is_some_and(|bound| bound.function() == cache.cached);
        if fits
            // SAFETY: `st.th` is the running thread; only a plain field is read.
            && !unsafe { VmThread::from_thread(st.th) }.tracing_active()
            && let Some(object) = Gc::<BoundMethod>::downcast(callee)
                .and_then(|bound| AnyGen::downcast(bound.receiver()))
            && object.kind() == GenKind::Generator
            && matches!(object.state(), GenState::Created | GenState::Suspended)
        {
            quicken::plans::taken(Op::CALL_NATIVE, "generator_next");
            // SAFETY: the X word was fetched; the state allows a resume with `None`.
            return unsafe { generator::resume_from_call(st, o, object, Value::NONE, o.a()) };
        }
        fits
    } else {
        false
    };
    if cache.perm[0] == NATIVE_TYPED_WINDOW
        && callee == cache.cached
        && cache.version != quicken::POISON
    {
        // SAFETY: callee identity and the validity word pin the sampled plain window.
        return unsafe { call_typed_window(st, o, callee, Op::CALL_NATIVE) };
    }
    generic!(st, o);
    if stepped {
        cold_path();
        // A running or finished generator, another receiver, or tracing: the generic call
        // raises and reports as the native body does. The plan still fits the callee.
        // SAFETY: as `call_miss!`: the X word is rewound for the canonical body, which
        // fetches it once; no miss is counted.
        return unsafe {
            st.pc = st.pc.sub(1);
            CALL(st, o)
        };
    }
    // Under tracing or monitoring the native body runs, so `c_call`/`c_return` pair up.
    if cache.aux == NATIVE_ISINSTANCE
        && callee == cache.cached
        && cache.version != quicken::POISON
        // SAFETY: `st.th` is the running thread; only a plain field is read.
        && likely(!unsafe { VmThread::from_thread(st.th) }.tracing_active())
    {
        // SAFETY: B and B+1 are the verified arguments of the two-argument window; the
        // check reads types only and the runtime borrow ends with it.
        let found = unsafe {
            typeops::isinstance_quick(Rt::from_thread_ref(st.th), st.r(o.b()), st.r(o.b() + 1))
        };
        if let Some(found) = found {
            quicken::plans::taken(Op::CALL_NATIVE, "isinstance");
            // SAFETY: A is a verified register.
            unsafe { st.w(o.a(), if found { Value::TRUE } else { Value::FALSE }) };
            return Ctl::Next;
        }
    }
    if callee == cache.cached {
        // A builtin function is checked first: its plan needs no class downcast.
        let (valid, class) = if cache.aux == NATIVE_FUNCTION
            || cache.aux == NATIVE_LEN
            || cache.aux == NATIVE_ORD
            || cache.aux == NATIVE_NEXT
            || cache.aux == NATIVE_ISINSTANCE
            || cache.aux == NATIVE_JS_CONTROL
            || cache.aux == NATIVE_JS_UNWRAP
            || cache.aux == NATIVE_JS_CONSTRUCTOR_RESULT
            || cache.aux == NATIVE_JS_PRIVATE
        {
            (cache.version != quicken::POISON, None)
        } else {
            // A class plan caches a class; the downcast only re-proves it, so no panic path.
            let class = Gc::<Type>::downcast(callee);
            let valid = class.is_some_and(|class| {
                class.ty().version.get() == cache.version
                    && class.version.get() == cache.class_version
            });
            (valid, class)
        };
        if likely(valid) {
            if let Some(class) = class
                && (cache.aux == CLASS_PY_INIT || cache.aux == CLASS_ALLOCATE_ONLY)
            {
                let init = (cache.aux == CLASS_PY_INIT).then_some(cache.init);
                quicken::plans::taken(
                    Op::CALL_NATIVE,
                    if init.is_some() {
                        "class_py_init"
                    } else {
                        "class_allocate_only"
                    },
                );
                // SAFETY: both versions validate the cached object.__new__/init plan.
                return unsafe {
                    call::class_from_frame(st, o, o.a(), o.b(), o.c(), Value::NONE, class, init)
                };
            }
            let args = st.base.wrapping_add(o.b());
            let value = slow!(st, o, native_cached(st.th, callee, args, o.c(), cache.aux));
            // SAFETY: A is a register; a failed native call never overwrites it.
            unsafe { st.w(o.a(), value) };
            return Ctl::Next;
        }
    }
    call_miss!(st, o, site, miss_call)
}

/// Attempts a pure native entry without publishing the frame or copying the registers.
/// On a decline, use the *current* boxed definition so its language-specific coercions,
/// arity handling and exceptions remain authoritative.
///
/// # Safety
/// X was fetched. `form` is the guarded plain or `NO_SELF` native call at this site.
#[inline(always)]
unsafe fn call_typed_window(st: &mut St, o: impl Operands, callee: Value, form: Op) -> Ctl {
    let method = form == Op::CALL_METHOD_NATIVE;
    let first = o.b() + usize::from(method);
    // `set_native_def` can replace a definition without changing callee identity. Read the
    // current entry rather than caching either its kernel or its boxed fallback.
    // SAFETY: the handler owns the running thread and the verified positional window.
    if !unsafe { VmThread::from_thread_ref(st.th) }.tracing_active()
        && let Some(NativeEntry::Bound { def, .. }) = descr::native_entry(callee)
        && !def.js_receiver
        && let Some(window) = def.typed_window
        // SAFETY: a plain window starts at B, a NO_SELF window at B+1; both contain C values.
        && let Some(value) =
            (window.call)(unsafe { slice::from_raw_parts(st.base.add(first), o.c()) })
    {
        quicken::plans::taken(form, "typed_window");
        // SAFETY: A is a verified register, written only after the window is consumed.
        unsafe { st.w(o.a(), value) };
        return Ctl::Next;
    }

    generic!(st, o);
    // SAFETY: the unchanged window still holds all boxed arguments and the current callee.
    unsafe {
        if method {
            call::call_method_from_frame(st, o, o.a(), o.b(), o.c(), Value::NONE)
        } else {
            call::call_from_frame(st, o, o.a(), o.b(), o.c(), Value::NONE)
        }
    }
}

/// `new C(...)` of the cached JS class in either variant: the plan's guards, the receiver from
/// the heap's charged grant (`instance::try_new_granted`, which cannot collect) and the
/// constructor's `CONT_JS_NEW` frame, with no call staging. `None` before any effect when a
/// guard fails, the constructor has no exact positional arity, the frame or depth does not fit
/// or the grant is empty: [`js_new_cached`] then constructs (or raises) in the generic variant.
///
/// # Safety
/// As `CALL_NATIVE`, with its X word fetched; `cache` is the site's `NATIVE_JS_NEW_CLASS` plan.
#[inline(always)]
unsafe fn js_new_class_quick(
    st: &mut St,
    o: impl Operands,
    intrinsic: Value,
    cache: &CallCache,
) -> Option<Ctl> {
    // SAFETY: the running VM and verified argument window are live.
    let (vm, ctor) = unsafe { (VmThread::from_thread_ref(st.th), st.r(o.b())) };
    if ctor != cache.cached
        || cache.version == quicken::POISON
        || intrinsic != vm.intrinsic(compiler::Intrinsic::JsNew)
        || vm.tracing_active()
    {
        return None;
    }
    let class = Gc::<Type>::downcast(ctor)?;
    if class.version.get() != cache.class_version || class.ty().version.get() != cache.version {
        return None;
    }
    // Live: the current class holds its initializer. A fast arity proves it linked, fixed
    // positional, non-resumable and without `arguments` or `JS_THIS` (`JsNewPlan::arity`).
    let init = Gc::<Function>::exact(cache.init)?;
    let arity = init.fast_arity();
    let code = init.code();
    if arity == NO_FAST_ARITY || arity == 0 || init.version() == 0 || !code.has_flags(CodeFlags::JS) {
        return None;
    }
    let arity = usize::from(arity);
    let window = o.b();
    let target = st.base.wrapping_add(window + 2);
    // SAFETY: `st.th` is the running thread.
    let th = unsafe { &*st.th };
    let room = th.stack_end.addr().saturating_sub(target.addr()) / size_of::<Value>();
    if code.framesize() + abi::FRAME_HEADER_SLOTS > room || th.depth >= th.recursion_limit() {
        return None;
    }
    // SAFETY: the running thread; the grant runs no code and cannot collect.
    let instance = objects::instance::try_new_granted(unsafe { Rt::from_thread(st.th) }, class)?;
    quicken::plans::taken(Op::CALL_NATIVE, "js_new_class");
    let args = st.base.wrapping_add(window + 1);
    let copy = (o.c() - 1).min(arity - 1);
    // SAFETY: the complete frame fits; the source is the call window, which nothing has
    // written; the receiver needs no root until the frame (and `R[B-3]`) holds it, and
    // nothing below can collect.
    unsafe {
        core::ptr::copy(args, target.add(1), copy);
        target.write(instance);
        for index in 1 + copy..arity {
            target.add(index).write(Value::UNDEFINED);
        }
        let func = Value::heap(abi::Kind::Func, init.as_ptr());
        Some(frame::enter_cont_construct(
            st,
            o,
            o.a(),
            window,
            0,
            func,
            instance,
            frame::CONT_JS_NEW,
        ))
    }
}

/// The quickened `JsNew` path. A changed class or function version misses before using a weak
/// cached body. A missing or effectful prototype lookup simply takes the generic native call.
///
/// # Safety
/// As `CALL_NATIVE`, with its X word fetched.
#[cold]
#[inline(never)]
unsafe fn js_new_cached(
    st: &mut St,
    o: impl Operands,
    site: *mut CallCache,
    intrinsic: Value,
    cache: CallCache,
) -> Ctl {
    // SAFETY: the running VM and verified argument window are live.
    let (vm, ctor) = unsafe { (VmThread::from_thread_ref(st.th), st.r(o.b())) };
    if intrinsic == vm.intrinsic(compiler::Intrinsic::JsNew)
        && ctor == cache.cached
        && cache.version != quicken::POISON
    {
        if cache.aux == NATIVE_JS_NEW_BUILTIN {
            let class = Gc::<Type>::downcast(ctor).filter(|class| {
                class.version.get() == cache.class_version && class.ty().version.get() == cache.version
            });
            if let (Some(class), Some(construct)) = (class, cache.construct) {
                if vm.tracing_active() {
                    // SAFETY: retain the ordinary native call and its tracing events.
                    return unsafe { call::call_from_frame(st, o, o.a(), o.b(), o.c(), Value::NONE) };
                }
                quicken::plans::taken(Op::CALL_NATIVE, "js_new_builtin");
                // The arguments follow the constructor in the window.
                let args = st.base.wrapping_add(o.b() + 1);
                // SAFETY: identity and versions pin the class's construction; the window holds
                // its `C - 1` arguments.
                let value = slow!(st, o, construct_cached(st.th, class, args, o.c() - 1, construct));
                // SAFETY: A is a register; a failed construction never overwrites it.
                unsafe { st.w(o.a(), value) };
                return Ctl::Next;
            }
            return call_miss!(st, o, site, miss_call);
        }
        if cache.aux == NATIVE_JS_NEW_NATIVE {
            let class = Gc::<Type>::downcast(ctor).filter(|class| {
                class.version.get() == cache.class_version && class.ty().version.get() == cache.version
            });
            if let Some(class) = class {
                if vm.tracing_active() {
                    // SAFETY: retain the ordinary native call and its tracing events.
                    return unsafe { call::call_from_frame(st, o, o.a(), o.b(), o.c(), Value::NONE) };
                }
                quicken::plans::taken(Op::CALL_NATIVE, "js_new_native");
                // SAFETY: identity and versions pin the class's allocation and initializer.
                return unsafe { js_new_native_call(st, o, class, cache.init) };
            }
            return call_miss!(st, o, site, miss_call);
        }
        let plan = if cache.aux == NATIVE_JS_NEW_CLASS {
            Gc::<Type>::downcast(ctor)
                .filter(|class| {
                    class.version.get() == cache.class_version
                        && class.ty().version.get() == cache.version
                })
                .and_then(|class| {
                    Gc::<Function>::exact(cache.init).map(|init| JsNewPlan::Class(class, init))
                })
        } else {
            Gc::<Function>::exact(ctor)
                .filter(|func| func.version() == cache.version)
                .map(JsNewPlan::Function)
        };
        if let Some(plan) = plan {
            if !vm.tracing_active()
                && let Some(arity) = plan.arity()
                && let Some(proto) = js_new_prototype(&vm.rt, ctor, plan)
            {
                quicken::plans::taken(
                    Op::CALL_NATIVE,
                    if cache.aux == NATIVE_JS_NEW_CLASS {
                        "js_new_class"
                    } else {
                        "js_new_function"
                    },
                );
                // SAFETY: identity, versions, signature, and prototype are current.
                return unsafe { call::js_new_from_frame(st, o, plan, arity, proto) };
            }
            // SAFETY: retain the ordinary native call and its tracing/profiling events.
            return unsafe { call::call_from_frame(st, o, o.a(), o.b(), o.c(), Value::NONE) };
        }
    }
    call_miss!(st, o, site, miss_call)
}

/// The inline result of a `NATIVE_LEN` / `NATIVE_ORD` call on `argument`: `len` of an exact
/// str, list, tuple or dict, or `ord` of an exact one-character str, exactly as the builtins'
/// bodies compute them; `None` for any other argument (the body decides).
#[inline(always)]
fn intrinsic(kind: u32, argument: Value) -> Option<Value> {
    if kind == NATIVE_ORD {
        let point = string::single_code_point(Gc::<Str>::exact(argument)?)?;
        return Value::int(i64::from(point));
    }
    let length = if let Some(text) = Gc::<Str>::exact(argument) {
        string::len(text)
    } else if let Some(items) = Gc::<List>::exact(argument) {
        list::len(items)
    } else if let Some(items) = Gc::<Tuple>::exact(argument) {
        tuple::len(items)
    } else {
        dict::len(Gc::<Dict>::exact(argument)?)
    };
    Value::int(length as i64)
}

/// `CALL_BUILTIN_TYPE`: a class (identity, class and metatype versions) constructed through
/// its direct native entry (`typeops::direct_construct`) on the argument window: no
/// `type.__call__`, no `__new__`/`__init__` lookup, no argument tuple; or `type(x)`
/// answered inline.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn CALL_BUILTIN_TYPE(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: X and the call window were verified.
    let (site, callee) = unsafe {
        let index = st.fetch().bits() as usize;
        (call_site(st, index), st.r(o.b() - 2))
    };
    // SAFETY: the live code owns the record; fields are read through the pointer.
    let (cached, version, class_version, construct) = unsafe {
        (
            (*site).cached,
            (*site).version,
            (*site).class_version,
            (*site).construct,
        )
    };
    if likely(callee == cached)
        && let Some(class) = Gc::<Type>::downcast(callee)
        && class.version.get() == class_version
        && class.ty().version.get() == version
    {
        if let Some(construct) = construct {
            quicken::plans::taken(Op::CALL_BUILTIN_TYPE, "construct");
            let args = st.base.wrapping_add(o.b());
            let value = slow!(
                st,
                o,
                construct_cached(st.th, class, args, o.c(), construct)
            );
            // SAFETY: A is a register; a failed construction never overwrites it.
            unsafe { st.w(o.a(), value) };
            return Ctl::Next;
        }
        quicken::plans::taken(Op::CALL_BUILTIN_TYPE, "type_of");
        // The plan without a constructor is `type(x)` (one argument, `type`'s own call).
        // SAFETY: the window holds the argument; reading a type's value never allocates.
        unsafe {
            let rt = Rt::from_thread_ref(st.th);
            let value = rt.type_of(st.r(o.b())).value(rt);
            st.w(o.a(), value);
        }
        return Ctl::Next;
    }
    call_miss!(st, o, site, miss_call)
}

/// Runs a cached class's direct constructor on the call window.
///
/// # Safety
/// `th` is published by `slow!`; `args` points at the verified, rooted window of `nargs`
/// values; `construct` is `class`'s current direct constructor (version-guarded).
#[inline(never)]
unsafe fn construct_cached(
    th: *mut Thread,
    class: Gc<Type>,
    args: *const Value,
    nargs: usize,
    construct: DirectConstruct,
) -> u64 {
    // SAFETY: caller contract; value-stack storage never moves.
    let rt = unsafe { Rt::from_thread(th) };
    // SAFETY: the verified window contains nargs rooted values.
    let args = unsafe { slice::from_raw_parts(args, nargs) };
    to_abi(construct(rt, class, args))
}

/// The marked yield offset for a zero-argument method call to the builtin async `next`.
///
/// `next` is the verified canonical successor of the call and `dst` its result register.
/// This proves only the bytecode shape and builtin identity, not scheduler ownership or
/// that the receiver can take the direct request.
pub fn marked_async_next(code: &Code, next: u32, dst: usize, callee: Value) -> Option<u32> {
    if !matches!(descr::native_entry(callee), Some(NativeEntry::Unbound { def, .. })
        if js_runtime::is_async_generator_next(def))
    {
        return None;
    }
    projected_async_next_marker(code, next, dst)
}

fn projected_async_next_marker(code: &Code, next: u32, dst: usize) -> Option<u32> {
    let words = code.canon();
    let next = next as usize;
    let jump = *words.get(next)?;
    if jump.op_byte() != Op::JMP as u8 || jump.sd() <= 0 {
        return None;
    }
    let read_yield = |at: usize| {
        let first = *words.get(at)?;
        if first.op_byte() == Op::WIDE as u8 {
            let wide = abi::Wide::new(first, *words.get(at + 1)?);
            (wide.core().op_byte() == Op::YIELD as u8).then_some((wide.a(), wide.c(), 2))
        } else {
            (first.op_byte() == Op::YIELD as u8).then_some((first.a(), first.c(), 1))
        }
    };

    let marked = next + 1;
    let (a, c, width) = read_yield(marked)?;
    if a != dst
        || c != compiler::opflags::YIELD_JS_AWAIT_CALL_ITEM as usize
        || jump.sd() as usize <= width
        || words.get(marked + width)?.op_byte() != Op::JMP as u8
    {
        return None;
    }
    // A generic call must jump past the internal yield and unpack jump, to the await
    // of its actual return value. It may not interpret that value as a receiver.
    let (a, c, _) = read_yield(marked + jump.sd() as usize)?;
    (a == dst && c == compiler::opflags::YIELD_JS_AWAIT as usize).then_some(marked as u32)
}

/// The fast variant of [`CALL_METHOD_LEAF`]: the hits that call nothing (D8), so the
/// handler keeps no frame. `list.append` into spare capacity, a Map/Set operation on a key
/// that needs no conversion ([`CollectionMethod::run_leaf`]) and a JS method leaf
/// ([`MethodLeaf::run_leaf`]) run on the live window. Every other site, a leaf's decline
/// and a miss bail with nothing changed, and the instruction runs again as
/// [`CALL_METHOD_NATIVE`].
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
unsafe fn call_method_leaf(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: the X word names this site's record, which the live code owns; the verified
    // method window contains callee and receiver slots.
    let (site, callee, receiver) = unsafe {
        let index = st.fetch().bits() as usize;
        (call_site(st, index), st.r(o.b() - 2), st.r(o.b()))
    };
    // SAFETY: `st.th` is the running runtime, read only.
    let rt = unsafe { Rt::from_thread_ref(st.th) };
    // SAFETY: the live code owns the record; a missing JS argument is undefined.
    let hit = unsafe { site_leaf(rt, site, callee, receiver, |offset| method_arg(st, o, offset)) };
    let Some((value, kind)) = hit else {
        return Ctl::Exit(crate::slow::BAIL);
    };
    quicken::plans::taken(Op::CALL_METHOD_NATIVE, kind);
    // SAFETY: A is a verified register.
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}

/// What the leaf of a [`CALL_METHOD_LEAF`] site answers for `callee` called on `receiver`
/// with the window's arguments `arg(1)`, `arg(2)` (`undefined` when missing), and the plan
/// kind the hit counts; `None` where the site would call its native body. The guards are
/// the site's: the callee's identity, and the receiver's exact type version or, for a
/// `Math` function, the empty receiver slot and the validity word. Allocates nothing and
/// calls nothing.
///
/// # Safety
/// `site` is a live call record; the Map/Set leaves rely on its version pinning an exact
/// Map or Set.
#[inline(always)]
unsafe fn site_leaf(
    rt: &Rt,
    site: *const CallCache,
    callee: Value,
    receiver: Value,
    arg: impl Fn(usize) -> Value,
) -> Option<(Value, &'static str)> {
    // SAFETY: caller contract.
    let (aux, cached, version) = unsafe { ((*site).aux, (*site).cached, (*site).version) };
    if callee != cached {
        return None;
    }
    // Every leaf's receiver is a heap object, except a `Math` function's: its window has
    // the empty receiver slot, and the callee's identity and the validity word are its
    // guards, as for `CALL_METHOD_NATIVE`.
    if !receiver.is_heap() {
        if !receiver.is_no_self() || aux != AUX_NO_SELF || version == quicken::POISON {
            return None;
        }
        // SAFETY: caller contract; the record's spare byte names the leaf.
        let math = MathLeaf::from_id(unsafe { (*site).perm[MATH_LEAF_PERM] })?;
        return Some((math.run(arg(1), arg(2))?, "math_leaf"));
    }
    if rt.type_of(receiver).version.get() != version {
        return None;
    }
    let leaf = (aux & LEAF_MASK) >> LEAF_SHIFT;
    // `list.append` always has its one argument.
    let first = arg(1);
    // SAFETY (the Map/Set arms): the receiver version pins exact Map or Set for these plans.
    let value = match leaf {
        LEAF_LIST_APPEND => match Gc::<List>::exact(receiver) {
            // SAFETY: the store needs no barrier (tested just before).
            Some(list) if !watched_store(list.header_ptr(), first) && unsafe { list::append_unwatched(list, first) } => {
                Some(Value::NONE)
            }
            _ => None,
        },
        LEAF_MAP_GET => unsafe { CollectionMethod::Get.run_leaf(rt, receiver, first, Value::UNDEFINED) },
        LEAF_MAP_HAS => unsafe { CollectionMethod::Has.run_leaf(rt, receiver, first, Value::UNDEFINED) },
        // SAFETY: as for the other Map/Set arms.
        LEAF_MAP_DELETE => unsafe { CollectionMethod::Delete.run_leaf(rt, receiver, first, Value::UNDEFINED) },
        LEAF_SET_ADD => unsafe { CollectionMethod::Add.run_leaf(rt, receiver, first, Value::UNDEFINED) },
        LEAF_MAP_SET => unsafe { CollectionMethod::Set.run_leaf(rt, receiver, first, arg(2)) },
        _ => match MethodLeaf::from_id(leaf) {
            Some(method) => method.run_leaf(receiver, first),
            None => None,
        },
    }?;
    Some((value, match leaf {
        LEAF_LIST_APPEND => "list_append",
        LEAF_MAP_GET.. => "map_leaf",
        _ => "js_leaf",
    }))
}

/// The baseline tier's [`CALL_METHOD_LEAF`] hit: what the site's leaf answers for the call
/// window whose receiver slot is `window` (the callee two slots below, then `nargs`
/// arguments), or `UNBOUND` where the site would call its native body, with nothing done.
/// Allocates nothing and runs no code, so the caller publishes nothing.
///
/// # Safety
/// `site` is the live record of the running code's call site, and `window` its verified
/// method window in the running frame.
pub unsafe extern "C" fn method_leaf_site(
    th: *mut Thread,
    site: *const CallCache,
    window: *const Value,
    nargs: usize,
) -> u64 {
    // SAFETY: caller contract: the callee and receiver slots and `nargs` arguments.
    let (rt, callee, receiver) = unsafe { (Rt::from_thread_ref(&*th), *window.sub(2), *window) };
    // SAFETY: caller contract; argument `offset` is read only when the window holds it.
    let arg = |offset: usize| if offset <= nargs { unsafe { *window.add(offset) } } else { Value::UNDEFINED };
    // SAFETY: caller contract.
    match unsafe { site_leaf(rt, site, callee, receiver, arg) } {
        Some((value, kind)) => {
            quicken::plans::taken(Op::CALL_METHOD_NATIVE, kind);
            value.to_bits()
        }
        None => Value::UNBOUND.to_bits(),
    }
}

/// The byte offset in a [`CallCache`] of the [`MathLeaf`] id of a `NO_SELF` site, which the
/// baseline tier's compiled `Math` leaves guard ([`compiled_method_leaf`]).
pub const MATH_LEAF_OFFSET: usize = core::mem::offset_of!(CallCache, perm) + MATH_LEAF_PERM;

/// The leaf of the [`CALL_METHOD_LEAF`] site `site` that the baseline tier compiles to machine
/// code in place of calling [`method_leaf_site`], or `None`.
///
/// The compiled code guards what
/// this read: the site's `aux` word (which holds a receiver leaf's id) and, for a `Math` leaf,
/// its id byte at [`MATH_LEAF_OFFSET`]. Called at compile time; pure.
pub fn compiled_method_leaf(site: &CallCache) -> Option<js_runtime::CompiledLeaf> {
    if site.aux == AUX_NO_SELF {
        return MathLeaf::from_id(site.perm[MATH_LEAF_PERM]).and_then(js_runtime::CompiledLeaf::of_math);
    }
    let leaf = (site.aux & LEAF_MASK) >> LEAF_SHIFT;
    if leaf >= LEAF_COLLECTION || site.aux & (AUX_LIST_APPEND | AUX_EMIT) != 0 {
        return None;
    }
    js_runtime::CompiledLeaf::of_method(MethodLeaf::from_id(leaf)?)
}

/// `CALL_METHOD_LEAF`: a [`CALL_METHOD_NATIVE`] site whose plan has a leaf that calls
/// nothing ([`LEAF_MASK`]). The fast variant is that leaf alone ([`call_method_leaf`]), so
/// a hit keeps no frame. Its bail continues as `CALL_METHOD_NATIVE` on the same site and
/// record: in the threaded driver in that handler's fast variant (`dispatch::bail_target`),
/// elsewhere in the generic one.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn CALL_METHOD_LEAF(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: handler-body contract.
    unsafe { if o.fast() { call_method_leaf(st, o) } else { CALL_METHOD_NATIVE(st, o) } }
}

/// `CALL_METHOD_NATIVE`: a method descriptor (`list.append`, `str.join`, `dict.get`, …) called
/// on a receiver whose exact type has the recorded version. Leaf operations can use the
/// live window directly; other hits publish the frame before calling the cached body.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn CALL_METHOD_NATIVE(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: the verified method window contains callee and receiver slots.
    let (site, callee, receiver) = unsafe {
        let index = st.fetch().bits() as usize;
        (call_site(st, index), st.r(o.b() - 2), st.r(o.b()))
    };
    // SAFETY: the live code owns the record.
    let cache = unsafe { *site };
    let aux = cache.aux;
    // SAFETY: the X word is fetched and the method window was verified.
    if let Some(ctl) = unsafe { enter_function_adapter(st, o, callee, true) } {
        return ctl;
    }
    if likely(callee == cache.cached) {
        let no_self = receiver.is_no_self();
        let fits = if aux == AUX_NO_SELF {
            let fits = no_self && cache.version != quicken::POISON;
            if fits && cache.perm[0] == NATIVE_TYPED_WINDOW {
                // SAFETY: the callee, validity word and empty receiver slot all matched.
                return unsafe { call_typed_window(st, o, callee, Op::CALL_METHOD_NATIVE) };
            }
            fits
        } else if no_self {
            false
        } else {
            // SAFETY: `st.th` is the running runtime; the guard reads the receiver's type only.
            let rt = unsafe { Rt::from_thread_ref(st.th) };
            rt.type_of(receiver).version.get() == cache.version
        };
        if likely(fits) {
            // One test sends a site with none of the plans below, every plain native method
            // call, straight to its body.
            if aux & AUX_PLANNED != 0 {
                if aux & AUX_EMIT != 0 {
                    generic!(st, o);
                    // SAFETY: the X word is fetched; the receiver passed the site's type-version
                    // guard, which its `_events` slot relies on.
                    if let Some(ctl) = unsafe { crate::emit::start(st, o, Some(site)) } {
                        quicken::plans::taken(Op::CALL_METHOD_NATIVE, "emit");
                        return ctl;
                    }
                }
                if o.fast()
                    && let Some(method) = collection_method(aux)
                {
                    // SAFETY: the call window is verified, and the receiver version pins
                    // exact Map or Set for these plans. Missing JS arguments are undefined.
                    let value = unsafe {
                        method.run(
                            Rt::from_thread_ref(st.th),
                            receiver,
                            method_arg(st, o, 1),
                            if matches!(method, CollectionMethod::Set) {
                                method_arg(st, o, 2)
                            } else {
                                Value::UNDEFINED
                            },
                        )
                    };
                    if let Some(value) = value {
                        quicken::plans::taken(Op::CALL_METHOD_NATIVE, "map_leaf");
                        // SAFETY: A is a verified register.
                        unsafe { st.w(o.a(), value) };
                        return Ctl::Next;
                    }
                    // A leaf decline has no visible effects. The generic variant invokes
                    // the ordinary native body, with the frame published.
                    generic!(st, o);
                }
                if cache.aux & AUX_GENERATOR_STEP != 0 {
                    // SAFETY: the verified method window holds the receiver and any argument.
                    if let Some((object, sent)) = unsafe { generator_step(st, o, receiver) } {
                        quicken::plans::taken(Op::CALL_METHOD_NATIVE, "generator_step");
                        // SAFETY: the X word was fetched; `generator_step` checked the state.
                        return unsafe { generator::resume_from_call(st, o, object, sent, o.a()) };
                    }
                    // A running or finished generator, a fresh one sent a value, or tracing:
                    // the native body raises or reports.
                    generic!(st, o);
                }
                if cache.aux & AUX_LIST_APPEND != 0
                    && let Some(list) = Gc::<List>::exact(receiver)
                {
                    // SAFETY: B+1 is the verified first argument of the method window.
                    let item = unsafe { st.r(o.b() + 1) };
                    // The append allocates nothing.
                    if !watched_store(list.header_ptr(), item)
                        // SAFETY: the store needs no barrier (tested just before).
                        && unsafe { list::append_unwatched(list, item) }
                    {
                        quicken::plans::taken(Op::CALL_METHOD_NATIVE, "list_append");
                        // SAFETY: A is a verified register.
                        unsafe { st.w(o.a(), Value::NONE) };
                        return Ctl::Next;
                    }
                    // Growth or a watched heap store runs in the generic variant (D8), straight through
                    // `list::append` rather than the descriptor's entry decoding.
                    generic!(st, o);
                    quicken::plans::taken(Op::CALL_METHOD_NATIVE, "list_append_grow");
                    let _ = slow!(st, o, list_append(st.th, list, item));
                    // SAFETY: A is a verified register; a failed append never reaches it.
                    unsafe { st.w(o.a(), Value::NONE) };
                    return Ctl::Next;
                }
                if o.fast()
                    && let Some(leaf) = MethodLeaf::from_id((aux & LEAF_MASK) >> LEAF_SHIFT)
                {
                    // SAFETY: the call window is verified; a missing JS argument is undefined.
                    let (rt, arg) = unsafe { (Rt::from_thread_ref(st.th), method_arg(st, o, 1)) };
                    if let Some(value) = leaf.run(rt, receiver, arg) {
                        quicken::plans::taken(Op::CALL_METHOD_NATIVE, "js_leaf");
                        // SAFETY: A is a verified register.
                        unsafe { st.w(o.a(), value) };
                        return Ctl::Next;
                    }
                    // A leaf decline has no visible effects: the generic variant calls the
                    // native body, with the frame published.
                    generic!(st, o);
                }
                if cache.aux & AUX_STR_JOIN != 0
                    // SAFETY: the verified method window and X word are as in CALL_METHOD.
                    && let Some(result) = unsafe { join_generator(st, o, callee) }
                {
                    return result;
                }
                // `ag.next(v?)` on an idle JS async generator: its frame runs in this driver and
                // the call gives the request's promise once the frame leaves (ADR 0196).
                if aux & AUX_ASYNC_NEXT != 0 {
                    generic!(st, o);
                    // Only a compiler-marked, immediately awaited result can carry scheduling
                    // permission. Read the current frame's provenance, not host.draining:
                    // user callbacks can also run with the host draining its queue.
                    // SAFETY: `st.base` is live, and specialization verified that the word
                    // after the successor JMP is the internal YIELD of this unique call site.
                    let projected = unsafe {
                        (aux & AUX_PROJECTED_NEXT != 0 && generator::is_scheduler_owned_async_frame(st.base))
                            .then(|| st.pc.add(1))
                    };
                    // SAFETY: only the generic variant reaches this point; X fetched, window verified.
                    if let Some(ctl) = unsafe { js_runtime::method_next_call(st, o, projected) } {
                        quicken::plans::taken(Op::CALL_METHOD_NATIVE, "async_next");
                        return ctl;
                    }
                }
            }
            if let Some(entry) = cache.construct {
                let unbound = cache.init.is_no_self();
                let (receiver, first, count) = if unbound {
                    (receiver, o.b() + 1, o.c())
                } else if no_self {
                    (cache.init, o.b() + 1, o.c())
                } else {
                    (cache.init, o.b(), o.c() + 1)
                };
                quicken::plans::taken(Op::CALL_METHOD_NATIVE, "native_direct");
                // SAFETY: the code that installed `entry` and `perm[0]` paired the
                // pointer with its ABI. The current guards pin callee and receiver;
                // publish the live window before any native body may allocate or reenter.
                let result = unsafe {
                    crate::slow::publish(st, o);
                    direct_method(
                        Rt::from_thread(st.th),
                        entry,
                        cache.perm[0],
                        receiver,
                        slice::from_raw_parts(st.base.add(first), count),
                    )
                };
                return match result {
                    Ok(value) => {
                        // SAFETY: A is a verified register.
                        unsafe { st.w(o.a(), value) };
                        Ctl::Next
                    }
                    Err(_) => Ctl::Raise,
                };
            }
            // A NO_SELF window's arguments start after the empty receiver slot.
            let (args, nargs) = if no_self {
                (st.base.wrapping_add(o.b() + 1), o.c())
            } else {
                (st.base.wrapping_add(o.b()), o.c() + 1)
            };
            let value = slow!(st, o, native_method_cached(st.th, callee, args, nargs));
            // SAFETY: A is a register; a failed native call never overwrites it.
            unsafe { st.w(o.a(), value) };
            return Ctl::Next;
        }
    }
    call_miss!(st, o, site, miss_call_method)
}

/// The `aux` bits of every [`CALL_METHOD_NATIVE`] plan that answers or enters without the
/// cached native body: a site with none of them set calls that body.
const AUX_PLANNED: u32 = AUX_EMIT
    | AUX_MAP_MASK
    | AUX_GENERATOR_STEP
    | AUX_LIST_APPEND
    | LEAF_MASK
    | AUX_STR_JOIN
    | AUX_ASYNC_NEXT;

/// Reads the Map method's argument `offset`, or uses the JS default if omitted.
///
/// # Safety
/// `o` describes a verified method call window; `offset` is one-based.
#[inline(always)]
unsafe fn method_arg(st: &St, o: impl Operands, offset: usize) -> Value {
    if o.c() >= offset {
        // SAFETY: the argument is in the verified window.
        unsafe { st.r(o.b() + offset) }
    } else {
        Value::UNDEFINED
    }
}

/// # Safety
/// `entry` was stored by `native_method_plan` for `abi` and this arity. The published
/// frame precisely roots the callee, receiver and arguments.
#[inline(always)]
unsafe fn direct_method(
    rt: &mut Rt,
    entry: DirectConstruct,
    abi: u8,
    receiver: Value,
    args: &[Value],
) -> PyResult<Value> {
    let arg = |index: usize| args.get(index).copied().unwrap_or(Value::UNDEFINED);
    // SAFETY: caller contract; each conversion restores the original function type.
    unsafe {
        match abi {
            METHOD_NO_ARGS => core::mem::transmute::<_, fn(_, _) -> _>(entry)(rt, receiver),
            METHOD_ONE_ARG => core::mem::transmute::<_, fn(_, _, _) -> _>(entry)(rt, receiver, arg(0)),
            METHOD_ONE_ARG_FRAME => {
                core::mem::transmute::<_, fn(_, _, _, bool) -> _>(entry)(rt, receiver, arg(0), true)
            }
            METHOD_TWO_ARGS => {
                core::mem::transmute::<_, fn(_, _, _, Value) -> _>(entry)(rt, receiver, arg(0), arg(1))
            }
            METHOD_POSITIONAL => core::mem::transmute::<_, fn(_, _, &[_]) -> _>(entry)(rt, receiver, args),
            METHOD_NO_ARGS_FRAME => {
                core::mem::transmute::<_, fn(_, _, bool) -> _>(entry)(rt, receiver, true)
            }
            METHOD_POSITIONAL_FRAME => {
                core::mem::transmute::<_, fn(_, _, &[_], bool) -> _>(entry)(rt, receiver, args, true)
            }
            METHOD_KEYWORDS => {
                core::mem::transmute::<_, fn(_, _, &[_], _) -> _>(entry)(rt, receiver, args, Value::NONE)
            }
            _ => unreachable!("invalid cached method ABI"),
        }
    }
}

/// The Python generator `receiver` of a [`AUX_GENERATOR_STEP`] hit and the value its resume
/// sends, when the step resumes it in this driver: an exact generator of Python code,
/// suspended, or fresh and sent nothing or `None` (else `send` raises), with no tracing (the
/// native body reports `c_call`/`c_return`).
///
/// # Safety
/// A verified `CALL_METHOD` window with a receiver, C its argument count (0 or 1).
#[inline(always)]
unsafe fn generator_step(st: &St, o: impl Operands, receiver: Value) -> Option<(AnyGen, Value)> {
    let object = AnyGen::downcast(receiver)?;
    // SAFETY: caller contract: the argument follows the receiver.
    let sent = if o.c() == 1 { unsafe { st.r(o.b() + 1) } } else { Value::NONE };
    let resumable = match object.state() {
        GenState::Suspended => true,
        GenState::Created => sent.is_none(),
        _ => false,
    };
    // SAFETY: `st.th` is the running thread; only a plain field is read.
    (resumable
        && object.kind() == GenKind::Generator
        && !object.func().code().has_flags(CodeFlags::JS)
        && !unsafe { VmThread::from_thread_ref(st.th) }.tracing_active())
    .then_some((object, sent))
}

/// Uses the same driver for an exact generator fed to exact `str.join` with the JIT on.
/// All other calls, including reentrant calls on a running generator, take the normal path.
///
/// # Safety
/// A verified `CALL_METHOD` window, its payload fetched.
#[inline(always)]
unsafe fn join_generator(st: &mut St, o: impl Operands, callee: Value) -> Option<Ctl> {
    if o.c() != 1 {
        return None;
    }
    // SAFETY: caller contract.
    let (object, vm) = unsafe {
        Gc::<Str>::exact(st.r(o.b()))?;
        (
            AnyGen::downcast(st.r(o.b() + 1))?,
            VmThread::from_thread(st.th),
        )
    };
    if !vm.config().jit
        || vm.tracing_active()
        || vm.rt.heap().alloc_observed()
        || object.kind() != GenKind::Generator
        || !matches!(object.state(), GenState::Created | GenState::Suspended)
        || !matches!(descr::native_entry(callee), Some(NativeEntry::Unbound { def, owner })
            if def.name == "join" && owner == vm.rt.ty(BuiltinType::Str))
    {
        return None;
    }
    if o.fast() {
        return Some(Ctl::Exit(crate::slow::BAIL));
    }
    // SAFETY: only the generic variant reaches here; the call and generator passed the checks.
    unsafe {
        crate::slow::publish(st, o);
        generator::resume_join(st, o, object)
    }
}

/// `list.append(item)` that may grow the list's storage (`list::append`).
///
/// # Safety
/// th is published by slow!; `list` and `item` are rooted by the call window.
#[cold]
#[inline(never)]
unsafe extern "C" fn list_append(th: *mut Thread, list: Gc<List>, item: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { Rt::from_thread(th) };
    unit_to_abi(list::append(rt, list, item))
}

/// A baseline CALL_METHOD_NATIVE whose live opcode, method identity, window convention
/// and receiver version have already matched. Call the same cached entry as the fast
/// handler instead of reclassifying the method descriptor. No cache borrow survives a
/// user callback. `window` includes a real receiver, but not a NO_SELF marker.
///
/// # Safety
/// Published, rooted call frame; `site` and `window[..count]` belong to the guarded call.
pub unsafe extern "C" fn native_method_site(
    th: *mut Thread, site: *const CallCache, window: *const Value, count: usize,
) -> u64 {
    let (entry, abi, bound, callee) = unsafe {
        ((*site).construct, (*site).perm[0], (*site).init, (*site).cached)
    };
    let args = unsafe { slice::from_raw_parts(window, count) };
    if let Some(entry) = entry {
        let (receiver, args) = if bound.is_no_self() { (args[0], &args[1..]) } else { (bound, args) };
        // SAFETY: an installed native method plan pairs this entry with its ABI; a
        // typed-window plan stores no construct entry. The instruction was published.
        return to_abi(unsafe { direct_method(Rt::from_thread(th), entry, abi, receiver, args) });
    }
    unsafe { native_method_cached(th, callee, window, count) }
}



/// Calls the body of a cached method descriptor or builtin function.
///
/// A descriptor gets `args[0]` and the rest of `args`, a builtin function `args` (a
/// `NO_SELF` window): directly when the arguments fit its shape,
/// else through the generic call (CPython's errors).
///
/// # Safety
/// th is published by slow!; args points at the verified, rooted window (for a descriptor,
/// receiver first, whose exact type passed the descriptor's receiver check at warm-up).
#[cold]
#[inline(never)]
pub unsafe extern "C" fn native_method_cached(
    th: *mut Thread,
    callee: Value,
    args: *const Value,
    nargs: usize,
) -> u64 {
    // SAFETY: caller contract; value-stack storage never moves.
    let rt = unsafe { Rt::from_thread(th) };
    // SAFETY: the verified window contains nargs (at least the receiver) rooted values.
    let args = unsafe { slice::from_raw_parts(args, nargs) };
    // SAFETY: the published call window roots the callee and arguments; any bound
    // receiver is traced by the callee. The caller proved the descriptor receiver.
    let direct = unsafe {
        match descr::native_entry(callee) {
            Some(NativeEntry::Unbound { def, .. }) => {
                descr::call_def_from_frame(rt, def, args[0], &args[1..])
            }
            Some(NativeEntry::Bound { def, bound }) => {
                descr::call_def_from_frame(rt, def, bound, args)
            }
            // A class-method descriptor: the class it is called on is its receiver, checked
            // as the descriptor's own call checks it (any other receiver gets that call's error).
            None => descr::class_method_entry(callee)
                .filter(|&(_, owner)| descr::class_fits(args[0], owner))
                .and_then(|(def, _)| descr::call_def_from_frame(rt, def, args[0], &args[1..])),
        }
    };
    quicken::plans::taken(
        Op::CALL_METHOD_NATIVE,
        if direct.is_some() {
            "native_direct"
        } else {
            "native_generic"
        },
    );
    // SAFETY: the published window roots the callee and arguments.
    to_abi(direct.unwrap_or_else(|| unsafe {
        descr::call_native_from_frame(
            rt,
            Gc::<NativeFunction>::downcast(callee).expect("cached method descriptor"),
            args,
            Value::NONE,
        )
    }))
}

/// Calls a cached native target directly, retaining descriptor arity and receiver checks.
///
/// Generic class plans retain the full live __new__/__init__ protocol. Eligible
/// object.__new__/Python-init plans instead use `CONT_INIT` directly in `CALL_NATIVE`.
///
/// # Safety
/// th is published by slow! and args points at the verified, rooted argument window.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn native_cached(
    th: *mut Thread,
    callee: Value,
    args: *const Value,
    nargs: usize,
    kind: u32,
) -> u64 {
    // SAFETY: caller contract; value-stack storage never moves.
    let rt = unsafe { Rt::from_thread(th) };
    // SAFETY: the verified window contains nargs rooted Python values.
    let args = unsafe { slice::from_raw_parts(args, nargs) };
    if kind == NATIVE_JS_CONTROL
        && let Some(value) = js_runtime::control_quick(rt, args)
    {
        return to_abi(Ok(value));
    }
    if let Some(value) = js_helper_quick(rt, kind, args) {
        return to_abi(Ok(value));
    }
    if kind == NATIVE_JS_PRIVATE {
        // The plan pinned the helper, whose arity this site's window fits.
        return to_abi(
            js_runtime::private_quick(args)
                .or_else(|| js_runtime::private_quick_write(rt, args))
                .map_or_else(|| js_runtime::private_call(rt, args), Ok),
        );
    }
    let result = if kind == NATIVE_CLASS {
        typeops::call_type(
            rt,
            Gc::<Type>::downcast(callee).expect("cached class"),
            args,
            Value::NONE,
        )
    } else {
        // The definition's body directly (objects-api.md §16.5) when the shape fits; the
        // generic descriptor call (receiver checks, CPython's errors) otherwise.
        // SAFETY: the published window roots the callee and arguments; any bound receiver
        // is traced by the callee and an unbound receiver is checked here.
        let direct = unsafe {
            match descr::native_entry(callee) {
                Some(NativeEntry::Bound { def, bound }) => {
                    descr::call_def_from_frame(rt, def, bound, args)
                }
                Some(NativeEntry::Unbound { def, owner }) => match args.split_first() {
                    Some((&receiver, rest))
                        if descr::receiver_fits(rt.type_of(receiver), owner) =>
                    {
                        descr::call_def_from_frame(rt, def, receiver, rest)
                    }
                    _ => None,
                },
                None => None,
            }
        };
        quicken::plans::taken(
            Op::CALL_NATIVE,
            if direct.is_some() {
                "native_direct"
            } else {
                "native_generic"
            },
        );
        // SAFETY: the published window roots the callee and arguments.
        direct.unwrap_or_else(|| unsafe {
            descr::call_native_from_frame(
                rt,
                Gc::<NativeFunction>::downcast(callee).expect("cached native function"),
                args,
                Value::NONE,
            )
        })
    };
    to_abi(result)
}

/// `CALL_EX`: expands the two argument packs through the shared binder.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn CALL_EX(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: every call has a verified X word; C == B names the packs.
    unsafe {
        st.fetch();
        call::call_ex_from_frame(st, o, o.a(), o.b())
    }
}

/// `MAKE_FUNCTION`: installs optional inputs in flag order, then closure cells.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn MAKE_FUNCTION(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: B and C index verified code/spec constants.
    let (code, spec) = unsafe { (st.k(o.b()), st.k(o.c())) };
    if crate::environment::is_env_spec(spec) {
        // A shared environment, out of line and without `St`: this handler's own fast
        // path keeps its registers.
        // SAFETY: the running thread and frame; the spec's window is verified.
        let granted = unsafe { crate::environment::try_make_function_granted(st.th, st.base, code, spec) };
        let value = if granted.is_missing() {
            slow!(st, o, make_function(st.th, code, spec))
        } else {
            granted
        };
        // SAFETY: A is a register and no input is overwritten before success.
        unsafe { st.w(o.a(), value) };
        return Ctl::Next;
    }
    // SAFETY: the running thread and frame; the spec's window is verified.
    let value = match unsafe { try_make_function(st.th, st.base, code, spec) } {
        Some(value) => value,
        None => slow!(st, o, make_function(st.th, code, spec)),
    };
    // SAFETY: A is a register and no input is overwritten before success.
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}

/// [`make_function`] of a closure without optional inputs and with at most four cells when
/// the heap grants both objects without collecting (any handler variant may run it); `None`,
/// having made nothing reachable, otherwise.
///
/// # Safety
/// `th` is the running thread and `base` its frame, which holds the verified spec window.
#[inline(always)]
unsafe fn try_make_function(th: *mut Thread, base: *mut Value, code: Value, spec: Value) -> Option<Value> {
    // SAFETY: caller contract; nothing below collects or raises.
    let vm = unsafe { VmThread::from_thread(th) };
    let spec = code::window_spec(spec);
    if !spec.inputs.is_empty() || spec.cells > 4 {
        return None;
    }
    let code = Gc::<Code>::downcast(code)?;
    // SAFETY: the running frame has a function.
    let parent = unsafe { frame_function(frame::header(base, FUNC_SLOT)) };
    let function = function::try_new(vm, code, parent.globals(), parent.builtins())?;
    if spec.cells != 0 {
        // SAFETY: the verified window holds exactly the child's closure cells.
        let cells = unsafe { slice::from_raw_parts(base.add(spec.base as usize), spec.cells as usize) };
        let closure = tuple::try_from_slice(&mut vm.rt, cells)?;
        function::init_field(&vm.rt, function, FunctionField::Closure, closure);
    }
    Some(function.value(&vm.rt))
}

/// `MAKE_CELL`: replaces the slot with a new empty or KEEP-initialized cell.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn MAKE_CELL(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: A is a register; KEEP explicitly permits its UNBOUND value.
    let contents = match o.d() as u32 {
        0 => Value::UNBOUND,
        MAKE_CELL_LAZY_EMPTY => {
            // SAFETY: A is the verified local slot of the lazy binding.
            unsafe { st.w(o.a(), Value::UNBOUND) };
            return Ctl::Next;
        }
        MAKE_CELL_LAZY_NEXT => {
            // SAFETY: A is the verified local slot of the lazy binding.
            let old = unsafe { st.r(o.a()) };
            let Some(old) = Gc::<ClosureCell>::downcast(old) else { return Ctl::Next };
            let contents = old.get();
            if Gc::<ClosureCell>::downcast(contents).is_none() {
                // SAFETY: A is verified; the boxed iteration, if escaped, keeps its value.
                unsafe { st.w(o.a(), contents) };
                return Ctl::Next;
            }
            // A Python cell as a user value needs an outer, unambiguous storage cell.
            contents
        }
        // SAFETY: KEEP uses the verified contents of A as they are, including UNBOUND.
        _ => unsafe { st.r(o.a()) },
    };
    // SAFETY: handler bodies receive the running thread.
    let value = match cell::try_new(unsafe { Rt::from_thread(st.th) }, contents) {
        // SAFETY: as above.
        Some(cell) => cell.value(unsafe { Rt::from_thread_ref(st.th) }),
        None => slow!(st, o, make_cell(st.th, contents)),
    };
    // SAFETY: A is a register; the old value remains intact on failure.
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}

/// `CELL_REF`: loads a cell itself, without dereferencing its contents; a captured value
/// (`CellSource::Value`) is that value, which a nested closure captures in turn.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn CELL_REF(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: the descriptor and its slot/closure index were verified; every running frame
    // has an exact function whose closure tuple holds one cell per free-variable descriptor.
    // Unchecked accesses: a panic branch would give the handler a stack frame.
    let value = unsafe {
        let code = running_code(st);
        match code.cells().get_unchecked(o.d()).source {
            CellSource::Slot(slot) => (st.r(slot as usize), None),
            CellSource::LazySlot(slot) => (st.r(slot as usize), Some(slot as usize)),
            CellSource::Closure(index) | CellSource::Value(index) => {
                let function = frame_function(frame::header(st.base, FUNC_SLOT));
                let closure = Gc::<Tuple>::exact(function.closure()).unwrap_unchecked();
                (tuple::item_at(closure, index as usize).unwrap_unchecked(), None)
            }
        }
    };
    let (value, lazy) = value;
    let value = if let Some(slot) = lazy
        && Gc::<ClosureCell>::downcast(value).is_none()
    {
        let cell = slow!(st, o, make_cell(st.th, value));
        // SAFETY: the descriptor's slot was verified, and remains rooted during allocation.
        unsafe { st.w(slot, cell) };
        cell
    } else {
        value
    };
    // SAFETY: A is a register; all inputs were read first.
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}

/// `LOAD_BUILD_CLASS`: looks up only builtins, never the module globals.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn LOAD_BUILD_CLASS(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: D indexes a global site; every running frame has a function.
    let (builtins, name) = unsafe {
        (
            frame_function(frame::header(st.base, FUNC_SLOT)).builtins(),
            (*global_site(st, o.d())).name,
        )
    };
    let value = slow!(st, o, load_build_class(st.th, builtins, name));
    // SAFETY: A is a register.
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}

/// `DICT_MERGE`: merges a mapping into the keyword pack, rejecting duplicate keys.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn DICT_MERGE(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: A is the second pack slot, so A-3 is the verified callee slot.
    let (target, source, callee) = unsafe { (st.r(o.a()), st.r(o.d()), st.r(o.a() - 3)) };
    let _ = slow!(st, o, dict_merge(st.th, target, source, callee));
    Ctl::Next
}

/// Allocates a cell, preserving UNBOUND as an empty cell.
///
/// # Safety
/// `th` is the running thread, published by `slow!`.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn make_cell(th: *mut Thread, contents: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { Rt::from_thread(th) };
    let result = cell::new(rt, contents).map(|cell| cell.value(rt));
    to_abi(result)
}

/// Builds a function from its verified spec and rooted input window.
///
/// # Safety
/// `th` is published; code/spec and the spec's input window are verified.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn make_function(th: *mut Thread, code: Value, spec: Value) -> u64 {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    if crate::environment::is_env_spec(spec) {
        // SAFETY: caller contract: the published frame is the instruction's.
        return unsafe { crate::environment::make_function_published(th, code, spec) };
    }
    let code = Gc::<Code>::downcast(code).expect("MAKE_FUNCTION code constant");
    let spec = code::window_spec(spec);
    // SAFETY: the published frame has a function and the window is inside its slots.
    let parent = unsafe { frame_function(frame::header(vm.rt.th.base, FUNC_SLOT)) };
    let Ok(function) = function::new(vm, code, parent.globals(), parent.builtins()) else {
        return Value::ERR.to_bits();
    };
    let mut offset = spec.base as usize;
    // Most closures take no optional inputs.
    let inputs = if spec.inputs.is_empty() { [].as_slice() } else {
        [
            (FunctionInputs::DEFAULTS, FunctionField::Defaults),
            (FunctionInputs::KWDEFAULTS, FunctionField::KwDefaults),
            (FunctionInputs::ANNOTATE, FunctionField::Annotate),
            (FunctionInputs::TYPE_PARAMS, FunctionField::TypeParams),
        ].as_slice()
    };
    for &(flag, field) in inputs {
        if spec.inputs.contains(flag) {
            // SAFETY: each present flag consumes one verified input slot.
            let value = unsafe { vm.rt.th.base.add(offset).read() };
            if function::init_input(&mut vm.rt, function, field, value).is_err() {
                return Value::ERR.to_bits();
            }
            offset += 1;
        }
    }
    if spec.cells != 0 {
        // SAFETY: the remaining window holds exactly the child's closure cells. The
        // published caller roots it; tuple storage copies it before returning.
        let cells =
            // SAFETY: the published caller roots the verified closure-cell window.
            unsafe { slice::from_raw_parts(vm.rt.th.base.add(offset), spec.cells as usize) };
        let Ok(closure) = tuple::from_slice(&mut vm.rt, cells) else {
            return Value::ERR.to_bits();
        };
        function::init_field(&vm.rt, function, FunctionField::Closure, closure);
    }
    function.value(&vm.rt).to_bits()
}

/// Builtins mapping lookup with `__build_class__`'s special missing-name error.
///
/// # Safety
/// `th` is the published running thread.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn load_build_class(th: *mut Thread, builtins: Value, name: Value) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { Rt::from_thread(th) };
    let value = if let Some(dict) = Gc::<Dict>::exact(builtins) {
        dict::lookup(rt, dict, name)
    } else {
        match container::getitem(rt, builtins, name) {
            Ok(value) => Ok(Some(value)),
            Err(_) if rt.catch(Exc::KeyError) => Ok(None),
            Err(error) => Err(error),
        }
    };
    to_abi(value.and_then(|value| {
        value.ok_or_else(|| rt.raise(Exc::NameError, "__build_class__ not found"))
    }))
}

/// Keyword-pack merge with CPython's call-context error rewriting.
///
/// # Safety
/// `th` is published and target is the exact dict pack of a verified call window.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn dict_merge(
    th: *mut Thread,
    target: Value,
    source: Value,
    callee: Value,
) -> u64 {
    // SAFETY: caller contract.
    let rt = unsafe { Rt::from_thread(th) };
    let target = Gc::<Dict>::exact(target).expect("keyword pack is an exact dict");
    let result = match merge_mapping(rt, target, source) {
        // CPython 3.15 reports a duplicate key out of band (`dupkey`): a `KeyError` the
        // mapping itself raises propagates unchanged.
        Ok(Some(key)) => duplicate_keyword(rt, callee, key),
        Ok(None) => Ok(()),
        Err(error) => Err(error),
    };
    let result = match result {
        // CPython 3.15 (`_PyEval_FormatKwargsError`): an `AttributeError` becomes the
        // mapping error only when the pack has no `keys` attribute.
        Err(error) if rt.pending_matches(Exc::AttributeError) => {
            let exception = rt.take_exception();
            let keys = rt.name(Name::Keys);
            match attribute::getattr_opt(rt, source, keys) {
                Ok(None) => Err(rt.raise(
                    Exc::TypeError,
                    format_args!(
                        "Value after ** must be a mapping, not {}",
                        rt.type_name(source)
                    ),
                )),
                Ok(Some(_)) => Err(rt.raise_value(exception)),
                Err(_) => Err(error),
            }
        }
        result => result,
    };
    unit_to_abi(result)
}

fn duplicate_keyword(rt: &mut Rt, callee: Value, key: Value) -> PyResult<()> {
    let callee = call::function_str(rt, callee)?;
    let key = repr::to_str(rt, key)?;
    let key = Gc::<Str>::downcast(key).expect("str result");
    Err(rt.raise(
        Exc::TypeError,
        format_args!(
            "{callee} got multiple values for keyword argument '{}'",
            *key
        ),
    ))
}

/// Merges the `**` mapping `source` into the keyword pack `target`; `Ok(Some(key))` names a
/// key `target` already holds (CPython's `_PyDict_MergeUniq` `dupkey`).
fn merge_mapping(rt: &mut Rt, target: Gc<Dict>, source: Value) -> PyResult<Option<Value>> {
    if let Some(source) = Gc::<Dict>::exact(source) {
        let snapshot = dict::keys_snapshot(rt, source);
        let mut cursor = 0;
        while let Some((key, value)) = dict::next_item(source, &mut cursor) {
            if dict::contains(rt, target, key)? {
                return Ok(Some(key));
            }
            dict::setitem(rt, target, key, value)?;
            if !dict::keys_unchanged(source, snapshot) {
                return Err(rt.raise(Exc::RuntimeError, "dict mutated during update"));
            }
        }
        return Ok(None);
    }
    let keys_name = rt.name(Name::Keys);
    let keys_method = attribute::getattr(rt, source, keys_name)?;
    let keys = objects::call::call(rt, keys_method, &[], Value::NONE)?;
    let iterator = match container::iter(rt, keys) {
        Ok(iterator) => iterator,
        Err(_) if rt.catch(Exc::TypeError) => {
            // CPython 3.15's `method_output_as_list`.
            let (source_type, keys_type) = (rt.type_of(source), rt.type_of(keys));
            let owner = objects::typeops::fully_qualified_name(rt, source_type)?;
            let result = objects::typeops::fully_qualified_name(rt, keys_type)?;
            return Err(rt.raise(
                Exc::TypeError,
                format_args!("{owner}.keys() must return an iterable, not {result}"),
            ));
        }
        Err(error) => return Err(error),
    };
    // CPython snapshots all keys before it starts indexing the mapping.
    let snapshot = list::from_slice(rt, &[])?;
    let snapshot = Gc::<List>::exact(snapshot).expect("fresh list");
    while let Some(key) = container::next(rt, iterator)? {
        list::append(rt, snapshot, key)?;
    }
    for index in 0..list::len(snapshot) {
        let key = list::getitem(rt, snapshot, Value::int(index as i64).expect("list index"))?;
        if dict::contains(rt, target, key)? {
            return Ok(Some(key));
        }
        let value = container::getitem(rt, source, key)?;
        dict::setitem(rt, target, key, value)?;
    }
    // Non-str keys are checked by CALL_EX, not here: duplicate-key errors in a later
    // merge take precedence, as they do in CPython.
    Ok(None)
}
