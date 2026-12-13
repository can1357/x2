//! Generators, coroutines and async generators.
//!
//! The generator, coroutine and async-generator families (codegen.md §1.6), and
//! the frame side of their lifecycle: how a suspended object becomes a running `GEN` frame
//! and how that frame leaves again.
//!
//! # The object
//!
//! All three families share [`GenCore`] followed inline by the **slot image**. JS coroutines
//! start with the argument prefix or the largest suspension seen; other images cover the full frame. Slot 0 is the object
//! itself. The core holds the state ([`GenState`]), the function (giving the code, `KBASE`
//! and globals), the resume PC, the PC of the suspended `YIELD`,
//! the slot that receives the next sent value, and the object's own handled-exception entry
//! (codegen.md §1.2), which is linked on top of the thread's stack while the frame runs.
//! An object whose body is not JavaScript keeps the `__name__` and `__qualname__` its
//! function had at creation in two slots after the image; a JavaScript body reads its
//! function's until Python assigns one ([`GenCore::name`]).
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
//! - **An `async_generator_asend` awaitable** ([`resume_from_asend`], the `SEND` handler,
//!   ADR 0091): as for Python, with [`INFO_ASEND_RESUMER`]; leaving the frame applies the
//!   awaitable's protocol to the awaitable in `SEND`'s B (a plain yield completes the step and
//!   jumps with the value, a delegated yield falls through, a return raises
//!   `StopAsyncIteration` at the `SEND`, an exception completes the step: [`asend_unwound`]).
//! - **A JS `next(v)` request** (`resume_for_js_call`, from the `CALL_METHOD_NATIVE` of
//!   `wrapper.next(v)`, ADR 0196): the raw
//!   async generator of an idle JS async generator, with [`INFO_JS_ASYNC_RESUMER`]; its yield,
//!   `await`, return or escaping exception completes the request
//!   (`js_runtime::asyncfn::finish_next_in_driver`) and the call gives the request's promise.
//! - **The persistent job driver** (`run_job_driver`, ADR 0196): a frame resumed by a
//!   microtask (an `await`'s continuation) is resumed from Rust with [`INFO_JOB_RESUMER`] and
//!   its driver below the header; leaving it finishes the microtask and, when the next one also
//!   only resumes a frame, pushes that frame in its place in the same nested driver.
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
//! # The image
//!
//! Only `[0, image_top)` of the image is initialised and traced: a new object is one
//! uninitialised allocation whose core is cleared and whose image prefix is written by the
//! binder ([`AnyGen::set_slot`] raises the top, filling any gap); a suspension keeps the
//! `YIELD`'s live slots and lowers the top to them; retirement drops the top to 0. Nothing
//! above the top is read, except through a frame object (`gi_frame.f_locals`): once one
//! exists ([`AnyGen::set_frame`]) the slots above the top read `None` (`UNBOUND` before the
//! first run), as they always did. A collection traces a suspended image as a frame at its
//! `YIELD` (`GenCore::trace_suspended_image`): temporaries outside that pc's collector set,
//! the send register and a yielded item the resume instruction does not need are dead and
//! become `None`.
//!
//! # Feeding native consumers
//!
//! [`consume`] runs an exact generator for a native consumer
//! (`objects::container::GeneratorSink`: `list(g)`, `tuple(g)`, `sorted(g)`, `"".join(g)`,
//! `list.extend(g)`, `sum`, `min`/`max`, `any`/`all`, set and dict construction, through the
//! runtime's generator consume hook): one nested driver runs the frame, and each `YIELD`
//! offers the item to the sink and, when it is taken, continues at the resume point with
//! `None` sent, without leaving the driver or copying the frame ([`INFO_FEED_RESUMER`]). A
//! sink never runs Python code, so no Python code runs between two items either way: this is
//! the per-item protocol minus its bookkeeping. When the sink stops, declines the item (it
//! needs the general protocol) or raises, the object suspends normally at that `YIELD`, as a
//! per-item consumer would leave it.
//!
//! # Inlined bodies in traces (jit-ir.md §5.8)
//!
//! A trace may run the bodies of several suspended exact generators nested inside each
//! other (a consumer's `ITER_NEXT` resumes `g1`, whose `ITER_NEXT` or `SEND` resumes `g2`,
//! …) without pushing their `GEN` frames. The contract between such a trace and this module:
//!
//! - **Running state.** While a trace runs a body, the object's state field says what the
//!   trace stored there: the guard `state == Suspended` on entering a body only rejects a
//!   generator that is currently running when every enclosing inlined body either stored
//!   `Running` on entry or is guarded unequal to it. Without that, a body that advances an
//!   enclosing generator (`next(it)` where `it` is that generator) would resume it instead of
//!   raising the reentrancy error.
//! - **Leaving at a `YIELD`.** The trace leaves the object exactly as [`suspend`] does: the
//!   image slots live at the `YIELD`, `pc` (its resume point: the `SEND` two words before a
//!   non-`WIDE` delegated `YIELD`), `yield_pc`, `image_top` = the `YIELD`'s live top, state
//!   `Suspended`, the write barrier. Only without a frame object (`gi_frame`), outside a
//!   handler (finalizer registration), and with no handled exception to unlink (nothing in
//!   the body may observe the thread's handled-exception stack: no calls into Python).
//! - **Exits.** Every inlined object is left by [`GenCore::suspend_at`], a synthetic
//!   suspension at an instruction start: the innermost at the exit pc, each enclosing one at
//!   its resuming instruction (`ITER_NEXT` or `SEND`, re-executed). The interpreter then
//!   re-executes the consumer's `ITER_NEXT`, which resumes the chain level by level at once,
//!   so no code observes a synthetic suspension (no `gi_yieldfrom`, `throw()` or `close()`
//!   runs before it is resumed). A resume writes no sent value there ([`NO_SEND_SLOT`]): a
//!   `SEND` re-executed this way needs its C (the sent value) in the image, which is `None`
//!   for a `__next__`-driven chain.
//! - **Not in traces.** A body's `RETURN` (finishing the object: [`finish_object`]), a raise
//!   in it (the unwinder finishes the object and relinks exception state), `throw()`,
//!   `close()`, coroutines and async generators, and anything that would make the object
//!   observable to Python code. These exit (or abort the recording) before their
//!   instruction.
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
//! | `cr_origin` | [`GenCore::origin`]: `None` unless `sys.set_coroutine_origin_tracking_depth` was on |
//! | `__name__`, `__qualname__` | [`GenCore::name`], [`GenCore::qualname`]; settable to str |
//! | `send`, `throw`, `close`, `__next__`, `__iter__`, `__await__`, `asend`, `athrow`, `aclose`, `__anext__`, `__aiter__` | codegen.md §1.6 |
//! | `__repr__` | `<generator object QUALNAME at 0x…>` (`coroutine`, `async_generator`) |

use core::cell::Cell;
use core::hint::{cold_path, unlikely};
use core::ops::Deref;
use core::ptr::{self, NonNull};
use core::slice;

use abi::{
    CALLER_BASE_SLOT, CallerBase, Ctl, FRAME_HEADER_SLOTS, FUNC_SLOT, FrameInfo, FrameKind,
    FrameRet, GcHeader, INFO_SLOT, Ins, Kind, ObjKind, Op, RET_SLOT, St, Value, Wide,
    branch_barrier,
};
use compiler::CodeFlags;
use compiler::opflags::{YIELD_DELEGATED, YIELD_JS_AWAIT, YIELD_VALUE};
use gc::{Heap, Tracer};
use objects::container::{Consumed, GeneratorSink, SinkStep};
use objects::list::{self, List};
use objects::string::{self, Str};
use objects::tuple;
use objects::{
    BuiltinType, ErrArg, Exc, Gc, HeapObject, InstanceLayout, Name, PyResult, Raised, Rt, Type,
    attribute, call, copy_values, family_of, intern, mro, repr, to_abi,
};

use crate::code::{Code, running_code};
use crate::coro::normalize_throw;
use crate::frame::{self, Start};
use crate::function::{Function, FunctionField, frame_function};
use crate::operand::Operands;
use crate::scratch::rooted;
use crate::slow::{POLL_AFTER, frame_overflow, generic, recursion_error, slow};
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
/// finalizer list (gc.md "Design" (d)).
pub const FINALIZER_REGISTERED: u32 = 1 << 8;
/// [`GenCore::flags`] bit set at allocation: the body is JavaScript code (so a resume
/// without a sent value tests one word, not the function's code flags).
pub const JS_BODY: u32 = 1 << 9;

/// The state shared by the three families; the slot image follows it inline.
#[repr(C)]
#[derive(Debug)]
pub struct GenCore {
    header: GcHeader,
    state: Cell<GenState>,
    /// Independent of the mutable generator protocol flags.
    spilled: Cell<bool>,
    flags: Cell<u32>,
    pc: Cell<u32>,
    yield_pc: Cell<u32>,
    send_slot: Cell<u32>,
    nslots: Cell<u32>,
    image_top: Cell<u32>,
    /// Physical image size, distinct from the running stack frame's `nslots`. Occupies
    /// the padding before `func`; the native frame/slot offsets stay unchanged.
    image_capacity: Cell<u32>,
    func: Cell<Value>,
    /// The `sys.set_asyncgen_hooks` finalizer of an async generator whose body is not
    /// JavaScript. A JavaScript body is never finalized: there the word holds the
    /// `(name, qualname)` tuple Python assigned, `None` while it reads its function's.
    finalizer_or_js_names: Cell<Value>,
    frame: Cell<Value>,
    /// `cr_origin` for coroutines; the lazily created own-property dict for JS generators.
    /// The two uses are disjoint by family. Both are strong edges, initially `None`.
    origin_or_js_dict: Cell<Value>,
    /// The `Feed` of the [`consume`] run feeding this object's `YIELD`s, else null. A native
    /// stack object of that run. A coroutine cannot be fed: when `spilled`, this holds
    /// its GC-managed register buffer. Only generators may interpret a pointer as a `Feed`.
    auxiliary: Cell<*mut ()>,
    exc: ExcEntry,
}

// Keep the generator's property word in the original coroutine-origin slot. No Python
// generator grows, and existing JIT offsets (notably the start of the image) do not move.
const _: () = assert!(GenCore::JS_EXPANDO_OFFSET == GenCore::FRAME_OFFSET + size_of::<Value>());

impl GenCore {
    /// Byte offset of the physical image size (`u32` slot count), for compiled code.
    pub const IMAGE_CAPACITY_OFFSET: usize = core::mem::offset_of!(Self, image_capacity);
    /// Byte offset of the life-cycle state (a `u8` [`GenState`]), for compiled code.
    pub const STATE_OFFSET: usize = core::mem::offset_of!(Self, state);
    /// Byte offset of the flag word (`u32`: [`ASYNC_RUNNING`], [`ASYNC_HOOKS_INITED`],
    /// [`FINALIZER_REGISTERED`], …), for compiled code.
    pub const FLAGS_OFFSET: usize = core::mem::offset_of!(Self, flags);
    /// Byte offset of the resume PC (`u32` word offset), for compiled code.
    pub const PC_OFFSET: usize = core::mem::offset_of!(Self, pc);
    /// Byte offset of the last `YIELD`'s PC (`u32` word offset), for compiled code.
    pub const YIELD_PC_OFFSET: usize = core::mem::offset_of!(Self, yield_pc);
    /// Byte offset of the image slot a resume writes the sent value to (`u32`;
    /// [`NO_SEND_SLOT`]: none), for compiled code.
    pub const SEND_SLOT_OFFSET: usize = core::mem::offset_of!(Self, send_slot);
    /// Byte offset of the initialised image top (`u32` slot count), for compiled code.
    pub const IMAGE_TOP_OFFSET: usize = core::mem::offset_of!(Self, image_top);
    /// Byte offset of the function (`Value`), for compiled code.
    pub const FUNC_OFFSET: usize = core::mem::offset_of!(Self, func);
    /// Byte offset of the frame object (`Value`; `None` until one is made), for compiled code.
    pub const FRAME_OFFSET: usize = core::mem::offset_of!(Self, frame);
    /// Byte offset of the own-property dict (`None` until needed) for JS generators only.
    pub const JS_EXPANDO_OFFSET: usize = core::mem::offset_of!(Self, origin_or_js_dict);
    /// Byte offset of the slot image, which follows the core inline.
    pub const IMAGE_OFFSET: usize = size_of::<Self>();
    /// Byte offset of the stack frame's slot count (`u32`, the code's `framesize`), for compiled
    /// code.
    pub const NSLOTS_OFFSET: usize = core::mem::offset_of!(Self, nslots);
    /// Byte offset of the object's handled-exception entry ([`ExcEntry`]), for compiled code.
    pub const EXC_OFFSET: usize = core::mem::offset_of!(Self, exc);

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

    /// Suspends the object at `pc` as its `YIELD` there would, but with no sent value (a JIT
    /// exit inside an inlined generator body, jit-ir.md §5.8).
    ///
    /// `pc` (an instruction start: the exit pc, or for an enclosing inlined object the
    /// `ITER_NEXT`/`SEND` that resumed the inner one) becomes the resume and yield pc, the
    /// send slot becomes [`NO_SEND_SLOT`], the initialised image top is raised to at least
    /// `image_top` (clamped to [`Self::nslots`]), and the state becomes `Suspended` (a trace
    /// may have marked the object `Running` while it ran the body). The caller has written
    /// image slots `[0, image_top)` with initialised values and runs the write barrier on the
    /// object. See the module docs, "Inlined bodies in traces".
    pub fn suspend_at(&self, pc: u32, image_top: usize) {
        self.pc.set(pc);
        self.yield_pc.set(pc);
        self.send_slot.set(NO_SEND_SLOT);
        self.state.set(GenState::Suspended);
        let top = image_top.min(self.image_capacity()) as u32;
        if top > self.image_top.get() {
            self.image_top.set(top);
        }
    }

    /// Slots required on the stack while running: the code's `framesize`.
    #[inline]
    pub const fn nslots(&self) -> usize {
        self.nslots.get() as usize
    }

    /// Number of slots available in the active backing store.
    #[inline]
    pub const fn image_capacity(&self) -> usize {
        if self.spilled.get() {
            self.nslots()
        } else {
            self.image_capacity.get() as usize
        }
    }

    /// The image stays inline until a deeper suspension or writable frame inspection grows it.
    #[inline]
    const fn storage(&self, inline: *mut Value) -> *mut Value {
        if self.spilled.get() {
            self.auxiliary.get().cast()
        } else {
            inline
        }
    }

    /// Image slots initialised and traced (`[0, image_top)`, module docs "The image"): the
    /// suspended `YIELD`'s live top, the binder's prefix of a fresh object, 0 once finished
    /// without a frame object.
    #[inline]
    pub const fn image_top(&self) -> usize {
        self.image_top.get() as usize
    }

    /// The function whose code this object runs.
    #[inline]
    pub fn func(&self) -> Gc<Function> {
        Gc::<Function>::exact(self.func.get()).expect("a generator's function is a function")
    }

    /// `__name__`: the function's when the object was created, or the one assigned since.
    /// A JavaScript body reads its function's current one until Python assigns one.
    #[inline]
    pub fn name(&self) -> Value {
        self.name_at(0, FunctionField::Name)
    }

    /// `__qualname__`, as [`Self::name`].
    #[inline]
    pub fn qualname(&self) -> Value {
        self.name_at(1, FunctionField::QualName)
    }

    fn name_at(&self, index: usize, field: FunctionField) -> Value {
        if self.flags.get() & JS_BODY == 0 {
            // SAFETY: both slots are written at creation.
            return unsafe { self.names().add(index).read() };
        }
        match Gc::<tuple::Tuple>::exact(self.finalizer_or_js_names.get()) {
            Some(names) => tuple::item(names, index),
            None => self.func().field(field),
        }
    }

    /// The `__name__` and `__qualname__` slots of an object whose body is not JavaScript:
    /// [`NAME_SLOTS`] values after its inline image, which such an object never spills.
    const fn names(&self) -> *mut Value {
        debug_assert!(self.flags.get() & JS_BODY == 0 && !self.spilled.get());
        // SAFETY: the allocation of such an object extends that far (`object_size`).
        unsafe {
            ptr::from_ref(self)
                .add(1)
                .cast::<Value>()
                .cast_mut()
                .add(self.image_capacity.get() as usize)
        }
    }

    /// The finalizer `sys.set_asyncgen_hooks` installed when an async generator first ran
    /// ([`finalize`] calls it), or `None`.
    #[inline]
    pub const fn finalizer(&self) -> Value {
        if self.flags.get() & JS_BODY == 0 {
            self.finalizer_or_js_names.get()
        } else {
            Value::NONE
        }
    }

    /// The cached frame object ([`traceback::generator_frame`]), or `None` before the first
    /// access.
    #[inline]
    pub const fn frame(&self) -> Value {
        let frame = self.frame.get();
        if frame.is_missing() { Value::NONE } else { frame }
    }

    /// Whether compiled raw image access is valid: full inline storage and no observed frame.
    /// The recorder and emitted `GenFrame == None` guard must agree, including after a spill.
    #[inline]
    pub const fn can_inline_image(&self) -> bool {
        self.frame.get().is_none()
    }

    /// `cr_origin`: a tuple of `(filename, line, name)` for up to the origin-tracking depth
    /// (`sys.set_coroutine_origin_tracking_depth`) frames, from the coroutine's creator
    /// outwards, when tracking was on at its creation; `None` otherwise and for the other
    /// families.
    #[inline]
    pub const fn origin(&self) -> Value {
        if matches!(self.header.kind(), ObjKind::Coroutine) {
            self.origin_or_js_dict.get()
        } else {
            Value::NONE
        }
    }

    /// The object's handled-exception entry.
    #[inline]
    pub const fn exc(&self) -> &ExcEntry {
        &self.exc
    }

    /// Content size: the core, the image and the names of a body that is not JavaScript.
    const fn content_size(&self) -> usize {
        object_size(self.image_capacity.get() as usize, self.flags.get() & JS_BODY != 0)
    }

    /// The initialised prefix of the image (`[0, image_top)`), read through `self`'s own
    /// allocation.
    const fn image(&self) -> &[Value] {
        // SAFETY: the image follows the core inline; its first `image_top <= nslots` values
        // are initialised (module docs, "The image").
        unsafe {
            slice::from_raw_parts(
                self.storage(ptr::from_ref(self).add(1).cast::<Value>().cast_mut()),
                self.image_top.get() as usize,
            )
        }
    }

    /// Reports every value the object holds; the frame's (the image and the frame object)
    /// as borrowed.
    ///
    /// CPython's cycle collector never finds a cycle through a generator's frame: the
    /// finalizer (`close()`) of a suspended or created generator or async generator, or of a
    /// started coroutine, clears the frame before the count, the frame's link to its own
    /// object (image slot 0) is not a reference, and the frame object's link back is
    /// borrowed. So such an object that its own frame refers to, directly or through other
    /// objects, is freed by reference counting and not counted by `gc.collect()`; one that a
    /// real cycle refers to still is. A never-started coroutine's finalizer only warns, so
    /// its image stays a strong part of any cycle. The census ignores the borrowed edges
    /// ([`Tracer::borrowed`]); liveness is unchanged.
    fn trace(&self, tracer: &mut Tracer) {
        if self.spilled.get() {
            tracer.buffer(self.auxiliary.get());
        }
        tracer.values(&[
            self.func.get(),
            self.finalizer_or_js_names.get(),
            self.origin_or_js_dict.get(),
            self.exc.value(),
        ]);
        if self.flags.get() & JS_BODY == 0 {
            // SAFETY: both slots are written at creation.
            tracer.values(unsafe { slice::from_raw_parts(self.names().cast_const(), NAME_SLOTS) });
        }
        tracer.borrowed(self.frame.get());
        let warn_only =
            self.header.kind() == ObjKind::Coroutine && self.state.get() == GenState::Created;
        if warn_only {
            tracer.values(self.image());
        } else if !self.trace_suspended_image(tracer) {
            tracer.borrowed_slots(self.image());
        }
    }

    /// Reports a suspended image as the collector reports a frame at its `YIELD` (codegen.md
    /// §1.3.1, "Collector sets"): every fixed slot, and a temporary only when the collector
    /// set of the suspension pc holds it; the `YIELD`'s send register (written by every
    /// resumption before anything reads it, or never read because the resumption raises at
    /// the `YIELD`) and its item register when the resume instruction's collector set does
    /// not hold it are dead too. Dead slots become `None`, as `frame::report_stack` clears a
    /// frame's, so a suspended generator does not keep the item it yielded alive (CPython's
    /// frame drops it at the yield). The work happens here, at collection time, so suspending
    /// costs nothing extra. `false` when the object has no suspended frame to inspect.
    fn trace_suspended_image(&self, tracer: &mut Tracer) -> bool {
        if self.state.get() != GenState::Suspended {
            return false;
        }
        let Some(function) = Gc::<Function>::exact(self.func.get()) else {
            return false;
        };
        let code = function.code();
        let top = self.image_top();
        let fixed = code.nlocals().min(top);
        let (locals, temps) = self.image().split_at(fixed);
        tracer.borrowed_slots(locals);
        if temps.is_empty() {
            return true;
        }
        let at = code.at(self.yield_pc.get());
        let Some(temporaries) = code.collector_temporaries_at(at) else {
            tracer.borrowed_slots(temps);
            return true;
        };
        // SAFETY: `yield_pc` is an instruction start in this code (a `YIELD`, or the
        // instruction of a synthetic suspension, `suspend_at`), possibly WIDE-prefixed, and
        // the verifier guarantees the core word follows a prefix.
        let (op, item) = unsafe {
            let first = *at;
            if first.op_byte() == Op::WIDE as u8 {
                let wide = Wide::new(first, *at.add(1));
                (wide.core().op_byte(), wide.a())
            } else {
                (first.op_byte(), first.a())
            }
        };
        let item = if op == Op::YIELD as u8 {
            item
        } else {
            usize::MAX
        };
        let send = self.send_slot.get() as usize;
        let holds = |set: &[u64], slot: usize| {
            let index = slot - fixed;
            set.get(index / 64)
                .is_some_and(|word| word & (1 << (index % 64)) != 0)
        };
        let image = self.storage(ptr::from_ref(self).wrapping_add(1).cast::<Value>().cast_mut());
        let dead_item = if (fixed..top).contains(&item) && item != send && holds(temporaries, item)
            && !code.collector_temporaries_at(code.at(self.pc.get())).is_some_and(|set| holds(set, item))
        {
            item
        } else {
            usize::MAX
        };
        for slot in fixed..top {
            let live = holds(temporaries, slot) && slot != send && slot != dead_item;
            if live {
                // SAFETY: below the initialised top of the image, which follows the core
                // inside the object's allocation.
                tracer.borrowed(unsafe { image.add(slot).read() });
            } else {
                // SAFETY: as above; only the collecting thread (the GIL holder) runs this, and
                // `None` needs no barrier.
                unsafe { image.add(slot).write(Value::NONE) };
            }
        }
        true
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
        let Some(core) = NonNull::new(value.as_ptr::<GenCore>()) else {
            cold_path();
            return None;
        };
        Some(Self { core, kind })
    }

