//! Calls, function creation, closure-cell references and keyword-pack merging.
#![expect(
    non_snake_case,
    reason = "handler bodies are named after their opcodes"
)]

use core::slice;

use abi::{Ctl, FUNC_SLOT, Ins, Op, St, Thread, Value};
use compiler::{CellSource, FunctionInputs};
use objects::descr::{self, NativeEntry, NativeFunction};
use objects::dict::{self, Dict};
use objects::list::{self, List};
use objects::string::Str;
use objects::tuple::{self, Tuple};
use objects::{
    Exc, Gc, Name, PyResult, Rt, Type, attribute, container, repr, to_abi, typeops, unit_to_abi,
};

use crate::call;
use crate::cell;
use crate::code::{self, CallCache, Code, call_site, global_site, running_code};
use crate::frame;
use crate::function::{self, Function, FunctionField, NO_FAST_ARITY, frame_function};
use crate::operand::Operands;
use crate::quicken;
use crate::slow::{generic, slow};
use crate::state::VmThread;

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

/// `CALL_KW`: the call site's immutable keyword tuple names the final arguments.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn CALL_KW(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: X indexes this code's call sites and the window is verified.
    unsafe {
        let site = st.fetch().bits() as usize;
        let names = (*call_site(st, site)).kwnames;
        call::call_from_frame(st, o, o.a(), o.b(), o.c(), names)
    }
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
        let receiver = st.r(o.b());
        let (window, receiver_type) = if receiver.is_no_self() {
            (Window::NoSelf, None)
        } else {
            // The receiver stays in the window, so its type stays live, until sampling.
            (
                Window::SelfArg,
                Some((*st.th.cast::<Rt>()).type_of(receiver)),
            )
        };
        (
            call_site(st, index),
            running_code(st),
            st.r(o.b() - 2),
            window,
            receiver_type,
        )
    };
    // SAFETY: the method window was prepared by LOAD_METHOD.
    let result = unsafe { call::call_method_from_frame(st, o, o.a(), o.b(), o.c()) };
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

