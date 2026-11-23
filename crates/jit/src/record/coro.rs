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
//! the re-executed `SEND` takes the step from the start. The first step of a fresh async
//! generator looks its hooks up (`agen_hooks`) and its first suspension registers it for
//! finalization (`gen_register`), as the interpreter's do. An explicit `asend(v)` /
//! `__anext__()` call makes the same awaitable ([`agen_method`]), `v` its payload. The body's
//! `RETURN` (exhaustion) closes the object and raises `StopAsyncIteration` into the `async
//! for`'s handler ([`asend_returned`]). A delegated `YIELD` (an `await` inside the body),
//! `athrow()` and `aclose()` end the recording.
//!
//! **Native awaitables.** `await` of an exact asyncio `Future`/`Task` calls its native
//! `__await__` (`await_iter`), and a `SEND` into the native iterator it returns whose result
//! is ready (a done future) is the `native_send_ready` helper ([`native_send`]): no
//! `StopIteration` is made.

use objects::{BuiltinType, Gc, Type};
use vm::VmThread;
use vm::generator::{ASYNC_HOOKS_INITED, ASYNC_RUNNING, AnyGen, GenState};

use super::access::{gen_frame_guards, guard_type_is, heap_ref, k32, kval, runtime, value_ref};
use super::{Abort, Insn, Pending, RecResult, Recorder, generic};
use crate::helpers::{self, ir_ok};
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
    if !created && asend_class(rec).is_some_and(|class| rt.type_of(value) == class) {
        // An `async_generator_asend` awaitable is its own iterator (`__await__` is identity).
        let Some(object) = heap_ref(rec, source)? else {
            return generic::callg(rec, insn);
        };
        guard_type_is(rec, object, rt.type_of(value))?;
        rec.set(insn.a, object);
        return Ok(());
    }
    let native = vm::coro::native_awaitable(recording_vm(rec), value).filter(|_| !created);
    if let Some(native) = native {
        // asyncio's `Future`/`Task`: its native `__await__` (exact type guarded).
        let Some(object) = heap_ref(rec, source)? else {
            return generic::callg(rec, insn);
        };
        guard_type_is(rec, object, rt.type_of(value))?;
        if (native.await_ready)(rt, value) && awaits_at_once(rec, insn) {
            // `await` of a done future: its result straight away (`await_ready`, `MISSING`
            // with nothing done when it is not ready: the trace exits before the instruction).
            // It stands in for the iterator until the `SEND` that would return it
            // ([`awaited_send`]), two instructions on.
            let result = helpers::call(rec, helpers::AWAIT_READY, &[object])?;
            let missing = kval(rec, abi::Value::MISSING)?;
            rec.guard(IrOp::NE, result, missing)?;
            rec.set(insn.a, result);
            return Ok(());
        }
        let iterator = helpers::call(rec, helpers::AWAIT_ITER, &[object])?;
        rec.set(insn.a, iterator);
        return Ok(());
    }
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

/// True when `GET_AWAITABLE A, D` is the start of an `await`'s delegation: `LOAD_NONE c` then
/// `SEND _, A, c` (what the compiler emits for `await`).
fn awaits_at_once(rec: &Recorder, insn: &Insn) -> bool {
    let Some(load) = super::decode(rec.code, insn.next) else {
        return false;
    };
    let Some(send) = super::decode(rec.code, load.next) else {
        return false;
    };
    load.op == abi::Op::LOAD_NONE
        && send.op == abi::Op::SEND
        && send.b == insn.a
        && send.c == load.a
        && load.a != insn.a
}

/// True when `SEND`'s delegate (B) holds the result [`get_awaitable`] took from a done
/// native awaitable (an `await_ready` call in the slot map).
pub(super) fn awaited_delegate(rec: &Recorder, insn: &Insn) -> bool {
    let Some(&r) = rec.slots.get(rec.baseslot + insn.b) else {
        return false;
    };
    r != IrRef::NONE_OPERAND
        && !r.is_const()
        && rec.ir.op(r).is_call()
        && rec.ir.ins(r).op2 == helpers::AWAIT_READY.0
}

/// `SEND A, B, C + J` whose delegate is a done native awaitable's result
/// ([`awaited_delegate`]): the step returns it, so A gets it (untyped: its readers unbox it
/// by their own values) and control jumps. Nothing is guarded here and nothing can fail: the
/// interpreter's B holds the iterator, so a snapshot at this `SEND` (or at the `LOAD_NONE`
/// before it) would resume it with the result in B; the only exits of the fused `await` are
/// those [`get_awaitable`] took before `GET_AWAITABLE`.
pub(super) fn awaited_send(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let result = rec.get_val(insn.b)?;
    rec.set(insn.a, result);
    rec.pending = Pending::IterNext;
    Ok(())
}

