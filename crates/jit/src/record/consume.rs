//! Native consumers of a fresh generator expression, recorded with the expression's body
//! inlined as a loop and no generator object (jit.md §11 "Inlined consumers").
//!
//! `all(f(x) for x in xs)`, `any(…)`, `sum(…)`, `min(…)`, `max(…)`, `sorted(…)`, the exact
//! `tuple`, `list`, `set`, `frozenset` and `dict` classes and `sep.join(…)` in the loop frame
//! compile to `GET_ITER`
//! (a fresh iterator of an exact list, tuple, str, dict or range), `CALL` of the expression's
//! function (which only creates the generator), then `CALL` of the builtin. The recorder
//! notes the `GET_ITER` (the mark), leaves the generator unmade (`defer_generator`), and at the
//! builtin's call records the body as an inlined frame whose slots live in the slot map
//! (`begin_consumer`): the interpreter runs it in the consumer's nested driver, where each
//! instruction is recorded; each `YIELD` is the consumer's step on the item (a truth test, an
//! addition), its `RETURN` or a stopping item the call's result. Until the call's result,
//! every snapshot is the state before the mark: an exit runs the whole expression again in the
//! interpreter, which the body allows because it only reads (its iterator is the fresh one).
//! Anything the body does that this cannot record (a call, a store, an item whose test needs
//! Python) gives the call back to `CALLG` with the generator made (`abandon_consumer`).

use abi::{Kind, Op, St, Value};
use objects::descr::{self, NativeEntry};
use objects::string::Str;
use objects::{BuiltinType, Gc, Rt, Type};
use vm::VmThread;
use vm::function::Function;
use vm::generator::{GenKind, INFO_FEED_RESUMER};

use super::access::{self, runtime};
use super::{
    Abort, FRAME_HEADER_SLOTS, InlineFrame, Insn, Pending, RecResult, Recorder, Scratch, decode,
    generic, live_of,
};
use crate::helpers;
use crate::ir::{IrOp, IrRef, IrType};

/// What a native consumer does with the items.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum ConsumerKind {
    /// `all(…)`: stops at the first false item (`False`), else `True`.
    All,
    /// `any(…)`: stops at the first true item (`True`), else `False`.
    Any,
    /// `sum(…)`: the sum of int items, or of float items.
    Sum,
    /// `min(…)`: the first smallest of int items, or of float items.
    Min,
    /// `max(…)`: the first largest of int items, or of float items.
    Max,
    /// `tuple(…)`: a new tuple of the items.
    Tuple,
    /// `list(…)`: a new list of the items.
    List,
    /// `separator.join(…)` (a `CALL_METHOD` on an exact str): the items, exact strs, joined.
    Join,
    /// `sorted(…)`: a new list of the items (numbers, or exact strs), sorted.
    Sorted,
    /// `set(…)`: a new set of the items (numbers, exact strs, `None`).
    Set,
    /// `frozenset(…)`: as `set`, frozen.
    FrozenSet,
    /// `dict(…)`: a new dict of the items (exact pairs, their keys as `set` items).
    Dict,
}

/// The most items a collecting consumer (`tuple`, `list`) records; more go to `CALLG`.
const COLLECT_MAX: usize = 32;

impl ConsumerKind {
    /// The consumer the call `insn` (`CALL` or `CALL_METHOD`, callee `callee`, `receiver` in
    /// its B) makes, if any: `all`, `any` or `sum` of `builtins`, the exact `tuple` or `list`
    /// class, or `str.join` on an exact str.
    pub(super) fn of(rt: &Rt, insn: &Insn, callee: Value, receiver: Value) -> Option<Self> {
        if insn.op == Op::CALL_METHOD {
            let join = matches!(
                descr::native_entry(callee),
                Some(NativeEntry::Unbound { def, owner })
                    if def.name == "join" && owner == rt.ty(BuiltinType::Str)
            );
            return (join && Gc::<Str>::exact(receiver).is_some()).then_some(Self::Join);
        }
        if insn.op != Op::CALL {
            return None;
        }
        let class = Gc::<Type>::downcast(callee);
        if class == Some(rt.ty(BuiltinType::Tuple)) {
            return Some(Self::Tuple);
        }
        if class == Some(rt.ty(BuiltinType::List)) {
            return Some(Self::List);
        }
        if class == Some(rt.ty(BuiltinType::Set)) {
            return Some(Self::Set);
        }
        if class == Some(rt.ty(BuiltinType::FrozenSet)) {
            return Some(Self::FrozenSet);
        }
        if class == Some(rt.ty(BuiltinType::Dict)) {
            return Some(Self::Dict);
        }
        match super::calls::builtin_name(rt, callee)? {
            "all" => Some(Self::All),
            "any" => Some(Self::Any),
            "sum" => Some(Self::Sum),
            "min" => Some(Self::Min),
            "max" => Some(Self::Max),
            "sorted" => Some(Self::Sorted),
            _ => None,
        }
    }

