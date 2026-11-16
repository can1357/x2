//! Generators, coroutines and async generators.
//!
//! The generator, coroutine and async-generator families (codegen.md §1.6, PLAN.md F8), and
//! the frame side of their lifecycle: how a suspended object becomes a running `GEN` frame
//! and how that frame leaves again.
//!
//! # The object
//!
//! All three families share [`GenCore`] followed inline by the **slot image**: `framesize`
//! values, the frame's slots while it is not running. Slot 0 of resumable code is the object
//! itself. The core holds the state ([`GenState`]), the function (giving the code, `KBASE`
//! and globals), `__name__`/`__qualname__`, the resume PC, the PC of the suspended `YIELD`,
//! the slot that receives the next sent value, and the object's own handled-exception entry
//! (codegen.md §1.2), which is linked on top of the thread's stack while the frame runs.
//!
//! # Entering and leaving a `GEN` frame
//!
//! A resume copies the image onto the value stack above the current frame's top, writes a
//! `GEN` header, links the exception entry and continues at the saved PC (PC 0 runs `ENTER`,
//! the `MAKE_CELL`s and `RESUME` first). The header's `ret` word says who resumed it:
//!
//! - **Rust** ([`resume_native`]: `send()`, `__next__`, `throw()`, the async-generator
//!   protocol objects): the `info` word has [`frame::INFO_NATIVE_RESUMER`] and `ret` holds
//!   the resumer's published PC (for frame walking). The frame runs in a nested driver; a yield or a
//!   return leaves that driver with the value (`Ctl::Exit`), and the resumer reads
//!   [`GenCore::state`] to tell them apart (`Suspended` yielded, `Finished` returned or
//!   raised, the latter with exit word `ERR`).
//! - **Python** ([`resume_from_send`], the `SEND` handler): `ret` is the PC after `SEND`'s X
//!   word and `ret_dst` is `SEND`'s A. No native recursion. A yield writes the value to
//!   `R[A]` of the resumer and continues after `SEND` (fall through); a return writes it and
//!   continues at `SEND`'s jump target (the X word just before `ret`).
//!
//! [`suspend`] (the `YIELD` handler) and [`finish`] (`RETURN`/`RETURN_NONE` in a `GEN` frame)
//! are the two ways out besides an exception, which the unwinder handles: it finishes the
//! object, turns `StopIteration` (and, in an async generator, `StopAsyncIteration`) into
//! `RuntimeError` (PEP 479) and continues in the resumer. A running `GEN` frame counts
//! against the recursion limit like any other frame.
//!
//! # Creation and the protocol
//!
//! Calling a function whose code is resumable binds the arguments into a fresh image
//! ([`crate::call`]) and returns the object; no instruction runs. [`send`], [`throw_args`] and
//! [`close`] implement the generator protocol of codegen.md §1.6 for the builtins' methods
//! (`send`, `__next__`, `throw`, `close`, and the async-generator protocol objects built on
//! them), returning [`Sent`] so the caller can turn a return into `StopIteration` or
//! `StopAsyncIteration`. A `throw()` into an object that never ran raises at its first
//! instruction (no handler covers the prologue, so it finishes the object), so `RESUME`
//! simply stores `None` in its A. [`finalize`] is CPython's finalizer for suspended
//! objects, for the collector's finalizer queue.
//!
//! # Python-visible attributes (for the builtins engineers)
//!
//! | Attribute | Behaviour |
//! |---|---|
//! | `gi_code` / `cr_code` / `ag_code` | `func.__code__` |
//! | `gi_running` / `cr_running` / `ag_running` | state is `Running` (`ag_running` is the async flag, [`ASYNC_RUNNING`]) |
//! | `gi_suspended` / `cr_suspended` | state is `Suspended` |
//! | `gi_frame` / `cr_frame` / `ag_frame` | [`traceback::generator_frame`]: one cached frame object until finished, then `None` |
//! | `gi_yieldfrom` / `cr_await` / `ag_await` | [`AnyGen::delegate`] |
//! | `cr_origin` | `None` |
//! | `__name__`, `__qualname__` | [`GenCore::name`], [`GenCore::qualname`]; settable to str |
//! | `send`, `throw`, `close`, `__next__`, `__iter__`, `__await__`, `asend`, `athrow`, `aclose`, `__anext__`, `__aiter__` | codegen.md §1.6 |
//! | `__repr__` | `<generator object QUALNAME at 0x…>` (`coroutine`, `async_generator`) |

use core::cell::Cell;
use core::ops::Deref;
use core::ptr::{self, NonNull};
use core::slice;

use abi::{
    CALLER_BASE_SLOT, CallerBase, Ctl, FRAME_HEADER_SLOTS, FUNC_SLOT, FrameInfo, FrameKind,
    FrameRet, GcFlags, GcHeader, INFO_SLOT, Kind, ObjKind, Op, RET_SLOT, St, Value, Wide,
    branch_barrier,
};
use compiler::CodeFlags;
use compiler::opflags::YIELD_DELEGATED;
use gc::Tracer;
use objects::string::Str;
use objects::{
    BuiltinType, ErrArg, Exc, Gc, HeapObject, InstanceLayout, Name, PyResult, Raised, Rt, Type,
    attribute, call, copy_values, family_of, intern, mro, repr, to_abi,
};

use crate::code::{Code, running_code};
use crate::coro::normalize_throw;
use crate::frame::{self, Start};
use crate::function::{Function, FunctionField, frame_function};
use crate::operand::Operands;
use crate::slow::{RECURSION_MESSAGE, generic, recursion_error, slow};
use crate::state::{ExcEntry, VmThread};
use crate::traceback;

/// Where a generator is in its life.
#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GenState {
    /// Created by a call; no instruction has run.
    Created = 0,
    /// Suspended at a `YIELD`.
    Suspended = 1,
    /// Its frame is on the value stack.
    Running = 2,
    /// Returned or raised; never runs again.
    Finished = 3,
}

/// Which of the three families an object is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GenKind {
    /// `generator`.
    Generator,
    /// `coroutine`.
    Coroutine,
    /// `async_generator`.
    AsyncGenerator,
}

impl GenKind {
    /// The family a call of `code` creates; `None` for code that is not resumable.
    pub const fn of(code: &Code) -> Option<Self> {
        if code.has_flags(CodeFlags::GENERATOR) {
            Some(Self::Generator)
        } else if code.has_flags(CodeFlags::COROUTINE) {
            Some(Self::Coroutine)
        } else if code.has_flags(CodeFlags::ASYNC_GENERATOR) {
            Some(Self::AsyncGenerator)
        } else {
            None
        }
    }

