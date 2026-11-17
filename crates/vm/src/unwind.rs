//! The unwinder (PLAN.md §2.5 "Exceptions"; codegen.md §1.2, §1.3): from a pending
//! exception at a published PC to the handler that takes it, or out of the driver.
//!
//! **Entry.** A body that returns `Ctl::Raise` has made an exception pending through a slow
//! path, which published `th.pc` (the raising instruction) and `th.base` (its frame). Both
//! drivers then call [`unwind`] with the body's `St`; `RERAISE` calls [`reraise`] instead.
//!
//! **Per frame**, starting with the raising one:
//!
//! 1. *Record.* The exception is materialised (a lazily raised builtin exception becomes an
//!    instance only here, when Python code can see it). If it is not the exception this
//!    thread last chained (a fresh raise, not one propagating from a callee), its
//!    `__context__` becomes `sys.exception()` with CPython's cycle breaking. A traceback
//!    entry `(function, pc)` is prepended to its `__traceback__` ([`crate::traceback`]).
//!    `RERAISE` skips this step for its own frame.
//! 2. *Look up* the faulting PC in the code's exception table (binary search over the sorted,
//!    flattened regions). On a hit the exception is stored in the region's `exc_dst`
//!    register, the pending state is cleared and execution continues at the handler
//!    (`Ctl::Next`); no other register changes.
//! 3. *Pop* the frame (uncounting it from the recursion depth) and continue by its kind:
//!    - `PY`: in the caller, with faulting PC `ret - 1` (inside the call instruction, so the
//!      caller's table and position runs see the call);
//!    - `CONT`: as `PY` (no continuation runs on the exception path; the faulting PC is
//!      [`dunder::caller_pc`], the instruction's start when its last word is a jump
//!      displacement). An `AttributeError` leaving a `__getattr__` frame (`CONT_GETATTR`,
//!      `CONT_METHOD_ATTR`) first gets the kept object and name as `obj`/`name` when it has
//!      neither (CPython's `set_attribute_error_context`). A
//!      `StopIteration` (or subclass) leaving a `CONT_NEXT` frame (`__next__` of a `for`
//!      loop, [`crate::dunder`]) is the end of the loop: it is cleared and the caller
//!      continues after its `ITER_NEXT`, as CPython's `FOR_ITER` does when `tp_iternext`
//!      raised it. The traceback entry of the `__next__` frame was already recorded (CPython
//!      records it too); the caller gets none;
//!    - `ENTRY`: leave the driver with `ERR`; the Rust caller sees the exception pending;
//!    - `GEN`: finish the generator (PEP 479: a `StopIteration`, or in an async generator a
//!      `StopAsyncIteration`, becomes `RuntimeError: … raised StopIteration` with the
//!      original as cause and context), then continue in a Python resumer (`SEND`) like a
//!      `PY` frame or leave the driver for a Rust resumer.
//!
//! **Tracing** (`sys.settrace`/`sys.monitoring`, [`crate::trace`]): when tracing is active,
//! every frame reports the exception after step 1 (`on_raise`, which may replace it), a
//! handler that takes it (`on_handled`; a callback that raises makes the frame unwind the new
//! exception from the same PC) and a frame it leaves before step 3 (`on_unwind`).
//!
//! The unwinder returns `Ctl::Raise` only when materialising the exception raised a new one
//! that replaced it; the drivers then run it again.

use abi::{
    CALLER_BASE_SLOT, CallerBase, Ctl, FRAME_HEADER_SLOTS, FUNC_SLOT, FrameInfo, FrameKind,
    FrameRet, INFO_SLOT, RET_SLOT, St, Value,
};
use objects::{Exc, Name, Rt, exceptions};

use crate::code::running_code;
use crate::dunder;
use crate::frame::{
    self, CONT_GETATTR, CONT_ID_MASK, CONT_METHOD_ATTR, CONT_NEXT, INFO_NATIVE_RESUMER, header,
    kbase_of,
};
use crate::generator::{self, AnyGen, GenKind};
use crate::operand::Operands;
use crate::slow::publish;
use crate::state::VmThread;
use crate::traceback::{self, exception_field, set_exception_field};

