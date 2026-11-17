//! Recording of the asynchronous protocol instructions (jit-ir.md §5.8): `GET_AWAITABLE` of
//! a fresh exact coroutine and `GET_AITER` of an exact async generator are the object
//! itself, behind guards on its exact type (and, for the coroutine, its `Created` state,
//! which also says it is not awaited yet). Anything else runs through `CALLG`.
//!
//! **`async for` steps (ADR 0091).** `AITER_NEXT` over an exact async generator makes its
//! `async_generator_asend` awaitable as a `NEWOBJ` with its four fields ([`aiter_next`]); the
//! `SEND` that drives such an awaitable with `None` inlines the async generator's body
//! ([`asend_send`]), as the interpreter's `generator::resume_from_asend` pushes its frame.
//! The body's plain `YIELD` suspends the object as for any generator body, completes the step
//! (the awaitable's state `CLOSED`, a store into the sunk awaitable) and hands the item to
//! the `SEND`'s A ([`asend_yielded`]). The trace never marks the async generator running
//! (`ASYNC_RUNNING`) or the awaitable active: setting and clearing them within one recorded
//! step leaves nothing behind, and an exit inside the body leaves the awaitable `INITIAL`, so
//! the re-executed `SEND` takes the step from the start. A delegated `YIELD` (an `await`
//! inside the body) or a `RETURN` (`StopAsyncIteration`) ends the recording.

use objects::{BuiltinType, Gc, Type};
use vm::VmThread;
use vm::generator::{ASYNC_HOOKS_INITED, ASYNC_RUNNING, AnyGen, FINALIZER_REGISTERED, GenState};

use super::access::{gen_frame_guards, guard_type_is, heap_ref, k32, kval, runtime, value_ref};
use super::{Abort, Insn, RecResult, Recorder, generic};
use crate::helpers::ir_ok;
use crate::ir::{Field, IrOp, IrRef, IrType};

/// `GET_AWAITABLE A, D`: a coroutine never started (`Created`, so neither finished nor
/// awaited: `vm::coro::await_iterator` returns it unchanged) is its own awaitable, its exact
/// type and state guarded; anything else (a suspended coroutine, an iterable-coroutine
/// generator, an object with `__await__`) through `CALLG`.
pub(super) fn get_awaitable(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let source = insn.d as usize;
    let rt = runtime(rec);
    let value = rec.value(source);
    let created = rt.is_exact(value, BuiltinType::Coroutine)
        && AnyGen::downcast(value).is_some_and(|object| object.state() == GenState::Created);
    if !created {
        return generic::callg(rec, insn);
    }
    let Some(object) = heap_ref(rec, source)? else {
        return generic::callg(rec, insn);
    };
    guard_type_is(rec, object, rt.ty(BuiltinType::Coroutine))?;
    let state = rec.emit(IrOp::FLOAD, IrType::U8, object.0, Field::GenState as u16)?;
    let created = ir_ok(rec.ir().k32(IrType::U8, GenState::Created as u32))?;
    rec.guard(IrOp::EQ, state, created)?;
    rec.set(insn.a, object);
    Ok(())
}

/// `GET_AITER A, D`: an exact async generator's `__aiter__` returns it (and its type has
/// `__anext__`), so A is the object, its exact type guarded; anything else through `CALLG`.
pub(super) fn get_aiter(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let source = insn.d as usize;
    let rt = runtime(rec);
    if !rt.is_exact(rec.value(source), BuiltinType::AsyncGenerator) {
        return generic::callg(rec, insn);
    }
    let Some(object) = heap_ref(rec, source)? else {
        return generic::callg(rec, insn);
    };
    guard_type_is(rec, object, rt.ty(BuiltinType::AsyncGenerator))?;
    rec.set(insn.a, object);
    Ok(())
}

/// The trailing field of an `async_generator_asend` awaitable holding its async generator.
const ASEND_TARGET_FIELD: u16 = 0;

/// True for the flag word of an async generator a recorded step may take: its
/// `sys.set_asyncgen_hooks` hooks looked up (so `__anext__` runs no Python), registered for
/// finalization (so its suspension registers nothing), and no awaitable running it.
const fn steady(flags: u32) -> bool {
    let needed = ASYNC_HOOKS_INITED | FINALIZER_REGISTERED;
    flags & needed == needed && flags & ASYNC_RUNNING == 0
}

/// The guard that the async generator `object` (a heap ref) has the flag word `flags`.
fn guard_flags(rec: &mut Recorder, object: IrRef, flags: u32) -> RecResult<()> {
    let loaded = rec.emit(IrOp::FLOAD, IrType::U32, object.0, Field::GenFlags as u16)?;
    let expected = k32(rec, flags)?;
    rec.guard(IrOp::EQ, loaded, expected)
}

/// The `async_generator_asend` class when its instances are what [`aiter_next`] builds: plain
/// instances without inline values whose first four fields are the awaitable's.
fn asend_class(rec: &Recorder) -> Option<Gc<Type>> {
    // SAFETY: the recording's thread is the running one, stopped between two instructions;
    // only the registered-type table is read.
    let vm = unsafe { VmThread::from_thread(rec.st().th) };
    vm::coro::asend_type(vm).filter(|class| {
        let layout = class.layout();
        layout.kind == Some(abi::ObjKind::Instance)
            && layout.fields >= 4
            && class.inline_capacity.get() == 0
    })
}