    /// The builtin type of objects of this family.
    pub const fn builtin(self) -> BuiltinType {
        match self {
            Self::Generator => BuiltinType::Generator,
            Self::Coroutine => BuiltinType::Coroutine,
            Self::AsyncGenerator => BuiltinType::AsyncGenerator,
        }
    }
}

/// [`GenCore::send_slot`] while no slot receives a sent value (a fresh object: `RESUME`
/// stores the first value itself).
pub const NO_SEND_SLOT: u32 = u32::MAX;

/// [`GenCore::flags`] bit owned by the async-generator protocol: an `asend`/`athrow`
/// awaitable is running (`ag_running`).
pub const ASYNC_RUNNING: u32 = 1 << 0;
/// [`GenCore::flags`] bit owned by the async-generator protocol: the finalizer hooks of
/// `sys.set_asyncgen_hooks` were looked up.
pub const ASYNC_HOOKS_INITED: u32 = 1 << 1;
/// [`GenCore::flags`] bit owned by the coroutine protocol: a coroutine was awaited (for
/// `RuntimeError: cannot reuse already awaited coroutine`).
pub const AWAITED: u32 = 1 << 2;
/// [`GenCore::flags`] bit owned by finalization: the object is registered with the heap's
/// finalizer list (gc.md "Phase 7 design" (d)).
pub const FINALIZER_REGISTERED: u32 = 1 << 8;

/// The state shared by the three families; the slot image follows it inline.
#[repr(C)]
#[derive(Debug)]
pub struct GenCore {
    header: GcHeader,
    state: Cell<GenState>,
    flags: Cell<u32>,
    pc: Cell<u32>,
    yield_pc: Cell<u32>,
    send_slot: Cell<u32>,
    nslots: Cell<u32>,
    image_top: Cell<u32>,
    func: Cell<Value>,
    name: Cell<Value>,
    qualname: Cell<Value>,
    finalizer: Cell<Value>,
    frame: Cell<Value>,
    exc: ExcEntry,
}

impl GenCore {
    /// The life-cycle state.
    #[inline]
    pub const fn state(&self) -> GenState {
        self.state.get()
    }

    /// Protocol flags ([`ASYNC_RUNNING`], [`ASYNC_HOOKS_INITED`], [`AWAITED`]).
    #[inline]
    pub const fn flags(&self) -> u32 {
        self.flags.get()
    }

    /// Replaces the protocol flags.
    #[inline]
    pub fn set_flags(&self, flags: u32) {
        self.flags.set(flags);
    }

    /// Word offset where the next resume continues; 0 before the first resume.
    #[inline]
    pub const fn pc(&self) -> u32 {
        self.pc.get()
    }

    /// Word offset of the `YIELD` the object is suspended at (meaningful when `Suspended`).
    #[inline]
    pub const fn yield_pc(&self) -> u32 {
        self.yield_pc.get()
    }

    /// The register that receives the next sent value, or [`NO_SEND_SLOT`].
    #[inline]
    pub const fn send_slot(&self) -> u32 {
        self.send_slot.get()
    }

    /// Slots in the image: the code's `framesize`.
    #[inline]
    pub const fn nslots(&self) -> usize {
        self.nslots.get() as usize
    }

    /// The function whose code this object runs.
    #[inline]
    pub fn func(&self) -> Gc<Function> {
        Gc::<Function>::exact(self.func.get()).expect("a generator's function is a function")
    }

    /// `__name__`.
    #[inline]
    pub const fn name(&self) -> Value {
        self.name.get()
    }

    /// `__qualname__`.
    #[inline]
    pub const fn qualname(&self) -> Value {
        self.qualname.get()
    }

    /// The finalizer `sys.set_asyncgen_hooks` installed when an async generator first ran
    /// ([`finalize`] calls it), or `None`.
    #[inline]
    pub const fn finalizer(&self) -> Value {
        self.finalizer.get()
    }

    /// The cached frame object ([`traceback::generator_frame`]), or `None` before the first
    /// access.
    #[inline]
    pub const fn frame(&self) -> Value {
        self.frame.get()
    }

    /// The object's handled-exception entry.
    #[inline]
    pub const fn exc(&self) -> &ExcEntry {
        &self.exc
    }

    /// Content size: the core plus the image.
    const fn content_size(&self) -> usize {
        size_of::<Self>() + self.nslots() * size_of::<Value>()
    }

    /// The image, read through `self`'s own allocation.
    const fn image(&self) -> &[Value] {
        // SAFETY: the image follows the core inline and holds `nslots` initialised values
        // (zero bits are `0.0` until the constructor stores `UNBOUND`).
        unsafe { slice::from_raw_parts(ptr::from_ref(self).add(1).cast::<Value>(), self.nslots()) }
    }

    /// Reports every value the object holds.
    fn trace(&self, tracer: &mut Tracer) {
        tracer.values(&[
            self.func.get(),
            self.name.get(),
            self.qualname.get(),
            self.finalizer.get(),
            self.frame.get(),
            self.exc.value(),
        ]);
        tracer.values(self.image());
    }
}