    /// True for a consumer that keeps every item and builds its result after the body.
    const fn collects(self) -> bool {
        matches!(
            self,
            Self::Tuple
                | Self::List
                | Self::Join
                | Self::Sorted
                | Self::Set
                | Self::FrozenSet
                | Self::Dict
        )
    }

    /// The [`helpers::CONSUMER_BUILD`] operation that makes this consumer's result, if any.
    const fn build_op(self) -> Option<i64> {
        match self {
            Self::Sorted => Some(helpers::BUILD_SORTED),
            Self::Set => Some(helpers::BUILD_SET),
            Self::FrozenSet => Some(helpers::BUILD_FROZENSET),
            Self::Dict => Some(helpers::BUILD_DICT),
            _ => None,
        }
    }
}

/// The register a consumer call `insn` takes the generator from: B for `CALL`, B + 1 (after
/// the receiver) for `CALL_METHOD`.
const fn generator_slot(insn: &Insn) -> usize {
    if matches!(insn.op, Op::CALL_METHOD) {
        insn.b + 1
    } else {
        insn.b
    }
}

/// A `GET_ITER` (of the loop frame or of an inlined function's frame) that made a fresh
/// iterator, or the `CALL` right before it that made a fresh `enumerate`, `zip` or `reversed`
/// it takes as its own iterator: the state before it, where an exit inside an inlined
/// consumer resumes.
#[derive(Clone)]
pub(super) struct Mark {
    /// Its word offset in its frame's code.
    pc: u32,
    /// The inline depth of its frame.
    depth: usize,
    /// The word offset of its `GET_ITER` (`u32::MAX` while a marked `CALL` waits for it).
    iter_pc: u32,
    /// A marked `CALL`'s result register, until its `GET_ITER`.
    made: Option<usize>,
    /// The slot map before it.
    slots: Vec<IrRef>,
    /// The first IR ref of it.
    ir: IrRef,
    /// The `CALLG` steps recorded before it.
    callgs: u32,
    /// The instruction being recorded is a `CALL` right after it.
    follows: bool,
}

/// A generator the recording left unmade ([`Recorder::defer_generator`]): the next
/// instruction consumes it.
#[derive(Clone)]
pub(super) struct DeferredGen {
    /// The register the interpreter's object is in.
    slot: usize,
    /// The word offset of the consuming instruction.
    consumer_pc: u32,
    /// The generator function.
    function: Value,
    /// Its typed `func` ref.
    function_ref: IrRef,
    /// Its `val` ref (for `gen_new`).
    callee_ref: IrRef,
    /// The arguments (image slots from `first`).
    args: Vec<IrRef>,
    /// The code's first parameter slot.
    first: usize,
}

/// The consumer call being recorded with the generator's body inlined.
pub(super) struct Consumer {
    /// What it does with the items.
    kind: ConsumerKind,
    /// The loop-frame `CALL`.
    call: Insn,
    /// The call's handler state.
    st: St,
    /// The loop frame's driver floor.
    native_sp: *const u8,
    /// The generator.
    deferred: DeferredGen,
    /// The body's frame was entered by the consumer.
    entered: bool,
    /// The join's body was entered without starting a nested driver.
    same_driver: bool,
    /// The running sum.
    acc: Option<IrRef>,
    /// A collecting consumer's items so far (`val` refs; typed `str` for `join`).
    items: Vec<IrRef>,
    /// `sorted`'s items are exact strs (`Some(true)`) or numbers (`Some(false)`), once one
    /// arrived.
    textual: Option<bool>,
    /// `join`'s separator (a typed `str` ref).
    separator: Option<IrRef>,
    /// The call is in an inlined function's frame: a body that cannot be recorded is given
    /// up by [`Recorder::abandon_inner_consumer`], never as a `CALLG` step.
    nested: bool,
    /// The call's result, once the body returned or an item stopped it.
    result: Option<IrRef>,
}