/// Whether step 1 runs for the frame where unwinding starts.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Record {
    /// Record a traceback entry (and chain the context of a fresh exception).
    Here,
    /// The exception was re-raised by `RERAISE`: no new entry, no context change.
    Skip,
}

/// Unwinds a pending exception.
///
/// Unwinds the pending exception raised at `th.pc` in the frame at `st.base` (see the
/// module docs). Returns `Ctl::Next` with `st` at a handler, `Ctl::Exit(ERR)` when the
/// exception leaves the driver, or `Ctl::Raise` to be run again.
///
/// # Safety
/// `st` is a running handler's state; an exception is pending and `th.pc`/`th.base` were
/// published for the frame at `st.base`.
#[cold]
#[inline(never)]
pub unsafe fn unwind(st: &mut St) -> Ctl {
    // SAFETY: caller contract.
    unsafe { unwind_frames(st, Record::Here) }
}

/// Reraises an exception.
///
/// `RERAISE`: raises `exception` (an instance) again from the current instruction without
/// a new traceback entry and without touching its `__context__` (codegen.md §1.5.9), then
/// unwinds. The handler returns what this returns.
///
/// # Safety
/// Handler-body contract ([`crate::ops`]).
pub unsafe fn reraise(st: &mut St, o: impl Operands, exception: Value) -> Ctl {
    // SAFETY: handler-body contract: `st.th` is the running thread.
    unsafe { publish(st, o) };
    // SAFETY: as above; nothing else borrows the state during the call.
    let vm = unsafe { VmThread::from_thread(st.th) };
    let _ = vm.raise_propagating(exception);
    // SAFETY: the exception is pending and `pc`/`base` are published.
    unsafe { unwind_frames(st, Record::Skip) }
}

/// Raises `exception` from frames a JIT trace inlined and takes it to the handler of the
/// trace's own frame, as `RAISE` and the unwinder do when those frames are on the stack.
///
/// `frames` lists `(function, pc)` innermost first: the raising frame at its `RAISE`, each
/// caller at its call, and last the trace's frame at its call, which a handler covers (the
/// caller checked that no other frame has one). The exception is chained to the handled one
/// (CPython's implicit chaining) and gets one traceback entry per frame, then the handler
/// takes it: the returned value goes to the handler's `exc_dst`. `None`, with nothing done,
/// when that cannot be done without the frames: tracing is active (its hooks see each frame),
/// or the exception is a `NameError`, whose first traceback entry reads its frame's locals.
pub fn raise_through(
    vm: &mut VmThread,
    exception: Value,
    frames: &[(Value, u32)],
) -> Option<Value> {
    let name_error = vm.rt.ty(objects::BuiltinType::NameError);
    if vm.trace.active() || objects::mro::is_subtype(vm.rt.type_of(exception), name_error) {
        return None;
    }
    let _ = vm.rt.raise_value(exception);
    for &(function, pc) in frames {
        // SAFETY: the frame base is read only for a `NameError`'s first entry, excluded above.
        unsafe { annotate(vm, function, pc, core::ptr::null_mut()) };
    }
    let exception = vm.rt.exception_value();
    vm.rt.clear_exception();
    vm.set_last_annotated(Value::NONE);
    Some(exception)
}