macro_rules! gen_families {
    ($($(#[$doc:meta])* $name:ident = $kind:ident;)*) => {$(
        $(#[$doc])*
        #[repr(C)]
        #[derive(Debug)]
        pub struct $name {
            core: GenCore,
        }

        // SAFETY: `#[repr(C)]` with the core (header first) first; all-zero is a valid
        // `Created` object with an empty image; `trace` reports the core and the image; the
        // size covers exactly the image allocated.
        unsafe impl HeapObject for $name {
            const KIND: ObjKind = ObjKind::$kind;

            fn trace(&self, tracer: &mut Tracer) {
                self.core.trace(tracer);
            }

            fn size(&self) -> usize {
                self.core.content_size()
            }
        }
    )*};
}

gen_families! {
    /// A `generator` object.
    Generator = Generator;
    /// A `coroutine` object.
    Coroutine = Coroutine;
    /// An `async_generator` object.
    AsyncGenerator = AsyncGenerator;
}

/// A pointer to an object of any of the three families, like a `Gc` (`Copy`, kept alive by
/// being on the native stack or in a traced field).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct AnyGen {
    core: NonNull<GenCore>,
    kind: GenKind,
}

impl Deref for AnyGen {
    type Target = GenCore;

    #[inline(always)]
    fn deref(&self) -> &GenCore {
        // SAFETY: an `AnyGen` only exists for a live object of one of the three families.
        unsafe { self.core.as_ref() }
    }
}

impl AnyGen {
    /// The object behind `value` if it is a generator, coroutine or async generator.
    pub fn downcast(value: Value) -> Option<Self> {
        let kind = match family_of(value)? {
            ObjKind::Generator => GenKind::Generator,
            ObjKind::Coroutine => GenKind::Coroutine,
            ObjKind::AsyncGenerator => GenKind::AsyncGenerator,
            _ => return None,
        };
        Some(Self {
            core: NonNull::new(value.as_ptr::<GenCore>())?,
            kind,
        })
    }

    /// Which family.
    #[inline]
    pub const fn kind(self) -> GenKind {
        self.kind
    }

    /// The boxed value (always `Obj`: the three types have no dedicated tag).
    #[inline]
    pub fn value(self) -> Value {
        Value::heap(Kind::Obj, self.core.as_ptr())
    }

    /// The object as an untyped heap pointer, for the barrier.
    #[inline]
    pub const fn header_ptr(self) -> NonNull<GcHeader> {
        self.core.cast()
    }

    /// The first image slot, with the provenance of the whole object.
    #[inline(always)]
    pub const fn slots(self) -> *mut Value {
        // SAFETY: the image starts right after the core, inside the object's allocation.
        unsafe { self.core.as_ptr().add(1).cast() }
    }

    /// Stores image slot `index` behind the barrier (the binder fills the image this way).
    pub fn set_slot(self, rt: &Rt, index: usize, value: Value) {
        assert!(index < self.nslots(), "image slot {index} out of range");
        rt.barrier_object(self.header_ptr());
        // SAFETY: in range of the image.
        unsafe { self.slots().add(index).write(value) };
        // Keep `[image_top, nslots)` all `None` (see `suspend`).
        if index >= self.image_top.get() as usize {
            self.image_top.set(index as u32 + 1);
        }
    }

    /// Sets `__name__`.
    pub fn set_name(self, rt: &Rt, name: Value) {
        rt.barrier_object(self.header_ptr());
        self.name.set(name);
    }

    /// Sets `__qualname__`.
    pub fn set_qualname(self, rt: &Rt, qualname: Value) {
        rt.barrier_object(self.header_ptr());
        self.qualname.set(qualname);
    }

    /// Records the async-generator finalizer (the protocol's first iteration does).
    pub fn set_finalizer(self, rt: &Rt, finalizer: Value) {
        rt.barrier_object(self.header_ptr());
        self.finalizer.set(finalizer);
    }

    /// Caches the frame object ([`traceback::generator_frame`] does).
    pub fn set_frame(self, rt: &Rt, frame: Value) {
        rt.barrier_object(self.header_ptr());
        self.frame.set(frame);
    }

    /// Moves the life-cycle state (the protocol code decides when).
    #[inline]
    pub fn set_state(self, state: GenState) {
        self.state.set(state);
    }

    /// The delegate of a suspended `yield from` / `await`: `R[A-1]` of the `YIELD` it is
    /// suspended at, when that `YIELD` is `YIELD_DELEGATED` (`gi_yieldfrom`, `cr_await`).
    pub fn delegate(self) -> Option<Value> {
        let a = self.delegating_yield()?;
        // SAFETY: `a - 1 < nslots`: the verifier checked `A` against the frame size.
        Some(unsafe { *self.slots().add(a - 1) })
    }

    /// When suspended at a `YIELD_DELEGATED` (inside a delegation loop), that `YIELD`'s A.
    fn delegating_yield(self) -> Option<usize> {
        if self.state() != GenState::Suspended {
            return None;
        }
        let at = self.func().code().at(self.yield_pc());
        // SAFETY: `yield_pc` is the start of a `YIELD` in this code, possibly WIDE-prefixed,
        // and the verifier guarantees the core word follows a prefix.
        let (a, c) = unsafe {
            let first = *at;
            if first.op_byte() == Op::WIDE as u8 {
                let wide = Wide::new(first, *at.add(1));
                (wide.a(), wide.c())
            } else {
                (first.a(), first.c())
            }
        };
        (c == YIELD_DELEGATED as usize && a != 0).then_some(a)
    }
}

/// Registers the three families and their types' layouts (variable size).
pub fn init(rt: &mut Rt) {
    rt.register_kind::<Generator>();
    rt.register_kind::<Coroutine>();
    rt.register_kind::<AsyncGenerator>();
    for (builtin, kind) in [
        (BuiltinType::Generator, ObjKind::Generator),
        (BuiltinType::Coroutine, ObjKind::Coroutine),
        (BuiltinType::AsyncGenerator, ObjKind::AsyncGenerator),
    ] {
        rt.set_builtin_layout(builtin, InstanceLayout::family(kind));
    }
}

/// Creates a resumable object.
///
/// A fresh object of `kind` for `function`: state `Created`, every image slot `UNBOUND`,
/// name and qualname from the function, no finalizer. The caller binds the
/// arguments into the image (slot 0 = the object, parameters from slot 1) with
/// [`AnyGen::set_slot`].
pub fn alloc(rt: &mut Rt, kind: GenKind, function: Gc<Function>) -> PyResult<AnyGen> {
    let code = function.code();
    let nslots = code.framesize();
    let Ok(count) = u32::try_from(nslots) else {
        return Err(rt.raise(Exc::SystemError, "generator frame too large"));
    };
    let size = size_of::<GenCore>() + nslots * size_of::<Value>();
    let ty = rt.ty(kind.builtin());
    let header = match kind {
        GenKind::Generator => rt.alloc::<Generator>(ty, size)?.header_ptr(),
        GenKind::Coroutine => rt.alloc::<Coroutine>(ty, size)?.header_ptr(),
        GenKind::AsyncGenerator => rt.alloc::<AsyncGenerator>(ty, size)?.header_ptr(),
    };
    let object = AnyGen {
        core: header.cast(),
        kind,
    };
    // Nothing below allocates: the object is complete before anything can trace it again.
    object.nslots.set(count);
    object.image_top.set(count);
    for index in 0..nslots {
        // SAFETY: the image holds `nslots` slots.
        unsafe { object.slots().add(index).write(Value::UNBOUND) };
    }
    rt.barrier_object(object.header_ptr());
    object.func.set(Value::heap(Kind::Func, function.as_ptr()));
    object.name.set(function.field(FunctionField::Name));
    object.qualname.set(function.field(FunctionField::QualName));
    object.finalizer.set(Value::NONE);
    object.frame.set(Value::NONE);
    object.exc.clear();
    object.exc.set_owner(object.header_ptr());
    object.send_slot.set(NO_SEND_SLOT);
    object.state.set(GenState::Created);
    if kind == GenKind::Coroutine {
        // A coroutine that is never awaited warns when it dies.
        register_finalizer(rt, object);
    }
    Ok(object)
}

/// Registers `object` with the heap's finalizer list, once.
fn register_finalizer(rt: &mut Rt, object: AnyGen) {
    if object.flags() & FINALIZER_REGISTERED == 0 {
        object.set_flags(object.flags() | FINALIZER_REGISTERED);
        rt.register_finalizer(object.value());
    }
}

/// What a resume from Rust produced.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Sent {
    /// The object yielded this value and is suspended.
    Yielded(Value),
    /// The object returned this value and is finished (`StopIteration(value)` for `send`,
    /// the `await` result for a coroutine, `StopAsyncIteration` for an async generator).
    Returned(Value),
}