impl Consumer {
    /// The word offset of the consumer's `CALL`.
    pub(super) const fn call_pc(&self) -> u32 {
        self.call.pc
    }

    /// True once the body's frame was entered in the consumer's nested driver.
    pub(super) const fn entered(&self) -> bool {
        self.entered
    }

    /// Join can hand control to a fed generator in the same driver instead of stepping.
    pub(super) const fn is_join(&self) -> bool {
        matches!(self.kind, ConsumerKind::Join)
    }

    /// Its body's `RETURN` itself needs the recorder's `after` callback.
    pub(super) const fn same_driver(&self) -> bool {
        self.same_driver
    }
}

impl Recorder {
    /// Notes the instruction `insn` (of the loop frame or of an inlined function's frame, not
    /// of a generator body) about to be recorded for the consumer pattern:
    /// a `GET_ITER` making a fresh iterator sets the mark, as does a `CALL` making a fresh
    /// `enumerate`, `zip` or `reversed` (kept by the `GET_ITER` of its result right after it);
    /// the generator's `CALL` right after the `GET_ITER` and the consumer's `CALL` keep it,
    /// anything else drops it.
    ///
    /// `st` is the instruction's handler state (the recorder's own is still the previous
    /// instruction's, or none at the first).
    pub(super) fn track_mark(&mut self, insn: &Insn, st: &St) {
        let depth = self.frames.len();
        let keep = match insn.op {
            Op::GET_ITER => {
                if let Some(mark) = &mut self.mark
                    && mark.depth == depth
                    && mark.made == Some(insn.d as usize)
                    && self.last == Some(mark.pc)
                {
                    // The marked call's iterator: an exit runs the call again.
                    mark.made = None;
                    mark.iter_pc = insn.pc;
                    return;
                }
                let source = self.value(insn.d as usize);
                // SAFETY: the running handler's thread is the recording's, its runtime live and
                // only read here, between two instructions.
                let rt = unsafe { objects::Rt::from_thread_ref(st.th) };
                let fresh = matches!(
                    source.kind(),
                    Kind::List | Kind::Tuple | Kind::Str | Kind::Dict
                ) || rt.is_exact(source, BuiltinType::Range);
                self.mark = fresh.then(|| Mark {
                    pc: insn.pc,
                    depth,
                    iter_pc: insn.pc,
                    made: None,
                    slots: self.slots.clone(),
                    ir: self.ir.nins(),
                    callgs: self.callgs,
                    follows: false,
                });
                return;
            }
            Op::CALL | Op::CALL_METHOD if self.deferred_gen.is_some() => true,
            Op::CALL if super::calls::fresh_iterator_call(self, insn) => {
                self.mark = Some(Mark {
                    pc: insn.pc,
                    depth,
                    iter_pc: u32::MAX,
                    made: Some(insn.a),
                    slots: self.slots.clone(),
                    ir: self.ir.nins(),
                    callgs: self.callgs,
                    follows: false,
                });
                return;
            }
            Op::CALL => {
                if let Some(mark) = &mut self.mark
                    && mark.depth == depth
                    && self.last == Some(mark.iter_pc)
                {
                    mark.follows = true;
                    true
                } else {
                    false
                }
            }
            _ => false,
        };
        if !keep {
            self.mark = None;
        }
    }