/// The recording's interpreter state, for the registries `vm::coro` keeps per type.
pub(super) const fn recording_vm(rec: &Recorder) -> &VmThread {
    // SAFETY: the recording's thread is the running one, stopped between two instructions;
    // only its registered-type table is read.
    unsafe { VmThread::from_thread(rec.st().th) }
}

/// True when `SEND`'s delegate (B) is a native iterator with a registered send step
/// (`vm::coro::native_send`: asyncio's `FutureIter`).
pub(super) fn native_delegate(rec: &Recorder, insn: &Insn) -> bool {
    vm::coro::native_send(recording_vm(rec), rec.value(insn.b)).is_some()
}

/// True when `SEND`'s delegate (B) is an `athrow()`/`aclose()` awaitable (an exact
/// `async_generator_athrow`): the interpreter's `SEND` steps its async generator in a nested
/// driver, which the trace runs as the instruction's `CALLG` step.
pub(super) fn athrow_delegate(rec: &Recorder, insn: &Insn) -> bool {
    let vm = recording_vm(rec);
    let delegate = rec.value(insn.b);
    vm::coro::adapter_target(vm.interpreter(), delegate).is_some()
        && vm::coro::asend_type(vm).is_none_or(|asend| runtime(rec).type_of(delegate) != asend)
}

/// `SEND A, B, C + J` of `None` into a native iterator ([`native_delegate`]) whose result is
/// ready (an awaited future that is done): its exact type and the `None` sent guarded, the
/// `native_send_ready` helper (`MISSING`, nothing done, when it is no longer ready: the trace
/// exits before the `SEND`), the result to A and the jump. A step that would yield (a pending
/// future) suspends the frame, which a trace does not record.
pub(super) fn native_send(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let delegate = rec.value(insn.b);
    let native =
        vm::coro::native_send(recording_vm(rec), delegate).ok_or(Abort("coroutine operation"))?;
    if !rec.value(insn.c).is_none() || !(native.ready)(runtime(rec), delegate) {
        return Err(Abort("native awaitable not ready"));
    }
    let sent = value_ref(rec, insn.c)?;
    let sent = rec.boxed(sent)?;
    let none = kval(rec, abi::Value::NONE)?;
    rec.guard(IrOp::EQ, sent, none)?;
    let Some(iterator) = heap_ref(rec, insn.b)? else {
        return Err(Abort("coroutine operation"));
    };
    guard_type_is(rec, iterator, runtime(rec).type_of(delegate))?;
    let result = helpers::call(rec, helpers::NATIVE_SEND_READY, &[iterator])?;
    let missing = kval(rec, abi::Value::MISSING)?;
    rec.guard(IrOp::NE, result, missing)?;
    rec.set(insn.a, result);
    rec.pending = Pending::IterNext;
    Ok(())
}

/// The trailing field of an `async_generator_asend` awaitable holding its async generator.
const ASEND_TARGET_FIELD: u16 = 0;

/// The trailing field of an `async_generator_asend` awaitable holding its payload.
const ASEND_PAYLOAD_FIELD: u16 = 1;
const _: () = assert!(vm::coro::ASEND_PAYLOAD_FIELD == 1);

/// The guard that the async generator `object` (a heap ref) has the flag word `flags`.
fn guard_flags(rec: &mut Recorder, object: IrRef, flags: u32) -> RecResult<()> {
    let loaded = rec.emit(IrOp::FLOAD, IrType::U32, object.0, Field::GenFlags as u16)?;
    let expected = k32(rec, flags)?;
    rec.guard(IrOp::EQ, loaded, expected)
}

/// The `async_generator_asend` class when its instances are what [`new_asend`] builds: plain
/// instances without inline values whose first four fields are the awaitable's.
fn asend_class(rec: &Recorder) -> Option<Gc<Type>> {
    vm::coro::asend_type(recording_vm(rec)).filter(|class| {
        let layout = class.layout();
        layout.kind == Some(abi::ObjKind::Instance)
            && layout.fields >= 4
            && class.inline_capacity() == Some(0)
    })
}