/// How a resume from Rust starts.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Resume {
    /// Continue at the resume point, delivering this value to the send slot.
    Send(Value),
    /// Raise this exception instance where the object is suspended (at its `YIELD`, or at
    /// its first instruction when it never ran).
    Throw(Value),
}

impl GenKind {
    /// The noun CPython's messages use: `generator`, `coroutine`, `async generator`.
    pub const fn noun(self) -> &'static str {
        match self {
            Self::Generator => "generator",
            Self::Coroutine => "coroutine",
            Self::AsyncGenerator => "async generator",
        }
    }
}

/// Copies `object`'s image to `base`, delivers `sent` to the send slot (when there is one),
/// writes the `GEN` header and makes the object the running one. Allocates nothing; the
/// caller has counted the frame.
///
/// Inlined so `ITER_NEXT_GEN` and `SEND` stay calls-free on their resume path (an outlined
/// copy saved and restored twelve registers per resume).
///
/// # Safety
/// `base + nslots` fits the value stack; `object` is `Created` or `Suspended`.
#[inline(always)]
unsafe fn push_frame(
    vm: &mut VmThread,
    object: AnyGen,
    base: *mut Value,
    caller: *mut Value,
    ret: FrameRet,
    info: FrameInfo,
    sent: Option<Value>,
) {
    let nslots = object.nslots();
    // Image slots at or above `image_top` are `None` and dead: a fresh object's top is
    // `nslots`, a suspended one's the YIELD's live top (`suspend`), raised by `set_slot`. Only
    // the part below it is copied; the stack's own slots above it hold values or `None` (the
    // collector's invariant), never read before written. Reading the top from the object,
    // not the code's live-top table, keeps the resume free of the function → code → table
    // load chain.
    let copied = object.image_top.get() as usize;
    // SAFETY: caller contract: the frame fits, and the image and the stack never overlap.
    unsafe {
        copy_values(object.slots(), base, copied);
        if let Some(sent) = sent
            && object.send_slot() != NO_SEND_SLOT
        {
            base.add(object.send_slot() as usize).write(sent);
        }
        base.offset(CALLER_BASE_SLOT)
            .write(CallerBase::new(caller).to_value());
        base.offset(RET_SLOT).write(ret.to_value());
        base.offset(FUNC_SLOT).write(object.func.get());
        base.offset(INFO_SLOT).write(info.to_value());
        vm.push_handled(object.exc());
        frame::note_top(&mut vm.rt.th, base.add(nslots));
    }
    object.set_state(GenState::Running);
}

/// Resumes an object from Rust.
///
/// Resumes `object` from Rust and runs it in a nested driver until it yields, returns or
/// raises. Returns the exit word: the yielded or returned value (tell them apart with
/// [`GenCore::state`]) or `ERR`. The caller has checked the state (`Created` or
/// `Suspended`) and, for [`Resume::Send`] into a `Created` object, that the value is
/// `None`. [`send`], [`throw_args`] and [`close`] do all of that.
pub fn resume_native(vm: &mut VmThread, object: AnyGen, resume: Resume) -> u64 {
    if vm.check_native_nesting().is_err() {
        return Value::ERR.to_bits();
    }
    let th = vm.thread_ptr();
    let nslots = object.nslots();
    // SAFETY: `th` is this state's thread; its published base is the innermost frame.
    let (caller, base, fits) = unsafe {
        let caller = (*th).base;
        let base = frame::frame_top(caller).add(FRAME_HEADER_SLOTS);
        (
            caller,
            base,
            base.add(nslots + FRAME_HEADER_SLOTS) <= (*th).stack_end,
        )
    };
    if !fits || !frame::push_depth(&mut vm.rt.th) {
        return to_abi(Err(vm.rt.raise(Exc::RecursionError, RECURSION_MESSAGE)));
    }
    let code = object.func().code();
    // SAFETY: as above.
    let ret = FrameRet::new(unsafe { (*th).pc }, FrameKind::Gen);
    let info = FrameInfo::new(0, frame::INFO_NATIVE_RESUMER, 0);
    let start = match resume {
        Resume::Send(sent) => {
            // SAFETY: the frame fits (checked above); the caller checked the state.
            unsafe { push_frame(vm, object, base, caller, ret, info, Some(sent)) };
            Start::At(code.at(object.pc()))
        }
        Resume::Throw(exception) => {
            let at = if object.state() == GenState::Created {
                code.at(0)
            } else {
                code.at(object.yield_pc())
            };
            // SAFETY: as above.
            unsafe { push_frame(vm, object, base, caller, ret, info, None) };
            let _ = vm.raise_propagating(exception);
            Start::RaiseAt(at)
        }
    };
    // SAFETY: the GEN frame at `base` is complete and `start` is its resume point.
    unsafe { frame::run_nested(vm, start, base) }
}

/// Resumes a delegate from SEND.
///
/// The `SEND` handler's resume of an exact generator or coroutine delegate: pushes its `GEN`
/// frame above the running frame and continues there. `SEND` has fetched its X word, so
/// `st.pc` is the instruction after it; `ret_dst` is `SEND`'s A. The caller has checked the
/// state and the sent value as [`send`] does.
///
/// # Safety
/// `st` is a running handler's state.
#[inline(always)]
pub unsafe fn resume_from_send(
    st: &mut St,
    o: impl Operands,
    object: AnyGen,
    sent: Value,
    ret_dst: usize,
) -> Ctl {
    // SAFETY: caller contract.
    unsafe { resume_in_driver(st, o, object, sent, ret_dst, 0) }
}