    /// For the `CALL` `insn` of the exact generator function `callee` (slot `callee_slot`,
    /// guarded) with its `.0` at `window`: true when the generator is left unmade because the
    /// next instruction is a consumer's `CALL` on it right after the mark (A holds `None` in
    /// the slot map until [`Self::begin_consumer`] or [`Self::materialize_deferred`]).
    pub(super) fn defer_generator(
        &mut self,
        insn: &Insn,
        callee_slot: usize,
        callee: Value,
        window: usize,
    ) -> RecResult<bool> {
        let Some(function) = Gc::<Function>::exact(callee) else {
            return Ok(false);
        };
        let code = function.code();
        let Some(mark) = &self.mark else {
            return Ok(false);
        };
        let fresh_arg = self
            .slots
            .get(self.baseslot + window)
            .is_some_and(|&r| r != IrRef::NONE_OPERAND && !r.is_const() && r >= mark.ir);
        // In the loop frame or in inlined function frames (no generator body: the mark's
        // snapshot rebuilds plain frames only).
        let ready = mark.depth == self.frames.len()
            && self
                .frames
                .iter()
                .all(|frame| frame.generator.is_none() && frame.plain_return())
            && self.consumer.is_none()
            && self.run.is_none()
            && self.elided.is_none()
            && mark.follows
            && mark.callgs == self.callgs
            && fresh_arg
            && insn.c == 1
            && GenKind::of(&code) == Some(GenKind::Generator)
            && code.has_flags(compiler::CodeFlags::OPTIMIZED)
            && code.param_count() == 1;
        let Some(next) = decode(self.code, insn.next).filter(|_| ready) else {
            return Ok(false);
        };
        let consumes = next.c == 1
            && generator_slot(&next) == insn.a
            && next.b.checked_sub(2).is_some_and(|slot| {
                ConsumerKind::of(runtime(self), &next, self.value(slot), self.value(next.b))
                    .is_some()
            });
        if !consumes {
            return Ok(false);
        }
        let function_ref = self.get(callee_slot)?;
        let callee_ref = access::value_ref(self, callee_slot)?;
        let arg = access::value_ref(self, window)?;
        self.deferred_gen = Some(DeferredGen {
            slot: insn.a,
            consumer_pc: next.pc,
            function: callee,
            function_ref,
            callee_ref,
            args: vec![arg],
            first: code.param_base(),
        });
        self.set(insn.a, IrRef::NONE);
        Ok(true)
    }

    /// Makes the generator [`Self::defer_generator`] left unmade (`gen_new`, the arguments
    /// stored), its exits resuming before the mark, and puts it in its register.
    pub(super) fn materialize_deferred(&mut self) -> RecResult<()> {
        let Some(deferred) = self.deferred_gen.take() else {
            return Ok(());
        };
        let mark = self
            .mark
            .clone()
            .ok_or(Abort("generator consumer without its mark"))?;
        self.snap_override = Some(self.snapshot_with(mark.pc, mark.slots)?);
        self.needsnap = true;
        let made = self.make_generator(&deferred);
        self.snap_override = None;
        self.needsnap = true;
        made?;
        // The consuming instruction starts after the generator: rolling it back (a raise, a
        // stitch) keeps the object in its register. (In an inlined frame the rollback point
        // stays the loop frame's instruction.)
        if self.frames.is_empty() {
            self.insn_start = self.ir.nins();
            self.insn_slots.clone_from(&self.slots);
        }
        Ok(())
    }

    /// `gen_new` of `deferred`, its arguments stored, into its register.
    fn make_generator(&mut self, deferred: &DeferredGen) -> RecResult<()> {
        let nargs = self.ki64(i64::try_from(deferred.args.len()).unwrap_or(0))?;
        let made = helpers::call(self, helpers::GEN_NEW, &[deferred.callee_ref, nargs])?;
        let missing = self.kval(Value::MISSING)?;
        self.guard(IrOp::NE, made, missing)?;
        let g = self.emit(IrOp::UNBOX, IrType::OBJ.guarded(), made.0, 0)?;
        for (index, &arg) in deferred.args.iter().enumerate() {
            let boxed = self.boxed(arg)?;
            let at = access::gen_slot(self, g, deferred.first + index)?;
            self.emit(IrOp::ASTORE, IrType::NIL, at.0, boxed.0)?;
        }
        self.emit(IrOp::OBAR, IrType::NIL, g.0, 0)?;
        self.set(deferred.slot, g);
        Ok(())
    }