const NATIVE_FUNCTION: u32 = 0;
const NATIVE_CLASS: u32 = 1;
const CLASS_PY_INIT: u32 = 2;
const CLASS_ALLOCATE_ONLY: u32 = 3;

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
    let plan = if let Some(function) = Gc::<Function>::exact(callee) {
        let arity = function.fast_arity();
        if arity != NO_FAST_ARITY
            && usize::from(arity) == nargs
            && function.defaults().is_none()
            && function.kwdefaults().is_none()
            && function.version() != 0
        {
            let form = if window == Window::Plain {
                Op::CALL_PY_EXACT
            } else {
                Op::CALL_METHOD_PY_EXACT
            };
            Some((form, function.version(), window as u32, 0, Value::NONE))
        } else {
            None
        }
    } else if window == Window::Plain {
        if Gc::<NativeFunction>::downcast(callee).is_some() {
            // Native metadata are immutable. A nonzero validity word lets stress mode
            // poison this guard in the same way it poisons function versions.
            Some((Op::CALL_NATIVE, 1, NATIVE_FUNCTION, 0, Value::NONE))
        } else if let Some(class) = Gc::<Type>::downcast(callee) {
            // SAFETY: th is the active VmThread's Rt prefix; this probe cannot allocate.
            let rt = unsafe { Rt::from_thread(th) };
            match typeops::class_call_plan(rt, class) {
                typeops::ClassCallPlan::PythonInit {
                    class_version,
                    metatype_version,
                    init,
                } => Some((
                    Op::CALL_NATIVE,
                    metatype_version,
                    CLASS_PY_INIT,
                    class_version,
                    init,
                )),
                typeops::ClassCallPlan::AllocateOnly {
                    class_version,
                    metatype_version,
                } => Some((
                    Op::CALL_NATIVE,
                    metatype_version,
                    CLASS_ALLOCATE_ONLY,
                    class_version,
                    Value::NONE,
                )),
                typeops::ClassCallPlan::Generic => {
                    let version = class.ty().version.get();
                    let class_version = class.version.get();
                    if version != 0
                        && class_version != 0
                        && typeops::uses_default_type_call(rt, class)
                    {
                        Some((
                            Op::CALL_NATIVE,
                            version,
                            NATIVE_CLASS,
                            class_version,
                            Value::NONE,
                        ))
                    } else {
                        None
                    }
                }
            }
        } else {
            None
        }
    } else if window == Window::NoSelf
        && let Some(NativeEntry::Bound { .. }) = descr::native_entry(callee)
    {
        // A builtin function reached through a module or class attribute (`math.sin(x)`):
        // the entry is fixed for the callable, so its identity is the whole guard.
        Some((Op::CALL_METHOD_NATIVE, 1, window as u32, 0, Value::NONE))
    } else if let Some(receiver_type) = receiver_type
        && let Some(NativeEntry::Unbound {
            owner: defining, ..
        }) = descr::native_entry(callee)
        && descr::receiver_fits(receiver_type, defining)
        && receiver_type.version.get() != 0
    {
        // A method descriptor on a receiver of this exact type (its version is unique to
        // it): the hit calls the definition's body without receiver checks.
        Some((
            Op::CALL_METHOD_NATIVE,
            receiver_type.version.get(),
            window as u32,
            0,
            Value::NONE,
        ))
    } else {
        None
    };
    let Some((form, version, aux, class_version, init)) = plan else {
        // SAFETY: the state is live and the canonical family is unchanged.
        unsafe { quicken::failed(th, state, canonical) };
        return;
    };
    // SAFETY: stress poisoning and metadata publication do not allocate.
    let poison = unsafe { quicken::poisoned(th) };
    let cached = if poison && form == Op::CALL_NATIVE {
        Value::NONE
    } else {
        callee
    };
    let version = if poison && form != Op::CALL_NATIVE {
        quicken::POISON
    } else {
        version
    };
    // SAFETY: the code owns the site; guards are published before the opcode byte.
    unsafe {
        (*site).version = version;
        (*site).aux = aux;
        (*site).cached = cached;
        (*site).class_version = class_version;
        (*site).init = init;
        Rt::from_thread(th).barrier(owner);
        quicken::install(th, at, form, state);
    }
}

// X was fetched to inspect the cache. Rewind only that payload before invoking the
// canonical body; it must consume the same X once and retain the original fault PC.
macro_rules! call_miss {
    ($st:ident, $o:ident, $site:ident, $canonical:ident) => {{
        // A miss runs in the generic variant (D8); the X fetch above is local to `st`.
        generic!($st, $o);
        // SAFETY: the verified call has just fetched its X word; the site is live.
        unsafe {
            quicken::miss($st.th, $o.start(), &raw mut (*$site).state);
            $st.pc = $st.pc.sub(1);
            $canonical($st, $o)
        }
    }};
}

/// `CALL_PY_EXACT`: identity and function-version guards, then the normal direct frame push.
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
    // SAFETY: the live code owns this cache record.
    let cache = unsafe { *site };
    if callee == cache.cached {
        // SAFETY: a Python cache stores only exact functions; identity proves the family.
        let function = unsafe { frame_function(callee) };
        if function.version() == cache.version {
            // SAFETY: identity/version imply the original exact positional signature.
            return unsafe { frame::enter_py(st, o, o.a(), o.b(), o.c(), callee) };
        }
    }
    call_miss!(st, o, site, CALL)
}

/// `CALL_METHOD_PY_EXACT`: the `LOAD_METHOD` function/receiver pair without a bound allocation.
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
    // SAFETY: the live code owns the record.
    let cache = unsafe { *site };
    if callee == cache.cached && no_self == (cache.aux == Window::NoSelf as u32) {
        // SAFETY: the cached identity was installed only for an exact Python function.
        let function = unsafe { frame_function(callee) };
        if function.version() == cache.version {
            let window = o.b() + usize::from(no_self);
            let nargs = o.c() + usize::from(!no_self);
            if no_self {
                // SAFETY: all guards succeeded before changing the spare header slot.
                unsafe { st.w(o.b() - 1, callee) };
            }
            // SAFETY: the layout and function version guarantee already-bound arguments.
            return unsafe { frame::enter_py(st, o, o.a(), window, nargs, callee) };
        }
    }
    call_miss!(st, o, site, CALL_METHOD)
}