/// Resumes a generator from `ITER_NEXT_GEN`.
///
/// The `for`-loop resume of an exact generator (`next()` without a native call): pushes its
/// `GEN` frame above the running frame with [`INFO_ITER_RESUMER`] and continues there. A
/// yield writes the item to `R[ret_dst]` and continues at `ITER_NEXT`'s jump target (the
/// loop body); a return continues after the instruction (the loop's exit) without writing
/// and without a `StopIteration`. `ITER_NEXT_GEN` has fetched its X word; the generator is
/// `Created` or `Suspended`.
///
/// # Safety
/// `st` is a running handler's state.
#[inline(always)]
pub unsafe fn resume_from_iter(
    st: &mut St,
    o: impl Operands,
    object: AnyGen,
    ret_dst: usize,
) -> Ctl {
    // SAFETY: caller contract.
    unsafe { resume_in_driver(st, o, object, Value::NONE, ret_dst, INFO_ITER_RESUMER) }
}

/// `FrameInfo` flag of a `GEN` frame resumed by `ITER_NEXT_GEN`: a yield jumps to the loop
/// body, a return falls through (see [`resume_from_iter`]).
pub const INFO_ITER_RESUMER: u16 = 2;

/// The shared body of [`resume_from_send`] and [`resume_from_iter`].
///
/// # Safety
/// As [`resume_from_send`].
#[inline(always)]
unsafe fn resume_in_driver(
    st: &mut St,
    o: impl Operands,
    object: AnyGen,
    sent: Value,
    ret_dst: usize,
    flags: u16,
) -> Ctl {
    let nslots = object.nslots();
    // SAFETY: the running frame's code is at `kbase[-6]`; its top is inside the stack.
    let (caller, base, fits) = unsafe {
        let caller = st.base;
        let base = caller.add(running_code(st).framesize() + FRAME_HEADER_SLOTS);
        (
            caller,
            base,
            base.add(nslots + FRAME_HEADER_SLOTS) <= (*st.th).stack_end,
        )
    };
    // SAFETY: `st.th` is the running thread.
    if !fits || !frame::push_depth(unsafe { &mut *st.th }) {
        let _ = slow!(st, o, recursion_error(st.th));
        return Ctl::Raise;
    }
    // SAFETY: `st.th` is the running thread; nothing else borrows its state during the call.
    let vm = unsafe { VmThread::from_thread(st.th) };
    // SAFETY: a generator's function is an exact function (`alloc`), kept alive by it.
    let function = unsafe { frame_function(object.func.get()) };
    // SAFETY: the frame fits; the caller checked the state.
    unsafe {
        let info = FrameInfo::new(ret_dst as u16, flags, 0);
        push_frame(
            vm,
            object,
            base,
            caller,
            FrameRet::new(st.pc, FrameKind::Gen),
            info,
            Some(sent),
        );
    }
    st.base = base;
    st.kbase = function.kbase();
    // The entry is word 0 of the execution copy, so the resume point is `entry + pc`.
    // SAFETY: `pc` is a word offset inside that copy (the start or a recorded resume point).
    st.pc = unsafe { function.entry().add(object.pc() as usize) };
    Ctl::Next
}

/// The object running in the current `GEN` frame (slot 0).
///
/// # Safety
/// `base` is the `BASE` of a frame running resumable code.
#[inline(always)]
pub unsafe fn running(base: *mut Value) -> AnyGen {
    // SAFETY: slot 0 of resumable code is the object (codegen.md §1.1), so the downcast
    // succeeds; no panic branch keeps `YIELD`'s fast variant a leaf.
    unsafe { AnyGen::downcast(base.read()).unwrap_unchecked() }
}

/// Image slots `suspend`'s fast variant moves with fixed-size loads and stores
/// ([`copy_values`] needs no `memcpy` call up to this count).
const LEAF_SLOTS: usize = 16;

/// `None` rows that clear up to [`LEAF_SLOTS`] stale image slots as one short copy.
static NONE_SLOTS: [Value; LEAF_SLOTS] = [Value::NONE; LEAF_SLOTS];

/// Whether a store into `object` must take the barrier's slow path (`gc::Heap::barrier`
/// remembers objects whose header has [`GcFlags::WATCH`]).
#[inline(always)]
const fn watched(object: AnyGen) -> bool {
    // SAFETY: the object is live, so its header's `gc` byte is readable.
    let bits = unsafe {
        object
            .header_ptr()
            .cast::<u8>()
            .add(GcHeader::GC_OFFSET)
            .read()
    };
    GcFlags::from_bits(bits).contains(GcFlags::WATCH)
}