    /// For the consumer `CALL` `insn` of `kind` (callee in slot B-2, the builtin): true when
    /// it consumes the generator [`Self::defer_generator`] left unmade, whose body is then
    /// entered as a frame of slot-map slots (the callee's identity guarded; from here on every
    /// snapshot is the state before the mark).
    pub(super) fn begin_consumer(&mut self, insn: &Insn, kind: ConsumerKind) -> RecResult<bool> {
        let pending = self.deferred_gen.as_ref().is_some_and(|deferred| {
            deferred.consumer_pc == insn.pc && deferred.slot == generator_slot(insn)
        });
        let depth = self.frames.len();
        let Some(mark) = self
            .mark
            .clone()
            .filter(|mark| pending && insn.c == 1 && mark.depth == depth)
        else {
            return Ok(false);
        };
        let nested = depth != 0;
        let Some(function) = Gc::<Function>::exact(
            self.deferred_gen
                .as_ref()
                .map_or(Value::NONE, |deferred| deferred.function),
        ) else {
            return Ok(false);
        };
        let code = function.code();
        let live = live_of(code)?;
        let ret_dst = u16::try_from(insn.a).map_err(|_| Abort("slot out of range"))?;
        self.snap_override = Some(self.snapshot_with(mark.pc, mark.slots)?);
        self.needsnap = true;
        let callee_slot = insn
            .b
            .checked_sub(2)
            .ok_or(Abort("malformed call window"))?;
        let callee = self.value(callee_slot);
        let callee_ref = access::value_ref(self, callee_slot)?;
        super::calls::guard_identity(self, callee_ref, callee)?;
        // `join`'s separator, typed `str` (its kind guarded) in the loop frame.
        let separator = match kind {
            ConsumerKind::Join => Some(self.get(insn.b)?),
            _ => None,
        };
        let deferred = self
            .deferred_gen
            .take()
            .ok_or(Abort("generator consumer without its generator"))?;
        let base_slot = self.baseslot + self.code.framesize() + FRAME_HEADER_SLOTS;
        self.frames.push(InlineFrame {
            base_slot,
            function: deferred.function_ref,
            value: deferred.function,
            ret_pc: insn.pc,
            ret_dst,
            nargs: 0,
            caller_code: self.code,
            caller_live: core::mem::replace(&mut self.live, live),
            caller_baseslot: self.baseslot,
            caller_base: self.cur_base,
            caller_last: self.last.take(),
            instance: None,
            // No object: the body's slots are all in the slot map ([`Self::is_virtual_body`]).
            generator: Some(IrRef::NONE),
            discard: false,
            operator: None,
            seeded: false,
            created: true,
            asend: None,
            context: false,
            task: false,
            iter_call: None,
        });
        self.code = code;
        self.baseslot = base_slot;
        self.cur_base = core::ptr::null_mut();
        self.slots.truncate(base_slot);
        for (index, &arg) in deferred.args.iter().enumerate() {
            self.put(base_slot + deferred.first + index, arg);
        }
        self.consumer = Some(Consumer {
            kind,
            call: *insn,
            st: self.st,
            native_sp: self.native_sp,
            deferred,
            entered: false,
            same_driver: false,
            acc: None,
            items: Vec::new(),
            textual: None,
            separator,
            nested,
            result: None,
        });
        Ok(true)
    }

    /// True when the current frame is an inlined consumer's body without an object.
    pub(super) fn is_virtual_body(&self) -> bool {
        self.frames
            .last()
            .is_some_and(|frame| frame.generator == Some(IrRef::NONE))
    }

    /// True while the consumer's body is the frame being recorded.
    pub(super) fn consuming(&self) -> bool {
        self.consumer
            .as_ref()
            .is_some_and(|consumer| consumer.entered)
            && self.is_virtual_body()
    }

    /// The first instruction of the consumer's generator, run by the consumer's nested driver
    /// while its `CALL` is the instruction being recorded: the call's state is set aside and
    /// the body is recorded from here (true). False for anything else under the call.
    ///
    /// # Safety
    /// `st` is a running handler's state on the recording's thread.
    pub(super) unsafe fn enter_consumer(&mut self, st: &St) -> bool {
        let Some(consumer) = &self.consumer else {
            return false;
        };
        if consumer.entered || self.insn.is_none_or(|insn| insn.pc != consumer.call.pc) {
            return false;
        }
        // The interpreter frame of the call: the consumer frame's caller.
        let caller = self
            .frames
            .last()
            .map_or(self.frame_base, |frame| frame.caller_base);
        // SAFETY: caller contract: the running frame's header is complete, its slot 0 is its
        // object when it runs resumable code; the call's frame is live.
        let (flags, own) = unsafe {
            let info = vm::frame::header(st.base, abi::INFO_SLOT);
            (
                abi::FrameInfo::from_value(info).flags(),
                st.base.read() == *caller.add(generator_slot(&consumer.call)),
            )
        };
        if !own || flags & INFO_FEED_RESUMER == 0 {
            return false;
        }
        // SAFETY: caller contract; only plain fields are read.
        let sp = unsafe { VmThread::from_thread(st.th) }.driver_native_sp();
        if let Some(consumer) = &mut self.consumer {
            consumer.entered = true;
            consumer.same_driver = flags & vm::generator::INFO_JOIN_RESUMER != 0;
        }
        self.native_sp = sp;
        self.cur_base = st.base;
        self.insn = None;
        self.nested = 0;
        true
    }