    /// The coroutine object `value` is, with no look at its header.
    ///
    /// # Safety
    /// `value` is what [`Self::value`] gave for a live object of [`GenKind::Coroutine`].
    #[inline(always)]
    pub(crate) const unsafe fn coroutine(value: Value) -> Self {
        // SAFETY: caller contract: a heap pointer to the object's core.
        Self { core: unsafe { NonNull::new_unchecked(value.as_ptr::<GenCore>()) }, kind: GenKind::Coroutine }
    }

    /// [`Self::downcast`] for a coroutine alone, in line: `None` for anything else.
    #[inline(always)]
    pub(crate) fn downcast_coroutine(value: Value) -> Option<Self> {
        // SAFETY: the header names a coroutine object.
        (family_of(value)? == ObjKind::Coroutine).then(|| unsafe { Self::coroutine(value) })
    }

    /// Own-property storage is available on raw JS generator objects, never on Python
    /// generators or coroutines (whose `cr_origin` uses the same word).
    #[inline]
    pub(crate) fn has_js_expando_slot(self) -> bool {
        self.kind != GenKind::Coroutine && self.func().code().has_flags(CodeFlags::JS)
    }

    /// Whether a JS own-property dict was published on this generator: without one its
    /// methods come from its prototype. A coroutine's `cr_origin` there is never a dict.
    #[inline(always)]
    pub(crate) fn has_js_expando(self) -> bool {
        self.origin_or_js_dict.get().is_dict()
    }

    /// Reads the generator's JS slot after [`Self::has_js_expando_slot`] was checked.
    pub(crate) fn js_expando(self) -> Value {
        debug_assert!(self.has_js_expando_slot());
        self.origin_or_js_dict.get()
    }

    /// Publishes a JS own-property dict, keeping the receiver's edge visible to the GC.
    pub(crate) fn set_js_expando(self, rt: &Rt, dict: Value) {
        debug_assert!(self.has_js_expando_slot() && dict.is_dict());
        rt.barrier_object(self.header_ptr());
        self.origin_or_js_dict.set(dict);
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

    /// The native stack pointer installed by `consume`, never a coroutine's spill buffer.
    #[inline]
    fn active_feed(self) -> Option<NonNull<()>> {
        if self.kind == GenKind::Generator { NonNull::new(self.auxiliary.get()) } else { None }
    }

    /// The first image slot, with the provenance of the backing allocation.
    #[inline(always)]
    pub const fn slots(self) -> *mut Value {
        // SAFETY: the unspilled image starts just after the core in this allocation.
        unsafe { self.core.as_ref().storage(self.core.as_ptr().add(1).cast()) }
    }

    /// Expand a compact image once to the stack width for a deeper suspension,
    /// writable frame inspection, or replacement of its function's code by Python.
    /// No GC safepoint between copying the image and installing its new address.
    #[cold]
    pub(crate) fn spill_image(self, rt: &mut Rt) -> PyResult<()> {
        let nslots = self.nslots();
        debug_assert!(self.kind == GenKind::Coroutine && self.image_capacity() < nslots);
        let data = rt.heap_buffer::<Value>(nslots)?.as_ptr();
        let copied = self.image_top();
        // SAFETY: `copied` is the initialized prefix of the inline image. The
        // new allocation has `nslots >= copied` slots and is disjoint from it.
        unsafe { copy_values(self.slots(), data, copied) };
        self.auxiliary.set(data.cast());
        self.spilled.set(true);
        if !self.frame().is_none() {
            self.fill_image(copied, nslots);
        }
        rt.barrier_object(self.header_ptr());
        Ok(())
    }

    /// Initialize an argument window in one pass. A method's receiver goes first;
    /// missing JS arguments read as `undefined`. No heap edge is published across a safepoint.
    pub(crate) fn bind_args(self, rt: &Rt, base: usize, count: usize, receiver: Option<Value>, args: &[Value]) {
        if count == 0 {
            return;
        }
        let end = base.checked_add(count).filter(|&end| end <= self.image_capacity())
            .expect("arguments fit the generator image");
        let top = self.image_top();
        if top < base {
            self.fill_image(top, base);
        }
        // SAFETY: the window fits the image. Arguments live in the caller's stack or
        // rooted binder scratch, never in the new callee image. No allocation or call
        // to guest code intervenes between the writes and the single owner barrier.
        unsafe {
            let dest = self.slots().add(base);
            let offset = usize::from(receiver.is_some());
            if let Some(this) = receiver {
                dest.write(this);
            }
            let copied = args.len().min(count - offset);
            copy_values(args.as_ptr(), dest.add(offset), copied);
            let bound = offset + copied;
            for index in bound..count {
                dest.add(index).write(Value::UNDEFINED);
            }
        }
        self.image_top.set(end.max(top) as u32);
        rt.barrier_object(self.header_ptr());
    }

    /// Stores image slot `index` behind the barrier (the binder fills the image this way).
    ///
    /// A slot at or above the initialised top raises it to `index + 1`, initialising the
    /// slots in between as a fresh object's (`UNBOUND`) or a suspended one's dead slots
    /// (`None`) read.
    pub fn set_slot(self, rt: &Rt, index: usize, value: Value) {
        assert!(index < self.image_capacity(), "image slot {index} out of range");
        let top = self.image_top.get() as usize;
        if index >= top {
            self.fill_image(top, index);
            self.image_top.set(index as u32 + 1);
        }
        if value.is_heap() {
            rt.barrier_object(self.header_ptr());
        }
        // SAFETY: in range of the image.
        unsafe { self.slots().add(index).write(value) };
    }

    /// Writes image slots `[from, to)` with what a dead slot reads in this state: `UNBOUND`
    /// before the first run, `None` after. Immediates: no barrier.
    fn fill_image(self, from: usize, to: usize) {
        let dead = if self.state() == GenState::Created {
            Value::UNBOUND
        } else {
            Value::NONE
        };
        for index in from..to {
            // Volatile stores: a plain loop becomes a `memset_pattern16` call for what is
            // almost always a handful of slots.
            // SAFETY: `to <= nslots`, in range of the image.
            unsafe { self.slots().add(index).write_volatile(dead) };
        }
    }

    /// Image slot `index` (`< nslots`) of an object that is not running; `None` above the
    /// initialised top (a dead slot).
    fn image_slot(self, index: usize) -> Value {
        if index < self.image_top.get() as usize {
            // SAFETY: below the top, so in range and initialised.
            unsafe { self.slots().add(index).read() }
        } else {
            Value::NONE
        }
    }

    /// Sets `__name__`.
    ///
    /// # Errors
    /// Allocation failure, for a JavaScript body's first assigned name.
    pub fn set_name(self, rt: &mut Rt, name: Value) -> PyResult<()> {
        self.store_name(rt, 0, name)
    }

    /// Sets `__qualname__`.
    ///
    /// # Errors
    /// As [`Self::set_name`].
    pub fn set_qualname(self, rt: &mut Rt, qualname: Value) -> PyResult<()> {
        self.store_name(rt, 1, qualname)
    }

    /// Stores an assigned name: in its slot, or for a JavaScript body, which has none, in a
    /// new record of both names.
    fn store_name(self, rt: &mut Rt, index: usize, value: Value) -> PyResult<()> {
        if self.flags() & JS_BODY == 0 {
            rt.barrier_object(self.header_ptr());
            // SAFETY: one of the object's two name slots.
            unsafe { self.names().add(index).write(value) };
            return Ok(());
        }
        // A native-stack array: the conservative scan keeps both alive across the allocation.
        let mut names = [self.name(), self.qualname()];
        names[index] = value;
        let record = tuple::from_slice(rt, &names)?;
        rt.barrier_object(self.header_ptr());
        self.finalizer_or_js_names.set(record);
        Ok(())
    }

    /// Records the async-generator finalizer (the protocol's first iteration does). A
    /// JavaScript body is never finalized ([`finalize`]), so it keeps none.
    pub fn set_finalizer(self, rt: &Rt, finalizer: Value) {
        if self.flags() & JS_BODY == 0 {
            rt.barrier_object(self.header_ptr());
            self.finalizer_or_js_names.set(finalizer);
        }
    }

    /// Caches the frame object ([`traceback::generator_frame`] does).
    ///
    /// From then on the whole image is readable (`f_locals` reads the image of an object
    /// that is not running): the slots above the initialised top are filled once here and
    /// kept `None` by every later suspension.
    pub fn set_frame(self, rt: &Rt, frame: Value) {
        if self.frame().is_none() {
            self.fill_image(self.image_top.get() as usize, self.image_capacity());
        }
        rt.barrier_object(self.header_ptr());
        // Native inlined resumes require a full *inline* image and guard this raw
        // field against None. A compact object must never satisfy that guard, even
        // if its function is later given another code object.
        self.frame.set(if frame.is_none() && self.image_capacity.get() < self.nslots.get() {
            Value::MISSING
        } else {
            frame
        });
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
        // `a - 1 < nslots`: the verifier checked `A` against the frame size.
        Some(self.image_slot(a - 1))
    }

    /// When suspended at a `YIELD_DELEGATED` (inside a delegation loop), that `YIELD`'s A.
    fn delegating_yield(self) -> Option<usize> {
        if self.state() != GenState::Suspended {
            return None;
        }
        let (op, a, c) = self.suspension_instruction();
        (op == Op::YIELD as u8 && c == YIELD_DELEGATED as usize && a != 0).then_some(a)
    }

    /// When suspended at a JS `await` (`YIELD … JS_AWAIT`) or `for await` step (`YIELD …
    /// JS_AWAIT_NEXT`), that `YIELD`'s C.
    pub(crate) fn js_await_flag(self) -> Option<u32> {
        use compiler::opflags::{
            YIELD_JS_AWAIT, YIELD_JS_AWAIT_CALL_ITEM, YIELD_JS_AWAIT_NEXT, YIELD_JS_AWAIT_NEXT_ITEM,
        };
        let (op, _, c) = self.suspension_instruction();
        let c = u32::try_from(c).ok()?;
        (op == Op::YIELD as u8
            && matches!(c, YIELD_JS_AWAIT | YIELD_JS_AWAIT_NEXT | YIELD_JS_AWAIT_NEXT_ITEM | YIELD_JS_AWAIT_CALL_ITEM))
            .then_some(c)
    }

    /// Whether the suspended frame has a compiler-proven raw-item continuation.
    pub(crate) fn can_project_async_item(self) -> bool {
        use compiler::opflags::{YIELD_JS_AWAIT_CALL_ITEM, YIELD_JS_AWAIT_NEXT_ITEM};
        matches!(self.js_await_flag(), Some(YIELD_JS_AWAIT_NEXT_ITEM | YIELD_JS_AWAIT_CALL_ITEM))
    }

    #[inline]
    fn suspension_instruction(self) -> (u8, usize, usize) {
        // SAFETY: the image's linked frame function holds its execution entry,
        // and yield_pc is an instruction offset in that function (as on resume).
        let at = unsafe { frame_function(self.func.get()).entry().add(self.yield_pc() as usize) };
        // SAFETY: `yield_pc` is an instruction start in this code (a `YIELD`, or the
        // instruction of a synthetic suspension, `GenCore::suspend_at`), possibly
        // WIDE-prefixed, and the verifier guarantees the core word follows a prefix.
        unsafe {
            let first = *at;
            if first.op_byte() == Op::WIDE as u8 {
                let wide = Wide::new(first, *at.add(1));
                (wide.core().op_byte(), wide.a(), wide.c())
            } else {
                (first.op_byte(), first.a(), first.c())
            }
        }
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
    rt.set_generator_consume_hook(consume_hook);
}

/// The runtime's generator consume hook (`container::consume`): [`consume`].
fn consume_hook(
    rt: &mut Rt,
    generator: Value,
    sink: &mut dyn GeneratorSink,
) -> Option<PyResult<Consumed>> {
    let object = AnyGen::downcast(generator)?;
    // SAFETY: `init` installs the hook only on the runtime `Interpreter::new` embeds.
    let vm = unsafe { VmThread::from_rt(rt) };
    consume(vm, object, sink)
}

/// Creates a resumable object.
///
/// A fresh object of `kind` for `function`: state `Created`, an empty initialised image
/// (top 0; the binder's [`AnyGen::set_slot`] calls initialise the prefix, every slot below
/// the top it reaches reading `UNBOUND` unless bound), name and qualname from the function,
/// no finalizer. The caller binds the arguments into the image (slot 0 = the object,
/// parameters from slot 1) with [`AnyGen::set_slot`].
///
/// One allocation without a cleared payload: only the core is zeroed; the image (possibly
/// compact for JS coroutines) stays untouched until the binder writes its prefix.
///
/// A coroutine created while origin tracking is on records its `cr_origin` first.
pub fn alloc(rt: &mut Rt, kind: GenKind, function: Gc<Function>) -> PyResult<AnyGen> {
    if kind == GenKind::Coroutine {
        // SAFETY: resumable objects are created only on the runtime a `VmThread` embeds.
        let vm = unsafe { VmThread::from_rt(rt) };
        let depth = vm.coroutine_origin_depth() as usize;
        if unlikely(depth > 0) {
            return alloc_with_origin(vm, function, depth);
        }
    }
    let object = alloc_object(rt, kind, function)?;
    if kind == GenKind::Generator && function.code().has_flags(CodeFlags::JS) {
        // A JS generator inherits from its function's `prototype` (unless that changed,
        // nothing to do here: `js_runtime` reads it from the function). A JS async
        // generator's object is the `js_runtime` wrapper, which does the same.
        rooted(rt, 1, |rt, slots| {
            slots.set(0, object.value());
            crate::js_runtime::adopt_generator_prototype(rt, object)
        })?;
    }
    Ok(object)
}

/// [`alloc`] of a coroutine while origin tracking is on.
#[cold]
#[inline(never)]
fn alloc_with_origin(vm: &mut VmThread, function: Gc<Function>, depth: usize) -> PyResult<AnyGen> {
    let origin = coroutine_origin(vm, depth)?;
    rooted(&mut vm.rt, 1, |rt, slots| {
        slots.set(0, origin);
        let object = alloc_object(rt, GenKind::Coroutine, function)?;
        rt.barrier_object(object.header_ptr());
        object.origin_or_js_dict.set(slots[0]);
        Ok(object)
    })
}

/// CPython's `compute_cr_origin`: `(co_filename, line, co_name)` of up to `depth` Python
/// frames, from the coroutine's creator outwards.
fn coroutine_origin(vm: &mut VmThread, depth: usize) -> PyResult<Value> {
    let frames: Vec<(*mut Value, u32)> = vm
        .python_frames()
        .take(depth)
        .map(|frame| {
            let line = frame.function.code().location(frame.offset()).line;
            (frame.base, line)
        })
        .collect();
    rooted(vm, frames.len(), |vm, slots| {
        for (slot, &(base, line)) in slots.cells().iter().zip(&frames) {
            // SAFETY: `base` is a live frame of the walk above (nothing here pops frames), and
            // its header holds the exact function it runs.
            let function = unsafe { frame_function(frame::header(base, FUNC_SLOT)) };
            let code = function.code();
            let line = Value::int(i64::from(line)).expect("line numbers are immediate ints");
            slot.set(tuple::from_slice(
                &mut vm.rt,
                &[code.filename(), line, code.name()],
            )?);
        }
        tuple::from_slice(&mut vm.rt, slots)
    })
}

/// What [`alloc`] needs of a code object, found once and kept with the code
/// ([`Code::gen_plan`]): where its resumable objects are allocated and how large their
/// images are.
#[derive(Clone, Copy, Debug)]
pub(crate) struct GenPlan {
    /// The family's type (a builtin, never collected).
    ty: NonNull<abi::OpaqueType>,
    site: gc::AllocSite,
    /// Image slots.
    capacity: u32,
}

/// The size, type and, for a small object of a plain type, plan of `kind` objects running
/// `code`; the plan is cached on the code.
fn plan(rt: &mut Rt, kind: GenKind, code: Gc<Code>) -> PyResult<(usize, Gc<Type>, Option<GenPlan>)> {
    let nslots = code.framesize();
    if u32::try_from(nslots).is_err() {
        return Err(rt.raise(Exc::SystemError, "generator frame too large"));
    }
    let capacity = if kind == GenKind::Coroutine && code.has_flags(CodeFlags::JS) {
        code.async_image_slots()
    } else {
        nslots
    };
    let ty = rt.ty(kind.builtin());
    // A type with trailing fields or `__del__` needs the generic allocator's finish.
    let plain = objects::instance::trailing_fields(ty.layout()) == 0
        && !ty.has_flags(objects::TypeFlags::HAS_FINALIZER);
    let family = match kind {
        GenKind::Generator => ObjKind::Generator,
        GenKind::Coroutine => ObjKind::Coroutine,
        GenKind::AsyncGenerator => ObjKind::AsyncGenerator,
    };
    let plan = rt
        .heap()
        .alloc_site(family, object_size(capacity, code.has_flags(CodeFlags::JS)))
        .filter(|_| plain)
        .map(|site| GenPlan { ty: ty.header_ptr().cast(), site, capacity: capacity as u32 });
    if let Some(plan) = plan {
        code.cache_gen_plan(plan);
    }
    Ok((capacity, ty, plan))
}

/// The `__name__` and `__qualname__` slots after the image of an object whose body is not
/// JavaScript ([`GenCore::names`]).
const NAME_SLOTS: usize = 2;

/// Content size of an object whose inline image holds `capacity` slots: the core, the
/// image and, unless the body is JavaScript (`js`), the name slots.
const fn object_size(capacity: usize, js: bool) -> usize {
    size_of::<GenCore>() + (capacity + if js { 0 } else { NAME_SLOTS }) * size_of::<Value>()
}

/// [`alloc`] without the origin: a granted slot of the plan cached on the code, then each
/// core field written once. Everything else (no plan yet, a large object, an empty grant)
/// leaves through [`alloc_object_slow`], so this path makes no call that returns here.
#[inline(always)]
fn alloc_object(rt: &mut Rt, kind: GenKind, function: Gc<Function>) -> PyResult<AnyGen> {
    let code = function.code();
    if let Some(plan) = code.gen_plan()
        // SAFETY: the plan's site is this heap's for the family and size (`plan`); `init_core`
        // writes every core field before anything can allocate; with `image_top` 0 the trace
        // reads only the core, and the size reads `image_capacity`.
        && let Some(header) = unsafe { rt.heap_mut().try_alloc_uninit_at(plan.site, plan.ty.as_ptr()) }
    {
        // SAFETY: a fresh object of the plan's size.
        let object = unsafe { init_core(header, kind, function, code, plan.capacity as usize) };
        if kind == GenKind::Coroutine && object.flags() & JS_BODY == 0 {
            return registered(rt, object);
        }
        return Ok(object);
    }
    alloc_object_slow(rt, kind, function)
}

/// [`alloc_object`] through the generic allocator, which refills grants and collects.
#[inline(never)]
fn alloc_object_slow(rt: &mut Rt, kind: GenKind, function: Gc<Function>) -> PyResult<AnyGen> {
    let code = function.code();
    let (capacity, ty, _) = plan(rt, kind, code)?;
    let size = object_size(capacity, code.has_flags(CodeFlags::JS));
    // SAFETY: as in `alloc_object`.
    let header = unsafe {
        match kind {
            GenKind::Generator => rt.alloc_uninit::<Generator>(ty, size)?.header_ptr(),
            GenKind::Coroutine => rt.alloc_uninit::<Coroutine>(ty, size)?.header_ptr(),
            GenKind::AsyncGenerator => rt.alloc_uninit::<AsyncGenerator>(ty, size)?.header_ptr(),
        }
    };
    // SAFETY: a fresh object of that size.
    let object = unsafe { init_core(header, kind, function, code, capacity) };
    if kind == GenKind::Coroutine {
        return registered(rt, object);
    }
    Ok(object)
}

/// An unstarted Python coroutine warns when it dies, so it is registered for finalization.
/// JS bodies have no finalization ([`finalize`]) and never register.
#[inline(never)]
fn registered(rt: &mut Rt, object: AnyGen) -> PyResult<AnyGen> {
    register_finalizer(rt, object);
    Ok(object)
}

/// Writes every field of the core of the fresh object at `header`, a `Created` `kind`
/// object of `function` (whose code is `code`) with an empty image of `capacity` slots.
/// Allocates nothing: the object is complete before anything can trace it.
///
/// # Safety
/// `header` is a new allocation of [`object_size`] bytes for `capacity` and `code` with its
/// header written, of the family of `kind`.
#[inline(always)]
unsafe fn init_core(
    header: NonNull<GcHeader>,
    kind: GenKind,
    function: Gc<Function>,
    code: Gc<Code>,
    capacity: usize,
) -> AnyGen {
    let nslots = code.framesize();
    let js = code.has_flags(CodeFlags::JS);
    let core = header.cast::<GenCore>().as_ptr();
    // SAFETY: caller contract: the core lies inside the allocation; each field is written
    // exactly once, in place.
    unsafe {
        (&raw mut (*core).state).write(Cell::new(GenState::Created));
        (&raw mut (*core).spilled).write(Cell::new(false));
        (&raw mut (*core).flags).write(Cell::new(if js { JS_BODY } else { 0 }));
        (&raw mut (*core).pc).write(Cell::new(0));
        (&raw mut (*core).yield_pc).write(Cell::new(0));
        (&raw mut (*core).send_slot).write(Cell::new(NO_SEND_SLOT));
        (&raw mut (*core).nslots).write(Cell::new(nslots as u32));
        (&raw mut (*core).image_top).write(Cell::new(0));
        (&raw mut (*core).image_capacity).write(Cell::new(capacity as u32));
        (&raw mut (*core).func).write(Cell::new(Value::heap(Kind::Func, function.as_ptr())));
        (&raw mut (*core).finalizer_or_js_names).write(Cell::new(Value::NONE));
        (&raw mut (*core).frame)
            .write(Cell::new(if capacity == nslots { Value::NONE } else { Value::MISSING }));
        (&raw mut (*core).origin_or_js_dict).write(Cell::new(Value::NONE));
        (&raw mut (*core).auxiliary).write(Cell::new(ptr::null_mut()));
        (&raw mut (*core).exc).write(ExcEntry::owned(header));
        if !js {
            // The function's names now: Python sees them even after it renames the function.
            let names = core.add(1).cast::<Value>().add(capacity);
            names.write(function.field(FunctionField::Name));
            names.add(1).write(function.field(FunctionField::QualName));
        }
    }
    AnyGen {
        core: header.cast(),
        kind,
    }
}

/// Registers `object` for finalization as a suspension does when it must be.
///
/// That is an async generator, or a suspension inside a handler. JIT traces that suspend an inlined body call
/// this where the interpreter's `suspend` would register it. Idempotent.
pub fn register_for_finalization(rt: &mut Rt, object: AnyGen) {
    register_finalizer(rt, object);
}

/// Registers `object` with the heap's finalizer list, once. A JS body never registers:
/// [`finalize`] drops it without running anything, as JS does.
fn register_finalizer(rt: &mut Rt, object: AnyGen) {
    if object.flags() & (FINALIZER_REGISTERED | JS_BODY) == 0 {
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
    /// Close an async generator proven to have no cleanup or observable frame.
    CloseAsyncWithoutCleanup,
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
/// copy saved and restored twelve registers per resume). With `leaf` (a handler's fast
/// variant, which bailed for an image above [`LEAF_SLOTS`]) the image moves with
/// [`copy_words`], so the handler makes no call and needs no stack frame.
///
/// # Safety
/// `base + nslots` fits the value stack; `object` is `Created` or `Suspended`; with `leaf`,
/// its image top is at most [`LEAF_SLOTS`].
#[inline(always)]
#[expect(
    clippy::too_many_arguments,
    reason = "the frame header's words, passed as they are computed, keep the resume inline"
)]
unsafe fn push_frame(
    vm: &mut VmThread,
    object: AnyGen,
    base: *mut Value,
    caller: *mut Value,
    ret: FrameRet,
    info: FrameInfo,
    sent: Option<Value>,
    leaf: bool,
) {
    // SAFETY: `base` has room for the verified frame header.
    unsafe {
        base.offset(CALLER_BASE_SLOT).write(CallerBase::new_unchecked(caller).to_value());
        base.offset(RET_SLOT).write(ret.to_value());
        base.offset(INFO_SLOT).write(info.to_value());
        activate_image(vm, object, base, sent, leaf);
    }
}

/// Activate a resumable in an already linked GEN frame. A direct job handoff
/// replaces its callee, but keeps its base, native caller, return PC and flags.
///
/// # Safety
/// As for `push_frame`, with the three linkage words already initialized.
#[inline(always)]
unsafe fn activate_image(
    vm: &mut VmThread, object: AnyGen, base: *mut Value, sent: Option<Value>, leaf: bool,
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
        if leaf {
            copy_words(object.slots(), base, copied.min(LEAF_SLOTS));
        } else {
            copy_values(object.slots(), base, copied);
        }
        if let Some(sent) = sent
            && object.send_slot() != NO_SEND_SLOT
        {
            base.add(object.send_slot() as usize).write(sent);
        }
        base.offset(FUNC_SLOT).write(object.func.get());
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
    resume_native_as(vm, object, resume, frame::INFO_NATIVE_RESUMER)
}

/// [`resume_native`] with the `GEN` frame's `info` flags (which include
/// [`frame::INFO_NATIVE_RESUMER`]).
fn resume_native_as(vm: &mut VmThread, object: AnyGen, resume: Resume, flags: u16) -> u64 {
    let function = object.func();
    if vm.check_native_nesting(function).is_err() {
        cold_path();
        return Value::ERR.to_bits();
    }
    let th = vm.thread_ptr();
    let nslots = object.nslots();
    // SAFETY: `th` is this state's thread; its published base is the innermost frame.
    let (caller, base, fits) = unsafe {
        let caller = (*th).base;
        let base = frame::frame_top(caller).wrapping_add(FRAME_HEADER_SLOTS);
        (
            caller,
            base,
            base.wrapping_add(nslots + FRAME_HEADER_SLOTS) <= (*th).stack_end,
        )
    };
    let code = function.code();
    if !fits || !frame::push_depth(&mut vm.rt.th) {
        return to_abi(Err(frame_overflow(&mut vm.rt, &code)));
    }
    // SAFETY: as above; the published PC is an instruction word (4-aligned, below 2**47)
    // or null.
    let ret = unsafe { FrameRet::new_unchecked((*th).pc, FrameKind::Gen) };
    let flags = if matches!(resume, Resume::Throw(_)) && object.state() == GenState::Created {
        flags | INFO_THROWN_UNSTARTED
    } else {
        flags
    };
    let info = FrameInfo::new_unchecked(0, flags, 0);
    let start = match resume {
        Resume::Send(sent) => {
            // SAFETY: the frame fits (checked above); the caller checked the state.
            unsafe { push_frame(vm, object, base, caller, ret, info, Some(sent), false) };
            Start::At(code.at(object.pc()))
        }
        Resume::Throw(exception) => {
            let at = if object.state() == GenState::Created {
                code.at(0)
            } else {
                code.at(object.yield_pc())
            };
            // SAFETY: as above.
            unsafe { push_frame(vm, object, base, caller, ret, info, None, false) };
            let _ = vm.raise_propagating(exception);
            // CPython's `_PyErr_ChainStackItem`: the thrown exception's `__context__` becomes
            // the exception the object was handling where it suspended (`gi_exc_state`).
            let handled = object.exc().value();
            if !handled.is_none() {
                let pending = vm.rt.exception_value();
                crate::unwind::chain_thrown(&mut vm.rt, handled, pending);
            }
            Start::RaiseAt(at)
        }
        Resume::CloseAsyncWithoutCleanup => {
            frame::pop_depth(&mut vm.rt.th);
            retire(&mut vm.rt, object);
            return Value::NONE.to_bits();
        }
    };
    // SAFETY: the GEN frame at `base` is complete and `start` is its resume point.
    unsafe { frame::run_nested(vm, start, base) }
}

/// `FrameInfo` flag of a `GEN` frame fed to a consumer: its `YIELD`s offer their item and
/// continue instead of suspending.
///
/// Used with [`frame::INFO_NATIVE_RESUMER`] by [`consume`],
/// or with [`INFO_JOIN_RESUMER`] by an exact join in the same driver.
pub const INFO_FEED_RESUMER: u16 = 4;

/// `info` flag of a `GEN` frame entered by an exception thrown into a never-started object.
///
/// The exception leaves the frame without PEP 479's `RuntimeError` conversion: CPython raises
/// it before `RESUME`, outside the handler that converts, so `g().throw(StopIteration())`
/// raises the `StopIteration` itself. No handler of the body covers that position, so nothing
/// else runs in the frame.
pub const INFO_THROWN_UNSTARTED: u16 = 256;

/// Why a [`consume`] run ended at a `YIELD`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum FeedEnd {
    /// The sink took the item and asked for no more.
    Stopped,
    /// The sink declined the item, which the run hands back.
    Declined,
}

/// What a [`consume`] run feeds, reached from [`GenCore`]'s `feed` pointer by the `YIELD`s of
/// the object's frame.
struct Feed<'a> {
    sink: &'a mut dyn GeneratorSink,
    end: Option<FeedEnd>,
    /// The exception a trace's offer ([`feed_traced`]) raised, parked until the interpreter
    /// re-executes that `YIELD`; `None` otherwise. A native stack object of the run, so the
    /// conservative stack scan keeps it alive.
    parked: Value,
}