/// `CALL_NATIVE`: direct native descriptor or default type-call dispatch.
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
    if callee == cache.cached {
        // A class plan caches a class; the downcast only re-proves it, so no panic path.
        let class = Gc::<Type>::downcast(callee);
        let valid = if cache.aux == NATIVE_FUNCTION {
            true
        } else {
            class.is_some_and(|class| {
                class.ty().version.get() == cache.version
                    && class.version.get() == cache.class_version
            })
        };
        if valid {
            if let Some(class) = class
                && (cache.aux == CLASS_PY_INIT || cache.aux == CLASS_ALLOCATE_ONLY)
            {
                let init = (cache.aux == CLASS_PY_INIT).then_some(cache.init);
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
    call_miss!(st, o, site, CALL)
}

/// `CALL_METHOD_NATIVE`: a method descriptor (`list.append`, `str.join`, `dict.get`, …) called
/// on a receiver whose exact type has the recorded version, through the definition's body
/// (`descr::call_def`, objects-api.md §16.5).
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
    if callee == cache.cached {
        let no_self = receiver.is_no_self();
        let fits = if cache.aux == Window::NoSelf as u32 {
            no_self
        } else if no_self {
            false
        } else {
            // SAFETY: `st.th` is the running runtime; the guard reads the receiver's type only.
            let rt = unsafe { &*st.th.cast::<Rt>() };
            rt.type_of(receiver).version.get() == cache.version
        };
        if fits {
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
    call_miss!(st, o, site, CALL_METHOD)
}

/// The body of a cached method descriptor on `args[0]` and the rest of `args`, or of a cached
/// builtin function on `args` (a `NO_SELF` window): directly when the arguments fit its shape,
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
    let direct = match descr::native_entry(callee) {
        Some(NativeEntry::Unbound { def, .. }) => descr::call_def(rt, def, args[0], &args[1..]),
        Some(NativeEntry::Bound { def, bound }) => descr::call_def(rt, def, bound, args),
        None => None,
    };
    to_abi(direct.unwrap_or_else(|| {
        descr::call_native(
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
        let direct = match descr::native_entry(callee) {
            Some(NativeEntry::Bound { def, bound }) => descr::call_def(rt, def, bound, args),
            Some(NativeEntry::Unbound { def, owner }) => match args.split_first() {
                Some((&receiver, rest)) if descr::receiver_fits(rt.type_of(receiver), owner) => {
                    descr::call_def(rt, def, receiver, rest)
                }
                _ => None,
            },
            None => None,
        };
        direct.unwrap_or_else(|| {
            descr::call_native(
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
    let value = slow!(st, o, make_function(st.th, code, spec));
    // SAFETY: A is a register and no input is overwritten before success.
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}

/// `MAKE_CELL`: replaces the slot with a new empty or KEEP-initialized cell.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn MAKE_CELL(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: A is a register; KEEP explicitly permits its UNBOUND value.
    let contents = if o.d() == 0 {
        Value::UNBOUND
    } else {
        // SAFETY: A is a register; KEEP explicitly permits its UNBOUND value.
        unsafe { st.r(o.a()) }
    };
    let value = slow!(st, o, make_cell(st.th, contents));
    // SAFETY: A is a register; the old value remains intact on failure.
    unsafe { st.w(o.a(), value) };
    Ctl::Next
}

/// `CELL_REF`: loads a cell itself, without dereferencing its contents.
///
/// # Safety
/// Handler-body contract.
#[inline(always)]
pub unsafe fn CELL_REF(st: &mut St, o: impl Operands) -> Ctl {
    // SAFETY: the descriptor and its slot/closure index were verified.
    let value = unsafe {
        let code = running_code(st);
        match code.cells()[o.d()].source {
            CellSource::Slot(slot) => st.r(slot as usize),
            CellSource::Closure(index) => {
                let function = frame_function(frame::header(st.base, FUNC_SLOT));
                let closure = Gc::<Tuple>::exact(function.closure()).expect("closure tuple");
                tuple::item(closure, index as usize)
            }
        }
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
    let code = Gc::<Code>::downcast(code).expect("MAKE_FUNCTION code constant");
    let spec = code::function_spec(spec);
    // SAFETY: the published frame has a function and the window is inside its slots.
    let parent = unsafe { frame_function(frame::header(vm.rt.th.base, FUNC_SLOT)) };
    let Ok(function) = function::new(vm, code, parent.globals(), parent.builtins()) else {
        return Value::ERR.to_bits();
    };
    let mut offset = spec.base as usize;
    for (flag, field) in [
        (FunctionInputs::DEFAULTS, FunctionField::Defaults),
        (FunctionInputs::KWDEFAULTS, FunctionField::KwDefaults),
        (FunctionInputs::ANNOTATE, FunctionField::Annotate),
        (FunctionInputs::TYPE_PARAMS, FunctionField::TypeParams),
    ] {
        if spec.inputs.contains(flag) {
            // SAFETY: each present flag consumes one verified input slot.
            let value = unsafe { vm.rt.th.base.add(offset).read() };
            function::set_field(vm, function, field, value);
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
        function::set_field(vm, function, FunctionField::Closure, closure);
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
    let result = merge_mapping(rt, target, source);
    let result = match result {
        Err(_) if rt.catch(Exc::AttributeError) => {
            call::function_str(rt, callee).and_then(|callee| {
                Err(rt.raise(
                    Exc::TypeError,
                    format_args!(
                        "{callee} argument after ** must be a mapping, not {}",
                        rt.type_name(source)
                    ),
                ))
            })
        }
        Err(error) if rt.pending_matches(Exc::KeyError) => {
            let exception = rt.take_exception();
            let name = rt.name(Name::Args);
            match attribute::getattr(rt, exception, name) {
                Ok(args) => {
                    let args = Gc::<Tuple>::exact(args).expect("exception args tuple");
                    if tuple::len(args) == 1 {
                        duplicate_keyword(rt, callee, tuple::item(args, 0))
                    } else {
                        Err(rt.raise_value(exception))
                    }
                }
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

fn merge_mapping(rt: &mut Rt, target: Gc<Dict>, source: Value) -> PyResult<()> {
    if let Some(source) = Gc::<Dict>::exact(source) {
        let version = source.keys_version.get();
        let mut cursor = 0;
        while let Some((key, value)) = dict::next_item(source, &mut cursor) {
            merge_item(rt, target, key, value)?;
            if source.keys_version.get() != version {
                return Err(rt.raise(Exc::RuntimeError, "dict mutated during update"));
            }
        }
        return Ok(());
    }
    let keys_name = rt.name(Name::Keys);
    let keys_method = attribute::getattr(rt, source, keys_name)?;
    let keys = objects::call::call(rt, keys_method, &[], Value::NONE)?;
    let iterator = match container::iter(rt, keys) {
        Ok(iterator) => iterator,
        Err(_) if rt.catch(Exc::TypeError) => {
            return Err(rt.raise(
                Exc::TypeError,
                format_args!(
                    "{}.keys() returned a non-iterable (type {})",
                    rt.type_name(source),
                    rt.type_name(keys)
                ),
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
            return Err(rt.raise(Exc::KeyError, key));
        }
        let value = container::getitem(rt, source, key)?;
        dict::setitem(rt, target, key, value)?;
    }
    // Non-str keys are checked by CALL_EX, not here: duplicate-key errors in a later
    // merge take precedence, as they do in CPython.
    Ok(())
}

fn merge_item(rt: &mut Rt, target: Gc<Dict>, key: Value, value: Value) -> PyResult<()> {
    if dict::contains(rt, target, key)? {
        return Err(rt.raise(Exc::KeyError, key));
    }
    dict::setitem(rt, target, key, value)
}