/// Suspends a generator at YIELD.
///
/// `YIELD`: copies the frame back into the image, records where to resume and where the next
/// sent value goes, unlinks the exception entry and delivers `value` to the resumer.
/// `st.pc` is already the next instruction; `send_slot` is `YIELD`'s B.
///
/// # Safety
/// `st` is a running handler's state in a `GEN` frame.
#[inline(always)]
pub unsafe fn suspend(st: &mut St, o: impl Operands, value: Value, send_slot: usize) -> Ctl {
    // SAFETY: caller contract.
    let object = unsafe { running(st.base) };
    // SAFETY: `st.th` is the running thread.
    let vm = unsafe { VmThread::from_thread(st.th) };
    // The frame's own code, from `KBASE`: no function → code load chain.
    // SAFETY: `st.kbase` is the running generator frame's `K[0]` (caller contract).
    let code = unsafe { running_code(st) };
    // SAFETY: both PCs belong to the running generator frame's execution copy.
    let (next_pc, yield_pc) = unsafe { (code.pc_of(st.pc), code.pc_of(o.start())) };
    // A delegated YIELD without a WIDE prefix resumes at its SEND, the two words before it
    // (codegen.md §1.5.10); a WIDE one at the next instruction (its `JMP` back to the SEND).
    // SAFETY: `o.start()` is this instruction's first word.
    let first = unsafe { *o.start() };
    // Byte compares: `Ins::op` decodes through the whole opcode table.
    let resume_pc = if first.op_byte() == Op::YIELD as u8 && first.c() == YIELD_DELEGATED as usize {
        yield_pc - 2
    } else {
        next_pc
    };
    // Only the YIELD's live slots are kept; the rest of the image becomes `None`, so the
    // image never holds a value the collector stopped seeing (it is traced whole). Only
    // `[live, image_top)` can still hold one: the slots past the previous suspension's live
    // top are `None` already, so suspension is O(live), not O(frame).
    let live = code.live_top(yield_pc).min(object.nslots());
    let stale = (object.image_top.get() as usize).max(live) - live;
    // A generator suspended inside a try/with/finally must run that cleanup when it dies, and
    // an async generator may have a finalizer hook: both need finalization (registered once,
    // so a registered object skips the handler-table search).
    let register = object.flags() & FINALIZER_REGISTERED == 0
        && (object.kind() == GenKind::AsyncGenerator || code.handler_at(yield_pc).is_some());
    // The steady state (short copies, no remembered-set entry, no registration) makes no
    // call, so the fast variant is a leaf; the rest runs in the generic variant (D8). Nothing
    // was written yet.
    if live > LEAF_SLOTS || stale > LEAF_SLOTS || register || watched(object) {
        generic!(st, o);
    }
    // The clamps change nothing where they apply (the fast variant bailed otherwise); they
    // let the compiler drop the `memcpy` arm of the copies there.
    let (copied, cleared) = if o.fast() {
        (live.min(LEAF_SLOTS), stale.min(LEAF_SLOTS))
    } else {
        (live, stale)
    };
    // SAFETY: the frame holds `nslots >= live` slots and the image `nslots >= live + stale`;
    // `NONE_SLOTS` is read only when `cleared <= LEAF_SLOTS`.
    unsafe {
        copy_values(st.base, object.slots(), copied);
        if cleared <= LEAF_SLOTS {
            copy_values(NONE_SLOTS.as_ptr(), object.slots().add(live), cleared);
        } else {
            for index in live..live + cleared {
                object.slots().add(index).write(Value::NONE);
            }
        }
    }
    object.image_top.set(live as u32);
    // In the fast variant the object is not watched, so the barrier would do nothing.
    if !o.fast() {
        vm.rt.barrier_object(object.header_ptr());
    }
    object.pc.set(resume_pc);
    object.yield_pc.set(yield_pc);
    if register {
        register_finalizer(&mut vm.rt, object);
    }
    object.send_slot.set(send_slot as u32);
    object.set_state(GenState::Suspended);
    vm.pop_handled(object.exc());
    // SAFETY: caller contract.
    unsafe { deliver(st, value, Completion::Yielded) }
}

/// `RETURN`/`RETURN_NONE` in a `GEN` frame: marks the object finished, drops its image and
/// handled exception, unlinks its entry and delivers `value` to the resumer.
///
/// # Safety
/// `st` is a running handler's state in a `GEN` frame.
pub unsafe fn finish(st: &mut St, value: Value) -> Ctl {
    // SAFETY: caller contract.
    let object = unsafe { running(st.base) };
    // SAFETY: `st.th` is the running thread.
    let vm = unsafe { VmThread::from_thread(st.th) };
    finish_object(vm, object);
    // SAFETY: caller contract.
    unsafe { deliver(st, value, Completion::Returned) }
}

/// Marks the running `object` (whose frame is the innermost) finished: no references kept,
/// entry unlinked. The unwinder uses this too when an exception leaves a `GEN` frame.
pub fn finish_object(vm: &VmThread, object: AnyGen) {
    retire(object);
    vm.pop_handled(object.exc());
}

/// Marks an object that is not running finished and drops its references; the image stays
/// when a frame object exists, which shows the last locals (as CPython's frame keeps them).
fn retire(object: AnyGen) {
    if object.frame().is_none() {
        for index in 0..object.nslots() {
            // SAFETY: in range of the image; `None` is an immediate, so no barrier is needed.
            unsafe { object.slots().add(index).write(Value::NONE) };
        }
    }
    object.exc().clear();
    object.set_state(GenState::Finished);
}

/// How a `GEN` frame is being left.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Completion {
    Yielded,
    Returned,
}

/// Pops the `GEN` frame (uncounting it) and hands `value` to its resumer (see the module
/// docs).
///
/// # Safety
/// `st` is a running handler's state in a `GEN` frame.
#[inline(always)]
unsafe fn deliver(st: &mut St, value: Value, completion: Completion) -> Ctl {
    // SAFETY: the header words of a GEN frame were written by `push_frame`; `st.th` is the
    // running thread.
    unsafe {
        frame::pop_depth(&mut *st.th);
        let info = FrameInfo::from_value(frame::header(st.base, INFO_SLOT));
        if info.flags() & frame::INFO_NATIVE_RESUMER != 0 {
            return Ctl::Exit(value.to_bits());
        }
        let resume = FrameRet::from_value(frame::header(st.base, RET_SLOT)).pc();
        let caller = CallerBase::from_value(frame::header(st.base, CALLER_BASE_SLOT)).base();
        st.base = caller;
        st.kbase = frame_function(caller.offset(FUNC_SLOT).read()).kbase();
        // `SEND`: a yield falls through, a return jumps; `ITER_NEXT_GEN`: a yield jumps to the
        // loop body, a return (exhaustion) falls through without a value.
        let iterating = info.flags() & INFO_ITER_RESUMER != 0;
        let jumps = iterating == (completion == Completion::Yielded);
        if !iterating || completion == Completion::Yielded {
            caller.add(info.ret_dst()).write(value);
        }
        st.pc = if jumps {
            branch_barrier();
            resume.offset(resume.sub(1).read().x_displacement())
        } else {
            resume
        };
    }
    Ctl::Next
}

/// Classifies the exit word of [`resume_native`].
fn outcome(vm: &VmThread, object: AnyGen, word: u64) -> PyResult<Sent> {
    let value = Value::from_bits(word);
    if value.is_err() {
        return Err(vm.rt.raised());
    }
    Ok(if object.state() == GenState::Suspended {
        Sent::Yielded(value)
    } else {
        Sent::Returned(value)
    })
}

/// `ValueError: generator already executing` (and the coroutine/async-generator forms).
fn already_executing(vm: &mut VmThread, object: AnyGen) -> Raised {
    let noun = object.kind().noun();
    vm.rt
        .raise(Exc::ValueError, format_args!("{noun} already executing"))
}

/// `RuntimeError: cannot reuse already awaited coroutine`.
fn reused_coroutine(vm: &mut VmThread) -> Raised {
    vm.rt
        .raise(Exc::RuntimeError, "cannot reuse already awaited coroutine")
}