    /// `YIELD A, B` of the consumer's body: the consumer's step on the item in A (its kind
    /// guarded): a test that goes on puts `None` in B (the resume's sent value), one that stops
    /// is the call's result; a sum adds it.
    pub(super) fn consumer_yield(&mut self, insn: &Insn) -> RecResult<()> {
        let kind = self.consumer.as_ref().ok_or(Abort("no consumer"))?.kind;
        let value = self.value(insn.a);
        if kind.collects() {
            return self.collect_item(insn, kind, value);
        }
        let item = self.get(insn.a)?;
        match kind {
            ConsumerKind::All | ConsumerKind::Any => {
                let truth = match value.kind() {
                    Kind::Bool => value.as_bool(),
                    Kind::None => false,
                    Kind::Int => {
                        let truth = value.as_int() != 0;
                        let zero = self.kint(0)?;
                        let op = if truth { IrOp::NE } else { IrOp::EQ };
                        self.guard(op, item, zero)?;
                        truth
                    }
                    _ => return Err(Abort("consumer item needs its truth protocol")),
                };
                if truth == (kind == ConsumerKind::Any) {
                    let result = self.constant(Value::from_bool(truth))?;
                    if let Some(consumer) = &mut self.consumer {
                        consumer.result = Some(result);
                    }
                    return Ok(());
                }
            }
            ConsumerKind::Sum => {
                let acc = self.consumer.as_ref().and_then(|consumer| consumer.acc);
                let t = self.ir().ty(item).base();
                let sum = match (value.kind(), acc) {
                    (Kind::Int | Kind::Float, None) => item,
                    (Kind::Int, Some(acc)) if t == IrType::INT && self.ty(acc).base() == t => {
                        self.emit(IrOp::ADDOV, IrType::INT.guarded(), acc.0, item.0)?
                    }
                    (Kind::Float, Some(acc)) if t == IrType::FLT && self.ty(acc).base() == t => {
                        self.emit(IrOp::ADD, IrType::FLT, acc.0, item.0)?
                    }
                    _ => return Err(Abort("consumer items of another kind")),
                };
                if let Some(consumer) = &mut self.consumer {
                    consumer.acc = Some(sum);
                }
            }
            ConsumerKind::Min | ConsumerKind::Max => {
                let acc = self.consumer.as_ref().and_then(|consumer| consumer.acc);
                let t = self.ir().ty(item).base();
                let op = if kind == ConsumerKind::Min {
                    IrOp::MIN
                } else {
                    IrOp::MAX
                };
                // `item < best` / `item > best`: the first of equal items stays.
                let best = match (value.kind(), acc) {
                    (Kind::Int | Kind::Float, None) => item,
                    (Kind::Int, Some(acc)) if t == IrType::INT && self.ty(acc).base() == t => {
                        self.emit(op, t, acc.0, item.0)?
                    }
                    (Kind::Float, Some(acc)) if t == IrType::FLT && self.ty(acc).base() == t => {
                        self.emit(op, t, acc.0, item.0)?
                    }
                    _ => return Err(Abort("consumer items of another kind")),
                };
                if let Some(consumer) = &mut self.consumer {
                    consumer.acc = Some(best);
                }
            }
            ConsumerKind::Tuple
            | ConsumerKind::List
            | ConsumerKind::Join
            | ConsumerKind::Sorted
            | ConsumerKind::Set
            | ConsumerKind::FrozenSet
            | ConsumerKind::Dict => {
                return Err(Abort("collecting consumer"));
            }
        }
        self.set(insn.b, IrRef::NONE);
        Ok(())
    }

    /// The `YIELD` of a collecting consumer's body: the item kept (`join`: an exact str, its
    /// kind guarded, at most [`helpers::JOIN_MAX`] of them; else at most [`COLLECT_MAX`]
    /// values, for `sorted`, `set`, `frozenset` and `dict` items that build without Python, as
    /// [`helpers::CONSUMER_BUILD`] checks again), `None` to B.
    fn collect_item(&mut self, insn: &Insn, kind: ConsumerKind, value: Value) -> RecResult<()> {
        let plain = match kind {
            ConsumerKind::Sorted => {
                let textual = Gc::<Str>::exact(value).is_some();
                let number = value.is_int_or_bool() || value.is_float();
                let first = self.consumer.as_ref().and_then(|consumer| consumer.textual);
                if let Some(consumer) = &mut self.consumer {
                    consumer.textual = Some(textual);
                }
                (textual || number) && first.is_none_or(|first| first == textual)
            }
            ConsumerKind::Set | ConsumerKind::FrozenSet => helpers::plain_key(value),
            ConsumerKind::Dict => helpers::plain_pair(value),
            _ => true,
        };
        if !plain {
            return Err(Abort("consumer item needs Python"));
        }
        let (item, limit) = if kind == ConsumerKind::Join {
            if Gc::<Str>::exact(value).is_none() {
                return Err(Abort("join item is not a str"));
            }
            (self.get(insn.a)?, helpers::JOIN_MAX)
        } else {
            (access::value_ref(self, insn.a)?, COLLECT_MAX)
        };
        let consumer = self.consumer.as_mut().ok_or(Abort("no consumer"))?;
        if consumer.items.len() == limit {
            return Err(Abort("consumer collects too many items"));
        }
        consumer.items.push(item);
        self.set(insn.b, IrRef::NONE);
        Ok(())
    }