/// The unwinding loop.
///
/// # Safety
/// As [`unwind`].
unsafe fn unwind_frames(st: &mut St, mut record: Record) -> Ctl {
    let th = st.th;
    loop {
        // SAFETY: `th` is the running thread; nothing else borrows its state here.
        let vm = unsafe { VmThread::from_thread(th) };
        // SAFETY: `st.kbase` belongs to the frame at `st.base`.
        let code = unsafe { running_code(st) };
        // SAFETY: the published PC belongs to the running frame's code.
        let pc = unsafe { code.pc_of((*th).pc) };
        if record == Record::Here {
            // SAFETY: the frame's function word is a function.
            let function = unsafe { header(st.base, FUNC_SLOT) };
            // SAFETY: `st.base` is the live frame running `function` (published above).
            unsafe { annotate(vm, function, pc, st.base) };
        }
        if vm.trace.active() {
            crate::trace::on_raise(vm, st.base, pc, record == Record::Skip);
        }
        // SAFETY: as above; the trace hook may have run Python, which leaves the state alone.
        let vm = unsafe { VmThread::from_thread(th) };
        if let Some(entry) = code.handler_at(pc) {
            if vm.trace.active() && !crate::trace::on_handled(vm, st.base, pc) {
                // The callback raised: unwind its exception from the same PC.
                record = Record::Here;
                continue;
            }
            let exception = vm.rt.exception_value();
            vm.rt.clear_exception();
            vm.set_last_annotated(Value::NONE);
            // SAFETY: `exc_dst` is a verified register; `target` an instruction start.
            unsafe { st.w(entry.exc_dst as usize, exception) };
            st.pc = code.at(entry.target);
            return Ctl::Next;
        }
        record = Record::Here;
        if vm.trace.active() {
            crate::trace::on_unwind(vm, st.base, pc);
        }
        // SAFETY: as above.
        let vm = unsafe { VmThread::from_thread(th) };
        // A frame with a frame object hands its slots over before it is popped (PEP 667).
        // SAFETY: `st.base` is the published frame being popped, still intact.
        unsafe { crate::traceback::release_frame_object(vm, st.base) };
        // SAFETY: every frame has its header words; `th` is the running thread.
        let (ret, caller, info) = unsafe {
            frame::pop_depth(&mut *th);
            (
                FrameRet::from_value(header(st.base, RET_SLOT)),
                CallerBase::from_value(header(st.base, CALLER_BASE_SLOT)).base(),
                FrameInfo::from_value(header(st.base, INFO_SLOT)),
            )
        };
        match ret.kind() {
            FrameKind::Py => {}
            // A CONT frame's continuation never runs on the exception path; a `for` loop's
            // `__next__` ending with `StopIteration` ends the loop.
            FrameKind::Cont => {
                let id = info.flags() & CONT_ID_MASK;
                if (id == CONT_GETATTR || id == CONT_METHOD_ATTR)
                    && vm.rt.pending_matches(Exc::AttributeError)
                {
                    // CPython's `set_attribute_error_context` on the failed `obj.name`: the
                    // frame keeps the object and the name in its two saved words.
                    // SAFETY: a getattr frame's saved words lie just below its header.
                    let (object, name) = unsafe {
                        let saved = st.base.sub(FRAME_HEADER_SLOTS + 2);
                        (saved.read(), saved.add(1).read())
                    };
                    let exception = vm.rt.exception_value();
                    exceptions::set_attribute_error_context(&vm.rt, exception, name, object);
                }
                if id == CONT_NEXT && vm.rt.pending_matches(Exc::StopIteration) {
                    vm.rt.clear_exception();
                    vm.set_last_annotated(Value::NONE);
                    // SAFETY: the caller is a live frame; `ret` is just past its `ITER_NEXT`
                    // (X word included), where exhaustion continues.
                    unsafe {
                        st.base = caller;
                        st.kbase = kbase_of(caller);
                        st.pc = ret.pc();
                        (*th).base = caller;
                        (*th).pc = dunder::caller_pc(ret, info.flags());
                    }
                    return Ctl::Next;
                }
                // SAFETY: the caller is a live frame.
                unsafe {
                    st.base = caller;
                    st.kbase = kbase_of(caller);
                    (*th).base = caller;
                    (*th).pc = dunder::caller_pc(ret, info.flags());
                }
                continue;
            }
            FrameKind::Entry => return Ctl::Exit(Value::ERR.to_bits()),
            FrameKind::Gen => {
                // SAFETY: a GEN frame runs resumable code, whose slot 0 is its object.
                let object = unsafe { generator::running(st.base) };
                finish_generator(vm, object);
                if info.flags() & INFO_NATIVE_RESUMER != 0 {
                    return Ctl::Exit(Value::ERR.to_bits());
                }
            }
        }
        // SAFETY: the caller is a live frame with a function; `ret` points just past the
        // call (or `SEND`) instruction in its code.
        unsafe {
            st.base = caller;
            st.kbase = kbase_of(caller);
            (*th).base = caller;
            (*th).pc = ret.pc().sub(1);
        }
    }
}

