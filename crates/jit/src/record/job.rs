//! Job-ending trace tails (docs/contracts/jit.md §15.1): a trace whose root frame is a JS
//! coroutine's plain job frame ends the job at that frame's own `await` or `return` with one
//! helper call and leaves through [`Link::JobEnd`], straight into the next job's trace
//! when the helper could activate it, instead of exiting for the job driver
//! (`vm::generator::run_job_traces`) to end the job and enter the next.

use abi::{FrameInfo, INFO_SLOT, Op, Value};
use compiler::opflags::YIELD_JS_AWAIT;
use objects::{Gc, Type};
use vm::VmThread;
use vm::generator::{AnyGen, FINALIZER_REGISTERED, GenKind, INFO_JOB_RESUMER, JS_BODY};

use super::{Abort, Insn, Link, RecResult, Recorder, access, frame_slots, full, sink};
use crate::helpers::natives::{JS_JOB_AWAITS, JS_JOB_RETURNS};
use crate::ir::{Field, IrOp, IrRef, IrType};

impl Recorder {
    /// The coroutine of the root frame when this records a continuation root (the trace the
    /// job driver enters at a resume point; a loop or entry trace of the same code is
    /// entered by anchors and baseline code, for which the helpers decline) and the
    /// recording runs it as a plain job frame of the job driver with no frame object: the
    /// frames whose job the helpers end (`vm::generator::traced_job_awaits`, which checks
    /// the same again at run time, when the trace may run under another resumer). Only the
    /// arm64 backend has the tail.
    fn job_coroutine(&self) -> Option<AnyGen> {
        if !cfg!(target_arch = "aarch64") || !self.js_async_continuation() {
            return None;
        }
        // SAFETY: the root frame is live under the recording, a `GEN` frame of resumable code.
        let (info, object) = unsafe {
            (
                FrameInfo::from_value(vm::frame::header(self.frame_base, INFO_SLOT)),
                vm::generator::running(self.frame_base),
            )
        };
        (info.flags() == vm::frame::INFO_NATIVE_RESUMER | INFO_JOB_RESUMER
            && object.kind() == GenKind::Coroutine
            && object.frame().is_none())
        .then_some(object)
    }

    /// The realm's exact `Promise` type when `value` is an instance of it.
    fn exact_promise(&self, value: Value) -> Option<Gc<Type>> {
        let rt = access::runtime(self);
        vm::jit_api::exact_promise_type(rt)
            .filter(|class| value.is_heap() && rt.type_of(value).as_ptr() == class.as_ptr())
    }

    /// The root frame's own plain `await` (`insn`, a narrow `YIELD … JS_AWAIT`) in a job
    /// frame, as the job driver's `suspend_job` does it: the operand is guarded an exact
    /// promise, the coroutine one without a frame object whose image holds the live slots,
    /// the live slots are stored into the image, and `JS_JOB_AWAITS` subscribes the await,
    /// suspends the object and finds what follows, or declines before any effect of its
    /// own (the guard's exit is the `YIELD`, which the interpreter then runs: the image
    /// stores are dead, as an image's slots are while its object runs). The trace ends
    /// there ([`Link::JobEnd`]) and the resume point is a stitch point. False, with
    /// nothing recorded, for an await this does not cover.
    pub(super) fn job_await(&mut self, insn: &Insn) -> RecResult<bool> {
        let Some(object) = self.job_coroutine() else {
            return Ok(false);
        };
        let Some(class) = self.exact_promise(self.value(insn.a)) else {
            return Ok(false);
        };
        if insn.c as u32 != YIELD_JS_AWAIT
            || insn.next != insn.pc + 1
            || self.fused.is_some()
            || object.flags() & (FINALIZER_REGISTERED | JS_BODY) == 0
        {
            return Ok(false);
        }
        // The guards exit to the `YIELD` itself.
        self.pc = insn.pc;
        self.needsnap = true;
        let promise =
            access::heap_ref(self, insn.a)?.ok_or(Abort("promise without a heap ref"))?;
        access::guard_type_is(self, promise, class)?;
        let promise = self.boxed(promise)?;
        let g = access::heap_ref(self, 0)?.ok_or(Abort("job frame without its coroutine"))?;
        // No frame object: with one, a suspension also clears the image's stale slots, and a
        // declined helper would leave the stores below visible in it.
        let frame = self.emit(IrOp::FLOAD, IrType::VAL, g.0, Field::GenFrame as u16)?;
        let none = self.kval(Value::NONE)?;
        self.guard(IrOp::EQ, frame, none)?;
        let image_top = self.code.live_top(insn.pc).min(self.code.framesize());
        let top = u32::try_from(image_top).map_err(|_| Abort("slot out of range"))?;
        // A smaller image suspends in the interpreter, which grows it and notes the size.
        let capacity = self.emit(IrOp::FLOAD, IrType::U32, g.0, Field::GenImageCapacity as u16)?;
        let needed = full(self.ir.k32(IrType::U32, top))?;
        self.guard(IrOp::UGE, capacity, needed)?;
        // Every guard precedes the first store: an exit never leaves the image half written.
        let mut live = Vec::with_capacity(image_top);
        for slot in 0..image_top {
            let value = self.get_val(slot)?;
            live.push(self.boxed(value)?);
        }
        for (slot, value) in live.into_iter().enumerate() {
            let at = access::gen_slot(self, g, slot)?;
            self.emit(IrOp::ASTORE, IrType::NIL, at.0, value.0)?;
        }
        self.emit(IrOp::OBAR, IrType::NIL, g.0, 0)?;
        let pc = access::kptr(self, self.code.at(insn.pc).addr())?;
        let top = self.ki64(i64::from(top))?;
        let ended = crate::helpers::call(self, JS_JOB_AWAITS, &[promise, pc, top])?;
        // A loop header's own anchor takes over at the resume point.
        let cont = (!self.code.loops().contains(&insn.next)).then_some(insn.next);
        self.close_job(ended, cont)?;
        Ok(true)
    }