/// Feeds a generator's items to a native consumer.
///
/// Runs `object` in one nested driver activation, offering each item it yields to `sink`
/// (module docs, "Feeding native consumers"), exactly as advancing it with `next()` and
/// handing each item to the consumer would: `Exhausted` when it returns (the value is
/// dropped, as a consumer catching `StopIteration` drops it), `Stopped` or `Declined(item)`
/// when the sink stopped at or declined an item (the object is then suspended at that
/// `YIELD`), or the error the generator or the sink raised. `None`, with nothing done, for a
/// coroutine or async generator, a running generator (the per-item path raises the
/// reentrancy error), and while tracing or monitoring is active (it reports every
/// resume and yield).
pub fn consume(
    vm: &mut VmThread,
    object: AnyGen,
    sink: &mut dyn GeneratorSink,
) -> Option<PyResult<Consumed>> {
    if object.kind() != GenKind::Generator || unlikely(vm.tracing_active()) {
        return None;
    }
    match object.state() {
        GenState::Running => return None,
        GenState::Finished => return Some(Ok(Consumed::Exhausted)),
        GenState::Created | GenState::Suspended => {}
    }
    let mut feed = Feed {
        sink,
        end: None,
        parked: Value::NONE,
    };
    object.auxiliary.set(ptr::from_mut(&mut feed).cast());
    let word = resume_native_as(
        vm,
        object,
        Resume::Send(Value::NONE),
        frame::INFO_NATIVE_RESUMER | INFO_FEED_RESUMER,
    );
    object.auxiliary.set(ptr::null_mut());
    let value = Value::from_bits(word);
    if value.is_err() {
        return Some(Err(vm.rt.raised()));
    }
    Some(Ok(match feed.end {
        None => Consumed::Exhausted,
        Some(FeedEnd::Stopped) => Consumed::Stopped,
        Some(FeedEnd::Declined) => Consumed::Declined(value),
    }))
}