/// The async generator `value` when a recorded `asend()`/`__anext__()` may take it: exact,
/// and no awaitable running it (`ASYNC_RUNNING`, which the trace never sets).
fn steppable(rec: &Recorder, value: abi::Value) -> Option<AnyGen> {
    AnyGen::downcast(value).filter(|object| {
        runtime(rec).is_exact(value, BuiltinType::AsyncGenerator)
            && object.flags() & ASYNC_RUNNING == 0
    })
}

/// `asend(payload)` (`__anext__()`: `payload` the `None` constant) on the exact async
/// generator `object` (heap ref `g`, its value `value`; its exact type is guarded here, its
/// flag word too): the hook lookup when it was not done yet (the `agen_hooks` helper, which
/// may call `firstiter`), then the fresh `async_generator_asend` awaitable (`NEWOBJ` of the
/// class, its fresh `hdr.aux` counts and its four fields as `vm::coro::fresh_asend_fields`
/// gives them, the payload in its field). The sink pass removes the awaitable when only the
/// `SEND` driving it sees it.
fn new_asend(
    rec: &mut Recorder,
    g: IrRef,
    object: AnyGen,
    class: Gc<Type>,
    payload: IrRef,
) -> RecResult<IrRef> {
    let rt = runtime(rec);
    guard_type_is(rec, g, rt.ty(BuiltinType::AsyncGenerator))?;
    guard_flags(rec, g, object.flags())?;
    if object.flags() & ASYNC_HOOKS_INITED == 0 {
        let boxed = rec.boxed(g)?;
        helpers::call(rec, helpers::AGEN_HOOKS, &[boxed])?;
    }
    let class_ref = rec.kobj(class.value(rt))?;
    let asend = rec.emit(IrOp::NEWOBJ, IrType::OBJ.guarded(), class_ref.0, 0)?;
    let aux = k32(rec, objects::instance::fresh_aux(rt, class, 0))?;
    let aux_field = rec.emit(IrOp::FREF, IrType::PTR, asend.0, Field::HdrAux as u16)?;
    rec.emit(IrOp::FSTORE, IrType::NIL, aux_field.0, aux.0)?;
    let fields = vm::coro::fresh_asend_fields(object.value(), abi::Value::NONE);
    for (index, field) in (0_u16..).zip(fields) {
        let stored = match index {
            ASEND_TARGET_FIELD => g,
            ASEND_PAYLOAD_FIELD => payload,
            _ => kval(rec, field)?,
        };
        let at = rec.emit(IrOp::IREF, IrType::PTR, asend.0, index)?;
        rec.emit(IrOp::ISTORE, IrType::NIL, at.0, stored.0)?;
    }
    rec.emit(IrOp::OBAR, IrType::NIL, asend.0, 0)?;
    Ok(asend)
}

/// `AITER_NEXT A, B, C + J` over an exact async generator no awaitable runs: `__anext__()`
/// returns a fresh `async_generator_asend` awaitable ([`new_asend`] with payload `None`), so
/// A gets one and control falls through. Anything else through `CALLG`.
pub(super) fn aiter_next(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let value = rec.value(insn.b);
    let (Some(object), Some(class)) = (steppable(rec, value), asend_class(rec)) else {
        return generic::callg(rec, insn);
    };
    let Some(g) = heap_ref(rec, insn.b)? else {
        return generic::callg(rec, insn);
    };
    // `async for`'s `SEND` right after inlines the step's body ([`asend_send`]) under guards
    // on the async generator's state, code and resume pc. Emitted here, before the awaitable
    // is made, so an entry for another async generator (each level of an `async for` chain
    // over one function has the level below as its source) leaves at this instruction with
    // nothing sunk to materialise, through the anchor exit the engine counts, not after the
    // `NEWOBJ` with the awaitable to build. `asend_send`'s copies fold into these.
    if inlinable_step(object, true) {
        guard_type_is(rec, g, runtime(rec).ty(BuiltinType::AsyncGenerator))?;
        let (code, pc) = (object.func().code(), object.pc());
        gen_frame_guards(rec, g, code, pc, object.state())?;
    }
    let none = kval(rec, abi::Value::NONE)?;
    let asend = new_asend(rec, g, object, class, none)?;
    rec.set(insn.a, asend);
    Ok(())
}

/// True when a recorded `SEND` of `None` into a fresh `async_generator_asend` awaitable of
/// the exact async generator `object` (its payload `None` when `payload_none`) inlines its
/// body ([`asend_send`]): suspended, or created with a `None` payload, without a `gi_frame`
/// object, its hooks looked up and no awaitable running it.
fn inlinable_step(object: AnyGen, payload_none: bool) -> bool {
    (match object.state() {
        GenState::Suspended => true,
        GenState::Created => payload_none,
        GenState::Running | GenState::Finished => false,
    }) && object.frame().is_none()
        && object.flags() & ASYNC_HOOKS_INITED != 0
        && object.flags() & ASYNC_RUNNING == 0
}