/// `gen.send(value)` / `next(gen)` (with `None`) / one step of an `await`: codegen.md §1.6.
/// A finished generator or async generator reports `Returned(None)`; a finished coroutine
/// raises `RuntimeError`.
pub fn send(vm: &mut VmThread, object: AnyGen, value: Value) -> PyResult<Sent> {
    match object.state() {
        GenState::Running => Err(already_executing(vm, object)),
        GenState::Finished if object.kind() == GenKind::Coroutine => Err(reused_coroutine(vm)),
        GenState::Finished => Ok(Sent::Returned(Value::NONE)),
        GenState::Created if !value.is_none() => {
            let noun = object.kind().noun();
            Err(vm.rt.raise(
                Exc::TypeError,
                format_args!("can't send non-None value to a just-started {noun}"),
            ))
        }
        GenState::Created | GenState::Suspended => {
            let word = resume_native(vm, object, Resume::Send(value));
            outcome(vm, object, word)
        }
    }
}

/// What a `GeneratorExit` thrown into a delegating object does to its delegate (CPython's
/// `close_on_genexit`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum OnGeneratorExit {
    /// `throw()` on a generator or coroutine: close the delegate, then raise here.
    CloseDelegate,
    /// The async-generator `athrow()`/`aclose()` path: forward to the delegate like any
    /// exception, so pending awaits can run.
    Forward,
}

/// Throws into a generator.
///
/// `gen.throw(*args)` (`coroutine.throw`, the async-generator `athrow`/`aclose` objects):
/// CPython's `_gen_throw`, codegen.md §1.6. `args` are the caller's 1–3 raw arguments
/// (`exception`, or the deprecated `type, value, traceback`; the caller checked the arity).
/// While the object is suspended inside `yield from`/`await`, they go **unchanged** to the
/// delegate: an exact generator or coroutine recursively, anything else through its `throw`
/// method, whatever they are (`throw(1)` reaches the delegate's `throw` as `(1,)`). A
/// `GeneratorExit` (class or instance) closes the delegate instead, except on the
/// async-generator path. Only where the exception is injected into this object — no delegate,
/// a delegate without `throw`, or after closing — are the arguments validated and normalised
/// (`coro::normalize_throw`), and then the state is checked: running → `ValueError: … already
/// executing`, finished coroutine → `RuntimeError: cannot reuse already awaited coroutine`,
/// finished otherwise → the exception propagates, else it is raised at the `YIELD` (at the
/// first instruction of a fresh object).
pub fn throw_args(vm: &mut VmThread, object: AnyGen, args: &[Value]) -> PyResult<Sent> {
    let on_exit = if object.kind() == GenKind::AsyncGenerator {
        OnGeneratorExit::Forward
    } else {
        OnGeneratorExit::CloseDelegate
    };
    throw_raw(vm, object, args, on_exit)
}

/// [`throw_args`] with CPython's `close_on_genexit` made explicit (it carries over to
/// delegates).
fn throw_raw(
    vm: &mut VmThread,
    object: AnyGen,
    args: &[Value],
    on_exit: OnGeneratorExit,
) -> PyResult<Sent> {
    let Some(a) = object.delegating_yield() else {
        return inject(vm, object, args);
    };
    // SAFETY: `a - 1` is a slot of the image (verified register).
    let delegate = unsafe { *object.slots().add(a - 1) };
    if on_exit == OnGeneratorExit::CloseDelegate && is_generator_exit(&vm.rt, args[0]) {
        object.set_state(GenState::Running);
        let closed = close_iter(vm, delegate);
        object.set_state(GenState::Suspended);
        return if closed == Ok(()) {
            inject(vm, object, args)
        } else {
            let exception = vm.rt.take_exception();
            throw_here(vm, object, exception)
        };
    }
    object.set_state(GenState::Running);
    let delegated = delegate_throw(vm, delegate, args, on_exit);
    object.set_state(GenState::Suspended);
    match delegated {
        Ok(None) => inject(vm, object, args),
        Ok(Some(Sent::Yielded(value))) => Ok(Sent::Yielded(value)),
        Ok(Some(Sent::Returned(result))) => resume_at_done(vm, object, a, result),
        Err(_) if vm.rt.pending_matches(Exc::StopIteration) => {
            let stop = vm.rt.take_exception();
            let key = intern::intern_static(&mut vm.rt, "value")?;
            let result = attribute::getattr_opt(&mut vm.rt, stop, key)?.unwrap_or(Value::NONE);
            resume_at_done(vm, object, a, result)
        }
        Err(_) => {
            let exception = vm.rt.take_exception();
            throw_here(vm, object, exception)
        }
    }
}

/// Throws the raw arguments into a delegate: an exact generator or coroutine directly,
/// anything else through its `throw` method. `Ok(None)` when it has none.
fn delegate_throw(
    vm: &mut VmThread,
    delegate: Value,
    args: &[Value],
    on_exit: OnGeneratorExit,
) -> PyResult<Option<Sent>> {
    if let Some(inner) = AnyGen::downcast(delegate)
        && inner.kind() != GenKind::AsyncGenerator
    {
        return throw_raw(vm, inner, args, on_exit).map(Some);
    }
    let name = vm.rt.name(Name::Throw);
    let Some(method) = attribute::getattr_opt(&mut vm.rt, delegate, name)? else {
        return Ok(None);
    };
    call::call(&mut vm.rt, method, args, Value::NONE).map(|value| Some(Sent::Yielded(value)))
}

/// CPython's `PyErr_GivenExceptionMatches(first, GeneratorExit)` for a raw `throw()`
/// argument: a subclass of `GeneratorExit`, or an instance of one.
fn is_generator_exit(rt: &Rt, first: Value) -> bool {
    let generator_exit = rt.ty(BuiltinType::GeneratorExit);
    Gc::<Type>::downcast(first).map_or_else(
        || is_instance(rt, first, BuiltinType::GeneratorExit),
        |class| mro::is_subtype(class, generator_exit),
    )
}

/// Injects the exception the raw `throw()` arguments describe into `object` itself (see
/// [`throw_args`]): normalises them, then checks the state.
fn inject(vm: &mut VmThread, object: AnyGen, args: &[Value]) -> PyResult<Sent> {
    let exception = normalize_throw(vm, args)?;
    match object.state() {
        GenState::Running => Err(already_executing(vm, object)),
        GenState::Finished if object.kind() == GenKind::Coroutine => Err(reused_coroutine(vm)),
        GenState::Finished => Err(vm.raise_propagating(exception)),
        GenState::Created | GenState::Suspended => throw_here(vm, object, exception),
    }
}