/// A fed `YIELD` (see [`consume`]): offers `item` to the sink; `true` to continue. The
/// caller published the instruction (D2).
#[cold]
#[inline(never)]
fn feed_item(vm: &mut VmThread, object: AnyGen, item: Value) -> PyResult<bool> {
    // SAFETY: `consume` points `feed` at its live `Feed` for the whole run, and only the
    // `YIELD`s of this object's frame, which that run resumed, reach it.
    let feed = unsafe { object.active_feed().expect("fed generator").cast::<Feed<'_>>().as_mut() };
    let end = match feed.sink.accept(&mut vm.rt, item)? {
        SinkStep::Next => return Ok(true),
        SinkStep::Stop => FeedEnd::Stopped,
        SinkStep::Decline => FeedEnd::Declined,
    };
    feed.end = Some(end);
    Ok(false)
}

/// The interpreter's fed `YIELD` (see [`consume`]): settles an offer a trace already made at
/// this `YIELD` ([`feed_traced`]) before offering anything.
///
/// A parked error is raised again (the `YIELD` hands its resumer `ERR`); an item the sink
/// already stopped at or declined is not offered twice (`false`, as the offer answered);
/// otherwise `item` is offered as [`feed_item`] does.
fn feed_yield(vm: &mut VmThread, object: AnyGen, item: Value) -> PyResult<bool> {
    let (parked, settled) = {
        // SAFETY: as in `feed_item`; the reference ends with this block.
        let feed = unsafe { object.active_feed().expect("fed generator").cast::<Feed<'_>>().as_mut() };
        (
            core::mem::replace(&mut feed.parked, Value::NONE),
            feed.end.is_some(),
        )
    };
    if !parked.is_none() {
        return Err(vm.rt.raise_value(parked));
    }
    if settled {
        return Ok(false);
    }
    feed_item(vm, object, item)
}

/// Offers `item` to the sink feeding the running `object` from a trace's `YIELD` (the feed
/// path of [`suspend`], minus the frame work).
///
/// `true` when the sink took it: the trace continues at the resume point, the send slot
/// `None`. `false` when the sink stopped at or declined the item, or raised; a raised
/// exception is taken and parked in the run's `Feed`. The trace then exits and the
/// interpreter re-executes the `YIELD`, which suspends normally ([`feed_yield`]): with the
/// parked exception pending again and `ERR` for the resumer, or with the stopped or declined
/// item, without a second offer.
pub fn feed_traced(vm: &mut VmThread, object: AnyGen, item: Value) -> bool {
    if object.kind() != GenKind::Generator {
        return false;
    }
    let Some(feed) = object.active_feed() else {
        let base = vm.rt.th.base;
        // SAFETY: the trace published its fed generator's frame. The flag identifies its
        // saved slots; a plain generator never reaches this helper.
        return unsafe {
            let info = FrameInfo::from_value(frame::header(base, INFO_SLOT));
            if info.flags() & INFO_JOIN_RESUMER == 0 {
                return false;
            }
            if join_yield(vm, base, item).is_ok() {
                return true;
            }
            let error = vm.rt.take_exception();
            base.offset(JOIN_ERROR_SLOT).write(error);
            false
        };
    };
    if let Ok(taken) = feed_item(vm, object, item) {
        return taken;
    }
    cold_path();
    let exception = vm.rt.take_exception();
    // SAFETY: as in `feed_item`.
    unsafe { (*feed.cast::<Feed<'_>>().as_ptr()).parked = exception };
    false
}

/// Offers an item to a join's private list (or settles a failed offer from a trace).
///
/// # Safety
/// `base` is a live join-fed `GEN` frame whose saved slots were initialized by its resumer.
unsafe fn join_yield(vm: &mut VmThread, base: *mut Value, item: Value) -> PyResult<()> {
    // SAFETY: caller contract.
    let (parts, error) = unsafe {
        (
            base.offset(JOIN_PARTS_SLOT).read(),
            base.offset(JOIN_ERROR_SLOT).replace(Value::NONE),
        )
    };
    if !error.is_none() {
        return Err(vm.rt.raise_value(error));
    }
    let list = Gc::<List>::exact(parts).expect("join's private list");
    list::append(&mut vm.rt, list, item)
}

/// The float sum of the sink feeding `object`'s `YIELD`s, if it has one now.
///
/// A trace may add a float item into it in place instead of offering it
/// ([`GeneratorSink::float_sum`]). `None` outside a
/// [`consume`] run, after an offer of this run stopped, was declined or raised (the
/// interpreter settles it at the `YIELD` first), or when the sink has no float sum now.
pub fn feed_float_sum(object: AnyGen) -> Option<NonNull<objects::FloatSum>> {
    with_feed_sink(object, |sink| sink.float_sum())
}

/// Inspects a sum's stable integer accumulator during a live feed, with the same
/// exclusions as [`feed_float_sum`]. Its `active` flag can change between offers.
pub fn with_feed_int_sum<T>(
    object: AnyGen,
    inspect: impl FnOnce(&mut objects::container::IntSum) -> T,
) -> Option<T> {
    with_feed_sink(object, |sink| sink.int_sum().map(inspect))
}

/// Accesses the current sink only while its run can accept another item.
fn with_feed_sink<T>(
    object: AnyGen,
    inspect: impl FnOnce(&mut dyn GeneratorSink) -> Option<T>,
) -> Option<T> {
    let mut feed = object.active_feed()?.cast::<Feed<'_>>();
    // SAFETY: a non-null `feed` is the live `Feed` of the `consume` run resuming `object`
    // (it is reset before that run returns); no other reference to it is active here.
    let feed = unsafe { feed.as_mut() };
    if feed.end.is_some() || feed.parked != Value::NONE {
        return None;
    }
    inspect(feed.sink)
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

/// No argument to a suspended JS generator's `next` denotes undefined. New
/// frames take the internal initial None sentinel, and Python iterators send None.
#[inline]
pub(crate) fn iter_send_value(object: AnyGen, js_caller: bool) -> Value {
    if js_caller && object.state() == GenState::Suspended && object.flags() & JS_BODY != 0 {
        Value::UNDEFINED
    } else {
        Value::NONE
    }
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
pub unsafe fn resume_from_iter<O: Operands>(
    st: &mut St,
    o: O,
    object: AnyGen,
    ret_dst: usize,
) -> Ctl {
    let width = match o.prefix_words() {
        0 => 0,
        1 => INFO_ITER_WIDE,
        _ => INFO_ITER_WIDE32,
    };
    let flags = INFO_ITER_RESUMER | width;
    // SAFETY: caller contract.
    unsafe {
        let sent = iter_send_value(object, running_code(st).has_flags(CodeFlags::JS));
        resume_in_driver(st, o, object, sent, ret_dst, flags)
    }
}

/// `FrameInfo` flag of a `GEN` frame resumed by `ITER_NEXT_GEN`: a yield jumps to the loop
/// body, a return falls through (see [`resume_from_iter`]).
pub const INFO_ITER_RESUMER: u16 = 2;

/// Resumes a generator from a call that steps it: a `CALL_NATIVE` of the builtin `next`
/// with one argument or of a bound `g.__next__`, or a `CALL_METHOD_NATIVE` of
/// `g.__next__()` or `g.send(x)`.
///
/// Pushes its `GEN` frame above the running frame with [`INFO_CALL_RESUMER`] and continues
/// there, `sent` received at its suspension (`None` for `next`): a yield writes the item to
/// `R[ret_dst]` (the call's A) and continues after the call, as a `SEND`'s yield does; a
/// return raises `StopIteration` (its value as the argument unless it is `None`, CPython's
/// `gen_send_ex2`) at the call. The call has fetched its X word; the generator is
/// `Suspended`, or `Created` and `sent` is `None`.
///
/// # Safety
/// `st` is a running handler's state.
#[inline(always)]
pub unsafe fn resume_from_call<O: Operands>(
    st: &mut St,
    o: O,
    object: AnyGen,
    sent: Value,
    ret_dst: usize,
) -> Ctl {
    let flags = INFO_CALL_RESUMER | if O::WIDE { INFO_ITER_WIDE } else { 0 };
    // SAFETY: caller contract.
    unsafe { resume_in_driver(st, o, object, sent, ret_dst, flags) }
}

/// `FrameInfo` flag of a `GEN` frame resumed by a stepping call ([`resume_from_call`]): a
/// yield falls through after the call, a return raises `StopIteration` there.
pub const INFO_CALL_RESUMER: u16 = 32;

/// JS `.next()` resumes with undefined (or `.next(v)` with `v`) and boxes both yield and
/// return as iterator results.
pub const INFO_JS_NEXT: u16 = 1 << 13;

/// Resumes a JS generator from the `CALL_METHOD` of `g.next()` or `g.next(v)` (C 0 or 1,
/// receiver in B): a suspended body receives `v`, or undefined without it; a fresh body
/// starts with the initial `None` and ignores `v`, as `Generator.prototype.next` does.
///
/// # Safety
/// `CALL_METHOD` has consumed X; object is a resumable synchronous JS generator; C is 0 or 1.
#[inline(always)]
pub(crate) unsafe fn resume_js_next<O: Operands>(st: &mut St, o: O, object: AnyGen) -> Ctl {
    let flags = INFO_JS_NEXT | INFO_CALL_RESUMER | if O::WIDE { INFO_ITER_WIDE } else { 0 };
    let sent = if o.c() == 1 && object.state() == GenState::Suspended {
        // SAFETY: the argument follows the receiver in the verified method window.
        unsafe { st.r(o.b() + 1) }
    } else {
        iter_send_value(object, true)
    };
    // SAFETY: caller contract.
    unsafe { resume_in_driver(st, o, object, sent, o.a(), flags) }
}

/// A `GEN` frame fed by an exact `str.join` call in the same driver.
pub const INFO_JOIN_RESUMER: u16 = 64;

/// The list of collected items and a parked feed error, below the frame's header.
pub(crate) const JOIN_SAVED_SLOTS: usize = 2;

const JOIN_PARTS_SLOT: isize = -(FRAME_HEADER_SLOTS as isize) - JOIN_SAVED_SLOTS as isize;
const JOIN_ERROR_SLOT: isize = JOIN_PARTS_SLOT + 1;

/// Starts the exact-string join's generator in the caller's driver. The parts list is
/// private and rooted with the `GEN` frame; only generator exhaustion validates the parts.
///
/// # Safety
/// `st` is a generic `CALL_METHOD` handler with X fetched; `object` is a created or
/// suspended exact generator. The caller has published its call site.
pub(crate) unsafe fn resume_join<O: Operands>(st: &mut St, o: O, object: AnyGen) -> Option<Ctl> {
    // SAFETY: the caller has published the call site.
    let vm = unsafe { VmThread::from_thread(st.th) };
    // Eight is list.extend's default length hint for an exact generator.
    let parts = match list::with_capacity(&mut vm.rt, 8) {
        Ok(parts) => parts.value(&vm.rt),
        Err(_) => return Some(Ctl::Raise),
    };
    // A collection during the allocation may have run callbacks.
    if vm.tracing_active()
        || vm.rt.heap().alloc_observed()
        || !matches!(object.state(), GenState::Created | GenState::Suspended)
    {
        return None;
    }
    let flags = INFO_FEED_RESUMER | INFO_JOIN_RESUMER | if O::WIDE { INFO_ITER_WIDE } else { 0 };
    // SAFETY: caller contract. There is no collection between the successful push and
    // installing its saved slots, which now keep the parts alive.
    let ctl = unsafe { resume_in_driver(st, o, object, Value::NONE, o.a(), flags) };
    if ctl == Ctl::Next {
        // SAFETY: a join frame reserves both slots below its header.
        unsafe {
            st.base.offset(JOIN_PARTS_SLOT).write(parts);
            st.base.offset(JOIN_ERROR_SLOT).write(Value::NONE);
        }
    }
    Some(ctl)
}

/// `FrameInfo` flag: the resumer has a `WIDE` prefix.
///
/// Next to [`INFO_ITER_RESUMER`], [`INFO_ASEND_RESUMER`] and [`INFO_CALL_RESUMER`], the
/// resuming `ITER_NEXT_GEN`, `SEND` or `CALL_NATIVE` has a `WIDE`
/// prefix, so its first word is three words before the return PC (two without).
pub const INFO_ITER_WIDE: u16 = 8;

/// `FrameInfo` flag of an `ITER_NEXT` resumer with a two-word `WIDE32` prefix.
pub const INFO_ITER_WIDE32: u16 = 1 << 14;

/// `FrameInfo` flag of an async generator's `GEN` frame resumed by `SEND` for an
/// `async_generator_asend` awaitable.
///
/// Set by [`resume_from_asend`]: its suspension, return and
/// exception apply the awaitable's protocol (`vm::coro`'s `async_result`) to the awaitable in
/// the `SEND`'s B.
pub const INFO_ASEND_RESUMER: u16 = 16;

/// A narrow async-for SEND entered directly, without allocating its asend.
pub const INFO_AITER_RESUMER: u16 = 1 << 12;

/// Resumes an exact async generator through a validated narrow async-for delegation.
///
/// # Safety
/// `st.pc` follows the SEND; the object is resumable, hooks initialized and not busy.
#[inline(always)]
pub unsafe fn resume_from_aiter(st: &mut St, o: impl Operands, object: AnyGen) -> Ctl {
    let ret_dst = o.a() + 1;
    unsafe { resume_in_driver(st, o, object, Value::NONE, ret_dst, INFO_AITER_RESUMER) }
}

/// The `SEND` handler's step of an `async_generator_asend` awaitable without a nested driver.
///
/// That is `async for` or `await ag.asend(v)`. When [`crate::coro::asend_step`] finds a plain
/// resume and the frame fits, the awaitable takes the async generator (on its first step),
/// whose `GEN` frame is pushed above the running frame with [`INFO_ASEND_RESUMER`], and
/// execution continues there; `None`, with nothing done, otherwise (the caller takes the
/// protocol path, which raises where CPython does, `RecursionError` included). `SEND` has
/// fetched its X word, so `st.pc` is the instruction after it.
///
/// A plain yield then completes the step and continues at `SEND`'s jump target with the
/// value in A, a delegated yield (an `await` inside the async generator) falls through with
/// its value in A, a return raises `StopAsyncIteration` at the `SEND`, and an exception
/// leaving the frame completes the step ([`asend_unwound`]).
///
/// # Safety
/// `st` is a running handler's state in the generic variant (the steps make calls).
pub unsafe fn resume_from_asend<O: Operands>(
    st: &mut St,
    o: O,
    delegate: Value,
    sent: Value,
) -> Option<Ctl> {
    let step = {
        // SAFETY: `st.th` is the running thread; the borrow ends with this block.
        let vm = unsafe { VmThread::from_thread(st.th) };
        crate::coro::asend_step(vm, delegate, sent)?
    };
    let object = step.object;
    let nslots = object.nslots();
    // SAFETY: the running frame's code is at `kbase[-6]`; its top is inside the stack.
    let (caller, base, fits) = unsafe {
        let caller = st.base;
        let base = caller.wrapping_add(running_code(st).framesize() + FRAME_HEADER_SLOTS);
        (
            caller,
            base,
            base.wrapping_add(nslots + FRAME_HEADER_SLOTS) <= (*st.th).stack_end,
        )
    };
    // SAFETY: `st.th` is the running thread.
    if !fits || !frame::push_depth(unsafe { &mut *st.th }) {
        return None;
    }
    // SAFETY: as above; nothing else borrows its state during the steps.
    let vm = unsafe { VmThread::from_thread(st.th) };
    if step.initial {
        crate::coro::asend_acquire(&mut vm.rt, delegate, object, step.registered);
    }
    // SAFETY: a generator's function is an exact function (`alloc`), kept alive by it.
    let function = unsafe { frame_function(object.func.get()) };
    let flags = INFO_ASEND_RESUMER | if O::WIDE { INFO_ITER_WIDE } else { 0 };
    // SAFETY: the frame fits; `asend_step` checked the state and the sent value; `st.pc` is
    // an instruction word of the execution copy (4-aligned, below 2**47).
    unsafe {
        let info = FrameInfo::new_unchecked(o.a() as u16, flags, 0);
        push_frame(
            vm,
            object,
            base,
            caller,
            FrameRet::new_unchecked(st.pc, FrameKind::Gen),
            info,
            Some(step.sent),
            false,
        );
    }
    st.base = base;
    st.kbase = function.kbase();
    // SAFETY: `pc` is a word offset inside the execution copy (the start or a resume point).
    st.pc = unsafe { function.entry().add(object.pc() as usize) };
    Some(Ctl::Next)
}

/// The first word of the `SEND` that resumed an [`INFO_ASEND_RESUMER`] frame returning to
/// `resume`, and that `SEND`'s B (the awaitable's register).
///
/// # Safety
/// `resume` is the return PC of such a frame with `info` its `FrameInfo`.
#[inline(always)]
const unsafe fn asend_resumer(resume: *const Ins, info: FrameInfo) -> (*const Ins, usize) {
    // SAFETY: caller contract: the `SEND` (core word, X word, after a `WIDE` prefix when the
    // flag says so) ends just before `resume`.
    unsafe {
        if info.flags() & INFO_ITER_WIDE != 0 {
            let start = resume.sub(3);
            (start, Wide::new(*start, *start.add(1)).b())
        } else {
            let start = resume.sub(2);
            (start, (*start).b())
        }
    }
}

/// Completes the awaitable step of an [`INFO_ASEND_RESUMER`] frame at `base` that an
/// exception is leaving.
///
/// The unwinder calls this after finishing the object and applying
/// PEP 479); does nothing for any other `GEN` frame.
///
/// # Safety
/// `base` is the `GEN` frame of `object`, its header intact, whose `FrameInfo` is `info`.
pub unsafe fn asend_unwound(vm: &VmThread, object: AnyGen, base: *mut Value, info: FrameInfo) {
    if info.flags() & INFO_AITER_RESUMER != 0 {
        crate::coro::direct_asend_raised(vm, object);
        return;
    }
    if info.flags() & INFO_ASEND_RESUMER == 0 {
        return;
    }
    // SAFETY: caller contract: the header holds the return word and the caller's base, a
    // live frame whose `SEND` B register holds the awaitable.
    let asend = unsafe {
        let resume = FrameRet::from_value(frame::header(base, RET_SLOT)).pc();
        let caller = CallerBase::from_value(frame::header(base, CALLER_BASE_SLOT)).base();
        let (_, slot) = asend_resumer(resume, info);
        caller.add(slot).read()
    };
    crate::coro::asend_raised(vm, asend, object);
}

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
    // A large image moves with `memcpy`: the generic variant's (D8; nothing written yet).
    if object.image_top.get() as usize > LEAF_SLOTS {
        generic!(st, o);
    }
    let nslots = object.nslots();
    // SAFETY: the running frame's code is at `kbase[-6]`; its top is inside the stack.
    let (caller, base, fits) = unsafe {
        let caller = st.base;
        let top = if flags & INFO_JOIN_RESUMER != 0 {
            frame::frame_top(caller).wrapping_add(JOIN_SAVED_SLOTS)
        } else {
            caller.add(running_code(st).framesize())
        };
        let base = top.wrapping_add(FRAME_HEADER_SLOTS);
        (
            caller,
            base,
            base.wrapping_add(nslots + FRAME_HEADER_SLOTS) <= (*st.th).stack_end,
        )
    };
    // SAFETY: `st.th` is the running thread.
    if !fits || !frame::push_depth(unsafe { &mut *st.th }) {
        let _ = slow!(st, o, recursion_error(st.th, object.func.get()));
        return Ctl::Raise;
    }
    // SAFETY: `st.th` is the running thread; nothing else borrows its state during the call.
    let vm = unsafe { VmThread::from_thread(st.th) };
    // SAFETY: a generator's function is an exact function (`alloc`), kept alive by it.
    let function = unsafe { frame_function(object.func.get()) };
    // SAFETY: the frame fits; the caller checked the state; `st.pc` is an instruction word
    // of the execution copy (4-aligned, below 2**47).
    unsafe {
        if flags & INFO_AITER_RESUMER != 0 {
            // The caller's GC live range includes the delegation temporaries at SEND.
            st.w(o.a(), Value::NONE);
            st.w(ret_dst, Value::NONE);
            object.set_flags(object.flags() | ASYNC_RUNNING);
        }
        let info = FrameInfo::new_unchecked(ret_dst as u16, flags, 0);
        push_frame(
            vm,
            object,
            base,
            caller,
            FrameRet::new_unchecked(st.pc, FrameKind::Gen),
            info,
            Some(sent),
            o.fast(),
        );
    }
    st.base = base;
    st.kbase = function.kbase();
    // The entry is word 0 of the execution copy, so the resume point is `entry + pc`.
    // SAFETY: `pc` is a word offset inside that copy (the start or a recorded resume point).
    st.pc = unsafe { function.entry().add(object.pc() as usize) };
    Ctl::Next
}

/// The coroutine of a JS async call a trace starts inline (`jit` `JS_CORO_NEW`): as
/// `call::start_js_coroutine` leaves it once its frame runs, `Running` with an empty image,
/// its handled-exception entry not linked while the body runs on the trace.
///
/// # Errors
/// Allocation failure.
pub fn alloc_traced_eager(vm: &mut VmThread, function: Gc<Function>) -> PyResult<AnyGen> {
    let object = alloc(&mut vm.rt, GenKind::Coroutine, function)?;
    object.set_state(GenState::Running);
    Ok(object)
}

/// Makes the frame a trace exit rebuilt for a coroutine a trace started inline
/// ([`alloc_traced_eager`]) the running frame `resume_for_js_call` pushes: its
/// handled-exception entry linked (outermost frame first).
///
/// # Safety
/// `object` runs in the frame just written above the frames linked so far, innermost of them.
pub unsafe fn adopt_traced_eager(vm: &mut VmThread, object: AnyGen) {
    object.set_state(GenState::Running);
    // SAFETY: caller contract: the entry is the object's, linked above its caller's.
    unsafe { vm.push_handled(object.exc()) };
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

/// The most image slots the fast variants of `YIELD`, `ITER_NEXT_GEN` and `SEND` move (with
/// [`copy_words`]); a larger live image takes the generic variant and `copy_values`.
pub const LEAF_SLOTS: usize = 16;

/// Copies `count` (at most [`LEAF_SLOTS`]) values in fixed-size chunks, one per bit of
/// `count`.
///
/// Each chunk is a constant-size copy, so it stays a few inline vector moves:
/// `copy_values` (or a loop, which LLVM turns into an unrolled one or a `memcpy` call) has a
/// `memcpy` arm whose call would give every handler that inlines it a stack frame, and a
/// word loop costs a compare and a branch per word. For the slots of a fast resume or
/// suspension.
///
/// # Safety
/// `count <= LEAF_SLOTS`; `source..source + count` is readable, `target..target + count`
/// writable, and they do not overlap.
#[inline(always)]
unsafe fn copy_words(source: *const Value, target: *mut Value, count: usize) {
    const _: () = assert!(LEAF_SLOTS == 16, "one chunk per bit of a count up to 16");
    debug_assert!(count <= LEAF_SLOTS);
    let (mut source, mut target) = (source, target);
    // SAFETY: the chunks taken sum to `count` (caller contract).
    unsafe {
        copy_chunk::<16>(&mut source, &mut target, count);
        copy_chunk::<8>(&mut source, &mut target, count);
        copy_chunk::<4>(&mut source, &mut target, count);
        copy_chunk::<2>(&mut source, &mut target, count);
        copy_chunk::<1>(&mut source, &mut target, count);
    }
}

/// [`copy_words`]' chunk of `N` values (a power of two), taken when `count` has that bit;
/// both cursors move past it.
///
/// # Safety
/// As [`copy_words`], for the chunk at the cursors.
#[inline(always)]
unsafe fn copy_chunk<const N: usize>(
    source: &mut *const Value,
    target: &mut *mut Value,
    count: usize,
) {
    if count & N != 0 {
        // SAFETY: caller contract.
        unsafe {
            source.copy_to_nonoverlapping(*target, N);
            *source = source.add(N);
            *target = target.add(N);
        }
    }
}

/// Writes `None` to `count` slots a word at a time (volatile, as [`copy_words`]).
///
/// # Safety
/// `target..target + count` is writable.
#[inline(always)]
unsafe fn clear_words(target: *mut Value, count: usize) {
    for index in 0..count {
        // SAFETY: caller contract.
        unsafe { target.add(index).write_volatile(Value::NONE) };
    }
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
pub unsafe fn suspend<O: Operands>(st: &mut St, o: O, value: Value, send_slot: usize) -> Ctl {
    // SAFETY: caller contract.
    let object = unsafe { running(st.base) };
    // SAFETY: `st.th` is the running thread.
    let vm = unsafe { VmThread::from_thread(st.th) };
    // The frame's own code, from `KBASE`: no function → code load chain.
    // SAFETY: `st.kbase` is the running generator frame's `K[0]` (caller contract).
    let code = unsafe { running_code(st) };
    // SAFETY: both PCs belong to the running generator frame's execution copy.
    let (next_pc, mut yield_pc) = unsafe { (code.pc_of(st.pc), code.pc_of(o.start())) };
    // A delegated YIELD without a WIDE prefix resumes at its SEND, the two words before it
    // (codegen.md §1.5.10); a WIDE one at the next instruction (its `JMP` back to the SEND).
    let mut resume_pc = if !O::WIDE && o.c() == YIELD_DELEGATED as usize {
        yield_pc - 2
    } else {
        next_pc
    };
    // SAFETY: the header words of a GEN frame were written by `push_frame`.
    let info = unsafe { FrameInfo::from_value(frame::header(st.base, INFO_SLOT)) };
    if info.flags() & (INFO_JS_NEXT | INFO_JS_ASYNC_RESUMER | INFO_JOB_RESUMER) != 0 {
        cold_path();
        // Iterator-result allocation and a JS request's or job's completion belong to the
        // published generic handler.
        generic!(st, o);
    }
    if info.flags() & !FAST_YIELD_RESUMERS != 0 {
        // The other resumers' deliveries call out of line; one test keeps them out of the
        // fast variant, which so needs no stack frame.
        generic!(st, o);
    }
    let mut flag = o.c() as u32;
    let mut send_slot = send_slot;
    if flag == YIELD_JS_AWAIT
        && info.flags() & (INFO_JOB_RESUMER | INFO_JS_DIRECT_JOB) != 0
        && object.kind() == GenKind::AsyncGenerator
        && crate::js_runtime::is_primitive(value)
    {
        cold_path();
        generic!(st, o);
        // SAFETY: the header identifies a scheduler-owned resumption and `st.pc` is
        // the verified successor of the current YIELD.
        if let Some((width, dest)) = unsafe { resume_primitive_yield(st, vm, info, value, send_slot) } {
            // Finish the adjacent value YIELD in this same generic handler. Its input is
            // already in place. Use *its* liveness, suspended PC and send destination.
            yield_pc = next_pc;
            resume_pc = next_pc + width;
            send_slot = dest;
            flag = YIELD_VALUE;
        }
    }
    if info.flags() & INFO_AITER_RESUMER != 0 && o.c() == YIELD_DELEGATED as usize {
        // The caller will itself suspend at the delegated YIELD, so its delegate
        // must now be real. Allocate with the child frame still published and live.
        generic!(st, o);
        unsafe { crate::slow::publish(st, o) };
        let Ok(asend) = crate::coro::active_async_for_asend(vm, object) else {
            return Ctl::Raise;
        };
        unsafe {
            let resume = FrameRet::from_value(frame::header(st.base, RET_SLOT)).pc();
            let caller = CallerBase::from_value(frame::header(st.base, CALLER_BASE_SLOT)).base();
            let (_, slot) = asend_resumer(resume, info);
            caller.add(slot).write(asend);
        }
    }
    let mut value = value;
    if info.flags() & INFO_FEED_RESUMER != 0 {
        // The sink may allocate (D8).
        generic!(st, o);
        // SAFETY: D2 before the sink, which can collect; `st.th` is the running thread.
        unsafe { crate::slow::publish(st, o) };
        let taken = if info.flags() & INFO_JOIN_RESUMER != 0 {
            // SAFETY: a join resumer installed its saved slots in this frame.
            unsafe { join_yield(vm, st.base, value) }.map(|()| true)
        } else {
            feed_yield(vm, object, value)
        };
        match taken {
            Ok(true) => {
                // Continue as a resume sending `None` would, without leaving the frame.
                // SAFETY: B (`send_slot`) is a verified register; `resume_pc` is an
                // instruction start of this frame's execution copy.
                unsafe {
                    st.w(send_slot, Value::NONE);
                    st.pc = code.at(resume_pc);
                }
                return Ctl::Next;
            }
            // Stopped or declined: suspend here normally, handing the item back.
            Ok(false) => {}
            // Suspend here normally and hand the resumer the pending error.
            Err(_) => {
                cold_path();
                value = Value::ERR;
            }
        }
    }
    // Only the YIELD's live slots are kept and traced (the initialised top drops to them).
    // Without a frame object nothing above is ever read, so nothing is cleared; with one,
    // `[live, image_top)` becomes `None` (the slots past the previous suspension's live top
    // are `None` already), so suspension is O(live), not O(frame).
    // The live top comes from the K block's yield entries, else from the code's live-top
    // table (inline, recorded for the next suspension here); only code whose table is not
    // computed yet computes it, in the generic variant, so the fast variant stays a leaf
    // (nothing but the idempotent record was written yet).
    // SAFETY: `st.kbase` is the running generator frame's `K[0]`.
    let live = if let Some(live) = unsafe { crate::code::cached_yield_top(st.kbase, yield_pc) } {
        live
    } else if let Some(live) = code.known_live_top(yield_pc) {
        code.record_yield_top(yield_pc, live);
        live
    } else {
        generic!(st, o);
        code.yield_live_top(yield_pc)
    }
    .min(object.nslots());
    if unlikely(live > object.image_capacity.get() as usize) {
        code.note_async_image_slots(live);
        if !object.spilled.get() {
            generic!(st, o);
            // SAFETY: only the published generic variant may report allocation failure.
            unsafe { crate::slow::publish(st, o) };
            if object.spill_image(&mut vm.rt).is_err() {
                return Ctl::Raise;
            }
        }
    }
    let stale = if object.frame().is_none() {
        0
    } else {
        (object.image_top.get() as usize).max(live) - live
    };
    // A Python generator suspended inside a try/with/finally must run that cleanup when it
    // dies, and a Python async generator may have a finalizer hook: both need finalization
    // (registered once, so a registered object skips the handler-table search). JS bodies
    // have none.
    let register = object.flags() & (FINALIZER_REGISTERED | JS_BODY) == 0
        && (object.kind() == GenKind::AsyncGenerator || code.handler_at(yield_pc).is_some());
    // An in-driver JS call suspending at a plain `await` gets its driver promise while the
    // frame, which keeps the operand and the object alive, is still the published one: the
    // subscription below then needs no rooting (`eager_awaited`).
    let driver = if !o.fast()
        && info.flags() & INFO_JS_ASYNC_RESUMER != 0
        && flag == YIELD_JS_AWAIT
        && object.kind() == GenKind::Coroutine
        && !register
    {
        // SAFETY: the generic variant runs here (bailed above): D2 before the allocation.
        unsafe { crate::slow::publish(st, o) };
        match crate::js_runtime::asyncfn::eager_driver(vm) {
            Ok(driver) => Some(driver),
            Err(_) => return Ctl::Raise,
        }
    } else {
        None
    };
    // The steady state (short copies, no remembered-set entry, no registration) makes no
    // call, so the fast variant is a leaf; the rest runs in the generic variant (D8). Nothing
    // was written yet.
    // SAFETY: the object is live.
    let watched = unsafe { Heap::needs_barrier(object.header_ptr()) };
    if live > LEAF_SLOTS || stale > LEAF_SLOTS || register || watched {
        generic!(st, o);
    }
    // SAFETY: the frame holds `nslots >= live` slots and the image `nslots >= live + stale`.
    unsafe {
        if o.fast() {
            // Word loops, no call (the fast variant bailed above `LEAF_SLOTS`; the clamps
            // change nothing).
            copy_words(st.base, object.slots(), live.min(LEAF_SLOTS));
            clear_words(object.slots().add(live), stale.min(LEAF_SLOTS));
        } else {
            copy_values(st.base, object.slots(), live);
            for index in live..live + stale {
                object.slots().add(index).write(Value::NONE);
            }
        }
    }
    object.image_top.set(live as u32);
    // Nothing but slot copies took place after the watch-bit check.
    if watched {
        vm.rt.barrier_object(object.header_ptr());
    }
    object.pc.set(resume_pc);
    object.yield_pc.set(yield_pc);
    if register {
        cold_path();
        register_finalizer(&mut vm.rt, object);
    }
    object.send_slot.set(send_slot as u32);
    object.set_state(GenState::Suspended);
    vm.pop_handled(object.exc());
    // An `ITER_NEXT_GEN` consumer's loop closes at that instruction, but the yield lands
    // directly on its loop body: the back edge never runs, so the delivery counts it. The
    // consumer's `ITER_NEXT_GEN` (the latch) starts two words before the return PC (its core
    // word and X word), plus any prefix.
    let latch = (info.flags() & INFO_ITER_RESUMER != 0).then(|| {
        let back = if !o.fast() && info.flags() & INFO_ITER_WIDE32 != 0 {
            4
        } else if info.flags() & INFO_ITER_WIDE != 0 {
            3
        } else {
            2
        };
        // SAFETY: the header words of a GEN frame were written by `push_frame`; the return PC
        // follows the resuming instruction in the consumer's code.
        unsafe {
            FrameRet::from_value(frame::header(st.base, RET_SLOT))
                .pc()
                .sub(back)
        }
    });
    if !o.fast() && info.flags() & INFO_JS_ASYNC_RESUMER != 0 {
        // An in-driver JS call (never a native resumer's frame): straight to its end.
        // SAFETY: caller contract; the generic variant runs here (bailed above).
        unsafe {
            frame::pop_depth(&mut *st.th);
            if let Some(driver) = driver {
                return eager_awaited(st, object, info, value, driver);
            }
            return end_js_call(st, object, info, StepEnd::Yielded(value));
        }
    }
    // A delegated yield keeps an asend active; use this YIELD's verified flag directly,
    // rather than decoding the instruction again through the newly suspended object.
    let completion = Completion::Yielded { flag, elided_await: flag != o.c() as u32 };
    // SAFETY: caller contract.
    let ctl = unsafe { deliver(st, object, value, completion, info) };
    match latch {
        // SAFETY: `deliver` left the consumer's frame running at its loop header.
        Some(latch) if matches!(ctl, Ctl::Next) => unsafe { count_consumer_loop(st, o, latch) },
        _ => ctl,
    }
}

/// Writes the result of an async generator's implicit await into the next value yield's
/// input slot and returns that yield's width and send destination. No bytecode runs
/// between the two yields; the ordinary value delivery
/// still enqueues the consumer. The skipped job would have run next, with no JS caller
/// left to queue other work first.
unsafe fn resume_primitive_yield(
    st: &mut St,
    vm: &VmThread,
    info: FrameInfo,
    value: Value,
    send_slot: usize,
) -> Option<(u32, usize)> {
    // SAFETY: the caller supplies a verified successor PC; a WIDE prefix has a core word.
    let first = unsafe { *st.pc };
    let (op, a, b, c, width) = if first.op_byte() == Op::WIDE as u8 {
        let wide = Wide::new(first, unsafe { *st.pc.add(1) });
        (wide.core().op_byte(), wide.a(), wide.b(), wide.c(), 2)
    } else {
        (first.op_byte(), first.a(), first.b(), first.c(), 1)
    };
    if op != Op::YIELD as u8
        || a != send_slot
        || c != YIELD_VALUE as usize
        || vm.rt.th.pending_poll() != 0
        || unsafe { crate::record::recording(st) }
    {
        return None;
    }
    // The caller checked that the object is a raw async generator. A job frame of
    // that family always has its wrapper as driver (driver promises exclude that family).
    // SAFETY: the persistent job driver's header includes this saved word.
    let driver = (info.flags() & INFO_JOB_RESUMER != 0)
        .then(|| unsafe { st.base.sub(JOB_DRIVER_SLOT).read() });
    if !crate::js_runtime::asyncfn::can_elide_primitive_yield(vm, driver) {
        return None;
    }
    // SAFETY: the verifier checked the original await's B as a destination register.
    unsafe { st.w(send_slot, value) };
    Some((width, b))
}

/// The D5 safepoint of an `ITER_NEXT_GEN` consumer's loop, after a yield delivered its item
/// (`st` is the consumer's frame at its loop header): ticks the header's hot counter and
/// tests `th.poll`, as `slow::poll_after!` does at a back edge, with the consumer's
/// `ITER_NEXT_GEN` at `latch` published as the completed instruction. The fast variant
/// leaves with [`POLL_AFTER`] (the driver services and continues at the header); the
/// generic variant calls [`crate::hot::service`] in place.
///
/// # Safety
/// `st` is a running handler's state in the consumer's frame, `st.pc` its loop header, and
/// `latch` the first word of the consumer's `ITER_NEXT_GEN`.
#[inline(always)]
unsafe fn count_consumer_loop(st: &mut St, o: impl Operands, latch: *const Ins) -> Ctl {
    // SAFETY: `st.kbase` is the consumer frame's `KBASE` and `st.pc` an instruction start
    // of its code (caller contract).
    let hot = unsafe { crate::hot::tick_loop(st.kbase, st.pc) };
    // SAFETY: `st.th` is the running thread.
    if (unsafe { (*st.th).pending_poll() } != 0) | hot {
        // SAFETY: as above; the consumer's frame is the innermost.
        unsafe {
            (*st.th).pc = latch;
            (*st.th).base = st.base;
        }
        if o.fast() {
            return Ctl::Exit(POLL_AFTER);
        }
        // SAFETY: `pc` and `base` are published above; `st.pc` is the next instruction.
        if Value::from_bits(unsafe { crate::hot::service(st.th, st.pc) }).is_err() {
            return Ctl::Raise;
        }
    }
    Ctl::Next
}

/// `RETURN`/`RETURN_NONE` in a `GEN` frame.
///
/// Marks the object finished, drops its image (or, with a frame object, keeps the final
/// locals and line: [`crate::traceback::generator_finished`]) and handled exception, unlinks
/// its entry and delivers `value` to the resumer.
///
/// # Safety
/// `st` is a running handler's state in a `GEN` frame, with the `RETURN` published.
pub unsafe fn finish(st: &mut St, value: Value) -> Ctl {
    // SAFETY: caller contract.
    let object = unsafe { running(st.base) };
    // SAFETY: `st.th` is the running thread.
    let vm = unsafe { VmThread::from_thread(st.th) };
    if !object.frame().is_none() {
        let pc = vm.rt.th.pc;
        // SAFETY: `st.base` is the object's frame, still intact, at the published `RETURN`.
        unsafe { crate::traceback::generator_finished(vm, object, st.base, pc) };
    }
    finish_object(vm, object);
    // SAFETY: caller contract.
    unsafe {
        let info = FrameInfo::from_value(frame::header(st.base, INFO_SLOT));
        if info.flags() & INFO_JS_ASYNC_RESUMER != 0 {
            // An in-driver JS call (never a native resumer's frame): straight to its end.
            frame::pop_depth(&mut *st.th);
            return end_js_call(st, object, info, StepEnd::Returned(value));
        }
        deliver(st, object, value, Completion::Returned, info)
    }
}

/// Marks the running `object` (whose frame is the innermost) finished: no references kept,
/// entry unlinked. The unwinder uses this too when an exception leaves a `GEN` frame.
#[inline]
pub fn finish_object(vm: &mut VmThread, object: AnyGen) {
    retire(&mut vm.rt, object);
    vm.pop_handled(object.exc());
}

/// Pushes the suspended `object` as the `GEN` frame of a Python resumer above `caller`.
///
/// A trace left `object` suspended at a resume point (`GenCore::pc`, no send slot); the
/// frame is pushed as a `SEND`
/// (`flags` 0) or `ITER_NEXT_GEN` ([`INFO_ITER_RESUMER`]) resume would, without running it:
/// the image copied, the header (`ret` = the resumer's next instruction, `ret_dst`), the
/// handled-exception entry linked, the state `Running`, `th.depth` counted and `th.base` set
/// to the new frame (a JIT generator call link, docs/contracts/jit.md §11). Returns the new
/// frame's base, or null with nothing changed when `room` slots (at least the frame) do not
/// fit above it or the new frame and `frames` more would pass the recursion limit.
///
/// # Safety
/// `vm` runs Python code with `caller` the innermost frame, whose header holds its function;
/// `object` is not running and has no frame object; `ret` is the word after the resuming
/// instruction in the caller's execution copy.
#[expect(
    clippy::too_many_arguments,
    reason = "the header words and the trace's needs, as the call link's helper passes them"
)]
pub unsafe fn push_traced(
    vm: &mut VmThread,
    object: AnyGen,
    caller: *mut Value,
    ret: *const Ins,
    ret_dst: u16,
    flags: u16,
    room: usize,
    frames: u32,
) -> *mut Value {
    // SAFETY: caller contract: the caller frame's header words are complete.
    let caller_code = unsafe { frame_function(caller.offset(FUNC_SLOT).read()) }.code();
    let base = caller.wrapping_add(caller_code.framesize() + FRAME_HEADER_SLOTS);
    let need = object.nslots().max(room) + FRAME_HEADER_SLOTS;
    let th = &mut vm.rt.th;
    if base.wrapping_add(need) > th.stack_end
        || th.depth.saturating_add(frames) >= th.recursion_limit()
        || !frame::push_depth(th)
    {
        return ptr::null_mut();
    }
    // SAFETY: the frame fits (checked); `ret` is an instruction word of the execution copy.
    unsafe {
        push_frame(
            vm,
            object,
            base,
            caller,
            FrameRet::new_unchecked(ret, FrameKind::Gen),
            FrameInfo::new_unchecked(ret_dst, flags, 0),
            None,
            false,
        );
    }
    vm.rt.th.base = base;
    base
}

/// Marks an object that is not running finished and drops its references; the image stays
/// when a frame object exists, which shows the last locals (as CPython's frame keeps them).
/// Otherwise the initialised top drops to 0: the collector stops seeing the image, and
/// nothing is written.
///
/// A finished object needs no finalization (no `close()`, no "never awaited" warning, no
/// async-generator finalizer hook): its registration is withdrawn, so the collection that
/// finds it dead frees it at once.
#[inline]
fn retire(rt: &mut Rt, object: AnyGen) {
    if object.frame().is_none() {
        object.image_top.set(0);
    }
    object.exc().clear();
    object.set_state(GenState::Finished);
    withdraw_finalizer(rt, object);
}

/// Withdraws a finished `object` from finalization when it is registered.
///
/// It needs no `close()`, warning or finalizer hook any more. JIT traces that finish an inlined body call
/// this after storing its `Finished` state.
#[inline]
pub fn withdraw_finalizer(rt: &mut Rt, object: AnyGen) {
    if object.flags() & FINALIZER_REGISTERED != 0 {
        object.set_flags(object.flags() & !FINALIZER_REGISTERED);
        rt.unregister_finalizer(object.value());
    }
}

/// How a `GEN` frame is being left.
#[derive(Clone, Copy)]
enum Completion {
    Yielded { flag: u32, elided_await: bool },
    Returned,
}

impl Completion {
    /// This completion with the value delivered.
    const fn end(self, value: Value) -> StepEnd {
        match self {
            Self::Yielded { .. } => StepEnd::Yielded(value),
            Self::Returned => StepEnd::Returned(value),
        }
    }
}

/// The `GEN` frame flags whose yields the fast `YIELD` delivers: plain `SEND`, `for`-loop,
/// call, asend and async-for resumes and a native resumer that is no job (with or without a
/// frame object). The rest take the generic variant.
const FAST_YIELD_RESUMERS: u16 = frame::INFO_NATIVE_RESUMER
    | INFO_ITER_RESUMER
    | INFO_ITER_WIDE
    | INFO_CALL_RESUMER
    | INFO_ASEND_RESUMER
    | INFO_AITER_RESUMER
    | frame::INFO_FRAME_OBJECT;

/// Pops `object`'s `GEN` frame (uncounting it) and hands `value` to its resumer (see the
/// module docs). A yield, including one driven by an asend, needs no Python calls. `info` is
/// the frame's header word, passed in so the caller's flag tests carry over.
///
/// # Safety
/// `st` is a running handler's state in a `GEN` frame whose `INFO` word is `info`.
#[inline(always)]
unsafe fn deliver(
    st: &mut St,
    object: AnyGen,
    value: Value,
    completion: Completion,
    info: FrameInfo,
) -> Ctl {
    // SAFETY: the header words of a GEN frame were written by `push_frame`; `st.th` is the
    // running thread.
    unsafe {
        frame::pop_depth(&mut *st.th);
        if info.flags() & frame::INFO_NATIVE_RESUMER != 0 {
            if info.flags() & INFO_JOB_RESUMER != 0 {
                let yield_flag = match completion {
                    Completion::Yielded { flag, elided_await } => Some((flag, elided_await)),
                    Completion::Returned => None,
                };
                return leave_job(st, object, completion.end(value), yield_flag);
            }
            return Ctl::Exit(value.to_bits());
        }
        if info.flags() & INFO_JS_NEXT != 0 {
            return deliver_js_next(st, info, value, matches!(completion, Completion::Returned));
        }
        // One test for the asyncio task step, join and JS async request resumers, out of line.
        if info.flags() & (INFO_TASK_RESUMER | INFO_JOIN_RESUMER | INFO_JS_ASYNC_RESUMER) != 0 {
            return deliver_special(st, object, value, completion, info);
        }
        if matches!(completion, Completion::Returned) && info.flags() & INFO_CALL_RESUMER != 0 {
            return deliver_call_return(st, value, info);
        }
        let resume = FrameRet::from_value(frame::header(st.base, RET_SLOT)).pc();
        let caller = CallerBase::from_value(frame::header(st.base, CALLER_BASE_SLOT)).base();
        st.base = caller;
        st.kbase = frame_function(caller.offset(FUNC_SLOT).read()).kbase();
        // `SEND`: a yield falls through, a return jumps; `ITER_NEXT_GEN`: a yield jumps to the
        // loop body, a return (exhaustion) falls through without a value.
        let iterating = info.flags() & INFO_ITER_RESUMER != 0;
        let yielded = matches!(completion, Completion::Yielded { .. });
        let jumps = if info.flags() & INFO_AITER_RESUMER != 0 {
            match completion {
                Completion::Yielded { flag: YIELD_DELEGATED, .. } => false,
                Completion::Yielded { .. } => {
                    object.set_flags(object.flags() & !ASYNC_RUNNING);
                    true
                }
                Completion::Returned => {
                    (*st.th).pc = resume.sub(2);
                    (*st.th).base = caller;
                    crate::coro::direct_asend_returned(VmThread::from_thread(st.th), object);
                    return Ctl::Raise;
                }
            }
        } else if info.flags() & INFO_ASEND_RESUMER != 0 {
            match completion {
                // An inner await suspends the consumer too; keep the asend active.
                Completion::Yielded { flag: YIELD_DELEGATED, .. } => false,
                Completion::Yielded { .. } => {
                    let (_, slot) = asend_resumer(resume, info);
                    crate::coro::asend_yielded(caller.add(slot).read(), object);
                    true
                }
                Completion::Returned => {
                    // Exhaustion raises StopAsyncIteration at SEND, not at RETURN.
                    let (start, slot) = asend_resumer(resume, info);
                    (*st.th).pc = start;
                    (*st.th).base = caller;
                    let asend = caller.add(slot).read();
                    let _ =
                        crate::coro::asend_returned(VmThread::from_thread(st.th), asend, object);
                    return Ctl::Raise;
                }
            }
        } else {
            iterating == yielded
        };
        if !iterating || yielded {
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

/// Restore the caller and publish its call site before allocating the result.
#[inline(never)]
unsafe fn deliver_js_next(st: &mut St, info: FrameInfo, value: Value, done: bool) -> Ctl {
    unsafe {
        let resume = FrameRet::from_value(frame::header(st.base, RET_SLOT)).pc();
        let caller = CallerBase::from_value(frame::header(st.base, CALLER_BASE_SLOT)).base();
        st.base = caller;
        st.kbase = frame_function(caller.offset(FUNC_SLOT).read()).kbase();
        (*st.th).pc = resume.sub(if info.flags() & INFO_ITER_WIDE != 0 { 3 } else { 2 });
        (*st.th).base = caller;
        match crate::js_runtime::iterator_result(&mut VmThread::from_thread(st.th).rt, value, done) {
            Ok(result) => { caller.add(info.ret_dst()).write(result); st.pc = resume; Ctl::Next }
            Err(_) => Ctl::Raise,
        }
    }
}

/// [`deliver`] for an asyncio task step ([`INFO_TASK_RESUMER`]), a join
/// ([`INFO_JOIN_RESUMER`]) or a JS async request ([`INFO_JS_ASYNC_RESUMER`]); the frame's
/// depth is already uncounted.
///
/// # Safety
/// As [`deliver`], whose header reads gave `info`.
#[cold]
#[inline(never)]
unsafe fn deliver_special(
    st: &mut St,
    object: AnyGen,
    value: Value,
    completion: Completion,
    info: FrameInfo,
) -> Ctl {
    if info.flags() & INFO_TASK_RESUMER != 0 {
        // SAFETY: caller contract.
        return unsafe { deliver_task(st, value, completion, info) };
    }
    if info.flags() & INFO_JS_ASYNC_RESUMER != 0 {
        // SAFETY: caller contract.
        return unsafe { end_js_call(st, object, info, completion.end(value)) };
    }
    // SAFETY: caller contract.
    unsafe { deliver_join(st, info, completion) }
}

/// Finishes the join at its original call site, after the generator has been popped.
///
/// # Safety
/// `st.base` still points to the join-fed frame, its depth already uncounted. A yielded
/// completion here means the sink raised, so a pending exception is already present.
#[cold]
#[inline(never)]
unsafe fn deliver_join(st: &mut St, info: FrameInfo, completion: Completion) -> Ctl {
    // SAFETY: caller contract; the saved return PC follows a verified CALL_METHOD.
    unsafe {
        let parts = st.base.offset(JOIN_PARTS_SLOT).read();
        let resume = FrameRet::from_value(frame::header(st.base, RET_SLOT)).pc();
        let caller = CallerBase::from_value(frame::header(st.base, CALLER_BASE_SLOT)).base();
        let core = resume.sub(2).read();
        let (start, b) = if info.flags() & INFO_ITER_WIDE != 0 {
            let start = resume.sub(3);
            (start, Wide::new(start.read(), core).b())
        } else {
            (resume.sub(2), core.b())
        };
        st.base = caller;
        st.kbase = frame_function(caller.offset(FUNC_SLOT).read()).kbase();
        (*st.th).base = caller;
        (*st.th).pc = start;
        if matches!(completion, Completion::Yielded { .. }) {
            return Ctl::Raise;
        }
        let separator = Gc::<Str>::exact(caller.add(b).read()).expect("join's exact str");
        let list = Gc::<List>::exact(parts).expect("join's private list");
        // Neither the separator nor the parts list can run Python during the final join.
        // The popped frame's saved slots no longer report the list, and only its items'
        // storage stays in native locals while the result is allocated: root it, and the
        // separator (rule G1).
        let rt = &mut VmThread::from_thread(st.th).rt;
        let joined = rooted(rt, 2, |rt, slots| {
            slots.set(0, parts);
            slots.set(1, separator.value(rt));
            string::join_parts(rt, separator, list::items_slice(&list))
        });
        match joined {
            Ok(result) => {
                caller.add(info.ret_dst()).write(result);
                st.pc = resume;
                Ctl::Next
            }
            Err(_) => Ctl::Raise,
        }
    }
}

/// [`deliver`] of a return to an [`INFO_CALL_RESUMER`] frame's `next(g)`: the call raises
/// `StopIteration` (with `value` as its argument unless it is `None`), published at the call.
/// The frame's depth is already uncounted. Only reached from the generic `RETURN` path.
///
/// # Safety
/// `st` is a running handler's state in such a `GEN` frame, whose `FrameInfo` is `info`.
#[cold]
#[inline(never)]
unsafe fn deliver_call_return(st: &mut St, value: Value, info: FrameInfo) -> Ctl {
    // SAFETY: caller contract: the header is intact; the caller is a live frame whose call
    // (core word, X word, after a `WIDE` prefix when the flag says so) ends just before the
    // return PC.
    unsafe {
        let resume = FrameRet::from_value(frame::header(st.base, RET_SLOT)).pc();
        let caller = CallerBase::from_value(frame::header(st.base, CALLER_BASE_SLOT)).base();
        let start = resume.sub(if info.flags() & INFO_ITER_WIDE != 0 {
            3
        } else {
            2
        });
        st.base = caller;
        st.kbase = frame_function(caller.offset(FUNC_SLOT).read()).kbase();
        (*st.th).pc = start;
        (*st.th).base = caller;
        let vm = VmThread::from_thread(st.th);
        let argument = if value.is_none() {
            ErrArg::Empty
        } else {
            ErrArg::Value(value)
        };
        let _ = vm.rt.raise(Exc::StopIteration, argument);
    }
    Ctl::Raise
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

/// Reentering a synchronous JS generator throws `TypeError`, not Python's `ValueError`.
fn already_executing(vm: &mut VmThread, object: AnyGen) -> Raised {
    if object.kind() == GenKind::Generator && object.flags() & JS_BODY != 0 {
        return crate::js_runtime::type_error(&mut vm.rt, "Generator is executing");
    }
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
    send_with_flags(vm, object, value, frame::INFO_NATIVE_RESUMER)
}

/// Like [`send`], for a DIRECT async-generator request reached as a host job's tail.
pub(crate) fn send_from_direct_job(vm: &mut VmThread, object: AnyGen, value: Value) -> PyResult<Sent> {
    send_with_flags(vm, object, value, frame::INFO_NATIVE_RESUMER | INFO_JS_DIRECT_JOB)
}

fn send_with_flags(vm: &mut VmThread, object: AnyGen, value: Value, flags: u16) -> PyResult<Sent> {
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
            let word = resume_native_as(vm, object, Resume::Send(value), flags);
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
/// (`coro::normalize_throw`), and then the state is checked: running → reentrancy error,
/// finished coroutine → `RuntimeError: cannot reuse already awaited coroutine`,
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
    // `a - 1` is a slot of the image (verified register).
    let delegate = object.image_slot(a - 1);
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
    let delegated = delegate_throw(vm, object, delegate, args, on_exit);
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

/// Throws the raw arguments into the delegate of `object`: an exact generator or coroutine
/// directly, anything else through its `throw` method. `Ok(None)` when it has none. While the
/// delegate runs, `object`'s frame is linked as the innermost one ([`with_linked_frame`]).
fn delegate_throw(
    vm: &mut VmThread,
    object: AnyGen,
    delegate: Value,
    args: &[Value],
    on_exit: OnGeneratorExit,
) -> PyResult<Option<Sent>> {
    if let Some(inner) = AnyGen::downcast(delegate)
        && inner.kind() != GenKind::AsyncGenerator
    {
        return with_linked_frame(vm, object, |vm| throw_raw(vm, inner, args, on_exit)).map(Some);
    }
    let name = vm.rt.name(Name::Throw);
    let Some(method) = attribute::getattr_opt(&mut vm.rt, delegate, name)? else {
        return Ok(None);
    };
    with_linked_frame(vm, object, |vm| {
        call::call(&mut vm.rt, method, args, Value::NONE)
    })
    .map(|value| Some(Sent::Yielded(value)))
}

/// Runs `body` with the suspended frame of `object` linked as the innermost frame.
///
/// CPython's `_gen_throw` links a delegating frame into the thread's frame chain while it
/// throws into the delegate, so the delegate's frames have it as their caller (`f_back`,
/// `sys._getframe`) and `gi_frame.f_back` of `object` is the thrower's frame. Here the
/// image's live prefix is copied above the innermost frame under a `GEN` header (resumed from
/// Rust, at its `YIELD`), published for the duration of `body`, then dropped: no instruction
/// of `object` runs and its image stays the authoritative copy of its slots. As in CPython the
/// linked frame does not count against the recursion limit.
fn with_linked_frame<R>(
    vm: &mut VmThread,
    object: AnyGen,
    body: impl FnOnce(&mut VmThread) -> PyResult<R>,
) -> PyResult<R> {
    let nslots = object.nslots();
    let th = &mut vm.rt.th;
    let caller = th.base;
    let saved_pc = th.pc;
    // SAFETY: the published base is the innermost frame; the linked frame starts above its top.
    let base = unsafe { frame::frame_top(caller).add(FRAME_HEADER_SLOTS) };
    let room = th.stack_end.addr().saturating_sub(base.addr()) / size_of::<Value>();
    let code = object.func().code();
    if nslots + FRAME_HEADER_SLOTS > room {
        return Err(frame_overflow(&mut vm.rt, &code));
    }
    // SAFETY: the frame and its header fit the stack (checked above); the image and the stack
    // never overlap, and the image's first `image_top` slots are initialised.
    unsafe {
        copy_values(object.slots(), base, object.image_top());
        base.offset(CALLER_BASE_SLOT)
            .write(CallerBase::new(caller).to_value());
        base.offset(RET_SLOT)
            .write(FrameRet::new(saved_pc, FrameKind::Gen).to_value());
        base.offset(FUNC_SLOT).write(object.func.get());
        base.offset(INFO_SLOT)
            .write(FrameInfo::new(0, frame::INFO_NATIVE_RESUMER, 0).to_value());
        th.base = base;
        th.pc = code.at(object.yield_pc());
        frame::note_top(th, base.add(nslots));
    }
    let result = body(vm);
    let th = &mut vm.rt.th;
    th.base = caller;
    th.pc = saved_pc;
    result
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
    if a >= object.image_capacity() && a < object.nslots() {
        rooted(&mut vm.rt, 1, |rt, slots| {
            slots.set(0, result);
            object.spill_image(rt)?;
            object.set_slot(rt, a, slots[0]);
            Ok(())
        })?;
    } else {
        object.set_slot(&vm.rt, a, result);
    }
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

/// Completes an async close without allocating/injecting `GeneratorExit` when
/// nothing can handle or observe it. Otherwise the awaitable must throw normally.
pub(crate) fn close_async_without_cleanup(
    vm: &mut VmThread,
    object: AnyGen,
) -> Option<PyResult<Sent>> {
    if object.state() != GenState::Suspended
        || !vm.baseline_allowed
        || !object.frame().is_none()
        || object.delegating_yield().is_some()
        || object.func().code().handler_at(object.yield_pc()).is_some()
    {
        return None;
    }
    // Enter the normal native resumer up to its stack and recursion checks.
    let word = resume_native(vm, object, Resume::CloseAsyncWithoutCleanup);
    Some(outcome(vm, object, word))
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
            retire(&mut vm.rt, object);
            return Ok(Value::NONE);
        }
        GenState::Finished => return Ok(Value::NONE),
        GenState::Running => return Err(already_executing(vm, object)),
        GenState::Suspended => {}
    }
    let mut exception = None;
    if let Some(a) = object.delegating_yield() {
        // `a - 1` is a slot of the image (verified register).
        let delegate = object.image_slot(a - 1);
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

/// `close()` called as a method of a generator or coroutine: [`close`], then the prompt
/// finalization CPython's reference counting gives what the closed frame held alone.
///
/// A suspended generator or coroutine left in the closed object's image (the iterator of a
/// `for` loop the frame was in, a local), other than the delegate [`close`] closes itself,
/// dies with the frame in CPython and runs its `finally` blocks at once (`os.fwalk` closing
/// its directory descriptors when the generator wrapping it is closed). When the image held
/// one that needs finalization, a collection runs after the close and the queued finalizers
/// run before this returns; one still referenced elsewhere is left alone. `from_frame`
/// certifies a direct call from a bytecode call window: the collection then scans the native
/// stack from the driver floor up, so obsolete stack words do not keep the orphan alive.
pub fn close_method(vm: &mut VmThread, object: AnyGen, from_frame: bool) -> PyResult<Value> {
    let orphans = object.state() == GenState::Suspended && holds_finalizable(object);
    let result = close(vm, object)?;
    if !orphans || object.state() != GenState::Finished {
        return Ok(result);
    }
    cold_path();
    rooted(vm, 1, |vm, slots| {
        slots.set(0, result);
        // SAFETY: the receiver is rooted by its call window when `from_frame` is true (the
        // dispatch's certificate) and the result by the slot; nothing else is held.
        unsafe { finalize_orphans(vm, from_frame) }?;
        Ok(slots[0])
    })
}

/// Whether the image of the suspended `object` holds another suspended generator or
/// coroutine registered for finalization, besides the delegate of a `yield from`.
fn holds_finalizable(object: AnyGen) -> bool {
    let delegate = object.delegating_yield().map(|a| a - 1);
    let top = object.image_top();
    (1..top).filter(|&index| Some(index) != delegate).any(|index| {
        AnyGen::downcast(object.image_slot(index)).is_some_and(|held| {
            held.state() == GenState::Suspended && held.flags() & FINALIZER_REGISTERED != 0
        })
    })
}

/// Collects (from the driver floor up when `from_frame` certifies it) and runs the
/// finalizers the collection queued ([`close_method`]).
///
/// # Safety
/// When `from_frame` is true, no native frame below the driver floor holds the only
/// reference to a heap object still needed.
#[cold]
unsafe fn finalize_orphans(vm: &mut VmThread, from_frame: bool) -> PyResult<()> {
    let floor = if from_frame {
        vm.untraced_driver_native_sp()
    } else {
        ptr::null()
    };
    if floor.is_null() {
        vm.rt.collect();
    } else {
        // SAFETY: caller contract.
        unsafe { vm.rt.heap_mut().collect_at_native_floor(floor) };
    }
    vm.service_collector_queues()
}

/// Finalizes a generator.
///
/// CPython's `_PyGen_Finalize`, for the collector's finalizer queue
/// and interpreter shutdown: a suspended object is closed (an async generator with a
/// finalizer hook is handed to it instead); a coroutine that never ran issues
/// `RuntimeWarning: coroutine '<qualname>' was never awaited` through [`VmThread::warn`]
/// (a warning turned into an error is reported as `Exception ignored while finalizing
/// coroutine <repr>`). Errors are reported as unraisable; a pending exception is preserved.
///
/// `JavaScript` generators, async functions and async generators have no finalization: an
/// unreachable suspended one is dropped without running its `finally` blocks, as in JS.
pub fn finalize(vm: &mut VmThread, object: AnyGen) {
    let state = object.state();
    if state == GenState::Finished || object.func().code().has_flags(CodeFlags::JS) {
        return;
    }
    let annotated = vm.last_annotated();
    let saved = vm.rt.take_exception();
    rooted(vm, 3, |vm, slots| {
        slots.set(0, object.value());
        slots.set(1, saved);
        slots.set(2, annotated);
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
    });
    if !saved.is_none() {
        let _ = vm.rt.raise_value(saved);
    }
    vm.set_last_annotated(annotated);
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

// ── asyncio task steps in the caller's driver (ADR 0121) ────────────────────────────────

/// `FrameInfo` flag of a coroutine's `GEN` frame resumed for an asyncio task step.
///
/// The step is the `CALL_EX` of `Context.run(step)` ([`task_step_probe`], ADR 0121): its yield, return or
/// escaping exception ends the step through [`TaskStepHooks::finish`], after which the
/// `CALL_EX` gives `None` (or raises what the step's bookkeeping raised). With
/// [`INFO_ITER_WIDE`] the `CALL_EX` has a `WIDE` prefix.
pub const INFO_TASK_RESUMER: u16 = 128;

/// A task step [`TaskStepHooks::probe`] recognised.
#[derive(Clone, Copy, Debug)]
pub struct TaskStep {
    /// The task's coroutine, `Created` or `Suspended`.
    pub object: AnyGen,
    /// The task.
    pub task: Value,
    /// The context `Context.run` enters.
    pub context: Value,
    /// The finished future a wake-up step consumes; `None` for a plain step.
    pub waking: Value,
}

/// How the coroutine frame of a task step ended.
#[derive(Clone, Copy, Debug)]
pub enum StepEnd {
    /// It suspended with this value.
    Yielded(Value),
    /// It returned this value.
    Returned(Value),
    /// An exception left it; the exception is pending.
    Raised,
}

/// The native asyncio's task-step protocol (`_asyncio` installs it with
/// [`VmThread::set_task_step_hooks`]).
#[derive(Clone, Copy, Debug)]
pub struct TaskStepHooks {
    /// `Some` when calling `callee` with the `CALL_EX` packs `positional` and `keywords` is
    /// `Context.run` of a native task's step (or wake-up with a result) that resumes the
    /// task's coroutine with `None`, its context not entered and no task running. Has no
    /// effect and allocates nothing.
    pub probe: fn(&mut VmThread, Value, Value, Value) -> Option<TaskStep>,
    /// Enters the step: the context entered, the wake-up's future released, the task made
    /// current, its waiter cleared; returns the context current before (any value, `UNBOUND`
    /// included), which the step keeps for `finish`. An error leaves nothing entered.
    pub enter: fn(&mut VmThread, &TaskStep) -> PyResult<Value>,
    /// Ends the running task's step whose coroutine frame ended as `end`: the task's
    /// bookkeeping (`task_step_impl` after the send), `leave_task`, the context's exit back to
    /// the given previous context. `Err` when that raised, as the native step would have.
    pub finish: fn(&mut VmThread, Value, StepEnd) -> PyResult<()>,
    /// Undoes `enter` for a step whose coroutine is left suspended instead (a JIT exit inside
    /// its body, which then runs the `CALL_EX` again): `leave_task`, the context's exit back to
    /// the given previous context. No bookkeeping; never raises.
    pub abandon: fn(&mut VmThread, Value),
}

/// The task step a `CALL_EX` whose call window starts at `window` makes, when the asyncio
/// hooks recognise one and the coroutine's frame fits above the running frame within the
/// recursion limit; `None` otherwise (the call takes the native path).
///
/// # Safety
/// `st` is a running handler's state; `window` is the `CALL_EX`'s verified window.
pub(crate) unsafe fn task_step_probe(st: &St, window: usize) -> Option<TaskStep> {
    // SAFETY: `st.th` is the running thread; the borrow ends with this function.
    let vm = unsafe { VmThread::from_thread(st.th) };
    let hooks = vm.task_step_hooks()?;
    // SAFETY: the callee and both packs are slots of the verified window.
    let (callee, positional, keywords) =
        unsafe { (st.r(window - 2), st.r(window), st.r(window + 1)) };
    let step = (hooks.probe)(vm, callee, positional, keywords)?;
    // SAFETY: the running frame's code is at `kbase[-6]`; the stack end bounds the push.
    let fits = unsafe {
        let base = st
            .base
            .add(running_code(st).framesize() + FRAME_HEADER_SLOTS);
        base.wrapping_add(step.object.nslots() + FRAME_HEADER_SLOTS) <= (*st.th).stack_end
            && (*st.th).depth < (*st.th).recursion_limit()
    };
    fits.then_some(step)
}

/// The slow path entering a probed task step ([`TaskStepHooks::enter`]).
///
/// # Safety
/// `th` is the running thread with `pc` and `base` published; `step` comes from
/// [`task_step_probe`] for the instruction being run, its values rooted by the call window.
pub(crate) unsafe extern "C" fn task_step_enter(
    th: *mut abi::Thread,
    step: *const TaskStep,
) -> u64 {
    // SAFETY: caller contract.
    let (vm, step) = unsafe { (VmThread::from_thread(th), &*step) };
    let Some(hooks) = vm.task_step_hooks() else {
        return Value::ERR.to_bits();
    };
    to_abi((hooks.enter)(vm, step))
}

/// The register of a task step's `CALL_EX` that keeps the context current before the step.
///
/// The call has window `window` and result register `ret_dst`; the register is one of the call's spare header words
/// (`window - 3`, else `window - 4` when that is the result), which the collector reports
/// for a frame suspended in the call.
pub const fn task_saved_slot(window: usize, ret_dst: usize) -> usize {
    if ret_dst == window - 3 {
        window - 4
    } else {
        window - 3
    }
}

/// Pushes the entered step's coroutine `object` as the `GEN` frame of the running frame's
/// `CALL_EX` (flags [`INFO_TASK_RESUMER`]) and continues there, resuming it with `None`.
///
/// # Safety
/// `st` is a running handler's state at a `CALL_EX` that has fetched its X word;
/// [`task_step_probe`] found the frame to fit and [`task_step_enter`] succeeded since.
pub(crate) unsafe fn resume_for_task<O: Operands>(
    st: &mut St,
    _: O,
    object: AnyGen,
    ret_dst: usize,
) -> Ctl {
    // SAFETY: the probe checked the room and the depth; nothing ran Python since.
    let (caller, base) = unsafe {
        let counted = frame::push_depth(&mut *st.th);
        debug_assert!(counted, "the task step's probe checked the recursion depth");
        let caller = st.base;
        (
            caller,
            caller.add(running_code(st).framesize() + FRAME_HEADER_SLOTS),
        )
    };
    // SAFETY: as above; nothing else borrows the thread's state during the push.
    let vm = unsafe { VmThread::from_thread(st.th) };
    // SAFETY: a generator's function is an exact function (`alloc`), kept alive by it.
    let function = unsafe { frame_function(object.func.get()) };
    let flags = INFO_TASK_RESUMER | if O::WIDE { INFO_ITER_WIDE } else { 0 };
    // SAFETY: the frame fits; the probe checked the state; `st.pc` is the word after the
    // `CALL_EX` in the execution copy (4-aligned, below 2**47).
    unsafe {
        let info = FrameInfo::new_unchecked(ret_dst as u16, flags, 0);
        push_frame(
            vm,
            object,
            base,
            caller,
            FrameRet::new_unchecked(st.pc, FrameKind::Gen),
            info,
            Some(Value::NONE),
            false,
        );
    }
    st.base = base;
    st.kbase = function.kbase();
    // SAFETY: `pc` is a word offset inside the execution copy (the start or a resume point).
    st.pc = unsafe { function.entry().add(object.pc() as usize) };
    Ctl::Next
}

/// The first word of the `CALL_EX` that resumed an [`INFO_TASK_RESUMER`] frame returning to
/// `resume`.
///
/// # Safety
/// `resume` is the return PC of such a frame with `info` its `FrameInfo`.
const unsafe fn task_resumer_call(resume: *const Ins, info: FrameInfo) -> (*const Ins, usize) {
    // SAFETY: caller contract: the `CALL_EX` (core word, X word, after a `WIDE` prefix when
    // the flag says so) ends just before `resume`.
    unsafe {
        if info.flags() & INFO_ITER_WIDE != 0 {
            let start = resume.sub(3);
            (start, Wide::new(*start, *start.add(1)).b())
        } else {
            let start = resume.sub(2);
            (start, (*start).b())
        }
    }
}

/// Ends a task step whose coroutine frame (already popped and uncounted: `caller` is the
/// frame of its `CALL_EX`, `resume` the word after it) ended as `end`: the caller is published
/// at the call, [`TaskStepHooks::finish`] runs, and the call gives `None` and continues after
/// itself, or raises there.
///
/// # Safety
/// `st` is a running handler's state; `caller` is a live frame whose `CALL_EX` resumed the
/// frame (`info` its `FrameInfo`).
unsafe fn end_task_step(
    st: &mut St,
    caller: *mut Value,
    resume: *const Ins,
    info: FrameInfo,
    end: StepEnd,
) -> Ctl {
    // SAFETY: caller contract: the caller is live and its `CALL_EX` window holds the saved
    // context in the register `task_saved_slot` names.
    let previous = unsafe {
        let (start, window) = task_resumer_call(resume, info);
        st.base = caller;
        st.kbase = frame_function(caller.offset(FUNC_SLOT).read()).kbase();
        (*st.th).pc = start;
        (*st.th).base = caller;
        caller.add(task_saved_slot(window, info.ret_dst())).read()
    };
    // SAFETY: `st.th` is the running thread, published at the call.
    let vm = unsafe { VmThread::from_thread(st.th) };
    // The caller is now the innermost frame at its `CALL_EX`, whose header words (the saved
    // context's register among them) a collection clears: the context stays rooted here
    // while the hook may allocate (rule G1).
    let finished = rooted(vm, 2, |vm, slots| {
        slots.set(0, previous);
        if let StepEnd::Yielded(value) | StepEnd::Returned(value) = end {
            slots.set(1, value);
        }
        match vm.task_step_hooks() {
            Some(hooks) => (hooks.finish)(vm, previous, end),
            None => Err(vm
                .rt
                .raise(Exc::SystemError, "x2: task step without asyncio hooks")),
        }
    });
    if finished.is_err() {
        return Ctl::Raise;
    }
    // SAFETY: `ret_dst` is the call's destination in the live caller.
    unsafe { caller.add(info.ret_dst()).write(Value::NONE) };
    st.pc = resume;
    Ctl::Next
}

/// [`deliver`] for an [`INFO_TASK_RESUMER`] frame (depth already uncounted).
///
/// # Safety
/// `st` is a running handler's state in such a frame, whose `FrameInfo` is `info`.
#[cold]
#[inline(never)]
unsafe fn deliver_task(st: &mut St, value: Value, completion: Completion, info: FrameInfo) -> Ctl {
    // SAFETY: caller contract: the header is intact and the caller is live.
    let (resume, caller) = unsafe {
        (
            FrameRet::from_value(frame::header(st.base, RET_SLOT)).pc(),
            CallerBase::from_value(frame::header(st.base, CALLER_BASE_SLOT)).base(),
        )
    };
    let end = match completion {
        Completion::Yielded { .. } => StepEnd::Yielded(value),
        Completion::Returned => StepEnd::Returned(value),
    };
    // SAFETY: caller contract.
    unsafe { end_task_step(st, caller, resume, info, end) }
}

/// Ends the task step of an [`INFO_TASK_RESUMER`] frame at `st.base` that the pending
/// exception is leaving (the unwinder calls this after finishing the object): `Some` with the
/// control flow when the step took the exception (the task failed or was cancelled) or its
/// bookkeeping raised another one (`Ctl::Raise`, published at the call), `None` for any
/// other `GEN` frame. The frame's depth is already uncounted.
///
/// # Safety
/// `st.base` is a `GEN` frame, its header intact, whose `FrameInfo` is `info`.
pub(crate) unsafe fn task_unwound(st: &mut St, info: FrameInfo) -> Option<Ctl> {
    if info.flags() & INFO_TASK_RESUMER == 0 {
        return None;
    }
    // SAFETY: caller contract: the header is intact and the caller is live.
    let (resume, caller) = unsafe {
        (
            FrameRet::from_value(frame::header(st.base, RET_SLOT)).pc(),
            CallerBase::from_value(frame::header(st.base, CALLER_BASE_SLOT)).base(),
        )
    };
    // SAFETY: caller contract.
    Some(unsafe { end_task_step(st, caller, resume, info, StepEnd::Raised) })
}

// ── JS async generators and promise jobs in the running driver (ADR 0196) ───────────────

/// `FrameInfo` flag of a JS async generator's raw `GEN` frame resumed in the caller's driver
/// for a JS `next(v)` request: `wrapper.next(v)` (`CALL_METHOD_NATIVE`),
/// `resume_for_js_call`.
///
/// Its yield, return or escaping exception completes the request
/// (`js_runtime::asyncfn::finish_next_in_driver`), after which the call gives the request's
/// promise. The call's window keeps the wrapper in the spare header word [`task_saved_slot`]
/// names; with [`INFO_ITER_WIDE`] the call has a `WIDE` prefix.
pub const INFO_JS_ASYNC_RESUMER: u16 = 1 << 9;

/// `FrameInfo` flag, with [`frame::INFO_NATIVE_RESUMER`], of the bottom `GEN` frame of the
/// persistent job driver (`run_job_driver`).
///
/// Its yield, return or escaping exception finishes the microtask that resumed it
/// (`js_runtime::asyncfn::job_left`), and the frame of the next microtask that only resumes a
/// frame takes its place in the same activation (`leave_job`).
pub const INFO_JOB_RESUMER: u16 = 1 << 10;

/// A native resumption of a DIRECT request during a scheduler-owned tail call, not a
/// synchronous `.next()` or `for await` from JS that could enqueue work before returning.
const INFO_JS_DIRECT_JOB: u16 = 1 << 11;

/// Whether the current frame belongs to the scheduler, not an ordinary JS call
/// or a user callback running inside a checkpoint.
///
/// # Safety
/// `base` is the live frame of a running handler, with an initialized header.
#[inline]
pub(crate) unsafe fn is_scheduler_owned_async_frame(base: *mut Value) -> bool {
    // SAFETY: the caller supplies the live frame. Test the current frame only.
    let ret = unsafe { FrameRet::from_value(frame::header(base, RET_SLOT)) };
    if ret.kind() != FrameKind::Gen {
        return false;
    }
    let info = unsafe { FrameInfo::from_value(frame::header(base, INFO_SLOT)) };
    info.flags() & (INFO_JOB_RESUMER | INFO_JS_DIRECT_JOB) != 0
}

/// The words a job driver's frame keeps below its header: the driver (a promise or an async
/// generator wrapper) whose microtask resumed it.
pub const JOB_SAVED_SLOTS: usize = 1;

/// Where a job driver's frame keeps its driver: the word below its header.
const JOB_DRIVER_SLOT: usize = FRAME_HEADER_SLOTS + 1;

/// Pushes a JS coroutine (eager function entry) or async generator (a `next`
/// request) as the `GEN` frame of the running call (X fetched, window `window`, result to
/// `o.a()`) with [`INFO_JS_ASYNC_RESUMER`], resuming it with `sent`, keeps `wrapper` in the
/// window's spare header word ([`task_saved_slot`]) and continues there. False, with nothing
/// done, when the frame does not fit above the running frame or the recursion limit is
/// reached.
///
/// # Safety
/// `st` is a running handler's state at such a call; `object` is `Created` (with `sent`
/// `None`) or `Suspended`; `window` is at least [`FRAME_HEADER_SLOTS`].
pub(crate) unsafe fn resume_for_js_call<O: Operands>(
    st: &mut St,
    o: O,
    object: AnyGen,
    sent: Value,
    wrapper: Value,
    window: usize,
) -> bool {
    let nslots = object.nslots();
    // SAFETY: the running frame's code is at `kbase[-6]`; its top is inside the stack.
    let (caller, base, fits) = unsafe {
        let caller = st.base;
        let base = caller.add(running_code(st).framesize() + FRAME_HEADER_SLOTS);
        (
            caller,
            base,
            base.wrapping_add(nslots + FRAME_HEADER_SLOTS) <= (*st.th).stack_end,
        )
    };
    // SAFETY: `st.th` is the running thread.
    if !fits || !frame::push_depth(unsafe { &mut *st.th }) {
        return false;
    }
    // SAFETY: as above; nothing else borrows the thread's state during the push.
    let vm = unsafe { VmThread::from_thread(st.th) };
    // SAFETY: a generator's function is an exact function (`alloc`), kept alive by it.
    let function = unsafe { frame_function(object.func.get()) };
    let flags = INFO_JS_ASYNC_RESUMER | if O::WIDE { INFO_ITER_WIDE } else { 0 };
    // SAFETY: the frame fits; the caller checked the state; the saved register is one of the
    // window's spare header words, not the result; `st.pc` is an instruction word of the
    // execution copy (4-aligned, below 2**47).
    unsafe {
        st.w(task_saved_slot(window, o.a()), wrapper);
        let info = FrameInfo::new_unchecked(o.a() as u16, flags, 0);
        push_frame(
            vm,
            object,
            base,
            caller,
            FrameRet::new_unchecked(st.pc, FrameKind::Gen),
            info,
            Some(sent),
            false,
        );
    }
    st.base = base;
    st.kbase = function.kbase();
    // SAFETY: `pc` is a word offset inside the execution copy (the start or a resume point).
    st.pc = unsafe { function.entry().add(object.pc() as usize) };
    true
}

/// Ends the JS `next` request of an [`INFO_JS_ASYNC_RESUMER`] frame at `st.base` (popped and
/// uncounted) whose raw generator `object` left as `end`: the caller is published at its
/// call, the request completes (`js_runtime::asyncfn::finish_next_in_driver`), and the call
/// gives the request's promise and continues after itself, or raises there.
///
/// # Safety
/// `st` is a running handler's (or the unwinder's) state in such a frame, its header intact,
/// whose `FrameInfo` is `info`.
unsafe fn end_js_call(st: &mut St, object: AnyGen, info: FrameInfo, end: StepEnd) -> Ctl {
    // SAFETY: caller contract: the header is intact; the caller is live, and its call (core
    // word and X word, like a task step's `CALL_EX`) kept the wrapper in the saved register,
    // which the collector reports while the call is suspended.
    let (caller, resume, wrapper) = unsafe {
        let resume = FrameRet::from_value(frame::header(st.base, RET_SLOT)).pc();
        let caller = CallerBase::from_value(frame::header(st.base, CALLER_BASE_SLOT)).base();
        let (start, window) = task_resumer_call(resume, info);
        let wrapper = caller.add(task_saved_slot(window, info.ret_dst())).read();
        st.base = caller;
        st.kbase = frame_function(caller.offset(FUNC_SLOT).read()).kbase();
        (*st.th).pc = start;
        (*st.th).base = caller;
        (caller, resume, wrapper)
    };
    // SAFETY: `st.th` is the running thread, published at the call.
    let vm = unsafe { VmThread::from_thread(st.th) };
    let value = match end {
        StepEnd::Yielded(value) | StepEnd::Returned(value) => value,
        StepEnd::Raised => Value::NONE,
    };
    if object.kind() == GenKind::Coroutine && let StepEnd::Returned(value) = end {
        // An immediately awaited return whose promise never escapes. The same
        // register is overwritten by successful await, with no callback, poll or
        // other job in between. Check *after* the inner body: it could enqueue work.
        let mut next = unsafe { *resume };
        if crate::jit_api::is_anchor(next.op_byte()) {
            // A stitch point after the call (jit.md §15) hides the word's opcode.
            // SAFETY: `st.kbase` is the caller's, whose code `resume` points into.
            let code = unsafe { running_code(st) };
            // SAFETY: `resume` is the caller's return address in that execution copy.
            next = code.canon()[unsafe { code.pc_of(resume) } as usize];
        }
        if next.op_byte() == Op::YIELD as u8 && next.c() == YIELD_JS_AWAIT as usize
            && next.a() == info.ret_dst() && next.b() == info.ret_dst()
            && crate::js_runtime::is_primitive(value)
            && unsafe { is_scheduler_owned_async_frame(caller) }
            && FrameInfo::from_value(unsafe { frame::header(caller, INFO_SLOT) }).flags() & INFO_JOB_RESUMER != 0
            && unsafe { running(caller) }.kind() == GenKind::Coroutine
            && !vm.rt.heap().alloc_observed()
            && !unsafe { crate::record::recording(st) }
            && crate::js_runtime::asyncfn::can_project_request(vm)
        {
            unsafe { caller.add(info.ret_dst()).write(value); st.pc = resume.add(1); }
            return Ctl::Next;
        }
        // No wrapper to keep: the finished coroutine is not needed again.
        return match crate::js_runtime::asyncfn::finish_eager_returned(vm, value) {
            Ok(promise) => {
                // SAFETY: `ret_dst` is the call's destination in the live caller.
                unsafe { caller.add(info.ret_dst()).write(promise) };
                st.pc = resume;
                Ctl::Next
            }
            Err(_) => Ctl::Raise,
        };
    }
    if object.kind() == GenKind::Coroutine && let StepEnd::Yielded(value) = end {
        return match crate::js_runtime::asyncfn::finish_eager_suspended(vm, object, value) {
            Ok(promise) => {
                // SAFETY: `ret_dst` is the call's destination in the live caller.
                unsafe { caller.add(info.ret_dst()).write(promise) };
                st.pc = resume;
                Ctl::Next
            }
            Err(_) => Ctl::Raise,
        };
    }
    // The caller now executes its call, whose header words (the saved register among them) a
    // collection clears: the wrapper and the value stay rooted here (rule G1).
    let finished = rooted(vm, 2, |vm, slots| {
        slots.set(0, wrapper);
        slots.set(1, value);
        if object.kind() == GenKind::Coroutine {
            crate::js_runtime::asyncfn::finish_eager_in_driver(vm, object, end)
        } else {
            crate::js_runtime::asyncfn::finish_next_in_driver(vm, wrapper, object, end)
        }
    });
    match finished {
        Ok(promise) => {
            // SAFETY: `ret_dst` is the call's destination in the live caller.
            unsafe { caller.add(info.ret_dst()).write(promise) };
            st.pc = resume;
            Ctl::Next
        }
        Err(_) => Ctl::Raise,
    }
}

/// Ends the in-driver JS call of the [`INFO_JS_ASYNC_RESUMER`] frame at `st.base` (popped
/// and uncounted) whose coroutine `object` suspended at a plain `await` of `value`: the fresh
/// promise `driver` drives it and awaits the operand, and the call gives that promise and
/// continues after itself. Subscribing to a pending exact promise takes no allocation, so
/// the caller is published at its call only for the rest (as [`end_js_call`] does).
///
/// # Safety
/// As [`end_js_call`]; nothing allocated since `driver` was made.
#[inline(never)]
unsafe fn eager_awaited(st: &mut St, object: AnyGen, info: FrameInfo, value: Value, driver: Value) -> Ctl {
    // SAFETY: caller contract: the header is intact and the caller is live.
    let (caller, resume) = unsafe {
        let resume = FrameRet::from_value(frame::header(st.base, RET_SLOT)).pc();
        let caller = CallerBase::from_value(frame::header(st.base, CALLER_BASE_SLOT)).base();
        st.base = caller;
        st.kbase = frame_function(caller.offset(FUNC_SLOT).read()).kbase();
        (caller, resume)
    };
    // SAFETY: `st.th` is the running thread.
    let vm = unsafe { VmThread::from_thread(st.th) };
    if !crate::js_runtime::asyncfn::drive_eager(vm, driver, object, value) {
        // SAFETY: as in `end_js_call`: the caller is published at its call.
        unsafe {
            let (start, _) = task_resumer_call(resume, info);
            (*st.th).pc = start;
            (*st.th).base = caller;
        }
        if crate::js_runtime::asyncfn::finish_eager_driven(vm, driver, object, value).is_err() {
            return Ctl::Raise;
        }
    }
    // SAFETY: `ret_dst` is the call's destination in the live caller.
    unsafe { caller.add(info.ret_dst()).write(driver) };
    st.pc = resume;
    Ctl::Next
}

/// Ends the JS `next` request of an [`INFO_JS_ASYNC_RESUMER`] frame at `st.base` that the
/// pending exception is leaving (the unwinder calls this after finishing the object): `Some`
/// with the control flow (the call goes on with the request's promise, or `Ctl::Raise` with an
/// uncatchable exception or a failure published at the call), `None` for any other `GEN`
/// frame. The frame's depth is already uncounted.
///
/// # Safety
/// `st.base` is the `GEN` frame of `object`, its header intact, whose `FrameInfo` is `info`.
pub(crate) unsafe fn async_next_unwound(
    st: &mut St,
    object: AnyGen,
    info: FrameInfo,
) -> Option<Ctl> {
    if info.flags() & INFO_JS_ASYNC_RESUMER == 0 {
        return None;
    }
    // SAFETY: caller contract.
    Some(unsafe { end_js_call(st, object, info, StepEnd::Raised) })
}

/// Runs the microtask that resumes `object` (the suspended coroutine of the driver promise
/// `driver`, or the suspended raw generator of the async generator wrapper `driver`) with
/// `sent` in a persistent job driver.
///
/// That is a nested driver whose bottom frame is the object's `GEN` frame with
/// [`frame::INFO_NATIVE_RESUMER`] and [`INFO_JOB_RESUMER`], the driver in its saved word.
/// Leaving that frame finishes the microtask (`js_runtime::asyncfn::job_left`, as
/// `asyncfn::step` would) and, while the next microtask is another such resumption, pushes
/// its frame in the same place instead of leaving the driver ([`leave_job`]).
///
/// `None`, with nothing done, when the native stack or the frame does not fit (the caller
/// steps the job natively, which raises there); else `Err`, the exception pending, when a
/// microtask's completion raised (uncatchable exceptions and failures of the promise
/// machinery, which the host reports as the job's error).
pub(crate) fn run_job_driver(
    vm: &mut VmThread,
    first: crate::js_runtime::asyncfn::JobResumption,
) -> Option<PyResult<()>> {
    let crate::js_runtime::asyncfn::JobResumption { driver, object, sent, skip_unpack } = first;
    if vm.rt.native_stack_overflow().is_some() {
        return None;
    }
    let th = vm.thread_ptr();
    let nslots = object.nslots();
    // SAFETY: `th` is this state's thread; its published base is the innermost frame, and the
    // driver's frame starts above its top and the saved word.
    let (caller, base, fits) = unsafe {
        let caller = (*th).base;
        let base = frame::frame_top(caller).add(JOB_SAVED_SLOTS + FRAME_HEADER_SLOTS);
        (
            caller,
            base,
            base.add(nslots + FRAME_HEADER_SLOTS) <= (*th).stack_end,
        )
    };
    if !fits || !frame::push_depth(&mut vm.rt.th) {
        return None;
    }
    let code = object.func().code();
    // SAFETY: as above; the published PC is an instruction word (4-aligned, below 2**47) or
    // null.
    let ret = unsafe { FrameRet::new_unchecked((*th).pc, FrameKind::Gen) };
    let info = FrameInfo::new_unchecked(0, frame::INFO_NATIVE_RESUMER | INFO_JOB_RESUMER, 0);
    // SAFETY: the frame and its saved word fit (checked above); the caller checked that the
    // object is suspended.
    unsafe {
        base.sub(JOB_DRIVER_SLOT).write(driver);
        push_frame(vm, object, base, caller, ret, info, Some(sent), false);
    }
    // SAFETY: the GEN frame at `base` is complete and its resume point is an instruction.
    // A projected resumption has a verified one-word JMP after the YIELD; its
    // fallthrough consumes the raw item we wrote to the ordinary send slot.
    let word = unsafe {
        frame::run_nested(vm, Start::At(code.at(object.pc() + u32::from(skip_unpack))), base)
    };
    Some(if Value::from_bits(word).is_err() {
        Err(vm.rt.raised())
    } else {
        Ok(())
    })
}

/// Direct scheduler-to-scheduler yield from baseline code. No Python, GC, or
/// user-visible state change on a miss. Both jobs occupy the same physical frame
/// and count as one recursion level throughout the transfer.
///
/// # Safety
/// `base` is the running frame of verified JS async-generator code. `yield_pc`,
/// `live` and `word` describe its narrow projected request, or the value yield
/// immediately following its implicit await. `value` is the original YIELD input,
/// or the receiver of the guarded builtin `next` when the call and its verified
/// projected yield are fused (`CALL`).
pub unsafe extern "C" fn try_job_yield<const CALL: bool>(
    th: *mut abi::Thread, base: *mut Value, value: Value, yield_pc: u32, live: u32, word: u32,
) -> *const Ins {
    // SAFETY: the running thread owns `base` and its four frame header words.
    let vm = unsafe { VmThread::from_thread(th) };
    let info = FrameInfo::from_value(unsafe { frame::header(base, INFO_SLOT) });
    if info.flags() != (frame::INFO_NATIVE_RESUMER | INFO_JOB_RESUMER) || !vm.baseline_allowed
        || vm.rt.th.pending_poll() != 0
    {
        return ptr::null();
    }
    // SAFETY: the job flag proves the saved driver; the caller proves the raw generator.
    let driver = unsafe { base.sub(JOB_DRIVER_SLOT).read() };
    let object = unsafe { running(base) };
    if object.flags() & (FINALIZER_REGISTERED | JS_BODY) == 0 || !object.can_inline_image()
        || live as usize > object.nslots()
    {
        return ptr::null();
    }
    let ins = Ins::from_bits(word);
    let flag = ins.c() as u32;
    let primitive = flag == YIELD_VALUE;
    if primitive && (!crate::js_runtime::is_primitive(value)
        || !crate::js_runtime::asyncfn::can_elide_primitive_yield(vm, Some(driver))) {
        return ptr::null();
    }
    if CALL && !crate::js_runtime::asyncfn::can_project_request(vm) {
        return ptr::null();
    }
    let room = vm.rt.th.stack_end.addr().saturating_sub(base.addr()) / size_of::<Value>();
    // The ordinary path checks room after decrementing depth. At exactly the
    // limit the stricter check here simply leaves the original yield to that path.
    let Some(next) = crate::js_runtime::asyncfn::handoff_yield(vm, driver, object, flag, primitive, value, room) else {
        return ptr::null();
    };
    // All guards passed. The queue has been updated; the image copies, GC
    // barrier and handled-exception swap cannot call user code or collect.
    unsafe {
        if primitive || CALL {
            base.add(ins.a()).write(value);
        }
        // The raw frame-marker guard above proves full inline storage.
        copy_values(base, object.core.as_ptr().add(1).cast(), live as usize);
        object.image_top.set(live);
        vm.rt.barrier_object(object.header_ptr());
        object.pc.set(yield_pc + 1);
        object.yield_pc.set(yield_pc);
        object.send_slot.set(ins.b() as u32);
        object.set_state(GenState::Suspended);
        vm.pop_handled(object.exc());

        base.sub(JOB_DRIVER_SLOT).write(next.driver);
        activate_image(vm, next.object, base, Some(next.sent), false);
        frame_function(next.object.func.get()).entry().add(next.object.pc() as usize + usize::from(next.skip_unpack))
    }
}

/// [`deliver`] (and, through [`job_unwound`], the unwinder) for the job driver's frame at
/// `st.base`, already popped and uncounted, whose object left as `end`.
///
/// Finishes its microtask with the native caller's state published, then pushes the frame of
/// the next microtask the driver runs in its place and continues there (`Ctl::Next`), or
/// leaves the driver (`Ctl::Exit`, with `ERR` when the completion raised). A recording or a
/// tracing function ends the chain: the host's loop runs the next microtask.
///
/// # Safety
/// `st` is a running handler's (or the unwinder's) state in a job driver's frame, its header
/// and saved word intact.
#[inline(always)]
unsafe fn leave_job(st: &mut St, object: AnyGen, end: StepEnd, yielded: Option<(u32, bool)>) -> Ctl {
    // SAFETY: caller contract.
    unsafe { leave_job_as(st, object, Some(end), yielded) }
}

/// [`leave_job`], with `end` `None` for a microtask that is finished already: its object
/// suspended with its await subscribed ([`suspend_job`]).
///
/// # Safety
/// As [`leave_job`].
#[inline(never)]
unsafe fn leave_job_as(
    st: &mut St,
    object: AnyGen,
    end: Option<StepEnd>,
    yielded: Option<(u32, bool)>,
) -> Ctl {
    let base = st.base;
    // SAFETY: caller contract: this job frame's saved driver is still live.
    let driver = unsafe { base.sub(JOB_DRIVER_SLOT).read() };
    // SAFETY: as above.
    let vm = unsafe { VmThread::from_thread(st.th) };
    // A recording has its dispatch state installed unless a tracing function runs (no
    // chain either way, below) or a nested activation suspended it: only then is the
    // engine asked, as `suspend_jit_recording` leaves its common case to one test.
    let chain = !vm.recording()
        // SAFETY: caller contract: `st.th` is the running thread.
        && (!vm.jit_recording_suspended() || !unsafe { crate::record::recording(st) });
    // Whether `run_job_traces` stepped the instruction that leaves this frame: it goes on
    // with the next job itself. The unwinder may run inside a trace's own step.
    let looped = vm.jit_local.job_step.replace(false) || matches!(end, Some(StepEnd::Raised));
    let room = (chain && !vm.tracing_active())
        .then(|| vm.rt.th.stack_end.addr().saturating_sub(base.addr()) / size_of::<Value>());
    let value = match end {
        Some(StepEnd::Yielded(value) | StepEnd::Returned(value)) => value,
        Some(StepEnd::Raised) | None => Value::NONE,
    };
    let handoff = room
        .zip(yielded.filter(|&(flag, _)| crate::js_runtime::asyncfn::hands_off(flag)))
        .and_then(|(room, (flag, elided_await))| {
            crate::js_runtime::asyncfn::handoff_yield(vm, driver, object, flag, elided_await, value, room)
        });
    // A coroutine's return that settles its promise and finds the next resumption with no
    // allocation or user code keeps the frame's linkage, as a direct handoff does.
    use crate::js_runtime::asyncfn::JobReturned;
    let returned = match (end, room) {
        (Some(StepEnd::Returned(value)), Some(room)) if object.kind() == GenKind::Coroutine => {
            crate::js_runtime::asyncfn::job_returned(vm, driver, value, room)
        }
        (None, Some(room)) => crate::js_runtime::asyncfn::job_suspended(vm, room),
        _ => JobReturned::Unsettled,
    };
    let left = if matches!(returned, JobReturned::Settled) { None } else { end };
    let next = if let Some(next) = handoff {
        next
    } else if let JobReturned::Next(next) = returned {
        next
    } else {
        // Only this path can allocate or enter user code. Publish the caller and
        // root the popped frame's driver and result before running it. A direct
        // handoff instead retains its linkage without loading or publishing it.
        // SAFETY: the job frame header remains intact until a collection or reentry.
        let (caller, ret) = unsafe {
            let caller = CallerBase::from_value(frame::header(base, CALLER_BASE_SLOT)).base();
            let ret = FrameRet::from_value(frame::header(base, RET_SLOT));
            vm.rt.th.base = caller;
            vm.rt.th.pc = ret.pc();
            (caller, ret)
        };
        match rooted(vm, 2, |vm, slots| {
            slots.set(0, driver);
            slots.set(1, value);
            crate::js_runtime::asyncfn::job_left(vm, driver, object, left, room)
        }) {
            Ok(Some(next)) => {
                // This path can reenter or collect with the caller published.
                // The vacant stack area may have been reused or cleared.
                let info = FrameInfo::new_unchecked(0, frame::INFO_NATIVE_RESUMER | INFO_JOB_RESUMER, 0);
                // SAFETY: this persistent job frame has room for its header.
                unsafe {
                    base.offset(CALLER_BASE_SLOT).write(CallerBase::new_unchecked(caller).to_value());
                    base.offset(RET_SLOT).write(ret.to_value());
                    base.offset(INFO_SLOT).write(info.to_value());
                }
                next
            }
            Ok(None) => return Ctl::Exit(Value::NONE.to_bits()),
            Err(_) => return Ctl::Exit(Value::ERR.to_bits()),
        }
    };
    // SAFETY: `job_left` checked that the frame fits `room` above `base` and the recursion
    // limit (as did a direct handoff), and nothing ran since. The object is suspended
    // or created with `None` sent. The linkage names the same native caller
    // throughout this activation.
    unsafe {
        let counted = frame::push_depth(&mut *st.th);
        debug_assert!(counted, "the job driver checked the recursion depth");
        let vm = VmThread::from_thread(st.th);
        base.sub(JOB_DRIVER_SLOT).write(next.driver);
        activate_image(vm, next.object, base, Some(next.sent), false);
        let function = frame_function(next.object.func.get());
        st.base = base;
        st.kbase = function.kbase();
        st.pc = function.entry().add(next.object.pc() as usize + usize::from(next.skip_unpack));
    }
    // (Most resume points have no continuation trace: the test stays here, the loop out of
    // line.)
    #[cfg(not(target_family = "wasm"))]
    // SAFETY: `st.kbase` is the activated frame's `K[0]`, `st.pc` its resume point; a slot
    // lives while its code does.
    if !looped
        && unsafe { crate::code::running_code_at(st.kbase).jit_slot(st.pc).as_ref() }
            .is_some_and(|slot| slot.trace)
    {
        // SAFETY: the next job's frame is complete at `st.base`, at its resume point.
        return unsafe { run_job_traces(st) };
    }
    Ctl::Next
}

/// Runs the jobs that follow in the job driver's frame at `st.base` (the first just
/// activated at its resume point `st.pc`) while each has a continuation trace there that
/// runs to the frame's own next `await` or `return`: enters the trace through its fast-entry
/// slot, as the interpreter's anchor would, then steps that one instruction, whose
/// [`leave_job`] finishes the microtask and activates the next job's frame. Anything else
/// (no slot, a pending poll, an exit elsewhere, a raise) continues in the caller's driver.
///
/// # Safety
/// As [`leave_job`], with the frame at `st.base` complete and `st.pc` its next instruction.
#[cfg(not(target_family = "wasm"))]
#[inline(never)]
unsafe fn run_job_traces(st: &mut St) -> Ctl {
    use crate::jit_api::{self, EXIT_CONTINUE, EXIT_JOB_ENDED, EXIT_RAISE};
    let th = st.th;
    let base = st.base;
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    // No trace runs from a trace's own step, nor under a dispatch state that keeps anchors
    // from entering (recording, tracing, stepping, stress).
    // (Asked only once a job has a trace to enter: most resume points have none.)
    let nested = |vm: &VmThread| {
        vm.jit_engine_ptr().is_none_or(|engine| {
            // SAFETY: the installed engine lives until this VM drops or replaces it.
            unsafe { engine.as_ref() }.running_traces() > vm.jit_local.floor_running.get()
        })
    };
    let mut entered = false;
    loop {
        // SAFETY: `th` is the running thread; `st` is the job's frame at an instruction
        // start; a claimed slot is live and entered at once; after the trace the published
        // boundary is an instruction start of the published frame's code.
        unsafe {
            // (The microtasks the last step ran may have switched the dispatch state.)
            if (*th).pending_poll() != 0 || !crate::dispatch::enters_traces(vm) {
                return Ctl::Next;
            }
            // A trace's slot only: baseline code runs the frame's `YIELD` itself, whose
            // `leave_job` would start this loop again below it.
            let code = crate::code::running_code_at(st.kbase);
            let Some(slot) = code.jit_slot(st.pc).as_ref() else {
                return Ctl::Next;
            };
            if !slot.trace || (!entered && nested(vm)) || !slot.try_claim(th, st.pc, base, code) {
                return Ctl::Next;
            }
            entered = true;
            vm.jit_local.job_trace.set(base);
            let word = jit_api::run_claimed(th, slot, base, st.kbase);
            vm.jit_local.job_trace.set(core::ptr::null_mut());
            let (pc, at) = ((*th).pc, (*th).base);
            match word {
                EXIT_CONTINUE => {}
                EXIT_JOB_ENDED => {
                    // A trace's tail ended the job (`traced_job_awaits`,
                    // `traced_job_returns`; the entered trace's, or after hand-overs that
                    // of the last job activated here) and left what follows to this
                    // driver: the frame at `base` is uncounted, its header and slot 0 as
                    // the activation left them (nothing was written back), its object
                    // suspended with its await subscribed, or finished with its driver
                    // promise settled. Neither stepped nor ended again: only the microtask
                    // that follows is found.
                    vm.jit_local.job_step.set(true);
                    match leave_job_as(st, running(base), None, None) {
                        Ctl::Next => {}
                        ctl => {
                            vm.jit_local.job_step.set(false);
                            return ctl;
                        }
                    }
                    if vm.jit_local.job_step.replace(false) || st.base != base {
                        return Ctl::Next;
                    }
                    continue;
                }
                EXIT_RAISE => {
                    st.pc = pc.add(1);
                    st.base = at;
                    st.kbase = frame::kbase_of(at);
                    st.ins = pc.read();
                    return Ctl::Raise;
                }
                word => return Ctl::Exit(word),
            }
            st.pc = pc;
            st.base = at;
            st.kbase = frame::kbase_of(at);
            let ins = pc.read();
            let leaves = match ins.op() {
                Some(Op::YIELD) => ins.c() as u32 == YIELD_JS_AWAIT,
                Some(Op::RETURN | Op::RETURN_NONE) => true,
                _ => false,
            };
            // An exit that started a side recording leaves every instruction to the
            // recording table of the caller's driver.
            if at != base || !leaves || !crate::dispatch::enters_traces(vm) {
                return Ctl::Next;
            }
            vm.jit_local.job_step.set(true);
            let info = FrameInfo::from_value(frame::header(base, INFO_SLOT));
            if ins.op() != Some(Op::YIELD)
                && info.flags() == frame::INFO_NATIVE_RESUMER | INFO_JOB_RESUMER
            {
                // A plain job frame's return (no frame object to release) is its
                // object's completion: what the stepped `RETURN` comes to, the boundary
                // the trace published being that instruction.
                let value = if ins.op() == Some(Op::RETURN) { base.add(ins.a()).read() } else { Value::NONE };
                st.pc = pc.add(1);
                match finish(st, value) {
                    Ctl::Next => {}
                    ctl => {
                        vm.jit_local.job_step.set(false);
                        return ctl;
                    }
                }
                if vm.jit_local.job_step.replace(false) || st.base != base {
                    return Ctl::Next;
                }
                continue;
            }
            if info.flags() == frame::INFO_NATIVE_RESUMER | INFO_JOB_RESUMER
                && let Some(object) = suspend_job(st, pc, ins)
            {
                match leave_job_as(st, object, None, None) {
                    Ctl::Next => {}
                    ctl => {
                        vm.jit_local.job_step.set(false);
                        return ctl;
                    }
                }
                if vm.jit_local.job_step.replace(false) || st.base != base {
                    return Ctl::Next;
                }
                continue;
            }
            let word = crate::dispatch::x2_jit_step(th, pc, base);
            let left = !vm.jit_local.job_step.replace(false);
            if word != crate::dispatch::STEP_EXIT {
                return Ctl::Exit(word);
            }
            st.pc = (*th).pc;
            st.base = (*th).base;
            st.kbase = frame::kbase_of(st.base);
            if !left || st.base != base {
                return Ctl::Next;
            }
        }
    }
}

/// The plain `await` (`ins`, a narrow `YIELD … JS_AWAIT` at `pc`) of the coroutine in the
/// plain job frame at `st.base`, done without the generic handler when nothing in it can
/// allocate or run code: the operand is a pending exact promise that takes the driver's
/// reaction inline (`asyncfn::job_awaits`), the image holds the live slots, and no frame
/// object or finalizer is involved. The object is then suspended as [`suspend`] leaves it
/// and its frame uncounted, for [`leave_job_as`] to go on. `None`, with nothing done, for
/// anything else.
///
/// # Safety
/// As [`leave_job`], with the frame at `st.base` complete at the instruction boundary `pc`
/// of its code, whose word is `ins`.
#[cfg(not(target_family = "wasm"))]
unsafe fn suspend_job(st: &mut St, pc: *const Ins, ins: Ins) -> Option<AnyGen> {
    let base = st.base;
    // SAFETY: caller contract: a `GEN` frame of the running thread.
    let (object, vm, code) = unsafe {
        (running(base), VmThread::from_thread(st.th), crate::code::running_code_at(st.kbase))
    };
    if object.kind() != GenKind::Coroutine
        || !object.frame().is_none()
        || object.flags() & (FINALIZER_REGISTERED | JS_BODY) == 0
    {
        return None;
    }
    // SAFETY: `pc` is an instruction of the frame's execution copy.
    let yield_pc = unsafe { code.pc_of(pc) };
    // SAFETY: `st.kbase` is the frame's `K[0]`.
    let live = unsafe { crate::code::cached_yield_top(st.kbase, yield_pc) }
        .or_else(|| code.known_live_top(yield_pc))?
        .min(object.nslots());
    if live > object.image_capacity.get() as usize {
        return None;
    }
    // SAFETY: the job frame keeps its driver below its header; A is a verified register.
    let (driver, value) = unsafe { (base.sub(JOB_DRIVER_SLOT).read(), base.add(ins.a()).read()) };
    if !crate::js_runtime::asyncfn::job_awaits(vm, driver, object, value) {
        return None;
    }
    // SAFETY: the frame holds `nslots >= live` slots and the image at least `live`.
    unsafe {
        copy_values(base, object.slots(), live);
        vm.rt.barrier_object(object.header_ptr());
        job_suspended_at(vm, object, yield_pc, ins, live);
    }
    Some(object)
}

/// Leaves the running `object` of a plain job frame, whose live slots `[0, live)` are in
/// its image (barrier done), suspended at the `YIELD` `ins` at word `yield_pc` as
/// [`suspend`] leaves it, its frame (the innermost, counted one) uncounted.
#[cfg(not(target_family = "wasm"))]
#[inline(always)]
fn job_suspended_at(vm: &mut VmThread, object: AnyGen, yield_pc: u32, ins: Ins, live: usize) {
    object.image_top.set(live as u32);
    object.pc.set(yield_pc + 1);
    object.yield_pc.set(yield_pc);
    object.send_slot.set(ins.b() as u32);
    object.set_state(GenState::Suspended);
    vm.pop_handled(object.exc());
    frame::pop_depth(&mut vm.rt.th);
}

/// How the helper of a job-ending trace tail (docs/contracts/jit.md §15.1) left the job.
#[cfg(not(target_family = "wasm"))]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TracedJob {
    /// Nothing was done: the trace takes its exit.
    Declined,
    /// The job is over and its frame uncounted: the job driver finds what follows.
    Ended,
    /// The job is over and the next one's frame is active in its place, the trace at its
    /// resume point claimed: that trace's machine-code entry, to enter with the same BASE.
    Next(*const u8),
}

/// What follows a job a trace just ended in the plain job frame at `base` (uncounted, its
/// header intact), as [`leave_job_as`] and [`run_job_traces`] go on, in one straight path
/// with no allocation, safepoint or user code: `settled`, the reaction of the driver
/// promise the job fulfilled, is the last microtask, and when no poll is pending, anchors
/// enter traces, and the microtask at the front is a resumption that fits whose resume
/// point has a trace slot that claims (`EntrySlot::try_claim`: room, recursion, untimed
/// entries left; a retired or flushed trace has no slot), the microtask is taken with its
/// context installed and its frame activated at `base`. Anything else is left to the job
/// driver, queued.
///
/// # Safety
/// `vm` runs a trace `run_job_traces` entered for the job frame at `base`
/// ([`traced_job`]), whose job is over.
#[cfg(not(target_family = "wasm"))]
#[inline(always)]
unsafe fn traced_job_next(
    vm: &mut VmThread,
    base: *mut Value,
    settled: Option<crate::js_runtime::asyncfn::SettledJob>,
) -> TracedJob {
    let th = vm.thread_ptr();
    // SAFETY: `th` is the running thread.
    if unsafe { (*th).pending_poll() } != 0 || !crate::dispatch::enters_traces(vm) {
        if let Some(settled) = settled {
            crate::js_runtime::asyncfn::job_queued(vm, settled);
        }
        return TracedJob::Ended;
    }
    let room = vm.rt.th.stack_end.addr().saturating_sub(base.addr()) / size_of::<Value>();
    let entry = Cell::new(core::ptr::null());
    let next = crate::js_runtime::asyncfn::claimed_resumption(vm, settled, room, |next| {
        // SAFETY: the suspended object's resume point is an instruction of its function's
        // execution copy, whose `K[0]` names the code; a slot lives while its code does;
        // nothing between the claim and the activation below can run or collect.
        unsafe {
            let function = frame_function(next.object.func.get());
            let pc = function.entry().add(next.object.pc() as usize + usize::from(next.skip_unpack));
            let code = crate::code::running_code_at(function.kbase());
            let Some(slot) = code.jit_slot(pc).as_ref() else {
                return false;
            };
            // The frame the activation below pushes is counted first (the resumption fits
            // the recursion limit), for the claim's own check to count it; a failed claim
            // uncounts it.
            (*th).depth += 1;
            if !slot.trace || !slot.try_claim(th, pc, base, code) {
                (*th).depth -= 1;
                return false;
            }
            entry.set(slot.mcode);
        }
        true
    });
    let Some(next) = next else {
        return TracedJob::Ended;
    };
    // SAFETY: the resumption fits `room` above `base` and the recursion limit (its frame
    // counted by the claim), the header at `base` is intact (nothing allocated or ran since
    // the job ended), and the object is suspended, or created with `None` sent.
    unsafe {
        base.sub(JOB_DRIVER_SLOT).write(next.driver);
        activate_image(vm, next.object, base, Some(next.sent), false);
    }
    TracedJob::Next(entry.get())
}

/// The coroutine whose job a trace running in the frame at `base` may end in place of the
/// job driver: `base` is the plain job frame [`run_job_traces`] entered the trace for
/// (another entrant, or the same trace under another resumer, takes the trace's exit
/// instead), no frame object is involved, and no recording or tracing function watches the
/// instruction. `None` otherwise.
///
/// # Safety
/// `base` is the published `GEN` frame of the running thread `vm`.
#[cfg(not(target_family = "wasm"))]
#[inline(always)]
unsafe fn traced_job(vm: &VmThread, base: *mut Value) -> Option<AnyGen> {
    // SAFETY: caller contract: slot 0 of resumable code is its object.
    let (info, object) = unsafe {
        (FrameInfo::from_value(frame::header(base, INFO_SLOT)), AnyGen::downcast_coroutine(base.read())?)
    };
    (vm.jit_local.job_trace.get() == base
        && info.flags() == frame::INFO_NATIVE_RESUMER | INFO_JOB_RESUMER
        && !vm.recording()
        && !vm.tracing_active()
        && object.frame().is_none())
    .then_some(object)
}

/// [`suspend_job`] from a job-ending trace tail (docs/contracts/jit.md §15.1) at the plain
/// `await` (the `YIELD … JS_AWAIT` word at `pc`) of `value` in the published frame, whose
/// live slots `[0, top)` the trace stored into the image (capacity and absent frame object
/// guarded, barrier done): the await is subscribed and the object suspended, its frame
/// uncounted, with no allocation, safepoint or user code, and the next job follows
/// ([`traced_job_next`]). `Declined`, with nothing done, where the job driver would not do
/// the same ([`traced_job`], a finalizer, a host that is not draining, an operand
/// `asyncfn::job_awaits` declines): the trace takes its exit.
///
/// # Safety
/// `vm` runs a trace whose published `th.base` is the `GEN` frame of the code `pc` lies in;
/// the object's image has room for `top` slots.
#[cfg(not(target_family = "wasm"))]
#[inline]
pub unsafe fn traced_job_awaits(vm: &mut VmThread, pc: *const Ins, top: usize, value: Value) -> TracedJob {
    let base = vm.rt.th.base;
    // SAFETY: caller contract; the job frame keeps its driver below its header.
    let (object, driver, ins) = unsafe {
        let Some(object) = traced_job(vm, base) else {
            return TracedJob::Declined;
        };
        (object, base.sub(JOB_DRIVER_SLOT).read(), pc.read())
    };
    if object.flags() & (FINALIZER_REGISTERED | JS_BODY) == 0
        || !crate::js_runtime::asyncfn::job_drains(vm)
        || !crate::js_runtime::asyncfn::job_awaits(vm, driver, object, value)
    {
        return TracedJob::Declined;
    }
    // SAFETY: caller contract: `pc` is an instruction of the frame's execution copy.
    let yield_pc = unsafe { crate::code::running_code_at(frame::kbase_of(base)).pc_of(pc) };
    job_suspended_at(vm, object, yield_pc, ins, top);
    // SAFETY: the job is over, in the frame `traced_job` accepted.
    unsafe { traced_job_next(vm, base, None) }
}

/// The job driver's return path ([`finish`], `asyncfn::job_returned`) from a job-ending
/// trace tail (docs/contracts/jit.md §15.1) for the coroutine in the published frame
/// returning `value`: the driver promise is fulfilled, the object finished and its frame
/// uncounted, with no allocation, safepoint or user code, and the next job follows, the
/// promise's one reaction last in line ([`traced_job_next`]). `Declined`, with nothing
/// done, where that path would do more ([`traced_job`], an object value, a promise past
/// its inline reaction, a host that is not draining): the trace takes its exit.
///
/// # Safety
/// `vm` runs a trace whose published `th.base` is a `GEN` frame at its `RETURN`.
#[cfg(not(target_family = "wasm"))]
#[inline]
pub unsafe fn traced_job_returns(vm: &mut VmThread, value: Value) -> TracedJob {
    let base = vm.rt.th.base;
    // SAFETY: caller contract; the job frame keeps its driver below its header.
    let (object, driver) = unsafe {
        let Some(object) = traced_job(vm, base) else {
            return TracedJob::Declined;
        };
        (object, base.sub(JOB_DRIVER_SLOT).read())
    };
    let Some(settled) = crate::js_runtime::asyncfn::job_fulfilled(vm, driver, value) else {
        return TracedJob::Declined;
    };
    finish_object(vm, object);
    frame::pop_depth(&mut vm.rt.th);
    // SAFETY: the job is over, in the frame `traced_job` accepted.
    unsafe { traced_job_next(vm, base, settled) }
}

/// [`leave_job`] for the job driver's frame at `st.base` that the pending exception is
/// leaving (the unwinder calls this after finishing `object`; the frame's depth is already
/// uncounted).
///
/// # Safety
/// As [`leave_job`].
pub(crate) unsafe fn job_unwound(st: &mut St, object: AnyGen) -> Ctl {
    // SAFETY: caller contract.
    unsafe { leave_job(st, object, StepEnd::Raised, None) }
}