/// The native method the `async_generator` type defines under `name` (`asend`, `__anext__`):
/// its own namespace, read without hashing.
fn agen_method_value(rec: &Recorder, name: &str) -> Option<abi::Value> {
    let class = runtime(rec).ty(BuiltinType::AsyncGenerator);
    let namespace = Gc::<objects::dict::Dict>::exact(class.dict.get())?;
    let mut cursor = 0;
    while let Some((key, value)) = objects::dict::next_item(namespace, &mut cursor) {
        let matches = Gc::<objects::string::Str>::exact(key).is_some_and(|key| {
            objects::string::len(key) == name.len()
                && objects::string::code_points(key)
                    .zip(name.bytes())
                    .all(|(point, byte)| point == u32::from(byte))
        });
        if matches {
            return Some(value);
        }
    }
    None
}

/// True when `CALL_METHOD A, B, C` calls an exact async generator's own `asend` (one
/// argument) or `__anext__` (none), which no awaitable runs.
pub(super) fn agen_method_call(rec: &Recorder, insn: &Insn) -> bool {
    let Some(callee_slot) = insn.b.checked_sub(2) else {
        return false;
    };
    let callee = rec.value(callee_slot);
    let name = match insn.c {
        0 => "__anext__",
        1 => "asend",
        _ => return false,
    };
    steppable(rec, rec.value(insn.b)).is_some()
        && agen_method_value(rec, name) == Some(callee)
        && rec.code().call_kwnames(insn.x as usize).is_none()
}

/// `CALL_METHOD A, B, C` of an async generator's `asend(v)` or `__anext__()`
/// ([`agen_method_call`]): the method's identity guarded, then the fresh awaitable
/// ([`new_asend`], payload `v` or `None`) to A.
pub(super) fn agen_method(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    rec.materialize_deferred()?;
    let callee_slot = insn.b - 2;
    let callee = rec.value(callee_slot);
    let object = steppable(rec, rec.value(insn.b)).ok_or(Abort("coroutine operation"))?;
    let class = asend_class(rec).ok_or(Abort("coroutine operation"))?;
    let callee_ref = value_ref(rec, callee_slot)?;
    super::calls::guard_identity(rec, callee_ref, callee)?;
    let Some(g) = heap_ref(rec, insn.b)? else {
        return Err(Abort("coroutine operation"));
    };
    let payload = if insn.c == 1 {
        let arg = value_ref(rec, insn.b + 1)?;
        rec.boxed(arg)?
    } else {
        kval(rec, abi::Value::NONE)?
    };
    let asend = new_asend(rec, g, object, class, payload)?;
    rec.set(insn.a, asend);
    Ok(())
}

/// True when `SEND`'s B holds an `async_generator_asend` awaitable this trace made with
/// [`new_asend`] (a `NEWOBJ` of the class in the slot map).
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
/// generator with the awaitable's payload (a fresh one only with `None`). The async generator
/// (the awaitable's target, forwarded from its store) must be suspended or created, without a
/// `gi_frame` object, its hooks looked up and no awaitable running it (its flag word guarded,
/// with `access::gen_frame_guards`); its body is inlined from its resume point, the payload in
/// its send slot, and the frame remembers the awaitable ([`asend_yielded`],
/// [`asend_returned`]). Anything else ends the recording.
pub(super) fn asend_send(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let refused = Abort("coroutine operation");
    let delegate = rec.value(insn.b);
    let rt = runtime(rec);
    if !rec.value(insn.c).is_none() {
        return Err(refused);
    }
    let fields = rt.fields(delegate).ok_or(refused)?;
    let target = fields.get(usize::from(ASEND_TARGET_FIELD));
    let payload_value = fields.get(usize::from(ASEND_PAYLOAD_FIELD));
    let object = AnyGen::downcast(target)
        .filter(|&object| {
            rt.is_exact(target, BuiltinType::AsyncGenerator)
                && inlinable_step(object, payload_value.is_none())
        })
        .ok_or(refused)?;
    let sent = value_ref(rec, insn.c)?;
    let sent = rec.boxed(sent)?;
    let none = ir_ok(rec.ir().kval(abi::Value::NONE.to_bits()))?;
    rec.guard(IrOp::EQ, sent, none)?;
    let asend = rec.get(insn.b)?;
    let at = rec.emit(IrOp::IREF, IrType::PTR, asend.0, ASEND_TARGET_FIELD)?;
    let g = rec.emit(IrOp::ILOAD, IrType::OBJ.guarded(), at.0, 0)?;
    let at = rec.emit(IrOp::IREF, IrType::PTR, asend.0, ASEND_PAYLOAD_FIELD)?;
    let payload = rec.emit(IrOp::ILOAD, IrType::VAL, at.0, 0)?;
    if object.state() == GenState::Created {
        // A created generator starts only with `None` (`vm::coro::asend_step`); anything
        // else raises in the interpreter.
        rec.guard(IrOp::EQ, payload, none)?;
    }
    let (code, pc) = (object.func().code(), object.pc());
    gen_frame_guards(rec, g, code, pc, object.state())?;
    guard_flags(rec, g, object.flags())?;
    rec.push_gen_frame(g, target)?;
    // The resume stores the payload, not `None`, where the last suspension said.
    let send = object.send_slot();
    if send != vm::generator::NO_SEND_SLOT {
        let slot = rec.baseslot() + send as usize;
        rec.put(slot, payload);
    }
    if let Some(frame) = rec.frames.last_mut() {
        frame.asend = Some(asend);
    }
    Ok(())
}