    /// `RETURN` of the consumer's body (its loop ran out): the call's result.
    pub(super) fn consumer_return(&mut self) -> RecResult<()> {
        let consumer = self.consumer.as_ref().ok_or(Abort("no consumer"))?;
        let (kind, acc) = (consumer.kind, consumer.acc);
        let result = match kind {
            ConsumerKind::All => self.constant(Value::TRUE)?,
            ConsumerKind::Any => self.constant(Value::FALSE)?,
            // `sum` of nothing is 0; an int sum starts at 0, a float sum at 0 + the first.
            ConsumerKind::Sum => match acc {
                Some(acc) => acc,
                None => self.kint(0)?,
            },
            ConsumerKind::Min | ConsumerKind::Max => acc.ok_or(Abort("min/max of nothing"))?,
            // Built after the body's frame is left ([`Self::finish_consumer`]).
            ConsumerKind::Tuple
            | ConsumerKind::List
            | ConsumerKind::Join
            | ConsumerKind::Sorted
            | ConsumerKind::Set
            | ConsumerKind::FrozenSet
            | ConsumerKind::Dict => IrRef::NONE,
        };
        if let Some(consumer) = &mut self.consumer {
            consumer.result = Some(result);
        }
        Ok(())
    }

    /// True when the consumer's body produced the call's result.
    pub(super) fn consumer_finished(&self) -> bool {
        self.consumer
            .as_ref()
            .is_some_and(|consumer| consumer.result.is_some())
    }

    /// Leaves the consumer's body with its result: the loop frame's state, the call as the
    /// instruction being recorded again (its `after` sees it complete) with the result in A.
    pub(super) fn finish_consumer(&mut self) -> RecResult<()> {
        let consumer = self.consumer.take().ok_or(Abort("no consumer"))?;
        let result = consumer.result.ok_or(Abort("consumer without a result"))?;
        let frame = self.frames.pop().ok_or(Abort("loop frame left"))?;
        self.code = frame.caller_code;
        self.live = frame.caller_live;
        self.baseslot = frame.caller_baseslot;
        self.cur_base = frame.caller_base;
        self.last = frame.caller_last;
        self.slots.truncate(frame.base_slot);
        // A collecting consumer's result is built in the loop frame, still under the mark's
        // snapshot: an exit (the allocation's, a refused join) runs the expression again.
        let result = if consumer.kind.collects() {
            self.collected(&consumer)?
        } else {
            result
        };
        self.snap_override = None;
        self.restore_call(&consumer);
        self.set(consumer.call.a, result);
        self.mark = None;
        Ok(())
    }