/// `AITER_NEXT A, B, C + J` over an exact async generator with a steady flag word
/// ([`steady`], guarded with its exact type): `__anext__()` returns a fresh
/// `async_generator_asend` awaitable, never raising, so A gets one (`NEWOBJ` of the class, its
/// fresh `hdr.aux` counts and its four fields stored as `vm::coro::fresh_asend_fields`
/// gives them) and control falls through. The sink pass removes the awaitable when only the
/// `SEND` driving it sees it. Anything else through `CALLG`.
pub(super) fn aiter_next(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let value = rec.value(insn.b);
    let rt = runtime(rec);
    let flags = AnyGen::downcast(value)
        .filter(|_| rt.is_exact(value, BuiltinType::AsyncGenerator))
        .map(|object| object.flags())
        .filter(|&flags| steady(flags));
    let (Some(flags), Some(class)) = (flags, asend_class(rec)) else {
        return generic::callg(rec, insn);
    };
    let Some(object) = heap_ref(rec, insn.b)? else {
        return generic::callg(rec, insn);
    };
    guard_type_is(rec, object, rt.ty(BuiltinType::AsyncGenerator))?;
    guard_flags(rec, object, flags)?;
    let class_ref = rec.kobj(class.value(rt))?;
    let asend = rec.emit(IrOp::NEWOBJ, IrType::OBJ.guarded(), class_ref.0, 0)?;
    let aux = k32(rec, objects::instance::fresh_aux(class, 0))?;
    let aux_field = rec.emit(IrOp::FREF, IrType::PTR, asend.0, Field::HdrAux as u16)?;
    rec.emit(IrOp::FSTORE, IrType::NIL, aux_field.0, aux.0)?;
    for (index, field) in (0_u16..).zip(vm::coro::fresh_asend_fields(value)) {
        let stored = if index == ASEND_TARGET_FIELD {
            object
        } else {
            kval(rec, field)?
        };
        let at = rec.emit(IrOp::IREF, IrType::PTR, asend.0, index)?;
        rec.emit(IrOp::ISTORE, IrType::NIL, at.0, stored.0)?;
    }
    rec.emit(IrOp::OBAR, IrType::NIL, asend.0, 0)?;
    rec.set(insn.a, asend);
    Ok(())
}

/// True when `SEND`'s B holds an `async_generator_asend` awaitable this trace made with
/// [`aiter_next`] (a `NEWOBJ` of the class in the slot map).
pub(super) fn drives_fresh_asend(rec: &Recorder, insn: &Insn) -> bool {
    let Some(&r) = rec.slots.get(rec.baseslot + insn.b) else {
        return false;
    };
    if r == IrRef::NONE_OPERAND || r.is_const() || rec.ir.op(r) != IrOp::NEWOBJ {
        return false;
    }
    let class_ref = rec.ir.ins(r).ref1();
    asend_class(rec).is_some_and(|class| {
        rec.ir.op(class_ref) == IrOp::KOBJ
            && rec.ir.payload(class_ref) == class.header_ptr().as_ptr().addr() as u64
    })
}

/// `SEND A, B, C + J` driving an awaitable [`drives_fresh_asend`] found, with `None` sent
/// (guarded): the awaitable is `INITIAL` (made by this trace), so the step resumes its async
/// generator with the payload `None`. The async generator (the awaitable's target, forwarded
/// from its store) must be suspended or created, without a `gi_frame` object, with a steady
/// flag word (guarded, with `access::gen_frame_guards`); its body is inlined from its resume
/// point and the frame remembers the awaitable ([`asend_yielded`]). Anything else ends the
/// recording.
pub(super) fn asend_send(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let refused = Abort("coroutine operation");
    let delegate = rec.value(insn.b);
    let rt = runtime(rec);
    if !rec.value(insn.c).is_none() {
        return Err(refused);
    }
    let fields = rt.fields(delegate).ok_or(refused)?;
    let target = fields.get(usize::from(ASEND_TARGET_FIELD));
    let object = AnyGen::downcast(target)
        .filter(|object| {
            rt.is_exact(target, BuiltinType::AsyncGenerator)
                && matches!(object.state(), GenState::Suspended | GenState::Created)
                && object.frame().is_none()
                && steady(object.flags())
        })
        .ok_or(refused)?;
    let sent = value_ref(rec, insn.c)?;
    let sent = rec.boxed(sent)?;
    let none = ir_ok(rec.ir().kval(abi::Value::NONE.to_bits()))?;
    rec.guard(IrOp::EQ, sent, none)?;
    let asend = rec.get(insn.b)?;
    let at = rec.emit(IrOp::IREF, IrType::PTR, asend.0, ASEND_TARGET_FIELD)?;
    let g = rec.emit(IrOp::ILOAD, IrType::OBJ.guarded(), at.0, 0)?;
    let (code, pc) = (object.func().code(), object.pc());
    gen_frame_guards(rec, g, code, pc, object.state())?;
    guard_flags(rec, g, object.flags())?;
    rec.push_gen_frame(g, target)?;
    if let Some(frame) = rec.frames.last_mut() {
        frame.asend = Some(asend);
    }
    Ok(())
}

/// A plain `YIELD` left the body of an async generator inlined by [`asend_send`] for the
/// awaitable `asend` (the caller suspended the object and handed the item to the `SEND`'s A,
/// whose jump the interpreter takes): the step completes, the awaitable's state is `CLOSED`.
/// (The caller ends the recording at a delegated `YIELD`, an `await` inside the body.)
///
/// # Errors
/// As [`Recorder::emit`].
pub(super) fn asend_yielded(rec: &mut Recorder, asend: IrRef) -> RecResult<()> {
    let closed = kval(rec, vm::coro::asend_closed_state())?;
    let field =
        u16::try_from(vm::coro::ASEND_STATE_FIELD).map_err(|_| Abort("field out of range"))?;
    let at = rec.emit(IrOp::IREF, IrType::PTR, asend.0, field)?;
    rec.emit(IrOp::ISTORE, IrType::NIL, at.0, closed.0)?;
    rec.emit(IrOp::OBAR, IrType::NIL, asend.0, 0)?;
    Ok(())
}