/// The async generator `g` inlined by [`asend_send`] for the awaitable `asend` returned (the
/// caller finished the object and left its frame for the loop frame, whose `SEND` at word
/// offset `send_pc` resumed it): as the interpreter's `deliver_asend`, the step completes
/// (the awaitable `CLOSED`), the async generator is closed and `StopAsyncIteration` is raised
/// at the `SEND`, where the loop frame's handler (the `async for`'s) takes it: the
/// `agen_exhausted` helper makes the exception, the `raise_caught` helper raises it there.
/// Only in the loop frame and with a handler covering the `SEND`.
///
/// # Errors
/// `async generator returned` otherwise, or as [`Recorder::emit`].
pub(super) fn asend_returned(
    rec: &mut Recorder,
    asend: IrRef,
    g: IrRef,
    send_pc: u32,
) -> RecResult<()> {
    let entry = rec
        .code
        .handler_at(send_pc)
        .filter(|_| rec.frames.is_empty())
        .ok_or(Abort("async generator returned"))?;
    close_step(rec, asend)?;
    let boxed = rec.boxed(g)?;
    let exception = helpers::call(rec, helpers::AGEN_EXHAUSTED, &[boxed])?;
    // SAFETY: the loop frame is live and its header holds its function.
    let function = unsafe { vm::frame::header(rec.frame_base, abi::FUNC_SLOT) };
    let handled = rec.raise_caught(exception, function, send_pc)?;
    rec.set(entry.exc_dst as usize, handled);
    rec.caught = Some(entry.target);
    Ok(())
}

/// The awaitable `asend`'s step completed: its state `CLOSED`.
fn close_step(rec: &mut Recorder, asend: IrRef) -> RecResult<()> {
    let closed = kval(rec, vm::coro::asend_closed_state())?;
    let field =
        u16::try_from(vm::coro::ASEND_STATE_FIELD).map_err(|_| Abort("field out of range"))?;
    let at = rec.emit(IrOp::IREF, IrType::PTR, asend.0, field)?;
    rec.emit(IrOp::ISTORE, IrType::NIL, at.0, closed.0)?;
    rec.emit(IrOp::OBAR, IrType::NIL, asend.0, 0)?;
    Ok(())
}

/// A plain `YIELD` left the body of the async generator `g` inlined by [`asend_send`] for
/// the awaitable `asend` (the caller suspended the object and handed the item to the `SEND`'s
/// A, whose jump the interpreter takes): the object is registered for finalization when it was
/// not (`registered`), as the interpreter's `suspend` does for every async generator, and the
/// step completes, the awaitable's state `CLOSED`. (The caller ends the recording at a
/// delegated `YIELD`, an `await` inside the body.)
///
/// # Errors
/// As [`Recorder::emit`].
pub(super) fn asend_yielded(
    rec: &mut Recorder,
    asend: IrRef,
    g: IrRef,
    registered: bool,
) -> RecResult<()> {
    if !registered {
        let boxed = rec.boxed(g)?;
        helpers::call(rec, helpers::GEN_REGISTER, &[boxed])?;
    }
    close_step(rec, asend)
}