/// Raises `exception` at the `YIELD` the object is suspended at (or at its first
/// instruction when it never ran) and runs it until it yields, returns or raises.
fn throw_here(vm: &mut VmThread, object: AnyGen, exception: Value) -> PyResult<Sent> {
    let word = resume_native(vm, object, Resume::Throw(exception));
    outcome(vm, object, word)
}

/// The delegate of the delegation loop whose `YIELD` has A = `a` finished with `result`:
/// stores it in `R[a]` and continues at the loop's `done` (the `SEND`'s jump target; its X
/// word sits just before the `YIELD`, codegen.md §1.6).
fn resume_at_done(vm: &mut VmThread, object: AnyGen, a: usize, result: Value) -> PyResult<Sent> {
    let code = object.func().code();
    let yield_pc = object.yield_pc();
    // SAFETY: the compiler emits `YIELD_DELEGATED` right after its `SEND`, whose X word is the
    // word before the `YIELD`.
    let jump = unsafe { code.at(yield_pc - 1).read() }.x_displacement();
    object.set_slot(&vm.rt, a, result);
    object.pc.set(yield_pc.wrapping_add_signed(jump as i32));
    object.send_slot.set(NO_SEND_SLOT);
    let word = resume_native(vm, object, Resume::Send(Value::NONE));
    outcome(vm, object, word)
}

/// Closes a delegate (CPython's `gen_close_iter`): an exact generator or coroutine directly,
/// anything else through its `close` method if it has one. A failing attribute lookup is
/// reported as unraisable and ignored.
fn close_iter(vm: &mut VmThread, delegate: Value) -> PyResult<()> {
    if let Some(inner) = AnyGen::downcast(delegate)
        && inner.kind() != GenKind::AsyncGenerator
    {
        return close(vm, inner).map(drop);
    }
    let name = vm.rt.name(Name::Close);
    match attribute::getattr_opt(&mut vm.rt, delegate, name) {
        Ok(Some(method)) => call::call(&mut vm.rt, method, &[], Value::NONE).map(drop),
        Ok(None) => Ok(()),
        Err(_) => {
            traceback::write_unraisable(vm, delegate);
            Ok(())
        }
    }
}

/// Closes a generator.
///
/// `gen.close()` (CPython 3.14's `gen_close`): a fresh object just finishes; a suspended one
/// gets `GeneratorExit` at its `YIELD` (after its delegate was closed). Returns the value
/// the generator returned while closing, else `None`; yielding instead raises
/// `RuntimeError: generator ignored GeneratorExit`.
pub fn close(vm: &mut VmThread, object: AnyGen) -> PyResult<Value> {
    match object.state() {
        GenState::Created => {
            retire(object);
            return Ok(Value::NONE);
        }
        GenState::Finished => return Ok(Value::NONE),
        GenState::Running => return Err(already_executing(vm, object)),
        GenState::Suspended => {}
    }
    let mut exception = None;
    if let Some(a) = object.delegating_yield() {
        // SAFETY: `a - 1` is a slot of the image (verified register).
        let delegate = unsafe { *object.slots().add(a - 1) };
        object.set_state(GenState::Running);
        let closed = close_iter(vm, delegate);
        object.set_state(GenState::Suspended);
        if closed.is_err() {
            exception = Some(vm.rt.take_exception());
        }
    }
    let exception = if let Some(exception) = exception {
        exception
    } else {
        let _ = vm.rt.raise(Exc::GeneratorExit, ErrArg::Empty);
        vm.rt.take_exception()
    };
    match throw_here(vm, object, exception) {
        Ok(Sent::Yielded(_)) => {
            let noun = object.kind().noun();
            Err(vm.rt.raise(
                Exc::RuntimeError,
                format_args!("{noun} ignored GeneratorExit"),
            ))
        }
        Ok(Sent::Returned(result)) => Ok(result),
        Err(raised) => {
            if vm.rt.catch(Exc::GeneratorExit) {
                return Ok(Value::NONE);
            }
            Err(raised)
        }
    }
}

/// Finalizes a generator.
///
/// CPython's `_PyGen_Finalize`, for the collector's finalizer queue (PLAN.md §2.3, Phase 7)
/// and interpreter shutdown: a suspended object is closed (an async generator with a
/// finalizer hook is handed to it instead); a coroutine that never ran issues
/// `RuntimeWarning: coroutine '<qualname>' was never awaited` through [`VmThread::warn`]
/// (a warning turned into an error is reported as `Exception ignored while finalizing
/// coroutine <repr>`). Errors are reported as unraisable; a pending exception is preserved.
pub fn finalize(vm: &mut VmThread, object: AnyGen) {
    let state = object.state();
    if state == GenState::Finished {
        return;
    }
    let saved = vm.rt.is_pending().then(|| vm.rt.take_exception());
    let finalizer = object.finalizer();
    let failed = if object.kind() == GenKind::AsyncGenerator && !finalizer.is_none() {
        call::call(&mut vm.rt, finalizer, &[object.value()], Value::NONE).is_err()
    } else if object.kind() == GenKind::Coroutine && state == GenState::Created {
        warn_unawaited(vm, object);
        false
    } else {
        close(vm, object).is_err()
    };
    if failed {
        traceback::write_unraisable(vm, object.value());
    }
    if let Some(exception) = saved {
        let _ = vm.rt.raise_value(exception);
    }
}

/// CPython's `_PyErr_WarnUnawaitedCoroutine`: the warning, at the innermost Python frame;
/// an error from it (an `error` filter) is unraisable.
fn warn_unawaited(vm: &mut VmThread, object: AnyGen) {
    let qualname = Gc::<Str>::downcast(object.qualname())
        .map_or_else(|| "?".to_owned(), |name| name.to_string());
    let category = vm.rt.ty(BuiltinType::RuntimeWarning).value(&vm.rt);
    let message = format!("coroutine '{qualname}' was never awaited");
    if vm
        .warn_with_source(category, &message, 1, object.value())
        .is_ok()
    {
        return;
    }
    let described = if let Ok(text) = repr::repr(&mut vm.rt, object.value()) {
        Gc::<Str>::downcast(text).map_or_else(String::new, |text| text.to_string())
    } else {
        vm.rt.clear_exception();
        "<object repr() failed>".to_owned()
    };
    traceback::write_unraisable_message(
        vm,
        Value::NONE,
        &format!("Exception ignored while finalizing coroutine {described}"),
    );
}

/// `isinstance(value, builtin)` without running Python code.
fn is_instance(rt: &Rt, value: Value, builtin: BuiltinType) -> bool {
    mro::is_subtype(rt.type_of(value), rt.ty(builtin))
}