    /// The result of the collecting consumer `consumer` from its items: a `NEWTUPLE` or
    /// `NEWLIST` (sunk unless it escapes), or for `join` the `str_join_items` helper on one to
    /// three items (`UNBOUND` guarded) or `str_join` on their tuple (`MISSING` guarded).
    fn collected(&mut self, consumer: &Consumer) -> RecResult<IrRef> {
        // The allocation's snapshot starts at it (nothing between them changes state).
        self.needsnap = true;
        let items = &consumer.items;
        if let Some(op) = consumer.kind.build_op() {
            let tuple = access::new_tuple(self, items)?;
            let op = self.ki64(op)?;
            let made = helpers::call(self, helpers::CONSUMER_BUILD, &[op, tuple])?;
            let missing = self.kval(Value::MISSING)?;
            self.guard(IrOp::NE, made, missing)?;
            return Ok(made);
        }
        match consumer.kind {
            ConsumerKind::Tuple => access::new_tuple(self, items),
            ConsumerKind::List => access::new_list(self, items),
            _ => {
                let separator = consumer
                    .separator
                    .ok_or(Abort("join without its separator"))?;
                if (1..=3).contains(&items.len()) {
                    let none = self.kval(Value::NONE)?;
                    let mut refs = [none; 3];
                    for (target, &item) in refs.iter_mut().zip(items) {
                        *target = item;
                    }
                    let count = self.ki64(i64::try_from(items.len()).unwrap_or(0))?;
                    let [i0, i1, i2] = refs;
                    let joined = helpers::call(
                        self,
                        helpers::STR_JOIN_ITEMS,
                        &[separator, count, i0, i1, i2],
                    )?;
                    let unbound = self.kval(Value::UNBOUND)?;
                    self.guard(IrOp::NE, joined, unbound)?;
                    return Ok(joined);
                }
                let tuple = access::new_tuple(self, items)?;
                let joined = helpers::call(self, helpers::STR_JOIN, &[separator, tuple])?;
                let missing = self.kval(Value::MISSING)?;
                self.guard(IrOp::NE, joined, missing)?;
                Ok(joined)
            }
        }
    }

    /// The consumer's `CALL` as the instruction being recorded again.
    const fn restore_call(&mut self, consumer: &Consumer) {
        self.native_sp = consumer.native_sp;
        self.insn = Some(consumer.call);
        self.st = consumer.st;
        self.pc = consumer.call.pc;
        self.needsnap = true;
        self.pending = Pending::Done;
        self.generic = false;
        self.scratch = Scratch::EMPTY;
        self.nested = 0;
    }

    /// Rolls an unsupported consumer back to its call. The generator is made before the
    /// call (with exits resuming at the mark), so it can be handed to a stitch or `CALLG`.
    pub(super) fn rewind_consumer(&mut self) -> RecResult<Insn> {
        if self
            .consumer
            .as_ref()
            .is_some_and(|consumer| consumer.nested)
        {
            // No `CALLG` below the loop frame.
            return Err(Abort("consumer in an inlined frame"));
        }
        let consumer = self.consumer.take().ok_or(Abort("no consumer"))?;
        if let Some(outer) = core::mem::take(&mut self.frames).into_iter().next() {
            self.code = outer.caller_code;
            self.live = outer.caller_live;
            self.baseslot = outer.caller_baseslot;
            self.cur_base = outer.caller_base;
            self.last = outer.caller_last;
        }
        self.ir.rollback(self.insn_start);
        self.slots.clone_from(&self.insn_slots);
        self.snap_override = None;
        self.restore_call(&consumer);
        self.deferred_gen = Some(consumer.deferred);
        self.materialize_deferred()?;
        self.mark = None;
        Ok(consumer.call)
    }

    /// Gives the consumer back to `CALLG`, which runs the call and its nested driver.
    pub(super) fn abandon_consumer(&mut self) -> RecResult<()> {
        let call = self.rewind_consumer()?;
        generic::callg(self, &call)
    }

    /// True when the consumer being recorded is a call of an inlined function's frame.
    pub(super) fn consumer_nested(&self) -> bool {
        self.consumer
            .as_ref()
            .is_some_and(|consumer| consumer.nested)
    }

    /// Gives up the consumer of an inlined function's frame whose body cannot be recorded:
    /// its frame (and any frame above it) dropped, the IR and the slot map back to the mark,
    /// whose word offset is returned: the recording then ends with a call link, a stitch
    /// before the loop frame's call, or at the mark ([`Recorder::fall_back`]).
    pub(super) fn abandon_inner_consumer(&mut self) -> RecResult<u32> {
        let consumer = self.consumer.take().ok_or(Abort("no consumer"))?;
        let index = self
            .frames
            .iter()
            .position(|frame| frame.generator == Some(IrRef::NONE))
            .ok_or(Abort("no consumer frame"))?;
        let frame = self
            .frames
            .drain(index..)
            .next()
            .ok_or(Abort("no consumer frame"))?;
        self.code = frame.caller_code;
        self.live = frame.caller_live;
        self.baseslot = frame.caller_baseslot;
        self.cur_base = frame.caller_base;
        self.last = frame.caller_last;
        let mark = self.mark.take().ok_or(Abort("consumer without its mark"))?;
        self.ir.rollback(mark.ir);
        self.slots = mark.slots;
        self.snap_override = None;
        self.deferred_gen = None;
        self.restore_call(&consumer);
        Ok(mark.pc)
    }
}