/// Step 1 of the module docs for the pending exception in the frame at `base` running
/// `function` at word offset `pc`. Never fails: an error while recording leaves the
/// exception without that entry.
///
/// # Safety
/// `base` is the live frame running `function`; it may be null when the pending exception is
/// no `NameError` (`traceback::new_entry_at` reads it only for a `NameError`'s first entry).
unsafe fn annotate(vm: &mut VmThread, function: Value, pc: u32, base: *mut Value) {
    let exception = vm.rt.exception_value();
    if exception != vm.last_annotated() {
        let handled = vm.handled_exception();
        chain_context(&mut vm.rt, handled, exception);
        vm.set_last_annotated(exception);
    }
    let recorded = exception_field(&mut vm.rt, exception, Name::Traceback)
        .and_then(|previous| {
            // SAFETY: base is the live frame running function (unwind_frames publishes it).
            unsafe { traceback::new_entry_at(vm, previous, function, pc, base) }
        })
        .and_then(|entry| set_exception_field(&mut vm.rt, exception, Name::Traceback, entry));
    if recorded.is_err() {
        vm.rt.clear_exception();
        let _ = vm.rt.raise_value(exception);
    }
}

/// Implicit chaining (CPython's `_PyErr_SetObject`): `exception.__context__ = handled`
/// unless they are the same object, first cutting `exception` out of `handled`'s context
/// chain so no cycle forms (Floyd's algorithm stops on pre-existing cycles).
fn chain_context(rt: &mut Rt, handled: Value, exception: Value) {
    if handled.is_none() || handled == exception {
        return;
    }
    let context_of = |rt: &mut Rt, value: Value| {
        exception_field(rt, value, Name::Context).unwrap_or(Value::NONE)
    };
    let mut current = handled;
    let mut slow = current;
    let mut advance_slow = false;
    loop {
        let context = context_of(rt, current);
        if context.is_none() {
            break;
        }
        if context == exception {
            let _ = set_exception_field(rt, current, Name::Context, Value::NONE);
            break;
        }
        current = context;
        if current == slow {
            break;
        }
        if advance_slow {
            slow = context_of(rt, slow);
        }
        advance_slow = !advance_slow;
    }
    if set_exception_field(rt, exception, Name::Context, handled).is_err() {
        rt.clear_exception();
        let _ = rt.raise_value(exception);
    }
}

/// An exception is leaving `object`'s frame: finish the object and apply PEP 479.
fn finish_generator(vm: &mut VmThread, object: AnyGen) {
    generator::finish_object(vm, object);
    let kind = object.kind();
    let raised = if vm.rt.pending_matches(Exc::StopIteration) {
        "StopIteration"
    } else if kind == GenKind::AsyncGenerator && vm.rt.pending_matches(Exc::StopAsyncIteration) {
        "StopAsyncIteration"
    } else {
        return;
    };
    let cause = vm.rt.take_exception();
    let _ = vm.rt.raise(
        Exc::RuntimeError,
        format_args!("{} raised {raised}", kind.noun()),
    );
    let error = vm.rt.exception_value();
    let chained = set_exception_field(&mut vm.rt, error, Name::Cause, cause)
        .and_then(|()| set_exception_field(&mut vm.rt, error, Name::Context, cause));
    if chained.is_err() {
        vm.rt.clear_exception();
        let _ = vm.rt.raise_value(error);
    }
    vm.set_last_annotated(error);
}