    /// The root frame's `RETURN`/`RETURN_NONE` (`insn`) in a job frame, as the job driver's
    /// return path does it for a value that is no object: `JS_JOB_RETURNS` fulfills the
    /// driver promise, finishes the coroutine and finds what follows, or declines before
    /// any effect (the guard's exit is the `RETURN`), and the trace ends there
    /// ([`Link::JobEnd`]). False, with nothing recorded, for a return this does not cover.
    pub(super) fn job_return(&mut self, insn: &Insn) -> RecResult<bool> {
        if self.job_coroutine().is_none() {
            return Ok(false);
        }
        if insn.op == Op::RETURN {
            let value = self.value(insn.a);
            // SAFETY: the recording's thread; only read.
            let vm = unsafe { VmThread::from_thread(self.st.th) };
            // (A promise is adopted quietly, yet settles nothing by itself.)
            if self.exact_promise(value).is_some() || !vm::jit_api::returns_quietly(vm, value) {
                return Ok(false);
            }
        }
        // The guard exits to the `RETURN` itself.
        self.pc = insn.pc;
        self.needsnap = true;
        let value = if insn.op == Op::RETURN {
            let value = self.get_val(insn.a)?;
            self.boxed(value)?
        } else {
            self.kval(Value::NONE)?
        };
        let ended = crate::helpers::call(self, JS_JOB_RETURNS, &[value])?;
        self.close_job(ended, None)?;
        Ok(true)
    }

    /// Closes the trace after the job-ending helper call `ended` with [`Link::JobEnd`]: the
    /// last snapshot is the helper's decline, the state before the instruction; past its
    /// guard the job is over, no slot is written back, and `ended` is where the tail goes
    /// on. `cont` is the stitch point where the next job of the coroutine resumes.
    fn close_job(&mut self, ended: IrRef, cont: Option<u32>) -> RecResult<()> {
        // As `guard_accepted`, for a helper whose decline is 0: no side trace grows at the
        // exit, which would record the same call. The guard is the trace's last
        // instruction: the tail branches to the address it tested.
        let declined = self.ki64(0)?;
        self.take_snapshot(self.pc, crate::ir::snap::SNAP_DECLINED)?;
        self.needsnap = false;
        self.guard(IrOp::NE, ended, declined)?;
        // SAFETY: the loop frame is live and has `framesize` slots.
        self.exit_slots = unsafe { frame_slots(self.frame_base, self.code.framesize()) };
        self.link = Link::JobEnd(cont);
        self.finish_arithmetic();
        self.pair_operations();
        if sink::ENABLED && !self.knobs.nosink {
            sink::sink(&mut self.ir);
        }
        self.plain = Some(self.ir.clone());
        Ok(())
    }
}
