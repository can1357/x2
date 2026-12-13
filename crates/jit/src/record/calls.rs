//! Recording of calls (jit-ir.md §3.5): a whitelist of leaf builtins becomes IR or a helper
//! call behind a callee identity guard; an exact Python function called positionally is
//! inlined (guards and argument binding here, the frame in the recorder core);
//! every other call runs through `CALLG` or, for Python callees the binder must handle, ends
//! the recording.
//!
//! A native whose definition has a typed entry (`MethodDef::sig`, ADR 0184) is one typed call
//! when its arguments qualify ([`typed`]), unless an exact builtin lowering applies ([`intrinsic`]).
//!
//! The leaves, each only for the argument kinds whose result the IR computes exactly as the
//! builtin does:
//! - `len(x)` of an exact list, tuple or dict: the length field;
//! - `abs(x)` of an int (`ABS`, guarded against `INT_MIN`) or a float;
//! - `min(a, b)` / `max(a, b)` of two ints or two floats: `MIN`/`MAX` (first wins ties);
//! - `isinstance(x, C)` that holds by the MRO, `C` a class whose metaclass is `type`: the
//!   constant `True` behind the guards that fix `type(x)` and `C`;
//! - `math.sqrt` (`FPMATH`, behind `x >= 0`), `math.sin`/`math.cos` (the C library's, behind
//!   `|x| < inf`), `math.floor` (`FPMATH` + guarded `CONV flt→int`), of an int or a float;
//! - `ord(c)` of a one-character str of width 1: its unit (`str.data`) behind the length and
//!   width guards; of a wider character, the `ord` helper;
//! - `range(...)` of one to three ints: the `range_new` helper;
//! - `bisect.bisect_left(a, x)` / `bisect_right(a, x)` of a float or int in an exact list or
//!   tuple: the `bisect_scalar` helper (a load-only call); another item kind exits to the call;
//! - `list.append(x)` on an exact list: the `list_append` helper;
//! - `set.add(x)` on an exact set, `x` hashed without Python: the `set_add` helper.

use core::ops::Range;

use abi::{Kind, ObjKind, Op, Value};
use compiler::CodeFlags;
use objects::descr::{self, BoundMethod, NativeEntry, NativeFunction};
use objects::dict::{self, Dict};
use objects::string::{self, Str};
use objects::tuple::{self, Tuple};
use objects::{BuiltinType, Gc, Name, Rt, Slot, Type, TypeFlags, float, list, mro, set};
use vm::dunder::ExitParams;
use vm::function::{Function, NO_FAST_ARITY};
use vm::generator::{AnyGen, GenKind};
use vm::js_runtime::{PureCall, PureOn, PureOp};
use vm::module::{self, Module};

use super::access::{
    aref, guard_type_is, guard_type_version, heap_ref, ki64, kval, runtime, runtime_mut, value_ref,
};
use super::consume::ConsumerKind;
use super::{Abort, AboveResult, FreshKind, Insn, RecResult, Recorder, access, generic, iter};
use crate::helpers::{self, ir_ok};
use crate::ir::ops::{FPM_CEIL, FPM_FLOOR, FPM_SQRT, FPM_TRUNC, conv_mode};
use crate::ir::{CallId, Field, IrOp, IrRef, IrType};

mod apply;
mod declared;
mod emit;
mod intrinsic;
mod js_leaf;
mod typed;

/// A whitelisted builtin.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Leaf {
    /// `builtins.len`.
    Len,
    /// `builtins.abs`.
    Abs,
    /// `builtins.min`.
    Min,
    /// `builtins.max`.
    Max,
    /// `builtins.sum` of one list or tuple.
    Sum,
    /// `builtins.isinstance`.
    IsInstance,
    /// `math.fma`, with exactly one binary64 rounding.
    Fma,
    /// `math.sqrt`.
    Sqrt,
    /// `math.sin`.
    Sin,
    /// `math.cos`.
    Cos,
    /// `math.floor`.
    Floor,
    /// `math.ceil`.
    Ceil,
    /// `math.trunc`.
    Trunc,
    /// `math.fabs`, which returns a float even for integer arguments.
    Fabs,
    /// The `range` class.
    Range,
    /// The one-argument `type` constructor.
    Type,
    /// `builtins.ord`.
    Ord,
    /// `builtins.iter` of one builtin container.
    Iter,
    /// `_bisect.bisect_left` of a float or int in an exact list or tuple ([`bisect_plan`]).
    BisectLeft,
    /// `_bisect.bisect_right` (`bisect.bisect`), as `BisectLeft`.
    BisectRight,
    /// `builtins.next` of one exact forward dict key or value iterator with an entry ahead
    /// (`next(iter(d))`, the oldest key).
    Next,
}

/// `CALL`/`CALL_KW A, B, C`: callee `R[B-2]`, arguments `R[B..B+C]`. An exact Python
/// function (or a bound method of one) is inlined, its arguments bound at recording
/// ([`inline_python`], [`bound_call`], [`inline_keywords`]); opted-in native bodies also
/// accept keyword calls.
pub(super) fn call(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let Some(callee_slot) = insn.b.checked_sub(2) else {
        return generic::callg(rec, insn);
    };
    let callee = rec.value(callee_slot);
    if super::split_count::consume(rec, insn, callee_slot, callee)? {
        return Ok(());
    }
    if super::slice_use::consume_len(rec, insn, callee_slot, callee)? {
        return Ok(());
    }
    if super::encode_len::consume(rec, insn, callee_slot, callee)? {
        return Ok(());
    }
    // The consumer of a generator expression the previous instruction left unmade: its body
    // inlined (`consume.rs`), or the generator made after all.
    if let Some(kind) = ConsumerKind::of(runtime(rec), insn, callee, rec.value(insn.b))
        && rec.begin_consumer(insn, kind)?
    {
        return Ok(());
    }
    rec.materialize_deferred()?;
    if super::map_sum::record(rec, insn, callee_slot, callee)? {
        return Ok(());
    }
    if insn.op == Op::CALL && insn.c == 1
        && let Some(NativeEntry::Bound { def, .. }) = descr::native_entry(callee)
        && def.intrinsic == Some(objects::Intrinsic::Next)
    {
        // `next(it)` with an item: the loop's inline step, including native rows.
        let iterator = rec.value(insn.b);
        if iter::next_leaf(rec, insn, iterator, |rec| guard_target(rec, callee_slot, callee, def))? {
            return Ok(());
        }
        // `next(g)` of a suspended exact generator: the interpreter's `CALL_NATIVE` resumes it
        // in the driver (`generator::resume_from_call`), so its body is inlined as for
        // `ITER_NEXT_GEN`; its `YIELD` writes A and control goes on after the call.
        if insn.form == Op::CALL_NATIVE
            && let Some(object) = iter::inlinable_generator(rec, iterator)
            && object.kind() == GenKind::Generator
            && let Some(g) = heap_ref(rec, insn.b)?
        {
            let callee_ref = value_ref(rec, callee_slot)?;
            guard_identity(rec, callee_ref, callee)?;
            let (code, pc) = (object.func().code(), object.pc());
            access::gen_frame_guards(rec, g, code, pc, object.state())?;
            return rec.push_gen_frame(g, iterator);
        }
    }
    // `step()` with `step = g.__next__` of a suspended exact generator: the interpreter's
    // `CALL_NATIVE` resumes it in the driver as it does for `next(g)`, so its body is
    // inlined the same way, the generator read from the bound method.
    if insn.op == Op::CALL
        && insn.c == 0
        && insn.form == Op::CALL_NATIVE
        && let Some((wrapper, receiver)) = generator_step(runtime(rec), callee)
        && let Some(object) = iter::inlinable_generator(rec, receiver)
        && object.kind() == GenKind::Generator
    {
        let g = step_receiver(rec, callee_slot, wrapper)?;
        let (code, pc) = (object.func().code(), object.pc());
        access::gen_frame_guards(rec, g, code, pc, object.state())?;
        return rec.push_gen_frame(g, receiver);
    }
    if Gc::<Function>::exact(callee).is_some() {
        if insn.op == Op::CALL_KW {
            return inline_keywords(rec, insn, callee_slot, callee, insn.b..insn.b + insn.c);
        }
        if insn.op != Op::CALL {
            return refused("call into Python: call form");
        }
        return inline_python(rec, insn, callee_slot, callee, insn.b, insn.c, false);
    }
    if let Some(method) = Gc::<BoundMethod>::downcast(callee)
        && Gc::<Function>::exact(method.function()).is_some()
    {
        if insn.op == Op::CALL_KW {
            return inline_keywords(rec, insn, callee_slot, callee, insn.b..insn.b + insn.c);
        }
        if insn.op != Op::CALL {
            return refused("call into Python: call form");
        }
        return bound_call(rec, callee_slot, method, insn.b, insn.c);
    }
    if insn.op != Op::CALL {
        let names = rec.code().call_sites()[insn.x as usize].kwnames;
        if trace_call(
            rec,
            insn,
            callee_slot,
            callee,
            insn.b..insn.b + insn.c,
            names,
        )? {
            return Ok(());
        }
        return other_call(rec, insn, callee);
    }
    if insn.c != 0 && rec.code().has_flags(CodeFlags::JS) {
        let rt = runtime(rec);
        // SAFETY: this is the active recording's live runtime.
        let (new, result, unwrap, private, reference) = unsafe {
            let vm = vm::VmThread::from_rt_ref(rt);
            (
                vm.intrinsic(compiler::Intrinsic::JsNew),
                vm.intrinsic(compiler::Intrinsic::JsConstructorResult),
                vm.intrinsic(compiler::Intrinsic::JsUnwrapExc),
                vm.intrinsic(compiler::Intrinsic::JsPrivate),
                vm.intrinsic(compiler::Intrinsic::JsReferenceCall),
            )
        };
        if callee == reference && insn.c >= 2
            && let Some(function) = Gc::<Function>::exact(rec.value(insn.b))
            && js_async_function(function)
        {
            // As `js_runtime::call_this` binds (`vm::ops::calls::CALL`): `this` for
            // `JS_THIS` code, first for code that is a method only, dropped otherwise.
            let code = function.code();
            let (receiver, first) = if code.has_flags(CodeFlags::JS_THIS) {
                (Some(insn.b + 1), insn.b + 2)
            } else if code.has_flags(CodeFlags::METHOD) {
                (None, insn.b + 1)
            } else {
                (None, insn.b + 2)
            };
            let intrinsic = value_ref(rec, callee_slot)?;
            guard_identity(rec, intrinsic, callee)?;
            return eager_call(rec, insn.b, function, receiver, first..insn.b + insn.c);
        }
        if callee == reference && insn.c >= 2
            && let Some(function) = Gc::<Function>::exact(rec.value(insn.b))
            && let Some((shift, _)) = function.reference_window()
        {
            let intrinsic = value_ref(rec, callee_slot)?;
            guard_identity(rec, intrinsic, callee)?;
            let target = rec.get(insn.b)?;
            return inline_js(rec, function, target, insn.b + shift,
                             JsInputs::Window(insn.c - shift), shift == 1);
        }
        if callee == private
            && matches!(insn.c, 3 | 4)
            && rec.value(insn.b).is_int()
            && private_fields(rec, insn, callee_slot, callee)?
        {
            return Ok(());
        }
        if callee == private && insn.c == 3 && rec.value(insn.b).is_int() {
            let op = rec.value(insn.b).as_int();
            let receiver = rec.value(insn.b + 1);
            let token = rec.value(insn.b + 2);
            if vm::js_runtime::private_read(op, receiver, token).is_some() {
                let function = value_ref(rec, callee_slot)?;
                guard_identity(rec, function, callee)?;
                let selector = rec.get(insn.b)?;
                let expected = rec.kint(op)?;
                rec.guard(IrOp::EQ, selector, expected)?;
                let object = value_ref(rec, insn.b + 1)?;
                let brand = value_ref(rec, insn.b + 2)?;
                if let Some((compiler::opflags::JsPrivateOp::GetData, slot)) = compiler::opflags::JsPrivateOp::decode(op)
                    && let Some(result) = match inline_private_slot(rec, slot, receiver, object, token, brand)? {
                        Some(result) => Some(result),
                        None => private_element(rec, slot, receiver, object, token, brand)?,
                    }
                {
                    rec.set(insn.a, result);
                    return Ok(());
                }
                let op = rec.ki64(op)?;
                let found = helpers::call(rec, helpers::members::JS_PRIVATE_READ, &[op, object, brand])?;
                let missing = rec.kval(Value::MISSING)?;
                rec.guard(IrOp::NE, found, missing)?;
                rec.set(insn.a, found);
                return Ok(());
            }
        }
        if callee == unwrap && insn.c == 1 {
            let thrown = rec.value(insn.b);
            let class = rt.type_of(thrown);
            let exact = vm::js_runtime::exact_error_constructor(rt, class.value(rt));
            // A type the interpreter saw caught as it is (a class extending `Error`): the
            // answer depends on the type alone, which its version pins.
            let seen = !exact && vm::js_runtime::unwrap_quick(rt, thrown).is_some();
            if exact || seen {
                // The catch intrinsic only unwraps JsThrownValue or propagates an
                // uncatchable exception. Neither is an exact standard Error instance.
                let version = class.version.get();
                let callee_ref = value_ref(rec, callee_slot)?;
                guard_identity(rec, callee_ref, callee)?;
                let object = rec.get(insn.b)?;
                guard_type_is(rec, object, class)?;
                if seen {
                    guard_type_version(rec, object, version)?;
                }
                rec.set(insn.a, object);
                return Ok(());
            }
        }
        if super::js::control::record(rec, insn, callee_slot, callee)? {
            return Ok(());
        }
        if callee == new && js_new(rec, insn, callee_slot, callee)? {
            return Ok(());
        }
        if callee == result && (1..=3).contains(&insn.c) {
            return constructor_result(rec, insn, callee_slot, callee);
        }
        // `BigInt(x)` of a `BigInt` returns `x` itself (`js_runtime::bigint`'s `construct`).
        // As a generic step it refused traces whose inlined callee converts (edigits).
        // SAFETY: this is the active recording's live runtime.
        let bigint = unsafe { vm::VmThread::from_rt_ref(rt) }.registered_type(&vm::js_runtime::JS_BIGINT_TYPE);
        if insn.c == 1
            && let Some(class) = bigint
            && callee == class.value(rt)
            && super::js::bigint::classify(rec, rec.value(insn.b)).is_some()
        {
            let callee_ref = value_ref(rec, callee_slot)?;
            guard_identity(rec, callee_ref, callee)?;
            guard_constructor_class(rec, class)?;
            let argument = super::js::bigint::identity_operand(rec, insn.b)?;
            rec.set(insn.a, argument);
            return Ok(());
        }
        // `BigInt(n)` of an integral Number in the immediate range: a new word-sized BigInt.
        if insn.c == 1
            && let Some(class) = bigint
            && callee == class.value(rt)
            && super::js::bigint::number_fits(rec.value(insn.b))
        {
            let callee_ref = value_ref(rec, callee_slot)?;
            guard_identity(rec, callee_ref, callee)?;
            guard_constructor_class(rec, class)?;
            let result = super::js::bigint::from_number(rec, insn.b)?;
            rec.set(insn.a, result);
            return Ok(());
        }
    }
    call_leaf(rec, insn, callee_slot, insn.b..insn.b + insn.c)
}

/// The value slot `slot` holds as the trace sees it: the constant the slot map holds for it
/// (a lowering may leave a window in another, equivalent shape than the interpreter's: a
/// classmethod's function and class where the interpreter has a bound method and
/// `NO_SELF`), else the runtime value.
fn slot_value(rec: &mut Recorder, slot: usize) -> RecResult<Value> {
    let r = value_ref(rec, slot)?;
    Ok(rec
        .ir()
        .const_bits(r)
        .map_or_else(|| rec.value(slot), Value::from_bits))
}

/// The receiver slot `slot` of a `CALL_METHOD` window whose callee the trace sees as
/// `callee` ([`slot_value`]), as the trace sees it. The trace's `LOAD_METHOD` stages a
/// method found on the receiver's type as the function and the receiver
/// ([`access::load_method`]) where the interpreter can stage the bound method and `NO_SELF`
/// (a type with a Python `__getattr__`: `dunder::start_getattr` writes what
/// `__getattribute__` returned): the receiver is then the bound method's, not `NO_SELF`,
/// whatever the interpreter's register holds.
fn window_receiver(rec: &mut Recorder, slot: usize, callee: Value) -> RecResult<Value> {
    let receiver = slot_value(rec, slot)?;
    let staged = rec.value(slot - 2);
    if receiver.is_no_self()
        && staged != callee
        && let Some(method) = Gc::<BoundMethod>::downcast(staged)
        && method.function() == callee
    {
        return Ok(method.receiver());
    }
    Ok(receiver)
}

/// `CALL_METHOD A, B, C` after `LOAD_METHOD B-2`: with `NO_SELF` in `R[B]`, a plain call of
/// `R[B-2]` with `R[B+1..B+1+C]`; with a receiver, the receiver comes first. An exact Python
/// function is inlined; with a receiver, `list.append` on an exact list is a leaf.
pub(super) fn call_method(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let Some(callee_slot) = insn.b.checked_sub(2) else {
        return generic::callg(rec, insn);
    };
    let callee = slot_value(rec, callee_slot)?;
    if super::split_join::consume(rec, insn, callee_slot, callee)? {
        return Ok(());
    }
    let receiver = window_receiver(rec, insn.b, callee)?;
    let names = rec.code().call_kwnames(insn.x as usize);
    if !names.is_none() {
        rec.materialize_deferred()?;
        rec.get(insn.b)?;
        let args = insn.b + usize::from(receiver.is_no_self())..insn.b + 1 + insn.c;
        if python_target(callee).is_some() {
            return inline_keywords(rec, insn, callee_slot, callee, args);
        }
        if trace_call(rec, insn, callee_slot, callee, args, names)? {
            return Ok(());
        }
        return other_call(rec, insn, callee);
    }
    // A typed call here would allocate a Promise and bypass the interpreter's private
    // async-next continuation. Stitch before the call so the VM can check ownership and
    // the live guards and enter that continuation when it is safe.
    if insn.c == 0
        && !receiver.is_no_self()
        && vm::jit_api::marked_async_next(&rec.code(), insn.next, insn.a, callee).is_some()
    {
        return Err(Abort("projected async next needs interpreter"));
    }
    // JS `g.next()` or `g.next(v)` of a suspended or fresh generator without handlers: the
    // interpreter resumes it in the driver (`generator::resume_js_next`), so its body is
    // inlined; its `YIELD` and `RETURN` write a virtual `{ value, done }` to A.
    if insn.form == Op::CALL_METHOD && insn.c <= 1 && vm::js_runtime::is_generator_next(callee)
        && let Some(object) = iter::inlinable_generator(rec, receiver)
        && object.kind() == GenKind::Generator && object.func().code().has_flags(CodeFlags::JS)
        && object.func().code().exceptions().is_empty()
        && let Some(g) = heap_ref(rec, insn.b)?
    {
        let target = value_ref(rec, callee_slot)?;
        guard_identity(rec, target, callee)?;
        access::gen_frame_guards(rec, g, object.func().code(), object.pc(), object.state())?;
        return rec.push_gen_frame(g, receiver);
    }
    // `g.__next__()` or `g.send(x)` of a suspended exact Python generator (or a fresh one
    // stepped by `__next__`): the interpreter's `CALL_METHOD_NATIVE` resumes it in the driver
    // as it does for `next(g)` (`ops::calls::generator_step`), so its body is inlined the
    // same way; its `YIELD` writes A.
    if insn.form == Op::CALL_METHOD_NATIVE
        && generator_method(callee, insn.c)
        && let Some(object) = iter::inlinable_generator(rec, receiver)
        && object.kind() == GenKind::Generator
        && !object.func().code().has_flags(CodeFlags::JS)
        && (insn.c == 0 || object.state() == vm::generator::GenState::Suspended)
        && let Some(g) = heap_ref(rec, insn.b)?
    {
        let target = value_ref(rec, callee_slot)?;
        guard_identity(rec, target, callee)?;
        access::gen_frame_guards(rec, g, object.func().code(), object.pc(), object.state())?;
        return rec.push_gen_frame(g, receiver);
    }
    // Keep the replayable, object-free lowering for simple generator expressions. A
    // non-virtual join feeds an actual generator frame, whose own traces collect its parts.
    let consumer = ConsumerKind::of(runtime(rec), insn, callee, receiver);
    if let Some(kind) = consumer
        && rec.begin_consumer(insn, kind)?
    {
        return Ok(());
    }
    rec.materialize_deferred()?;
    if consumer == Some(ConsumerKind::Join)
        && insn.c == 1
        && AnyGen::downcast(rec.value(insn.b + 1)).is_some_and(|g| {
            g.kind() == GenKind::Generator
                && matches!(
                    g.state(),
                    vm::generator::GenState::Created | vm::generator::GenState::Suspended
                )
        })
    {
        // Not a generic step: the method enters a fed frame in this driver and its return
        // resumes at the stitch continuation.
        return Err(Abort("join enters a fed generator"));
    }
    // The typed read guards the window's shape: `NO_SELF` (a constant after
    // `LOAD_METHOD_MODULE`) or a receiver of its kind.
    rec.get(insn.b)?;
    // `EventEmitter.prototype.emit`, whose listener the interpreter runs as a frame.
    if insn.c >= 1 && !receiver.is_no_self() && vm::emit::is_emit(callee)
        && emit::record(rec, insn, callee_slot, callee, receiver)?
    {
        return Ok(());
    }
    if Gc::<Function>::exact(callee).is_some() {
        let no_self = receiver.is_no_self();
        let window = insn.b + usize::from(no_self);
        let given = insn.c + usize::from(!no_self);
        return inline_python(rec, insn, callee_slot, callee, window, given, !no_self);
    }
    // `source.find(cb)`, `reduce`, `flatMap`, the typed array methods and `Array.from(source,
    // cb)` with a callback whose body is pure: the trace answers without the call, whatever
    // the length. A short array's window body below inlines to less than the helper most
    // answers call; an array's `forEach` calls none.
    if (1..=3).contains(&insn.c) && insn.next == insn.pc + 2
        && let Some(def) = descr::native_def(callee)
        && let Some(plan) = pure_plan(rec, insn, def, receiver)
        && (!plan.helper() || insn.c != 1 || plan.on != PureOn::Array
            || vm::js_runtime::window_body(runtime(rec), def, receiver).is_none())
    {
        return record_pure_call(rec, insn, callee_slot, callee, def, plan);
    }
    // `source.find(cb)` and the other callback methods with a window body: the trace runs
    // the body's bytecode, so it inlines the loop and the callback, not a native call.
    if insn.c == 1 && insn.next == insn.pc + 2 && receiver.is_list()
        && let Some(def) = descr::native_def(callee)
        && let Some((body, species)) = vm::js_runtime::window_body(runtime(rec), def, receiver)
        && let Some(callback) = Gc::<Function>::exact(rec.value(insn.b + 1))
        && callback.code().has_flags(CodeFlags::JS) && !callback.code().is_resumable()
        && (!callback.code().has_flags(CodeFlags::METHOD) || callback.code().has_flags(CodeFlags::JS_THIS))
    {
        guard_target(rec, callee_slot, callee, def)?;
        let arg = rec.get(insn.b + 1)?;
        if rec.ty(arg) != IrType::FUNC { return Err(Abort("untyped array callback")); }
        let observed = callback.code().value(runtime(rec));
        let k = rec.kobj(observed)?;
        if super::fresh_function::Recipe::of(rec.ir(), arg).is_none_or(|recipe| recipe.code != k) {
            let code = rec.emit(IrOp::FLOAD, IrType::PTR, arg.0, Field::FuncCode as u16)?;
            let expected = access::kptr(rec, callback.code().as_ptr().addr())?;
            rec.guard(IrOp::EQ, code, expected)?;
        }
        let array = value_ref(rec, insn.b)?;
        // `can_trace_window` as guards: the default species through the prototype's
        // entries, then what may change while the trace runs. A species the recording
        // cannot prove keeps the helper.
        if species && guard_array_species(rec, array)? {
            let species = rec.ki64(1)?;
            let ok = helpers::call(rec, helpers::natives::JS_CAN_WINDOW, &[array, species])?;
            let one = rec.ki64(1)?;
            rec.guard(IrOp::EQ, ok, one)?;
        } else {
            guard_window(rec, array)?;
        }
        let start = rec.code().at(insn.pc);
        rec.push_frame(body, insn.b, 2)?;
        // The recording driver will now execute precisely the implementation
        // we entered, using the original method's already populated window.
        // SAFETY: this is the recorder for the thread's current instruction.
        unsafe { vm::VmThread::from_thread_ref(rec.st.th) }.jit_local.recorded_method.set(Some((start.addr(), body)));
        return Ok(());
    }
    if error_init(rec, insn, callee_slot, callee, receiver)? {
        return Ok(());
    }
    // `dict.get` of a dict subclass (an `OrderedDict`) reads the table as for an exact dict
    // when the lookup needs no Python: probe it before the generic native call.
    if (1..=2).contains(&insn.c)
        && !receiver.is_kind(Kind::Dict)
        && is_dict_get(runtime(rec), callee, receiver)
        && Gc::<Dict>::downcast(receiver)
            .is_some_and(|mapping| dict::lookup_fast(runtime(rec), mapping, rec.value(insn.b + 1)).is_some())
    {
        return dict_get(rec, insn, callee_slot);
    }
    let window = insn.b + usize::from(receiver.is_no_self())..insn.b + 1 + insn.c;
    if native_call(rec, insn, callee_slot, callee, window.clone())? {
        return Ok(());
    }
    // A native taking `this` first with a checked trace body (`Promise.prototype.then`):
    // that body runs no guest code and exposes no frame, unlike the receiver call below.
    if !receiver.is_no_self()
        && let Some(NativeEntry::Bound { def, bound }) = descr::native_entry(callee)
        && def.js_receiver
        && def.trace.is_some()
    {
        let slots = insn.b..insn.b + 1 + insn.c;
        if receiver_body(rec, insn, callee_slot, callee, def, bound, slots.clone())?
            || trace_call(rec, insn, callee_slot, callee, slots, Value::NONE)?
        {
            return Ok(());
        }
    }
    if receiver_native(rec, insn, callee_slot, callee, receiver)? {
        return Ok(());
    }
    if receiver.is_no_self() {
        let first = insn.b + 1;
        if let Some(method) = Gc::<BoundMethod>::downcast(callee)
            && Gc::<Function>::exact(method.function()).is_some()
        {
            return bound_call(rec, callee_slot, method, first, insn.c);
        }
        return call_leaf(rec, insn, callee_slot, first..first + insn.c);
    }
    if sequence_index(rec, insn, callee_slot, callee, insn.b..insn.b + 1 + insn.c)? {
        return Ok(());
    }
    if (1..=2).contains(&insn.c) && is_dict_get(runtime(rec), callee, receiver) {
        return dict_get(rec, insn, callee_slot);
    }
    if insn.c == 1 && super::join::record(rec, insn, callee_slot, callee, receiver)? {
        return Ok(());
    }
    if insn.c == 1 && is_str_join(runtime(rec), callee, receiver, rec.value(insn.b + 1)) {
        let callee_ref = value_ref(rec, callee_slot)?;
        guard_identity(rec, callee_ref, callee)?;
        let separator = rec.get(insn.b)?;
        let items = rec.get(insn.b + 1)?;
        if let Some(parts) = access::tuple_items(rec, items).filter(|parts| parts.len() <= 3) {
            // A tuple this trace built: its items passed directly, the tuple sunk.
            let none = kval(rec, Value::NONE)?;
            let mut refs = [none; 3];
            for (target, &part) in refs.iter_mut().zip(&parts) {
                *target = part;
            }
            let count = ki64(rec, i64::try_from(parts.len()).unwrap_or(0))?;
            let [i0, i1, i2] = refs;
            let joined = helpers::call(
                rec,
                helpers::STR_JOIN_ITEMS,
                &[separator, count, i0, i1, i2],
            )?;
            let unbound = kval(rec, Value::UNBOUND)?;
            rec.guard(IrOp::NE, joined, unbound)?;
            rec.set(insn.a, joined);
            return Ok(());
        }
        let joined = helpers::call(rec, helpers::STR_JOIN, &[separator, items])?;
        rec.guard_accepted(joined)?;
        rec.set(insn.a, joined);
        return Ok(());
    }
    if super::encode_len::producer(rec, insn, callee_slot, callee, receiver)? {
        return Ok(());
    }
    let append = insn.c == 1
        && receiver.is_kind(Kind::List)
        && matches!(descr::native_entry(callee), Some(NativeEntry::Unbound { def, owner }) if list::is_append(def, owner));
    if !append {
        if let Some(missing_ok) = set_removal(runtime(rec), callee, receiver, insn) {
            return set_remove(rec, insn, callee_slot, callee, missing_ok);
        }
        if is_set_add(runtime(rec), callee, receiver, rec.value(insn.b + 1), insn) {
            return set_add(rec, insn, callee_slot, callee);
        }
        if native_method_leaf(runtime(rec), callee, receiver, rec, insn) {
            return native_method(rec, insn, callee_slot, callee);
        }
        if leaf_call(rec, insn, callee_slot, callee, window)? {
            return Ok(());
        }
        if trace_call(
            rec,
            insn,
            callee_slot,
            callee,
            insn.b..insn.b + 1 + insn.c,
            Value::NONE,
        )? {
            return Ok(());
        }
        return other_call(rec, insn, callee);
    }
    let callee_ref = value_ref(rec, callee_slot)?;
    guard_identity(rec, callee_ref, callee)?;
    let items = rec.get(insn.b)?;
    let item = value_ref(rec, insn.b + 1)?;
    access::append(rec, receiver, items, item)?;
    rec.set(insn.a, IrRef::NONE);
    Ok(())
}

/// The classes `isinstance(x, class_value)` tests without Python: a class whose metaclass is
/// exactly `type` (no `__instancecheck__`), or an exact tuple of one to four such classes.
fn isinstance_classes(rt: &Rt, class_value: Value) -> Option<Vec<Gc<Type>>> {
    let plain = |value: Value| {
        Gc::<Type>::downcast(value).filter(|_| rt.type_of(value) == rt.ty(BuiltinType::Type))
    };
    if let Some(class) = plain(class_value) {
        return Some(vec![class]);
    }
    let items = Gc::<Tuple>::exact(class_value)?;
    let items = tuple::as_slice(&items);
    if items.is_empty() || items.len() > 4 {
        return None;
    }
    items.iter().map(|&item| plain(item)).collect()
}

/// `Some(missing_ok)` when the `CALL_METHOD` `insn` is `set.remove(key)` (`false`) or
/// `set.discard(key)` (`true`) on an exact set.
fn set_removal(rt: &Rt, callee: Value, receiver: Value, insn: &Insn) -> Option<bool> {
    let Some(NativeEntry::Unbound { def, owner }) = descr::native_entry(callee) else {
        return None;
    };
    let set_type = rt.ty(BuiltinType::Set);
    if insn.c != 1 || owner != set_type || !rt.is_exact(receiver, BuiltinType::Set) {
        return None;
    }
    match def.name {
        "remove" => Some(false),
        "discard" => Some(true),
        _ => None,
    }
}

/// Whether the `CALL_METHOD` `insn` is `set.add(item)` on an exact set with an item the set
/// hashes and compares without Python.
fn is_set_add(rt: &Rt, callee: Value, receiver: Value, item: Value, insn: &Insn) -> bool {
    let Some(NativeEntry::Unbound { def, owner }) = descr::native_entry(callee) else {
        return false;
    };
    insn.c == 1
        && def.name == "add"
        && owner == rt.ty(BuiltinType::Set)
        && rt.is_exact(receiver, BuiltinType::Set)
        && set::lookup_fast(rt, receiver, item).is_some()
}

/// An [`is_set_add`] call: the callee's identity guarded, the mutation recorded, `None` to A.
fn set_add(rec: &mut Recorder, insn: &Insn, callee_slot: usize, callee: Value) -> RecResult<()> {
    let callee_ref = value_ref(rec, callee_slot)?;
    guard_identity(rec, callee_ref, callee)?;
    super::set_probe::add(rec, insn.b, insn.b + 1)?;
    rec.set(insn.a, IrRef::NONE);
    Ok(())
}

/// A [`set_removal`] call: the callee's identity guarded, the mutation recorded, `None` to A.
fn set_remove(
    rec: &mut Recorder,
    insn: &Insn,
    callee_slot: usize,
    callee: Value,
    missing_ok: bool,
) -> RecResult<()> {
    let callee_ref = value_ref(rec, callee_slot)?;
    guard_identity(rec, callee_ref, callee)?;
    super::set_probe::remove(rec, insn.b, insn.b + 1, missing_ok)?;
    rec.set(insn.a, IrRef::NONE);
    Ok(())
}

/// What a [`NATIVE_METHODS`] argument may be for the method to run without Python.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ArgRule {
    /// An int, float, str, bool or `None` (no `__index__`, `__eq__` or `__hash__` in
    /// Python).
    Plain,
    /// An exact list or tuple (iterated natively; its items are never called).
    Sequence,
    /// Anything (stored, never called).
    Any,
}

use ArgRule::{Any, Plain, Sequence};

/// The methods of exact builtin types a trace calls through the `native_method` helper: the
/// owner, the name, the fewest arguments and each argument's rule. Their arguments, guarded
/// by kind, keep them free of Python (no comparisons, hashes or iteration of user objects).
const NATIVE_METHODS: &[(BuiltinType, &str, usize, &[ArgRule])] = &[
    (BuiltinType::Str, "join", 1, &[Sequence]),
    (BuiltinType::Str, "startswith", 1, &[Plain, Plain, Plain]),
    (BuiltinType::Str, "endswith", 1, &[Plain, Plain, Plain]),
    (BuiltinType::Str, "split", 0, &[Plain, Plain]),
    (BuiltinType::Str, "rsplit", 0, &[Plain, Plain]),
    (BuiltinType::Str, "strip", 0, &[Plain]),
    (BuiltinType::Str, "lstrip", 0, &[Plain]),
    (BuiltinType::Str, "rstrip", 0, &[Plain]),
    (BuiltinType::Str, "lower", 0, &[]),
    (BuiltinType::Str, "upper", 0, &[]),
    (BuiltinType::Str, "casefold", 0, &[]),
    (BuiltinType::Str, "replace", 2, &[Plain, Plain, Plain]),
    (BuiltinType::Str, "find", 1, &[Plain, Plain, Plain]),
    (BuiltinType::Str, "rfind", 1, &[Plain, Plain, Plain]),
    (BuiltinType::Str, "index", 1, &[Plain, Plain, Plain]),
    (BuiltinType::Str, "rindex", 1, &[Plain, Plain, Plain]),
    (BuiltinType::Str, "count", 1, &[Plain, Plain, Plain]),
    (BuiltinType::Str, "isdigit", 0, &[]),
    (BuiltinType::Str, "isalpha", 0, &[]),
    (BuiltinType::Str, "isspace", 0, &[]),
    (BuiltinType::Str, "isalnum", 0, &[]),
    (BuiltinType::Str, "zfill", 1, &[Plain]),
    (BuiltinType::Str, "ljust", 1, &[Plain, Plain]),
    (BuiltinType::Str, "rjust", 1, &[Plain, Plain]),
    (BuiltinType::List, "extend", 1, &[Sequence]),
    (BuiltinType::List, "pop", 0, &[Plain]),
    (BuiltinType::List, "insert", 2, &[Plain, Any]),
    (BuiltinType::List, "reverse", 0, &[]),
    (BuiltinType::List, "copy", 0, &[]),
    (BuiltinType::List, "clear", 0, &[]),
    (BuiltinType::Dict, "items", 0, &[]),
    (BuiltinType::Dict, "keys", 0, &[]),
    (BuiltinType::Dict, "values", 0, &[]),
    (BuiltinType::Dict, "copy", 0, &[]),
    (BuiltinType::Dict, "clear", 0, &[]),
];

/// The rules of `callee`'s [`NATIVE_METHODS`] row when it is the unbound method of its owner
/// called on an exact receiver of that type.
fn native_rules(rt: &Rt, callee: Value, receiver: Value) -> Option<(usize, &'static [ArgRule])> {
    let Some(NativeEntry::Unbound { def, owner }) = descr::native_entry(callee) else {
        return None;
    };
    NATIVE_METHODS
        .iter()
        .find_map(|&(ty, name, fewest, rules)| {
            let hit = def.name == name && owner == rt.ty(ty) && rt.is_exact(receiver, ty);
            hit.then_some((fewest, rules))
        })
}

/// Whether the `CALL_METHOD` `insn` (receiver in B) calls a [`NATIVE_METHODS`] method with
/// arguments its rules accept.
fn native_method_leaf(
    rt: &Rt,
    callee: Value,
    receiver: Value,
    rec: &Recorder,
    insn: &Insn,
) -> bool {
    let Some((fewest, rules)) = native_rules(rt, callee, receiver) else {
        return false;
    };
    let count = insn.c;
    count >= fewest
        && count <= rules.len()
        && rules[..count].iter().enumerate().all(|(index, &rule)| {
            let value = rec.value(insn.b + 1 + index);
            match rule {
                Plain => {
                    matches!(
                        value.kind(),
                        Kind::Int | Kind::Float | Kind::Str | Kind::Bool
                    ) || value.is_none()
                }
                Sequence => matches!(value.kind(), Kind::List | Kind::Tuple),
                Any => true,
            }
        })
}

/// A [`native_method_leaf`] call: the callee's identity, the receiver's kind and each
/// argument's kind guarded (`Any` arguments unguarded), then an inline body or the
/// `native_method` helper (`ERRCHK`), its result to A.
fn native_method(
    rec: &mut Recorder,
    insn: &Insn,
    callee_slot: usize,
    callee: Value,
) -> RecResult<()> {
    let observed = rec.value(insn.b);
    let rules = native_rules(runtime(rec), callee, observed).map_or(&[][..], |(_, rules)| rules);
    let callee_ref = value_ref(rec, callee_slot)?;
    guard_identity(rec, callee_ref, callee)?;
    let receiver = rec.get(insn.b)?;
    if insn.c == 0
        && rec.ty(receiver) == IrType::LIST
        && descr::native_def(callee).is_some_and(|def| def.name == "pop")
        && Gc::<list::List>::exact(observed)
            .is_some_and(|list| list::len(list) != 0 && !list::has_holes(list))
    {
        let value = access::pop_last(rec, receiver)?;
        rec.set(insn.a, value);
        return Ok(());
    }
    if insn.c == 0 && rec.ty(receiver) == IrType::STR {
        super::split_count::producer(rec, insn, callee, receiver)?;
        super::case_eq::producer(rec, insn, callee, receiver);
    }
    if super::join::count(rec, insn, callee, receiver)? {
        return Ok(());
    }
    let missing = kval(rec, Value::MISSING)?;
    let mut args = [missing; 3];
    for (index, &rule) in rules.iter().take(insn.c).enumerate() {
        let slot = insn.b + 1 + index;
        let value = rec.value(slot);
        args[index] = if rule == Any {
            value_ref(rec, slot)?
        } else if value.is_none() || value.is_kind(Kind::Bool) {
            // `None` and the bools are singletons: the value itself is the guard.
            let r = value_ref(rec, slot)?;
            let r = rec.boxed(r)?;
            let expected = kval(rec, value)?;
            rec.guard(IrOp::EQ, r, expected)?;
            r
        } else {
            rec.get(slot)?
        };
    }
    if insn.c == 1 && rec.ty(receiver) == IrType::STR && rec.ty(args[0]) == IrType::STR {
        super::split_join::producer(rec, insn, callee, receiver, args[0])?;
    }
    let callee_ref = rec.kobj(callee)?;
    let result = helpers::call(
        rec,
        helpers::NATIVE_METHOD,
        &[callee_ref, receiver, args[0], args[1], args[2]],
    )?;
    rec.set(insn.a, result);
    Ok(())
}

/// Whether this native definition can be called without entering the interpreter.
pub(super) fn has_trace_body(callee: Value) -> bool {
    descr::native_def(callee).is_some_and(|def| def.trace.is_some())
}

/// Whether `callee` is a C API definition without a trace body, which a call site runs
/// through [`helpers::TRACE_FOREIGN`] (`docs/design/jit-c-calls.md`).
fn has_foreign_body(callee: Value) -> bool {
    descr::native_def(callee)
        .is_some_and(|def| def.trace.is_none() && helpers::foreign_body(def).is_some())
}

/// Whether the instruction being recorded may call the native definition `callee` through
/// its trace body ([`trace_native`]): it has one, and the site is allowed. A side trace starts
/// where its parent's
/// guard failed; when that was the trace body refusing (`MISSING`, which the recorder cannot
/// foresee: `sorted` of a set), the same call recorded the same way would fail at the side
/// trace's own start every time, so there it takes the interpreter's path, and so does every
/// later recording of that instruction (`Recorder::refused_natives`).
pub(super) fn may_trace_native(rec: &Recorder, callee: Value) -> bool {
    has_trace_body(callee) && site_allows_native(rec)
}

/// Only a decline of the native itself trains the site away from its checked trace body.
/// A different guard at the same bytecode (callee, receiver, dict probe, etc.) is not
/// evidence that the new operands need interpreter dispatch.
fn site_allows_native(rec: &Recorder) -> bool {
    let site = rec.code.at(rec.pc).addr();
    if rec.side && rec.count <= 1 && rec.start.parent.is_some_and(|parent| {
        // SAFETY: the recording's running thread has its engine registered.
        unsafe { super::Engine::of(vm::VmThread::from_thread(rec.st.th)) }
            .and_then(|engine| engine.trace(parent.trace))
            .is_some_and(|trace| trace.snapshots.get(parent.exit as usize)
                .is_some_and(|snap| snap.declined && snap.pc == rec.pc))
    }) {
        rec.refused_natives.borrow_mut().insert(site);
        return false;
    }
    !rec.refused_natives.borrow().contains(&site)
}

/// Calls the definition's checked trace body, exiting before the bytecode on refusal.
pub(super) fn trace_native(
    rec: &mut Recorder,
    callee: IrRef,
    names: IrRef,
    args: &[IrRef],
) -> RecResult<IrRef> {
    native_window(rec, helpers::TRACE_NATIVE, callee, names, args)
}

/// Calls helper `id` ([`helpers::TRACE_NATIVE`] or [`helpers::TRACE_FOREIGN`]) with the
/// callee, the keyword names and up to three arguments, exiting before the bytecode when it
/// declines (`MISSING`).
fn native_window(
    rec: &mut Recorder,
    id: CallId,
    callee: IrRef,
    names: IrRef,
    args: &[IrRef],
) -> RecResult<IrRef> {
    let missing = kval(rec, Value::MISSING)?;
    let mut window = [missing; 3];
    window[..args.len()].copy_from_slice(args);
    let [a0, a1, a2] = window;
    let result = helpers::call(rec, id, &[callee, names, a0, a1, a2])?;
    rec.guard_accepted(result)?;
    Ok(result)
}

/// Call a definition fixed by guards, with its already-bound receiver. There are no keyword
/// names, descriptor lookup, owner check or argument-window scan left for the helper.
pub(super) fn direct_native(
    rec: &mut Recorder,
    body: &'static objects::typeobj::TraceFn,
    receiver: IrRef,
    args: &[IrRef],
) -> RecResult<IrRef> {
    let address = access::kptr(rec, core::ptr::from_ref(body).addr())?;
    let count = ki64(rec, args.len() as i64)?;
    let [a0, a1] = core::array::from_fn(|i| args.get(i).copied().unwrap_or(IrRef::NONE));
    let result = helpers::call(rec, helpers::TRACE_NATIVE_DIRECT, &[address, receiver, count, a0, a1])?;
    rec.guard_accepted(result)?;
    Ok(result)
}

/// The call of the native function `function`, whose identity the caller fixed, with no
/// arguments and no `this`, through its declared leaf body; `None` without one.
pub(super) fn leaf_getter(rec: &mut Recorder, function: Value) -> RecResult<Option<IrRef>> {
    declared::bound(rec, function)
}

/// Whether the native slot `slot` has a body compiled code calls directly with its receiver
/// and `count` more boxed arguments: a typed entry taking values, or a leaf body.
pub(super) fn has_direct_slot(slot: Value, count: usize) -> bool {
    descr::native_def(slot).is_some_and(|def| {
        typed::takes_values(def, count + 1).is_some() || declared::slot_callable(def, count)
    })
}

/// Whether the native slot `slot` can be called from a trace on its own: a direct body
/// ([`has_direct_slot`]) taking `count` arguments after the receiver, or a trace body the
/// site allows ([`may_trace_native`]).
pub(super) fn may_call_slot(rec: &Recorder, slot: Value, count: usize) -> bool {
    has_direct_slot(slot, count) || may_trace_native(rec, slot)
}

/// The direct body of the native slot `slot` called with `receiver` (guarded by its type)
/// and `args`: its typed entry, else its leaf body; `None` when it has neither.
fn direct_slot(rec: &mut Recorder, slot: Value, receiver: IrRef, args: &[IrRef]) -> RecResult<Option<IrRef>> {
    if let Some(result) = typed::slot(rec, slot, receiver, args)? {
        return Ok(Some(result));
    }
    declared::slot(rec, slot, receiver, args)
}

/// A native slot fixed by a guard on `object`'s type version, `args[0]` the guarded receiver:
/// its direct body when it has one ([`has_direct_slot`]), else its trace body.
pub(super) fn trace_slot(
    rec: &mut Recorder,
    slot: Value,
    object: Value,
    args: &[IrRef],
) -> RecResult<IrRef> {
    if let [receiver, rest @ ..] = args
        && let Some(result) = direct_slot(rec, slot, *receiver, rest)?
    {
        return Ok(result);
    }
    let callee = rec.kobj(slot)?;
    if let Some(NativeEntry::Unbound { def, owner }) = descr::native_entry(slot)
        && let Some(body) = def.trace.as_ref()
        && descr::receiver_fits(runtime(rec).type_of(object), owner)
        && let [receiver, rest @ ..] = args
        && rest.len() <= 2
    {
        guard_definition(rec, callee, def)?;
        return direct_native(rec, body, *receiver, rest);
    }
    trace_native(rec, callee, IrRef::NONE, args)
}

/// The `__len__` slot wrapper of `value`'s type when `len(value)` and the value's truth run
/// that native's trace body without Python: an object of an immutable (static) type without
/// `__bool__`, whose `__len__` is a native method with a trace body (`collections.deque`).
pub(super) fn native_len(rt: &Rt, value: Value) -> Option<Value> {
    if value.kind() != Kind::Obj {
        return None;
    }
    let ty = rt.type_of(value);
    if !ty.has_flags(TypeFlags::IMMUTABLE) || ty.slot(Slot::Bool).is_some() {
        return None;
    }
    let len = ty.slot(Slot::Len)?;
    matches!(descr::native_entry(len), Some(NativeEntry::Unbound { def, .. }) if def.trace.is_some())
        .then_some(len)
        .or_else(|| has_direct_slot(len, 0).then_some(len))
}

/// `len()` of the object in slot `slot` through [`native_len`]'s `len` (which
/// [`may_trace_native`] allowed): the receiver's exact type guarded (an immutable type's slots
/// never change), the trace body called, its result an `int`.
pub(super) fn emit_native_len(rec: &mut Recorder, slot: usize, len: Value) -> RecResult<IrRef> {
    let value = rec.value(slot);
    let object = heap_ref(rec, slot)?.ok_or(Abort("len of an immediate"))?;
    guard_type_is(rec, object, runtime(rec).type_of(value))?;
    let result = if let Some(result) = direct_slot(rec, len, object, &[])? {
        result
    } else {
        let callee = rec.kobj(len)?;
        trace_native(rec, callee, IrRef::NONE, &[object])?
    };
    match rec.ty(result).base() {
        // A narrow typed result is already an int.
        IrType::INT => Ok(result),
        IrType::VAL => rec.emit(IrOp::UNBOX, IrType::INT.guarded(), result.0, 0),
        _ => Err(Abort("__len__ typed entry without an integer result")),
    }
}

/// Enters an exact lock without a Python frame; contention takes the ordinary `with` path.
/// A manager whose `__enter__` and `__exit__` are plain Python methods enters through
/// [`with_enter_python`].
pub(super) fn with_enter(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let slot = insn.d as usize;
    if runtime(rec)
        .type_of(rec.value(slot))
        .lock_enter
        .get()
        .is_none()
    {
        if with_enter_python(rec, insn)? {
            return Ok(());
        }
        return generic::callg(rec, insn);
    }
    let manager = value_ref(rec, slot)?;
    let exit = helpers::call(rec, helpers::LOCK_ENTER, &[manager])?;
    let missing = kval(rec, Value::MISSING)?;
    rec.guard(IrOp::NE, exit, missing)?;
    rec.set(insn.a, exit);
    rec.set(insn.a + 1, crate::ir::IrBuf::kbool(true));
    Ok(())
}

/// `WITH_ENTER` on a manager whose type's `__enter__` (arity 1) and `__exit__` are plain
/// Python methods, as the interpreter runs it (`vm::dunder::start_with_enter`): the type's
/// version guarded (which fixes both slots), `__exit__` bound first (a `NEWMETHOD`, which a
/// `WITH_EXIT` of it sees through and exits rebuild), then `__enter__` inlined in the
/// interpreter's `CONT_WITH_ENTER` frame keeping the bound exit in its saved word
/// ([`AboveResult::WithEnter`]). `Ok(false)`, with nothing emitted, for any other manager.
fn with_enter_python(rec: &mut Recorder, insn: &Insn) -> RecResult<bool> {
    let slot = insn.d as usize;
    let manager = rec.value(slot);
    let rt = runtime(rec);
    if manager.kind() != Kind::Obj || rt.heap().alloc_observed() {
        return Ok(false);
    }
    let Some(enter) = vm::dunder::python_method(rt, manager, Slot::Enter, 1)
        .filter(|enter| plain_parameters(*enter, 1))
    else {
        return Ok(false);
    };
    let Some(exit) = objects::slots::python_slot(rt, rt.type_of(manager), Slot::Exit) else {
        return Ok(false);
    };
    if Gc::<Function>::exact(exit.function).is_none() {
        return Ok(false);
    }
    let enter = enter.value(rt);
    let receiver = value_ref(rec, slot)?;
    let receiver = operand_guard(rec, OperandRef { value: manager, r: receiver })?;
    let exit = rec.kobj(exit.function)?;
    helpers::guard_unobserved_allocs(rec)?;
    let bound = rec.emit(IrOp::NEWMETHOD, IrType::OBJ.guarded(), exit.0, receiver.0)?;
    rec.push_above_frame(enter, &[receiver], AboveResult::WithEnter { dst: insn.a, exit: bound })?;
    Ok(true)
}

/// Runs an opted-in native exit on the normal (non-exceptional) `with` edge; a bound plain
/// Python `__exit__` of arity 4 is inlined there ([`with_exit_python`]). The exceptional
/// edge stays the interpreter's.
pub(super) fn with_exit(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    if !rec.value(insn.c).is_none() {
        return generic::callg(rec, insn);
    }
    let python = python_exit(rec.value(insn.b));
    if python.is_none() && !may_trace_native(rec, rec.value(insn.b)) {
        return generic::callg(rec, insn);
    }
    let exception = value_ref(rec, insn.c)?;
    let exception = rec.boxed(exception)?;
    let none = kval(rec, Value::NONE)?;
    rec.guard(IrOp::EQ, exception, none)?;
    if let Some((method, params)) = python {
        return with_exit_python(rec, insn, method, params, none);
    }
    let exit = value_ref(rec, insn.b)?;
    let result = trace_native(rec, exit, IrRef::NONE, &[IrRef::NONE; 3])?;
    rec.set(insn.a, result);
    Ok(())
}

/// `CALL_EX` of a native with a trace body ([`may_trace_native`]) and no probe, with a `*`
/// pack of at most three items the trace reads ([`access::pack_items`]) and no `**` pack (its
/// slot guarded `None`): the trace body called with the items, as a `CALL` with them in its
/// window is (`f(*args)` of a bound builtin, `lock.__exit__(*exc)`). `Ok(false)`, with
/// nothing emitted, otherwise.
fn native_call_ex(
    rec: &mut Recorder,
    insn: &Insn,
    callee_slot: usize,
    callee: Value,
) -> RecResult<bool> {
    let keywords = insn.b + 1;
    let probed = descr::native_def(callee).is_some_and(|def| def.probe.is_some());
    if probed || !rec.value(keywords).is_none() || !may_trace_native(rec, callee) {
        return Ok(false);
    }
    let Some(positional) = access::pack_items(rec, insn.b, 3)? else {
        return Ok(false);
    };
    rec.get(keywords)?;
    let callee = value_ref(rec, callee_slot)?;
    let names = rec.constant(Value::NONE)?;
    let result = native_window(rec, helpers::TRACE_NATIVE, callee, names, &positional)?;
    rec.set(insn.a, result);
    Ok(true)
}

/// The bound method `exit` and how its frame binds the arguments when the interpreter's
/// `WITH_EXIT` runs it as a frame (`vm::dunder::start_with_exit`): a method of an exact
/// Python function [`vm::dunder::exit_params`] accepts.
fn python_exit(exit: Value) -> Option<(Gc<BoundMethod>, ExitParams)> {
    let method = Gc::<BoundMethod>::downcast(exit)?;
    let function = Gc::<Function>::exact(method.function())?;
    let params = vm::dunder::exit_params(function)?;
    let count = match params {
        ExitParams::Exact => 4,
        ExitParams::Packed(positional) => positional + 1,
    };
    plain_parameters(function, count).then_some((method, params))
}

/// True when `function`'s frame binds exactly `nargs` positional parameters from its window
/// (no `*args`, `**kwargs` or generator), which an inlined frame above the caller's top needs.
fn plain_parameters(function: Gc<Function>, nargs: usize) -> bool {
    let code = function.code();
    !code.is_resumable() && code.param_base() == 0 && code.param_count() == nargs
}

/// `WITH_EXIT` of the bound Python `__exit__` `method` on the normal edge (its exception
/// context guarded `None`): the method's function and receiver guarded or seen through
/// ([`method_receiver`]), then its function inlined with `(receiver, None, None, None)` as
/// the interpreter's frame writing the raw result to A; a packing `__exit__` gets the values
/// past its positional parameters as its `*args` tuple (a sinkable `NEWTUPLE`).
fn with_exit_python(
    rec: &mut Recorder,
    insn: &Insn,
    method: Gc<BoundMethod>,
    params: ExitParams,
    none: IrRef,
) -> RecResult<()> {
    let receiver = method_receiver(rec, insn.b, method)?;
    let receiver = rec.boxed(receiver)?;
    let mut args = vec![receiver, none, none, none];
    if let ExitParams::Packed(positional) = params {
        let rest = access::new_tuple(rec, &args[positional..])?;
        args.truncate(positional);
        args.push(rest);
    }
    rec.push_above_frame(method.function(), &args, AboveResult::Write(insn.a))
}

/// A `this`-taking native with a probed trace body, called with at most one argument: the
/// body is called directly under the callee's identity guard, without the helper's
/// descriptor lookup and argument scan. When nothing reads the call's result (its
/// destination is dead after the instruction) and the definition has a body for that
/// ([`objects::typeobj::JsVoid`]), that body is the one called.
fn receiver_body(
    rec: &mut Recorder,
    insn: &Insn,
    callee_slot: usize,
    callee: Value,
    def: &'static objects::MethodDef,
    bound: Value,
    slots: Range<usize>,
) -> RecResult<bool> {
    // Only a probed body is known to answer whenever its probe does; any other keeps the
    // helper call it has.
    if def.probe.is_none()
        || slots.len() > 2
        || !site_allows_native(rec)
        || trace_declines(rec, callee, &slots, Value::NONE)
    {
        return Ok(false);
    }
    let dead = rec
        .code
        .live_sets()
        .and_then(|sets| Some(!sets.contains(sets.index_of(insn.next)?, insn.a as u32)))
        .unwrap_or(false);
    let body = match (def.js_void, def.trace.as_ref()) {
        (Some(void), _) if dead => &void.trace,
        (_, Some(body)) => body,
        _ => return Ok(false),
    };
    guard_target(rec, callee_slot, callee, def)?;
    let receiver = rec.constant(bound)?;
    let count = slots.len();
    let mut args = [IrRef::NONE; 2];
    for (arg, slot) in args.iter_mut().zip(slots) {
        *arg = value_ref(rec, slot)?;
    }
    let result = direct_native(rec, body, receiver, &args[..count])?;
    rec.set(insn.a, result);
    Ok(true)
}

fn trace_call(
    rec: &mut Recorder,
    insn: &Insn,
    callee_slot: usize,
    callee: Value,
    slots: Range<usize>,
    names: Value,
) -> RecResult<bool> {
    let id = if has_trace_body(callee) {
        helpers::TRACE_NATIVE
    } else if has_foreign_body(callee) {
        helpers::TRACE_FOREIGN
    } else {
        return Ok(false);
    };
    // With four arguments, use the no-receiver/no-keywords ABI: thread, static
    // body, and the four values exactly fill the six portable argument slots.
    if slots.len() == 4 && names.is_none()
        && let Some(NativeEntry::Bound { def, bound }) = descr::native_entry(callee)
        && bound.is_none() && let Some(body) = def.trace.as_ref()
        && site_allows_native(rec) && !trace_declines(rec, callee, &slots, names)
    {
        guard_target(rec, callee_slot, callee, def)?;
        let mut args = [IrRef::NONE; 5];
        args[0] = access::kptr(rec, core::ptr::from_ref(body).addr())?;
        for (arg, slot) in args[1..].iter_mut().zip(slots) {
            *arg = value_ref(rec, slot)?;
        }
        let result = helpers::call(rec, helpers::natives::JS_NATIVE_FOUR, &args)?;
        rec.guard_accepted(result)?;
        rec.set(insn.a, result);
        return Ok(true);
    }
    if slots.len() > 3 || !site_allows_native(rec) || trace_declines(rec, callee, &slots, names) {
        return Ok(false);
    }
    if id == helpers::TRACE_NATIVE && names.is_none() && slots.len() <= 2
        && let Some(NativeEntry::Bound { def, bound }) = descr::native_entry(callee)
        && let Some(body) = def.trace.as_ref()
        && Gc::<Module>::downcast(bound).is_some()
        && helpers::plan_sink(callee, names).is_none()
    {
        guard_target(rec, callee_slot, callee, def)?;
        let receiver = rec.constant(bound)?;
        let count = slots.len();
        let mut args = [IrRef::NONE; 2];
        for (arg, slot) in args.iter_mut().zip(slots) {
            *arg = value_ref(rec, slot)?;
        }
        let result = direct_native(rec, body, receiver, &args[..count])?;
        rec.set(insn.a, result);
        return Ok(true);
    }
    // Any other native whose identity fixes its trace body ([`helpers::direct_body`]): the
    // body is called with its receiver and up to three values in registers, without the
    // window's descriptor decode. A method descriptor's receiver is pinned by its exact
    // type, a class-method descriptor's class by identity.
    if id == helpers::TRACE_NATIVE && names.is_none() && helpers::plan_sink(callee, names).is_none()
        && let first = slots.clone().next().map(|slot| rec.value(slot))
        && let Some((def, body, kind)) = helpers::direct_body(runtime(rec), callee, first)
    {
        let (this, rest) = match kind {
            helpers::DirectReceiver::Bound(bound) => (bound, slots.clone()),
            _ => (rec.value(slots.start), slots.start + 1..slots.end),
        };
        let values: Vec<Value> = rest.clone().map(|slot| rec.value(slot)).collect();
        // `trace_declines` cannot probe a class-method descriptor: its decline stays generic.
        if def.probe.is_some_and(|probe| !probe(runtime_mut(rec), this, &values, Value::NONE)) {
            return Ok(false);
        }
        let instance = match kind {
            helpers::DirectReceiver::Instance => heap_ref(rec, slots.start)?,
            _ => None,
        };
        if rest.len() <= 3 && (instance.is_some() || !matches!(kind, helpers::DirectReceiver::Instance)) {
            guard_target(rec, callee_slot, callee, def)?;
            let receiver = match (kind, instance) {
                (helpers::DirectReceiver::Bound(bound), _) => rec.constant(bound)?,
                (_, Some(object)) => {
                    guard_type_is(rec, object, runtime(rec).type_of(this))?;
                    object
                }
                _ => {
                    let class = value_ref(rec, slots.start)?;
                    guard_identity(rec, class, this)?
                }
            };
            let mut args = [IrRef::NONE; 3];
            for (arg, slot) in args.iter_mut().zip(rest.clone()) {
                *arg = value_ref(rec, slot)?;
            }
            let result = if rest.len() == 3 {
                let address = access::kptr(rec, core::ptr::from_ref(body).addr())?;
                let result = helpers::call(rec, helpers::natives::JS_NATIVE_THREE, &[address, receiver, args[0], args[1], args[2]])?;
                rec.guard_accepted(result)?;
                result
            } else {
                direct_native(rec, body, receiver, &args[..rest.len()])?
            };
            rec.set(insn.a, result);
            return Ok(true);
        }
    }
    let direct = if id == helpers::TRACE_FOREIGN {
        direct_site(rec, callee, &slots, names)
    } else {
        None
    };
    // A method descriptor's receiver is guarded through its object ref.
    let receiver = match direct {
        Some((_, Some(_))) => heap_ref(rec, slots.start)?,
        _ => None,
    };
    let direct = direct.filter(|&(_, version)| version.is_none() || receiver.is_some());
    let callee_value = callee;
    let callee = value_ref(rec, callee_slot)?;
    let mut args = [IrRef::NONE; 3];
    let count = slots.len();
    for (arg, slot) in args.iter_mut().zip(slots) {
        *arg = value_ref(rec, slot)?;
    }
    let result = if let Some((site, receiver_version)) = direct {
        // The site's facts (definition, convention, arity, bound `self`) follow from the
        // callee's identity; a method descriptor's receiver check from its type's version.
        // The site is never freed (`ForeignDirect::site`), so the trace may keep its address.
        guard_identity(rec, callee, callee_value)?;
        if let (Some(version), Some(object)) = (receiver_version, receiver) {
            guard_type_version(rec, object, version)?;
        }
        let site = access::kptr(rec, site)?;
        native_window(rec, helpers::TRACE_CDIRECT, site, callee, &args[..count])?
    } else {
        let callee = if count == 2
            && helpers::plan_sink(callee_value, names).is_some()
            && super::format_length::is_plan_string(rec.ir(), args[0])
        {
            guard_identity(rec, callee, callee_value)?;
            rec.constant(callee_value)?
        } else {
            callee
        };
        let names = rec.constant(names)?;
        native_window(rec, id, callee, names, &args[..count])?
    };
    rec.set(insn.a, result);
    if id == helpers::TRACE_FOREIGN {
        // C code may have run Python that turned a profile or trace function or a monitoring
        // tool on: the trace then leaves after the call (its result stored), so the
        // interpreter reports the events of what follows.
        rec.snap_after(insn.next)?;
        let off = helpers::call(rec, helpers::TRACING_OFF, &[])?;
        let one = ir_ok(rec.ir().ki64(1))?;
        rec.guard(IrOp::EQ, off, one)?;
    }
    Ok(true)
}

/// The direct call site of the C API definition `callee` called with the arguments in
/// `slots` and no keywords ([`helpers::TRACE_CDIRECT`]), and for a method descriptor the
/// version of its receiver's type, which the trace guards (the receiver fits the
/// descriptor's owner now); `None` keeps [`helpers::TRACE_FOREIGN`].
fn direct_site(
    rec: &Recorder,
    callee: Value,
    slots: &Range<usize>,
    names: Value,
) -> Option<(usize, Option<u32>)> {
    if Gc::<Tuple>::exact(names).is_some_and(|names| tuple::len(names) != 0) {
        return None;
    }
    let direct = descr::foreign_direct()?;
    let receiver_version = match descr::native_entry(callee)? {
        NativeEntry::Bound { .. } => None,
        NativeEntry::Unbound { owner, .. } => {
            let receiver = rec.value(slots.start);
            if receiver.kind() != Kind::Obj {
                return None;
            }
            let ty = runtime(rec).type_of(receiver);
            let version = ty.version.get();
            if version == 0 || !descr::receiver_fits(ty, owner) {
                return None;
            }
            Some(version)
        }
    };
    let site = (direct.site)(runtime_mut(rec), callee, slots.len())?;
    Some((site, receiver_version))
}

/// Whether the trace body of `callee` would decline the arguments in `slots` and the keyword
/// names `names` as they are now, by the definition's probe (`objects::ProbeFn`; none: no).
/// The receiver is found as the `trace_native` helper finds it. Such a call stays on `CALLG`
/// instead of leaving the trace at every execution.
fn trace_declines(rec: &Recorder, callee: Value, slots: &Range<usize>, names: Value) -> bool {
    let Some(probe) = descr::native_def(callee).and_then(|def| def.probe) else {
        return false;
    };
    let values: Vec<Value> = slots.clone().map(|slot| rec.value(slot)).collect();
    let rt = runtime_mut(rec);
    match descr::native_entry(callee) {
        Some(NativeEntry::Bound { bound, .. }) => !probe(rt, bound, &values, names),
        Some(NativeEntry::Unbound { owner, .. }) => match values.split_first() {
            Some((&receiver, rest)) if descr::receiver_fits(rt.type_of(receiver), owner) => {
                !probe(rt, receiver, rest, names)
            }
            _ => true,
        },
        None => false,
    }
}

/// The fast arity of `function` and the number of trailing defaults a positional call with
/// `given` values fills, when the call binds without the binder; `None` otherwise
/// (keyword-only or variadic parameters, too many or too few values).
pub(super) fn binds_positionally(function: Gc<Function>, given: usize) -> Option<(usize, usize)> {
    let arity = function.fast_arity();
    if arity == NO_FAST_ARITY {
        return None;
    }
    let arity = usize::from(arity);
    if function.code().has_flags(CodeFlags::JS) && given != arity {
        // `JavaScript` binds missing parameters to `undefined` and drops excess values, never
        // Python defaults: [`bind_plan`] makes that binding.
        return None;
    }
    let available = Gc::<Tuple>::exact(function.defaults()).map_or(0, tuple::len);
    let fill = arity.checked_sub(given).filter(|&fill| fill <= available)?;
    Some((arity, fill))
}

/// Binds the `fill` trailing defaults of the exact function `callee` after the `given` values
/// at `window`, as constants under a `func.version` guard (the version changes with
/// `__defaults__`).
fn bind_defaults(
    rec: &mut Recorder,
    callee: Value,
    window: usize,
    given: usize,
    fill: usize,
) -> RecResult<()> {
    let Some(function) = Gc::<Function>::exact(callee) else {
        return Err(Abort("defaults of a non-function"));
    };
    if fill == 0 {
        return Ok(());
    }
    guard_function(rec, function)?;
    fill_defaults(rec, function, window, given, fill)
}

/// A private-name operation on a receiver that keeps the brand's elements in fields of its
/// own (`vm::js_runtime::private_fields`): a field or method read or a brand check (a window
/// of three values), or a field store or a field or method declaration (four). Guards the
/// helper, the operation, the brand and the receiver's exact type, which fixes where the
/// fields are, then reads or writes the element's field as an instance field behind the
/// presence guard the operation needs: a read or store needs the element, a declaration
/// its absence (on an instance this trace allocated, the load folds to the fresh field's
/// `UNBOUND` and the allocation can still sink). `false`, with nothing emitted, otherwise.
fn private_fields(rec: &mut Recorder, insn: &Insn, callee_slot: usize, callee: Value) -> RecResult<bool> {
    use compiler::opflags::JsPrivateOp;
    let selector = rec.value(insn.b).as_int();
    let Some((op, slot)) = JsPrivateOp::decode(selector) else { return Ok(false) };
    let receiver = rec.value(insn.b + 1);
    let token = rec.value(insn.b + 2);
    let Some((first, count)) = vm::js_runtime::private_fields(receiver, token) else { return Ok(false) };
    if slot >= count {
        return Ok(false);
    }
    let field = first + slot as u32;
    let rt = runtime(rec);
    let Some(capacity) = access::instance_fields(rt, receiver, field) else { return Ok(false) };
    // SAFETY: `private_fields` checked that the receiver's layout has every field of the brand.
    let present = unsafe { objects::instance::field_unchecked(receiver, field) } != Value::UNBOUND;
    let read = insn.c == 3;
    let fits = match op {
        JsPrivateOp::GetData => read && present,
        JsPrivateOp::Has => read,
        JsPrivateOp::SetField => !read && present,
        JsPrivateOp::Field | JsPrivateOp::Method => !read && !present,
        _ => false,
    };
    if !fits || (!read && rt.is_lazy_import(rec.value(insn.b + 3))) {
        return Ok(false);
    }
    let class = rt.type_of(receiver);
    let Some(object) = access::object_ref(rec, insn.b + 1)? else { return Ok(false) };
    let function = value_ref(rec, callee_slot)?;
    guard_identity(rec, function, callee)?;
    let selector_ref = rec.get(insn.b)?;
    let expected = rec.kint(selector)?;
    rec.guard(IrOp::EQ, selector_ref, expected)?;
    let brand = rec.get(insn.b + 2)?;
    guard_identity(rec, brand, token)?;
    guard_type_is(rec, object, class)?;
    let at = access::field_ref(rec, object, capacity, field)?;
    let loaded = rec.emit(IrOp::ILOAD, IrType::VAL, at.0, 0)?;
    let absent = kval(rec, Value::UNBOUND)?;
    rec.guard(if present { IrOp::NE } else { IrOp::EQ }, loaded, absent)?;
    let result = match op {
        JsPrivateOp::GetData => loaded,
        JsPrivateOp::Has => kval(rec, Value::from_bool(present))?,
        _ => {
            let value = value_ref(rec, insn.b + 3)?;
            rec.emit(IrOp::ISTORE, IrType::NIL, at.0, value.0)?;
            rec.emit(IrOp::OBAR, IrType::NIL, object.0, 0)?;
            if op == JsPrivateOp::SetField {
                value
            } else {
                kval(rec, Value::UNDEFINED)?
            }
        }
    };
    rec.set(insn.a, result);
    Ok(true)
}

/// A private method or function-/int-valued field (element `slot`) of a brand with one
/// receiver: its weak table's inline pair holds the receiver and its record. Keep the
/// table, not its weak key or the record, in trace roots.
fn inline_private_slot(
    rec: &mut Recorder, slot: usize, receiver: Value, object: IrRef, token: Value, brand: IrRef,
) -> RecResult<Option<IrRef>> {
    use crate::ir::ops::{XLOAD_VALUE, XLOAD_VOLATILE, XLOAD_WIDTH};
    let Some((table, offset, raw)) = vm::js_runtime::private_slot(slot, receiver, token) else { return Ok(None) };
    let ty = if raw.is_func() { IrType::FUNC } else if raw.is_int() { IrType::INT } else { return Ok(None) };
    guard_identity(rec, brand, token)?;
    let table = rec.kobj(table)?;
    let load = |rec: &mut Recorder, base: IrRef, byte: usize| -> RecResult<IrRef> {
        let byte = rec.ki64(byte as i64)?;
        let at = rec.emit(IrOp::ADD, IrType::PTR, base.0, byte.0)?;
        rec.emit(IrOp::XLOAD, IrType::VAL, at.0, XLOAD_WIDTH | XLOAD_VALUE | XLOAD_VOLATILE)
    };
    // GC may clear both words of the pair, and writes may replace a captured callback.
    let pair = rec.emit(IrOp::FREF, IrType::PTR, table.0, Field::HdrType as u16)?;
    let pair = {
        let byte = rec.ki64(offset)?;
        rec.emit(IrOp::ADD, IrType::PTR, pair.0, byte.0)?
    };
    let key = load(rec, pair, 0)?;
    let vacant = rec.kval(Value::UNBOUND)?;
    rec.guard(IrOp::NE, key, vacant)?;
    let object = rec.boxed(object)?;
    rec.guard(IrOp::EQ, key, object)?;
    // A live receiver keeps the record it was given.
    let record = load(rec, pair, 8)?;
    let record = rec.emit(IrOp::UNBOX, IrType::TUPLE.guarded(), record.0, 0)?;
    let items = rec.emit(IrOp::FREF, IrType::PTR, record.0, Field::TupleItem0 as u16)?;
    let raw = load(rec, items, slot * 8)?;
    rec.emit(IrOp::UNBOX, ty.guarded(), raw.0, 0).map(Some)
}

/// The [`PureCall`] of the method call `insn` (`def` on `receiver`), if any.
fn pure_plan(rec: &Recorder, insn: &Insn, def: &objects::MethodDef, receiver: Value) -> Option<PureCall> {
    let mut args = [Value::UNDEFINED; 3];
    for (index, arg) in args.iter_mut().enumerate().take(insn.c) {
        *arg = rec.value(insn.b + 1 + index);
    }
    vm::js_runtime::pure_call(runtime_mut(rec), def, receiver, &args[..insn.c])
}

/// Records the call `insn` of the builtin `def` that [`vm::js_runtime::pure_call`] planned,
/// with a callback whose body is pure (and maybe a `thisArg`, which such a body never reads):
/// guards keeping the plan valid, then the result without the call. An array's `forEach`
/// needs nothing more; the other calls make one helper call, so a closure made in the trace
/// for the call stays sunk.
fn record_pure_call(
    rec: &mut Recorder,
    insn: &Insn,
    callee_slot: usize,
    callee: Value,
    def: &objects::MethodDef,
    plan: PureCall,
) -> RecResult<()> {
    let slot = insn.b + 1 + plan.callback();
    let callback = Gc::<Function>::exact(rec.value(slot)).expect("a pure callback is a function");
    guard_target(rec, callee_slot, callee, def)?;
    let arg = rec.get(slot)?;
    if rec.ty(arg) != IrType::FUNC { return Err(Abort("untyped pure callback")); }
    // The code fixes the body, and with it the plan.
    let k = rec.kobj(callback.code().value(runtime(rec)))?;
    if super::fresh_function::Recipe::of(rec.ir(), arg).is_none_or(|recipe| recipe.code != k) {
        let code = rec.emit(IrOp::FLOAD, IrType::PTR, arg.0, Field::FuncCode as u16)?;
        let expected = access::kptr(rec, callback.code().as_ptr().addr())?;
        rec.guard(IrOp::EQ, code, expected)?;
    }
    let receiver = value_ref(rec, insn.b)?;
    match plan.on {
        PureOn::Array => {
            let list = list_ref(rec, receiver)?;
            // No holes or own properties: every element is an own data property.
            let aux = rec.emit(IrOp::FLOAD, IrType::U32, list.0, Field::HdrAux as u16)?;
            let zero = access::k32(rec, 0)?;
            rec.guard(IrOp::EQ, aux, zero)?;
            if plan.species() && guard_array_species(rec, receiver)? {
                return Err(Abort("array species unproven for a pure callback"));
            }
        }
        // The helper checks the receiver.
        PureOn::Typed => {}
        PureOn::From => {
            guard_identity(rec, receiver, rec.value(insn.b))?;
        }
    }
    // A tracing function set while the trace runs must see the calls.
    guard_unset(rec, vm::js_runtime::window_observers(runtime(rec)).tracing)?;
    let result = if plan.helper() {
        let extra = match plan.op {
            _ if plan.on == PureOn::From => value_ref(rec, insn.b + 1)?,
            PureOp::Reduce | PureOp::ReduceRight if insn.c == 2 => value_ref(rec, insn.b + 2)?,
            PureOp::Reduce | PureOp::ReduceRight => rec.kval(Value::MISSING)?,
            _ => rec.kval(Value::UNDEFINED)?,
        };
        let selector = rec.ki64(plan.selector())?;
        let argument = rec.ki64(plan.argument)?;
        let constant = rec.constant(plan.constant)?;
        let result = helpers::call(rec, helpers::natives::JS_PURE_CALL, &[selector, argument, constant, receiver, extra])?;
        if plan.declines() {
            let unbound = rec.kval(Value::UNBOUND)?;
            rec.guard(IrOp::NE, result, unbound)?;
        }
        result
    } else {
        rec.kval(Value::UNDEFINED)?
    };
    rec.set(insn.a, result);
    Ok(())
}

/// Guards that the byte at the address `flag` (an observer's switch) stays zero.
fn guard_unset(rec: &mut Recorder, flag: usize) -> RecResult<()> {
    use crate::ir::ops::XLOAD_VOLATILE;
    let unset = ir_ok(rec.ir().k32(IrType::U8, 0))?;
    let at = access::kptr(rec, flag)?;
    let set = rec.emit(IrOp::XLOAD, IrType::U8, at.0, XLOAD_VOLATILE)?;
    rec.guard(IrOp::EQ, set, unset)
}

/// Guards the run-time conditions of `vm::js_runtime::can_trace_window` for the exact list
/// `array` (its configuration ones held at recording): at most `WINDOW_MAX` items, no
/// allocation observer, tracing function, CPU profiler or stack sampler, no pending trace
/// poll, and room for the window's two frames below the recursion limit.
fn guard_window(rec: &mut Recorder, array: IrRef) -> RecResult<()> {
    use crate::ir::ops::XLOAD_VOLATILE;
    let list = list_ref(rec, array)?;
    let len = rec.emit(IrOp::FLOAD, IrType::I64, list.0, Field::ListLen as u16)?;
    let most = rec.ki64(vm::js_runtime::WINDOW_MAX as i64)?;
    rec.guard(IrOp::LE, len, most)?;
    helpers::guard_unobserved_allocs(rec)?;
    let observers = vm::js_runtime::window_observers(runtime(rec));
    for flag in [observers.tracing, observers.profiling] {
        guard_unset(rec, flag)?;
    }
    let zero = access::k32(rec, 0)?;
    if let Some(sampler) = observers.sampler {
        let at = access::kptr(rec, sampler)?;
        let set = rec.emit(IrOp::XLOAD, IrType::I64, at.0, 3 | XLOAD_VOLATILE)?;
        let null = rec.ki64(0)?;
        rec.guard(IrOp::EQ, set, null)?;
    }
    let poll = rec.emit(IrOp::FLOAD, IrType::U32, IrRef::TH.0, Field::ThPoll as u16)?;
    let bits = access::k32(rec, abi::Thread::TRACE_POLL_BITS)?;
    let pending = rec.emit(IrOp::BAND, IrType::U32, poll.0, bits.0)?;
    rec.guard(IrOp::EQ, pending, zero)?;
    let wide = |rec: &mut Recorder, field: Field| -> RecResult<IrRef> {
        let word = rec.emit(IrOp::FLOAD, IrType::U32, IrRef::TH.0, field as u16)?;
        rec.emit(IrOp::CONV, IrType::I64, word.0, conv_mode(IrType::U32, IrType::I64))
    };
    let depth = wide(rec, Field::ThDepth)?;
    let limit = wide(rec, Field::ThRecursionLimit)?;
    let two = rec.ki64(2)?;
    let after = rec.emit(IrOp::ADD, IrType::I64, depth.0, two.0)?;
    rec.guard(IrOp::LT, after, limit)
}

/// `array` typed as the exact list it was recorded as.
fn list_ref(rec: &mut Recorder, array: IrRef) -> RecResult<IrRef> {
    if rec.ty(array).base() == IrType::LIST {
        return Ok(array);
    }
    rec.emit(IrOp::UNBOX, IrType::LIST.guarded(), array.0, 0)
}

/// Guards `vm::js_runtime::array_species_proof` for the exact list `array`: it has no own
/// properties (`hdr.aux`), `Array.prototype`'s keys and its `constructor` entry are as
/// recorded and that constructor is `Array` at its recorded version. Whether the helper
/// must still check the species: only when the proof does not hold at recording.
fn guard_array_species(rec: &mut Recorder, array: IrRef) -> RecResult<bool> {
    let Some((proto, keys, slot, ctor, version)) = vm::js_runtime::array_species_proof(runtime(rec)) else {
        return Ok(true);
    };
    let list = list_ref(rec, array)?;
    let aux = rec.emit(IrOp::FLOAD, IrType::U32, list.0, Field::HdrAux as u16)?;
    let own = access::k32(rec, objects::list::JS_PROPERTIES)?;
    let flag = rec.emit(IrOp::BAND, IrType::U32, aux.0, own.0)?;
    let zero = access::k32(rec, 0)?;
    rec.guard(IrOp::EQ, flag, zero)?;
    let proto_ref = rec.kobj(proto.value(runtime(rec)))?;
    access::guard_keys_version(rec, proto_ref, Some(proto), keys)?;
    // SAFETY: the keys version just read pins the entry.
    let at = unsafe { objects::dict::value_slot(proto, slot) };
    let constructor = access::slot_value(rec, proto, at)?;
    let expected = rec.kval(ctor.value(runtime(rec)))?;
    rec.guard(IrOp::EQ, constructor, expected)?;
    let class = rec.kobj(ctor.value(runtime(rec)))?;
    let loaded = rec.emit(IrOp::FLOAD, IrType::U32, class.0, Field::TypeVersion as u16)?;
    let expected = access::k32(rec, version)?;
    rec.guard(IrOp::EQ, loaded, expected)?;
    Ok(false)
}

/// A private field or method (element `slot`) of a receiver with a record in the brand
/// `token`, which is guarded: its record from the brand's weak table (one lookup, shared by
/// the receiver's other private reads until a store or collection), then the element, which
/// must be present.
fn private_element(
    rec: &mut Recorder, slot: usize, receiver: Value, object: IrRef, token: Value, brand: IrRef,
) -> RecResult<Option<IrRef>> {
    use crate::ir::ops::{XLOAD_VALUE, XLOAD_WIDTH};
    let Some(table_value) = vm::js_runtime::private_table(receiver, token) else { return Ok(None) };
    guard_identity(rec, brand, token)?;
    let hashed = vm::js_runtime::private_hashed(receiver, token);
    let table = rec.kobj(table_value)?;
    let object = rec.boxed(object)?;
    let record = if let Some((_, base, shift)) = hashed {
        hashed_record(rec, table, object, base, shift)?
    } else {
        let record = helpers::call(rec, helpers::members::JS_PRIVATE_RECORD, &[table, object])?;
        let missing = rec.kval(Value::MISSING)?;
        rec.guard(IrOp::NE, record, missing)?;
        record
    };
    // A brand's table holds nothing but records.
    let record = rec.emit(IrOp::UNBOX, IrType::TUPLE, record.0, 0)?;
    let items = rec.emit(IrOp::FREF, IrType::PTR, record.0, Field::TupleItem0 as u16)?;
    let byte = rec.ki64((slot * 8) as i64)?;
    let at = rec.emit(IrOp::ADD, IrType::PTR, items.0, byte.0)?;
    let element = rec.emit(IrOp::XLOAD, IrType::VAL, at.0, XLOAD_WIDTH | XLOAD_VALUE)?;
    // SAFETY: `table` is the brand's live table, which the receiver has a record in.
    let observed = unsafe { vm::js_runtime::private_record(table_value, receiver) };
    if Gc::<Tuple>::exact(observed).and_then(|record| tuple::item_at(record, slot)).is_some_and(|value| value.is_int()) {
        // An int field: its type guard also rejects an absent element (UNBOUND).
        return rec.emit(IrOp::UNBOX, IrType::INT.guarded(), element.0, 0).map(Some);
    }
    // A record's absent element (not yet initialized, or an accessor's slot) is UNBOUND.
    let absent = rec.kval(Value::UNBOUND)?;
    rec.guard(IrOp::NE, element, absent)?;
    Ok(Some(element))
}

/// The value of `object`'s entry in the weak table `table` read in place, as
/// `weak_collections::Entries::find` finds it when the entry is in its home slot or the next
/// one: the slots' address and shift (at byte offsets `base` and `shift` of the table) give
/// the home slot of `object`'s bits; a receiver further along exits.
fn hashed_record(rec: &mut Recorder, table: IrRef, object: IrRef, base: i64, shift: i64) -> RecResult<IrRef> {
    use crate::ir::ops::{XLOAD_VALUE, XLOAD_WIDTH, conv_mode};
    // Inserting reallocates the slots and a collection moves entries back along their runs:
    // the loads are ordinary ones, which a store or a call that may store kills.
    let header = rec.emit(IrOp::FREF, IrType::PTR, table.0, Field::HdrType as u16)?;
    let field = |rec: &mut Recorder, offset: i64, ty: IrType, width: u16| -> RecResult<IrRef> {
        let byte = rec.ki64(offset)?;
        let at = rec.emit(IrOp::ADD, IrType::PTR, header.0, byte.0)?;
        rec.emit(IrOp::XLOAD, ty, at.0, width)
    };
    // No slots until the first insertion: shift 0 then, and never again after.
    let shift = field(rec, shift, IrType::U32, 2)?;
    let zero = access::k32(rec, 0)?;
    rec.guard(IrOp::NE, shift, zero)?;
    let slots = field(rec, base, IrType::PTR, 3)?;
    let shift = rec.emit(IrOp::CONV, IrType::I64, shift.0, conv_mode(IrType::U32, IrType::I64))?;
    let key = rec.emit(IrOp::CONV, IrType::I64, object.0, conv_mode(IrType::VAL, IrType::I64))?;
    let four = rec.ki64(4)?;
    let golden = rec.ki64(0x9E37_79B9_7F4A_7C15_u64.cast_signed())?;
    let scaled = rec.emit(IrOp::BSHR, IrType::I64, key.0, four.0)?;
    let scaled = rec.emit(IrOp::MUL, IrType::I64, scaled.0, golden.0)?;
    let home = rec.emit(IrOp::BSHR, IrType::I64, scaled.0, shift.0)?;
    let slot = |rec: &mut Recorder, index: IrRef| -> RecResult<IrRef> {
        let byte = rec.emit(IrOp::BSHL, IrType::I64, index.0, four.0)?;
        rec.emit(IrOp::ADD, IrType::PTR, slots.0, byte.0)
    };
    let at_home = slot(rec, home)?;
    let first = rec.emit(IrOp::XLOAD, IrType::I64, at_home.0, 3)?;
    let one = rec.ki64(1)?;
    let ones = rec.ki64(-1)?;
    let mask = rec.emit(IrOp::BSHR, IrType::I64, ones.0, shift.0)?;
    let next = rec.emit(IrOp::ADD, IrType::I64, home.0, one.0)?;
    let next = rec.emit(IrOp::BAND, IrType::I64, next.0, mask.0)?;
    let at_first = rec.emit(IrOp::CMPEQ, IrType::BOOL, first.0, key.0)?;
    let pair = rec.emit(IrOp::CARG, IrType::NIL, home.0, next.0)?;
    let index = rec.emit(IrOp::SELECT, IrType::I64, at_first.0, pair.0)?;
    let at = slot(rec, index)?;
    let stored = rec.emit(IrOp::XLOAD, IrType::I64, at.0, 3)?;
    rec.guard(IrOp::EQ, stored, key)?;
    let eight = rec.ki64(8)?;
    let value = rec.emit(IrOp::ADD, IrType::PTR, at.0, eight.0)?;
    rec.emit(IrOp::XLOAD, IrType::VAL, value.0, XLOAD_WIDTH | XLOAD_VALUE)
}

/// Pins the function and guards its current code and defaults.
fn guard_function(rec: &mut Recorder, function: Gc<Function>) -> RecResult<IrRef> {
    let value = function.value(runtime(rec));
    let constant = rec.kobj(value)?;
    let version = function.version();
    crate::deps::guard_version(rec, value, constant, Field::FuncVersion, version, version)?;
    Ok(constant)
}

/// Copies trailing defaults under the caller's function version guard.
fn fill_defaults(
    rec: &mut Recorder,
    function: Gc<Function>,
    window: usize,
    given: usize,
    fill: usize,
) -> RecResult<()> {
    if fill == 0 {
        return Ok(());
    }
    let defaults = Gc::<Tuple>::exact(function.defaults()).ok_or(Abort("missing defaults"))?;
    let first = tuple::len(defaults) - fill;
    for index in 0..fill {
        let default = tuple::item_at(defaults, first + index).unwrap_or(Value::NONE);
        let constant = rec.constant(default)?;
        rec.set(window + given + index, constant);
    }
    Ok(())
}

/// Inlines the call of the exact Python function `callee` (in slot `callee_slot`) with the
/// `given` positional values at `window..window+given` of the current frame: the callee
/// identity guard (code and linked entry for an exact-arity closure), the trailing
/// defaults ([`bind_defaults`]), then the callee frame
/// ([`Recorder::push_frame`]); a signature that needs the binder (keyword-only parameters,
/// `*args`, `**kwargs`) is bound at recording ([`inline_bound`]). A generator function's call
/// (which only creates the generator) runs through `CALLG`.
fn inline_python(
    rec: &mut Recorder,
    insn: &Insn,
    callee_slot: usize,
    callee: Value,
    window: usize,
    given: usize,
    has_receiver: bool,
) -> RecResult<()> {
    let Some(function) = Gc::<Function>::exact(callee) else {
        return refused("call into Python: not a function");
    };
    // A Node-API function runs its C callback without a frame of its own
    // (`napi_api::direct_call`): the call is a generic step, as a native's is, pinned to
    // this function (another closure of its code is another C callback).
    // SAFETY: this is the active recording's live runtime.
    if vm::js_runtime::napi_api::is_function(unsafe { vm::VmThread::from_rt_ref(runtime(rec)) }, function) {
        let callee_ref = value_ref(rec, callee_slot)?;
        guard_identity(rec, callee_ref, callee)?;
        return generic::callg(rec, insn);
    }
    if function.code().is_resumable() {
        return new_generator(rec, insn, callee_slot, callee, window, given, has_receiver);
    }
    let callee_ref = value_ref(rec, callee_slot)?;
    if super::fresh_function::inline(rec, function, callee_ref, window, given)? {
        return Ok(());
    }
    if !callee_ref.is_const() {
        let code = function.code();
        if code.has_flags(CodeFlags::JS) {
            let actual = rec.get(callee_slot)?;
            return inline_js(rec, function, actual, window, JsInputs::Window(given), has_receiver);
        }
        // For a full positional window neither defaults nor closure identity affect binding.
        // Keep the live function for capture and namespace loads and for exits inside it.
        if !function.closure().is_none() && usize::from(function.fast_arity()) == given {
            let actual = rec.get(callee_slot)?;
            if !actual.is_const() {
                let typed = guard_linked_closure(rec, actual, code)?;
                return rec.push(callee, super::Binding::Window(window), given, None, Some(typed));
            }
        }
    }
    guard_identity(rec, callee_ref, callee)?;
    let Some((arity, fill)) = binds_positionally(function, given) else {
        let code = function.code();
        if code.has_flags(CodeFlags::JS)
            && (code.has_flags(CodeFlags::VARARGS)
                || code.has_flags(CodeFlags::JS_ARGUMENTS)
                || code.has_flags(CodeFlags::JS_ARGC))
        {
            // A rest parameter, `arguments` or `JS_ARGC` count of a function known by
            // identity (a method found on its class) is bound as a live closure's is.
            let actual = rec.get(callee_slot)?;
            return inline_js(rec, function, actual, window, JsInputs::Window(given), has_receiver);
        }
        let inputs = window_refs(rec, window..window + given)?;
        return inline_bound(rec, callee, window, &inputs, given, &[], true, has_receiver);
    };
    bind_defaults(rec, callee, window, given, fill)?;
    rec.push_frame(callee, window, arity)
}

/// The call of the exact resumable function `callee` (in slot `callee_slot`) with exactly
/// its plain positional parameters (`given` values at `window..`), which only creates the
/// generator (coroutine, async generator): the callee's code guarded, `gen_new` makes the
/// object and the values are stored into its image (with the write barrier), the object to A.
/// A body the trace enters later reads those values from the slot map
/// ([`Recorder::note_fresh_gen`]). Any other binding runs through `CALLG`.
fn new_generator(
    rec: &mut Recorder,
    insn: &Insn,
    callee_slot: usize,
    callee: Value,
    window: usize,
    given: usize,
    has_receiver: bool,
) -> RecResult<()> {
    let Some(function) = Gc::<Function>::exact(callee) else {
        return generic::callg(rec, insn);
    };
    let code = function.code();
    // A JS async function's call runs its body to the first `await` and returns a promise;
    // a JS async generator's returns its wrapper (`vm::call::finish_generator`). Neither is
    // the raw object `gen_new` makes, so the interpreter's call does it.
    if js_async_function(function) {
        // The interpreter starts the coroutine in the driver from a method call that binds
        // its receiver as `this` (`call::js_this_method_from_frame`, the canonical form), and
        // from a plain call's `CALL_PY_EXACT` generator plan.
        if has_receiver {
            if insn.op == Op::CALL_METHOD
                && insn.form == Op::CALL_METHOD
                && code.has_flags(CodeFlags::JS_THIS)
            {
                return eager_call(rec, callee_slot, function, Some(window), window + 1..window + given);
            }
        } else if insn.op == Op::CALL
            && insn.form == Op::CALL_PY_EXACT
            && window == insn.b
            && vm::jit_api::plain_call_starts_coroutine(&rec.code(), insn.x as usize, function, given)
        {
            return eager_call(rec, callee_slot, function, None, window..window + given);
        }
        return Err(Abort(JS_ASYNC_CALL));
    }
    if code.has_flags(CodeFlags::JS)
        && (code.has_flags(CodeFlags::COROUTINE) || code.has_flags(CodeFlags::ASYNC_GENERATOR))
    {
        return generic::callg(rec, insn);
    }
    let plain = !function.entry().is_null()
        && code.argcount() == given
        && code.kwonly() == 0
        && !code.has_flags(CodeFlags::VARARGS)
        && !code.has_flags(CodeFlags::VARKEYWORDS);
    if !plain {
        return generic::callg(rec, insn);
    }
    // The code, not the function, is guarded: a generator expression (or a nested generator
    // function) is a new closure at each evaluation, all of one code.
    let typed = rec.get(callee_slot)?;
    let loaded = rec.emit(IrOp::FLOAD, IrType::PTR, typed.0, Field::FuncCode as u16)?;
    rec.kobj(code.value(runtime(rec)))?;
    let expected = access::kptr(rec, code.as_ptr() as usize)?;
    rec.guard(IrOp::EQ, loaded, expected)?;
    let callee_ref = value_ref(rec, callee_slot)?;
    if rec.defer_generator(insn, callee_slot, callee, window)? {
        return Ok(());
    }
    let args = window_refs(rec, window..window + given)?;
    let nargs = ki64(
        rec,
        i64::try_from(given).map_err(|_| Abort("too many arguments"))?,
    )?;
    let made = helpers::call(rec, helpers::GEN_NEW, &[callee_ref, nargs])?;
    rec.guard_accepted(made)?;
    let g = rec.emit(IrOp::UNBOX, IrType::OBJ.guarded(), made.0, 0)?;
    let first = code.param_base();
    let mut params = Vec::with_capacity(given);
    for (index, arg) in args.into_iter().enumerate() {
        let boxed = rec.boxed(arg)?;
        let at = access::gen_slot(rec, g, first + index)?;
        rec.emit(IrOp::ASTORE, IrType::NIL, at.0, boxed.0)?;
        params.push((first + index, arg));
    }
    rec.emit(IrOp::OBAR, IrType::NIL, g.0, 0)?;
    rec.set(insn.a, g);
    rec.note_fresh_gen(g, params);
    Ok(())
}

/// The abort of a JS async function's call. Outside a recording the interpreter starts the
/// coroutine as a frame of the running driver (`vm::call::start_js_coroutine`), which a
/// `CALLG` step would leave the trace for on every run: the trace ends before the call
/// ([`Recorder::fall_back`]) and goes on at the stitch point after it.
const JS_ASYNC_CALL: &str = "JS async call starts in the interpreter";

/// Records the call of the JS async function `function` (in slot `target_slot`), which the
/// interpreter starts in the driver, through its body ([`Recorder::push_eager_frame`]):
/// `receiver` is the slot bound as `this` (none for a call that binds none), `args` the
/// argument slots. A function whose start needs the binder ends the trace before the call.
fn eager_call(
    rec: &mut Recorder,
    target_slot: usize,
    function: Gc<Function>,
    receiver: Option<usize>,
    args: Range<usize>,
) -> RecResult<()> {
    let Some(implicit_this) = vm::jit_api::eager_frame_binding(function) else {
        return Err(Abort(JS_ASYNC_CALL));
    };
    // An allocation observer sees the ordinary call (`vm::call::start_js_coroutine` declines
    // while one is armed): no inline start then, and a trace leaves before the call once
    // one is.
    if runtime(rec).heap().alloc_observed() {
        return Err(Abort(JS_ASYNC_CALL));
    }
    helpers::guard_unobserved_allocs(rec)?;
    let code = function.code();
    let actual = rec.get(target_slot)?;
    let typed = if actual.is_const() {
        let value = function.value(runtime(rec));
        let version = function.version();
        crate::deps::guard_version(rec, value, actual, Field::FuncVersion, version, version)?;
        actual
    } else {
        guard_linked_closure(rec, actual, code)?
    };
    let receiver = match receiver {
        Some(slot) => Some(rec.get_val(slot)?),
        None => None,
    };
    let args = args.map(|slot| rec.get_val(slot)).collect::<RecResult<Vec<_>>>()?;
    rec.push_eager_frame(function, typed, receiver, &args, implicit_this)
}

/// Whether `function` is a JS async function.
fn js_async_function(function: Gc<Function>) -> bool {
    let code = function.code();
    code.has_flags(CodeFlags::JS) && GenKind::of(&code) == Some(GenKind::Coroutine)
}

/// Most keyword values a call binds at recording.
const MAX_KEYWORDS: usize = 8;

/// Most items of a `*` pack a `CALL_EX` unpacks at recording.
pub(in crate::record) const MAX_STAR_ITEMS: usize = 16;

/// Where one parameter of a call bound at recording ([`bind_plan`]) gets its value.
#[derive(Clone)]
enum Param {
    /// The call's input value at this index (positional values first, then keyword values).
    Input(usize),
    /// A positional default: an item of the immutable defaults tuple `func.version` fixes.
    Default(Value),
    /// A keyword-only default: the live value of this entry of the keyword-defaults dict.
    KwDefault(u32),
    /// `*args`: a tuple of the inputs in this range.
    VarArgs(Range<usize>),
    /// A `JavaScript` rest array of these inputs (a sinkable `NEWLIST`).
    JsRest(Range<usize>),
    /// `**kwargs`: a dict of these keyword names and the indices of their inputs, in order.
    VarKw(Vec<(Value, usize)>),
}

/// A call's binding computed at recording (CPython's `initialize_locals`): one entry per
/// parameter slot, and the keyword-defaults dict with its keys version when an entry reads it.
struct BindPlan {
    /// The parameters in slot order, `*args` and `**kwargs` included.
    params: Vec<Param>,
    /// The `__kwdefaults__` dict and its keys version, when a [`Param::KwDefault`] reads it.
    kwdefaults: Option<(Gc<Dict>, u32)>,
}

/// The binding of a call of `function` with `npos` positional inputs followed by one input
/// per keyword name of `names` (exact strs), as the interpreter's binder makes it.
///
/// `None` whenever the binder would raise (too many or missing values, an unexpected or
/// repeated keyword) or the binding depends on more than the call's guards fix: a resumable
/// or unversioned function, parameters not starting at slot 0, more than [`MAX_KEYWORDS`]
/// names, a keyword-only default missing from an exact-dict `__kwdefaults__` with a keys
/// version, or (`ordered` false: the names come from a `**` pack whose order the guards do
/// not fix) any keyword collected into `**kwargs`, whose exact key object must survive.
fn bind_plan(
    rt: &mut Rt,
    function: Gc<Function>,
    npos: usize,
    names: &[Value],
    ordered: bool,
    has_receiver: bool,
) -> Option<BindPlan> {
    let code = function.code();
    if function.entry().is_null()
        || code.is_resumable()
        || code.param_base() != 0
        || function.version() == 0
        || names.len() > MAX_KEYWORDS
    {
        return None;
    }
    if code.has_flags(CodeFlags::JS) {
        return js_bind_plan(code, npos, names, has_receiver);
    }
    let argcount = code.argcount();
    let total = argcount + code.kwonly();
    let varargs = code.has_flags(CodeFlags::VARARGS);
    let varkw = code.has_flags(CodeFlags::VARKEYWORDS);
    let mut params: Vec<Option<Param>> = vec![None; code.param_count()];
    let copied = npos.min(argcount);
    for (index, param) in params.iter_mut().enumerate().take(copied) {
        *param = Some(Param::Input(index));
    }
    if varargs {
        *params.get_mut(total)? = Some(Param::VarArgs(copied..npos));
    } else if npos > argcount {
        return None;
    }
    let mut collected = Vec::new();
    for (index, &keyword) in names.iter().enumerate() {
        let key = Gc::<Str>::exact(keyword)?;
        let found = (code.posonly()..total).find(|&slot| {
            let name = code.slot_name(slot);
            name == keyword || Gc::<Str>::exact(name).is_some_and(|name| string::eq(name, key))
        });
        match found {
            Some(slot) if params[slot].is_none() => {
                params[slot] = Some(Param::Input(npos + index));
            }
            None if varkw && !collected.iter().any(|&(name, _)| {
                Gc::<Str>::exact(name).is_some_and(|previous| string::eq(previous, key))
            }) => collected.push((keyword, npos + index)),
            _ => return None,
        }
    }
    if varkw {
        // Lookup guards on a runtime **pack establish equality but not key identity.
        // Only a recipe (or constant keyword names) can reproduce the collected keys.
        if !ordered && !collected.is_empty() {
            return None;
        }
        *params.get_mut(total + usize::from(varargs))? = Some(Param::VarKw(collected));
    }
    let defaults = Gc::<Tuple>::downcast(function.defaults());
    let defcount = defaults.map_or(0, tuple::len);
    for (slot, param) in params.iter_mut().enumerate().take(argcount).skip(copied) {
        if param.is_none() {
            let index = (slot + defcount).checked_sub(argcount)?;
            let default = defaults.and_then(|defaults| tuple::item_at(defaults, index))?;
            *param = Some(Param::Default(default));
        }
    }
    let mut kwdefaults = None;
    for (slot, param) in params.iter_mut().enumerate().take(total).skip(argcount) {
        if param.is_some() {
            continue;
        }
        let mapping = Gc::<Dict>::exact(function.kwdefaults())?;
        let name = Gc::<Str>::exact(code.slot_name(slot))?;
        let index = dict::str_entry_index(mapping, name)?;
        if kwdefaults.is_none() {
            let version = dict::keys_version(rt, mapping);
            if version == 0 {
                return None;
            }
            kwdefaults = Some((mapping, version));
        }
        *param = Some(Param::KwDefault(index));
    }
    let params = params.into_iter().collect::<Option<Vec<_>>>()?;
    Some(BindPlan { params, kwdefaults })
}

/// The binding of a positional call of `JavaScript` code (`CodeFlags::JS`) with `npos`
/// inputs, as `vm::call::bind_js_params` makes it: the first inputs in order, `undefined` for
/// every missing parameter (default-value expressions run in the prologue), excess inputs
/// dropped. When `JS_THIS` is set, slot 0 is `this`: a call with `has_receiver` already has
/// `this` in `inputs[0]`; without a receiver the call is refused so the binder supplies
/// `undefined` as `this`. A rest parameter (`VARARGS`) takes an array of the excess inputs
/// and a `JS_ARGC` count slot the count of explicit ones; keyword parameters or keyword
/// inputs are refused.
fn js_bind_plan(
    code: Gc<vm::code::Code>,
    npos: usize,
    names: &[Value],
    has_receiver: bool,
) -> Option<BindPlan> {
    if (code.has_flags(CodeFlags::JS_THIS) && (!has_receiver || npos == 0))
        || code.has_flags(CodeFlags::VARKEYWORDS)
        || code.kwonly() != 0
        || !names.is_empty()
    {
        return None;
    }
    let argcount = code.argcount();
    let rest = code.has_flags(CodeFlags::VARARGS);
    let argc = code.has_flags(CodeFlags::JS_ARGC);
    if code.param_count() != argcount + usize::from(rest) + usize::from(argc) {
        return None;
    }
    let mut params: Vec<Param> = (0..argcount)
        .map(|index| {
            if index < npos {
                Param::Input(index)
            } else {
                Param::Default(Value::UNDEFINED)
            }
        })
        .collect();
    if rest {
        // `bind_js_params`'s rest array: the inputs past the formal parameters.
        params.push(Param::JsRest(npos.min(argcount)..npos));
    }
    if argc {
        // The count `bind_js_params` stores: the inputs less the `this` slot.
        let this_slot = usize::from(code.has_flags(CodeFlags::JS_THIS) || code.has_flags(CodeFlags::METHOD));
        params.push(Param::Default(vm::call::argc_value(npos.saturating_sub(this_slot))));
    }
    Some(BindPlan {
        params,
        kwdefaults: None,
    })
}

/// Inlines the call of the exact Python function `callee` with `inputs` (`npos` positional
/// values, then one per keyword name of `names`) bound at recording ([`bind_plan`]) into its
/// frame at `window`, with no binder at run time; a call the binder would reject (or one
/// [`bind_plan`] declines) is a refused call, so it raises in the interpreter.
///
/// The caller has guarded the callee (its identity, or a bound method's `__func__`) and the
/// shape of every input. Here: `func.version` (it changes with `__code__`, `__defaults__`,
/// `__kwdefaults__` and `__closure__`), the keyword-defaults dict's keys version when a
/// default comes from it (its live value is loaded), then the `*args` tuple (`NEWTUPLE`,
/// sinkable) and the `**kwargs` dict (sinkable `NEWDICT`) built from the
/// inputs, every parameter slot from `window` on written, and the callee frame entered.
fn inline_bound(
    rec: &mut Recorder,
    callee: Value,
    window: usize,
    inputs: &[IrRef],
    npos: usize,
    names: &[Value],
    ordered: bool,
    has_receiver: bool,
) -> RecResult<()> {
    let Some(function) = Gc::<Function>::exact(callee) else {
        return refused("call into Python: not a function");
    };
    let Some(plan) = bind_plan(
        access::runtime_mut(rec),
        function,
        npos,
        names,
        ordered,
        has_receiver,
    ) else {
        return refused("call into Python: binding refused");
    };
    let func = rec.kobj(callee)?;
    let version = function.version();
    crate::deps::guard_version(rec, callee, func, Field::FuncVersion, version, version)?;
    // Every value first: the window keeps the call's inputs (the instruction's state for
    // every exit) until the slots are written at once.
    let mut refs = Vec::with_capacity(plan.params.len());
    for param in &plan.params {
        let r = match param {
            &Param::Input(index) => *inputs
                .get(index)
                .ok_or(Abort("binding past the call's values"))?,
            &Param::Default(value) => rec.constant(value)?,
            &Param::KwDefault(index) => {
                let (mapping, version) = plan
                    .kwdefaults
                    .ok_or(Abort("keyword default without its dict"))?;
                access::versioned_entry(rec, mapping, version, index)?
            }
            Param::VarArgs(range) => {
                let values = inputs
                    .get(range.clone())
                    .ok_or(Abort("binding past the call's values"))?;
                access::new_tuple(rec, values)?
            }
            Param::JsRest(range) => {
                let values = inputs
                    .get(range.clone())
                    .ok_or(Abort("binding past the call's values"))?;
                access::new_list(rec, values)?
            }
            Param::VarKw(pairs) => {
                let fields = pairs.iter().map(|&(name, index)| {
                    inputs.get(index).copied().map(|value| (name, value))
                        .ok_or(Abort("binding past the call's values"))
                }).collect::<RecResult<Vec<_>>>()?;
                super::fixed_dict::new(rec, &fields)?
            }
        };
        refs.push(r);
    }
    let count = refs.len();
    for (slot, r) in refs.into_iter().enumerate() {
        rec.set(window + slot, r);
    }
    rec.push_frame(callee, window, count)
}

/// Guards a live function's exact tag and current code without pinning its captures.
pub(super) fn guard_closure_code(rec: &mut Recorder, actual: IrRef, code: Gc<vm::code::Code>) -> RecResult<IrRef> {
    let typed = if rec.ty(actual).base() == IrType::FUNC { actual } else {
        rec.emit(IrOp::UNBOX, IrType::FUNC.guarded(), actual.0, 0)?
    };
    let current = rec.emit(IrOp::FLOAD, IrType::PTR, typed.0, Field::FuncCode as u16)?;
    rec.kobj(code.value(runtime(rec)))?;
    let expected = access::kptr(rec, code.as_ptr() as usize)?;
    rec.guard(IrOp::EQ, current, expected)?;
    Ok(typed)
}

/// [`guard_closure_code`], and that the function is linked: a closure made since its code
/// was last entered may not be, and a frame of it restored at an exit would have no
/// constants to run from.
pub(super) fn guard_linked_closure(rec: &mut Recorder, actual: IrRef, code: Gc<vm::code::Code>) -> RecResult<IrRef> {
    // A linked function's `KBASE` is its code's: frames the trace builds for it return
    // through it. One made before the code was prepared keeps the unlinked header's until
    // the binder links it.
    if !code.is_prepared() || code.kbase().is_null() {
        return Err(Abort("unlinked closure"));
    }
    let typed = guard_closure_code(rec, actual, code)?;
    let kbase = rec.emit(IrOp::FLOAD, IrType::PTR, typed.0, Field::FuncKbase as u16)?;
    let linked = access::kptr(rec, code.kbase().addr())?;
    rec.guard(IrOp::EQ, kbase, linked)?;
    Ok(typed)
}

/// `CALL` already has its inputs in the right window; a spread call does not.
#[derive(Clone, Copy)]
enum JsInputs<'a> {
    Window(usize),
    Packed(&'a [IrRef]),
}

/// The positional binder for a JS function depends on its current code, not its
/// closure identity or Python defaults. Use the live function in frame snapshots,
/// global namespace guards, and capture loads. Handles a staged method receiver and
/// missing/excess callback arguments as well as an exact call window.
///
/// A rest parameter (`...rest`) is bound to a new array of the inputs past the positional
/// parameters (`NEWLIST`, sunk when it does not escape), and `arguments` to a new arguments
/// object of the explicit inputs, as the interpreter's binder (`call::bind`) makes them.
fn inline_js(
    rec: &mut Recorder, function: Gc<Function>, actual: IrRef, window: usize,
    inputs: JsInputs<'_>, has_receiver: bool,
) -> RecResult<()> {
    let code = function.code();
    let params = code.argcount();
    let rest = code.has_flags(CodeFlags::VARARGS);
    let arguments = code.has_flags(CodeFlags::JS_ARGUMENTS);
    let argc = code.has_flags(CodeFlags::JS_ARGC);
    let bound = params + usize::from(rest) + usize::from(arguments) + usize::from(argc);
    if code.kwonly() != 0 || code.param_base() != 0 || code.param_count() != bound
        || code.has_flags(CodeFlags::VARKEYWORDS)
    {
        return refused("call into Python: binding refused");
    }
    let implicit_this = !has_receiver && code.has_flags(CodeFlags::JS_THIS)
        && (!code.has_flags(CodeFlags::METHOD) || rec.code().has_flags(CodeFlags::JS));
    let shift = usize::from(implicit_this);
    if shift > params { return refused("malformed JS function"); }
    // A closure this trace made of this prepared code, unseen by guest code since: its code
    // and entry are the construction's, so it needs no guard (and stays sinkable).
    let fresh = !function.entry().is_null()
        && super::fresh_function::Recipe::of(rec.ir(), actual)
            .is_some_and(|recipe| rec.ir().const_bits(recipe.code) == Some(code.value(runtime(rec)).to_bits()))
        && super::fresh_function::private(rec.ir(), actual);
    let typed = if fresh {
        actual
    } else if code.has_flags(CodeFlags::NESTED) || function.entry().is_null() {
        guard_linked_closure(rec, actual, code)?
    } else {
        // A function defined at the top level is made once per evaluation of its module:
        // pinning its identity makes its captures, globals and code constants of the trace,
        // under one guard (and a version dependency) instead of a load chain per entry.
        let value = function.value(runtime(rec));
        let constant = guard_identity(rec, actual, value)?;
        let version = function.version();
        crate::deps::guard_version(rec, value, constant, Field::FuncVersion, version, version)?;
        constant
    };
    let given = match inputs { JsInputs::Window(count) => count, JsInputs::Packed(refs) => refs.len() };
    let copied = given.min(params - shift);
    // The inputs the rest array and `arguments` hold, read before the window moves below.
    let input = |rec: &mut Recorder, index: usize| match inputs {
        JsInputs::Window(_) => value_ref(rec, window + index),
        JsInputs::Packed(refs) => Ok(refs[index]),
    };
    let rest_values = if rest {
        (copied..given).map(|index| input(rec, index)).collect::<RecResult<Vec<_>>>()?
    } else {
        Vec::new()
    };
    // As `call::bind_js_params`: every input but one bound to a `this` slot.
    let this_input = usize::from(
        !implicit_this && (code.has_flags(CodeFlags::JS_THIS) || code.has_flags(CodeFlags::METHOD)),
    );
    let explicit = if arguments {
        (this_input.min(given)..given).map(|index| input(rec, index)).collect::<RecResult<Vec<_>>>()?
    } else {
        Vec::new()
    };
    // Both are made before the window is written: an exit at their allocation runs the call
    // again in the interpreter, from the window as the caller left it.
    let rest_array = if rest { Some(access::new_list(rec, &rest_values)?) } else { None };
    let arguments_object = if arguments {
        let values = access::new_list(rec, &explicit)?;
        Some(helpers::call(rec, helpers::natives::JS_ARGUMENTS, &[values])?)
    } else {
        None
    };
    // Shift backwards so inserting a missing JS `this` doesn't clobber a live input.
    match inputs {
        JsInputs::Window(_) if implicit_this => {
            for index in (0..copied).rev() {
                let r = rec.get_val(window + index)?;
                rec.set(window + index + 1, r);
            }
        }
        JsInputs::Packed(refs) => {
            for (index, &r) in refs[..copied].iter().enumerate() {
                rec.set(window + shift + index, r);
            }
        }
        JsInputs::Window(_) => {}
    }
    if implicit_this || shift + copied < params {
        let undef = rec.kval(Value::UNDEFINED)?;
        if implicit_this { rec.set(window, undef); }
        for index in shift + copied..params { rec.set(window + index, undef); }
    }
    if let Some(array) = rest_array {
        rec.set(window + params, array);
    }
    if let Some(object) = arguments_object {
        rec.set(window + params + usize::from(rest), object);
    }
    if argc {
        // As `bind_js_params` counts: the inputs less any `this` slot.
        let count = rec.kval(vm::call::argc_value(given.saturating_sub(this_input)))?;
        rec.set(window + params + usize::from(rest), count);
    }
    let value = function.value(runtime(rec));
    rec.push(value, super::Binding::Window(window), bound, None, Some(typed))
}

/// The values of the call window slots `slots`, in order.
fn window_refs(rec: &mut Recorder, slots: Range<usize>) -> RecResult<Vec<IrRef>> {
    let mut refs = Vec::with_capacity(slots.len());
    for slot in slots {
        refs.push(value_ref(rec, slot)?);
    }
    Ok(refs)
}

/// The slot wrapper and the receiver of `callee` when it is a `method-wrapper` of
/// `generator.__next__` (what `g.__next__` evaluates to): calling it without arguments steps
/// the receiver.
pub(super) fn generator_step(rt: &Rt, callee: Value) -> Option<(Value, Value)> {
    let bound = Gc::<BoundMethod>::downcast(callee)?;
    if !rt.is_exact(callee, BuiltinType::MethodWrapper) {
        return None;
    }
    let wrapper = bound.function();
    matches!(
        descr::native_entry(wrapper),
        Some(NativeEntry::Unbound { def, .. })
            if def.intrinsic == Some(objects::Intrinsic::GeneratorNext)
    )
    .then_some((wrapper, bound.receiver()))
}

/// Whether `callee`, called as a method with `nargs` arguments besides the receiver, steps a
/// generator: the `generator.__next__` slot wrapper without one, `generator.send` with one.
fn generator_method(callee: Value, nargs: usize) -> bool {
    let Some(NativeEntry::Unbound { def, .. }) = descr::native_entry(callee) else {
        return false;
    };
    matches!(
        (def.intrinsic, nargs),
        (Some(objects::Intrinsic::GeneratorNext), 0) | (Some(objects::Intrinsic::GeneratorSend), 1)
    )
}

/// The generator the `method-wrapper` in slot `callee_slot` steps ([`generator_step`]), as
/// a heap ref behind the wrapper's guards: its exact type and its `__func__` `wrapper` (a
/// bound method never changes either).
fn step_receiver(rec: &mut Recorder, callee_slot: usize, wrapper: Value) -> RecResult<IrRef> {
    let Some(bound) = heap_ref(rec, callee_slot)? else {
        return Err(Abort("call into Python: bound method object"));
    };
    guard_type_is(rec, bound, runtime(rec).ty(BuiltinType::MethodWrapper))?;
    let func = rec.emit(IrOp::FLOAD, IrType::VAL, bound.0, Field::MethodFunc as u16)?;
    // Rooted by the trace: the guard compares its bits.
    rec.kobj(wrapper)?;
    let bits = kval(rec, wrapper)?;
    rec.guard(IrOp::EQ, func, bits)?;
    rec.emit(
        IrOp::FLOAD,
        IrType::OBJ.guarded(),
        bound.0,
        Field::MethodSelf as u16,
    )
}

/// The guards of the bound `method` in slot `callee_slot` (a method of an exact Python
/// function): its exact type and its `__func__` (a method never changes either); its
/// `__self__`, loaded.
fn method_receiver(
    rec: &mut Recorder,
    callee_slot: usize,
    method: Gc<BoundMethod>,
) -> RecResult<IrRef> {
    let Some(object) = heap_ref(rec, callee_slot)? else {
        return Err(Abort("call into Python: bound method object"));
    };
    let producer = rec.ir().ins(object);
    if producer.op() == IrOp::NEWMETHOD {
        // LOAD_ATTR already guarded the descriptor and its shadow check. A bound
        // method retains this function and receiver even if the class changes later.
        if rec.ir().const_bits(producer.ref1()) != Some(method.function().to_bits()) {
            return Err(Abort("bound method target changed during recording"));
        }
        return Ok(producer.ref2());
    }
    guard_type_is(rec, object, runtime(rec).ty(BuiltinType::Method))?;
    let func = rec.emit(IrOp::FLOAD, IrType::VAL, object.0, Field::MethodFunc as u16)?;
    let callee = method.function();
    // Rooted by the trace: the guard compares its bits.
    rec.kobj(callee)?;
    let bits = kval(rec, callee)?;
    rec.guard(IrOp::EQ, func, bits)?;
    rec.emit(IrOp::FLOAD, IrType::VAL, object.0, Field::MethodSelf as u16)
}

/// The Python function a call of `callee` runs with the window layout the interpreter's
/// binder uses: an exact function itself (no receiver), or the function of a bound method of
/// one (its `__self__` bound first).
fn python_target(callee: Value) -> Option<(Value, Option<Gc<BoundMethod>>)> {
    if Gc::<Function>::exact(callee).is_some() {
        return Some((callee, None));
    }
    let method = Gc::<BoundMethod>::downcast(callee)?;
    let function = method.function();
    Gc::<Function>::exact(function).map(|_| (function, Some(method)))
}

/// The callee's guards for a call through [`inline_bound`]: the identity of an exact
/// function, or [`method_receiver`]'s guards for a bound method; the inputs start with the
/// method's `__self__`.
fn target_inputs(
    rec: &mut Recorder,
    callee_slot: usize,
    callee: Value,
    method: Option<Gc<BoundMethod>>,
) -> RecResult<Vec<IrRef>> {
    let mut inputs = Vec::new();
    if let Some(method) = method {
        inputs.push(method_receiver(rec, callee_slot, method)?);
    } else {
        let callee_ref = value_ref(rec, callee_slot)?;
        guard_identity(rec, callee_ref, callee)?;
    }
    Ok(inputs)
}

/// Binds the trailing keyword values of a Python call from the call site's constant names.
/// `args` starts at the interpreter's frame base and includes a staged receiver, if any.
/// A generator function's call (which only creates the generator) runs through `CALLG`.
fn inline_keywords(
    rec: &mut Recorder,
    insn: &Insn,
    callee_slot: usize,
    callee: Value,
    args: Range<usize>,
) -> RecResult<()> {
    let Some((function, method)) = python_target(callee) else {
        return refused("call into Python: not a function");
    };
    if Gc::<Function>::exact(function).is_some_and(|f| f.code().is_resumable()) {
        return generic::callg(rec, insn);
    }
    let code = rec.code();
    let kwnames = code
        .call_sites()
        .get(insn.x as usize)
        .and_then(|site| Gc::<Tuple>::exact(site.kwnames));
    let Some(kwnames) = kwnames else {
        return refused("call into Python: keyword names");
    };
    let names = tuple::as_slice(&kwnames).to_vec();
    let Some(given) = args.len().checked_sub(names.len()) else {
        return refused("call into Python: keyword count");
    };
    let mut inputs = target_inputs(rec, callee_slot, callee, method)?;
    let npos = inputs.len() + given;
    let window = args.start;
    inputs.extend(window_refs(rec, args)?);
    inline_bound(rec, function, window, &inputs, npos, &names, true, false)
}

/// `CALL_EX A, B, C` (`f(*args, **kwargs)`) of an exact Python function or a bound method of
/// one whose packs have a shape the trace fixes: the `*` pack in `R[B]` an exact tuple or
/// list (one this trace built passes its values; any other is guarded to its length), the
/// `**` pack in `R[B+1]` `None` or an exact dict of str keys (its size and keys guarded).
/// Their values are bound at recording ([`inline_bound`]) in the interpreter's layout at B. A
/// generator function or any other callee runs through `CALLG`; a pack of another shape is a
/// refused call.
pub(super) fn call_ex(rec: &mut Recorder, insn: &Insn) -> RecResult<()> {
    let Some(callee_slot) = insn.b.checked_sub(2) else {
        return generic::callg(rec, insn);
    };
    let callee = rec.value(callee_slot);
    if context_run(rec, insn, callee_slot, callee)? || task_step(rec, insn, callee_slot, callee)? {
        return Ok(());
    }
    if native_call_ex(rec, insn, callee_slot, callee)? {
        return Ok(());
    }
    let Some((function, method)) = python_target(callee) else {
        return generic::callg(rec, insn);
    };
    if Gc::<Function>::exact(function).is_some_and(|f| f.code().is_resumable()) {
        return generic::callg(rec, insn);
    }
    let Some(positional) = access::pack_items(rec, insn.b, MAX_STAR_ITEMS)? else {
        return refused("call into Python: * pack shape");
    };
    let keywords = insn.b + 1;
    let (names, values, ordered) = if rec.value(keywords).is_none() {
        rec.get(keywords)?;
        (Vec::new(), Vec::new(), true)
    } else if let Some(fields) = super::fixed_dict::fields(rec, keywords) {
        let (names, values) = fields.into_iter().unzip();
        (names, values, true)
    } else {
        let Some(pack) = access::dict_pack(rec, keywords, MAX_KEYWORDS)? else {
            return refused("call into Python: ** pack shape");
        };
        (pack.0, pack.1, false)
    };
    if method.is_none() && names.is_empty()
        && let Some(func) = Gc::<Function>::exact(function)
        && func.code().has_flags(CodeFlags::JS)
    {
        let actual = rec.get(callee_slot)?;
        return inline_js(rec, func, actual, insn.b, JsInputs::Packed(&positional), false);
    }
    let mut inputs = target_inputs(rec, callee_slot, callee, method)?;
    let npos = inputs.len() + positional.len();
    inputs.extend(positional);
    inputs.extend(values);
    inline_bound(rec, function, insn.b, &inputs, npos, &names, ordered, false)
}

/// `CALL_EX` of `Context.run(f, *args)` without a `**` pack, `f` an exact non-resumable Python
/// function taking exactly the `args` (ADR 0121): recorded as the interpreter's
/// `CONT_CONTEXT` frame. Every guard comes first (the pack, `f`'s identity and version), then
/// `CONTEXT_ENTER`, whose refusal (no `Context.run`, or an entered context) is the only exit
/// there and has done nothing; then `f`'s frame above the caller's top with the previous
/// context in its saved word ([`AboveResult::Context`]). `false`, with nothing emitted, for
/// any other call.
fn context_run(
    rec: &mut Recorder,
    insn: &Insn,
    callee_slot: usize,
    callee: Value,
) -> RecResult<bool> {
    // SAFETY: the recording's thread runs the handler stopped between two instructions.
    let vm = unsafe { vm::VmThread::from_thread(rec.st().th) };
    let Some(hooks) = vm.context_hooks() else {
        return Ok(false);
    };
    let keywords = insn.b + 1;
    if (hooks.target)(vm, callee).is_none() || !rec.value(keywords).is_none() {
        return Ok(false);
    }
    let pack = rec.value(insn.b);
    let items: Vec<Value> = if let Some(items) = Gc::<objects::list::List>::exact(pack) {
        (0..list::len(items))
            .filter_map(|index| list::item_at(items, index))
            .collect()
    } else if let Some(items) = Gc::<Tuple>::exact(pack) {
        tuple::as_slice(&items).to_vec()
    } else {
        return Ok(false);
    };
    let Some((&first, rest)) = items.split_first() else {
        return Ok(false);
    };
    let Some(function) = Gc::<Function>::exact(first) else {
        return Ok(false);
    };
    let arity = function.fast_arity();
    if function.code().is_resumable()
        || items.len() > MAX_STAR_ITEMS
        || arity == NO_FAST_ARITY
        || usize::from(arity) != rest.len()
    {
        return Ok(false);
    }
    rec.get(keywords)?;
    let refs = access::pack_items(rec, insn.b, MAX_STAR_ITEMS)?.ok_or(Abort("Context.run pack"))?;
    guard_identity(rec, refs[0], first)?;
    let constant = rec.kobj(first)?;
    let version = function.version();
    crate::deps::guard_version(rec, first, constant, Field::FuncVersion, version, version)?;
    let callee_ref = value_ref(rec, callee_slot)?;
    let previous = helpers::call(rec, helpers::CONTEXT_ENTER, &[callee_ref])?;
    let missing = kval(rec, Value::MISSING)?;
    rec.guard(IrOp::NE, previous, missing)?;
    rec.push_above_frame(
        first,
        &refs[1..],
        AboveResult::Context {
            dst: insn.a,
            previous,
        },
    )?;
    Ok(true)
}

/// `CALL_EX` of `Context.run(step)` for an asyncio task step the native hooks take (ADR 0121):
/// its coroutine recorded as an inlined generator body. Every guard comes first (the
/// coroutine `TASK_STEP_PROBE` finds, its type, code, state, resume pc, frame object and send
/// slot), then `TASK_STEP_ENTER`, whose refusal (the probe declining) is the only exit there
/// and has done nothing; the previous context it returns goes to the call's saved register
/// (`vm::generator::task_saved_slot`), and the body is pushed with the consumer flags
/// `INFO_TASK_RESUMER`. Exits inside the body undo the step and run the `CALL_EX` again
/// (`exit::restore`). `false`, with nothing emitted, for any other call.
fn task_step(
    rec: &mut Recorder,
    insn: &Insn,
    callee_slot: usize,
    callee: Value,
) -> RecResult<bool> {
    // SAFETY: the recording's thread runs the handler stopped between two instructions.
    let vm = unsafe { vm::VmThread::from_thread(rec.st().th) };
    let Some(hooks) = vm.task_step_hooks() else {
        return Ok(false);
    };
    let (positional, keywords) = (rec.value(insn.b), rec.value(insn.b + 1));
    let Some(step) = (hooks.probe)(vm, callee, positional, keywords) else {
        return Ok(false);
    };
    let object = step.object;
    let code = object.func().code();
    if !rec.can_push_gen() || !code.has_flags(CodeFlags::OPTIMIZED) {
        return Ok(false);
    }
    let callee_ref = value_ref(rec, callee_slot)?;
    let positional_ref = value_ref(rec, insn.b)?;
    let keywords_ref = value_ref(rec, insn.b + 1)?;
    let packs = [callee_ref, positional_ref, keywords_ref];
    let probed = helpers::call(rec, helpers::TASK_STEP_PROBE, &packs)?;
    let missing = kval(rec, Value::MISSING)?;
    rec.guard(IrOp::NE, probed, missing)?;
    let g = rec.emit(IrOp::UNBOX, IrType::OBJ.guarded(), probed.0, 0)?;
    access::gen_frame_guards(rec, g, code, object.pc(), object.state())?;
    // `push_gen_frame`'s guard on the send slot, before the entry (the same guard there
    // folds away): nothing may exit between the step's entry and its body.
    let loaded = rec.emit(IrOp::FLOAD, IrType::U32, g.0, Field::GenSendSlot as u16)?;
    let expected = ir_ok(rec.ir().k32(IrType::U32, object.send_slot()))?;
    rec.guard(IrOp::EQ, loaded, expected)?;
    let previous = helpers::call(rec, helpers::TASK_STEP_ENTER, &packs)?;
    rec.guard(IrOp::NE, previous, missing)?;
    rec.set(vm::generator::task_saved_slot(insn.b, insn.a), previous);
    rec.push_gen_frame(g, object.value())?;
    rec.mark_task_step();
    Ok(true)
}

/// The call of a bound `method` of an exact Python function (`m = obj.f` hoisted, or the
/// fresh method a classmethod's `LOAD_METHOD` makes) with the `count` values at
/// `first..first+count` (`CALL`: B; `CALL_METHOD` with `NO_SELF`: B+1): the method's exact type
/// and its `__func__` guarded ([`method_receiver`]), its `__self__` loaded and bound at `first`
/// with the values shifted up one (the interpreter's `Receiver::Shift`), the defaults, then the
/// function's frame at `first`; a signature that needs the binder is bound at recording
/// ([`inline_bound`]).
fn bound_call(
    rec: &mut Recorder,
    callee_slot: usize,
    method: Gc<BoundMethod>,
    first: usize,
    count: usize,
) -> RecResult<()> {
    let callee = method.function();
    let Some(function) = Gc::<Function>::exact(callee) else {
        return refused("call into Python: bound method of a non-function");
    };
    if function.code().is_resumable() {
        return refused("call into Python: bound generator function");
    }
    let given = count + 1;
    let mut inputs = vec![method_receiver(rec, callee_slot, method)?];
    inputs.extend(window_refs(rec, first..first + count)?);
    let Some((arity, fill)) = binds_positionally(function, given) else {
        return inline_bound(rec, callee, first, &inputs, given, &[], true, true);
    };
    for (index, input) in inputs.into_iter().enumerate() {
        rec.set(first + index, input);
    }
    bind_defaults(rec, callee, first, given, fill)?;
    rec.push_frame(callee, first, arity)
}

/// Inlines the constructor continuation used by the interpreter for `new` on an exact JS
/// class/function. A function's receiver uses its *current* prototype; the helper declines
/// before any observable effect when that lookup no longer fits.
fn js_new(
    rec: &mut Recorder,
    insn: &Insn,
    callee_slot: usize,
    intrinsic: Value,
) -> RecResult<bool> {
    use vm::js_runtime::{self, JsNewPlan};
    if insn.c == 0 {
        return Ok(false);
    }
    let ctor = rec.value(insn.b);
    let rt = runtime(rec);
    if let Some(class) = Gc::<Type>::downcast(ctor)
        && let Some(kind) = js_runtime::buffers::trace_constructor_kind(rt, class)
        && (insn.c == 1 || js_runtime::buffers::trace_length_input(rec.value(insn.b + 1)))
    {
        let intrinsic_ref = value_ref(rec, callee_slot)?;
        guard_identity(rec, intrinsic_ref, intrinsic)?;
        // Bind the live constructor here so the native allocator does not look it up on
        // every iteration. Extra argument expressions have already run.
        let ctor_ref = value_ref(rec, insn.b)?;
        guard_identity(rec, ctor_ref, ctor)?;
        let ctor_ref = guard_constructor_class(rec, class)?;
        let length = if insn.c == 1 { kval(rec, Value::UNDEFINED)? } else { value_ref(rec, insn.b + 1)? };
        if let Some(array) = new_inline_typed(rec, insn, ctor_ref, kind, length)? {
            rec.set(insn.a, array);
            return Ok(true);
        }
        let length = rec.boxed(length)?;
        let kind = ki64(rec, kind as i64)?;
        let array = helpers::call(rec, helpers::constructors::JS_NEW_TYPED_ARRAY, &[kind, ctor_ref, length])?;
        rec.guard_accepted(array)?;
        rec.set(insn.a, array);
        return Ok(true);
    }
    if insn.c <= 2 && let Some(class) = js_runtime::trace_error_constructor(rt, ctor)
        && (insn.c == 1 || js_runtime::trace_error_message(rec.value(insn.b + 1)))
    {
        let intrinsic_ref = value_ref(rec, callee_slot)?;
        guard_identity(rec, intrinsic_ref, intrinsic)?;
        let ctor_ref = value_ref(rec, insn.b)?;
        guard_identity(rec, ctor_ref, ctor)?;
        let class_ref = guard_constructor_class(rec, class)?;
        // Only `throw new E(…)` can lose its construction to an elided throw.
        let thrown = super::decode(rec.code(), insn.next)
            .is_some_and(|next| next.op == Op::RAISE && next.a == insn.a);
        // SAFETY: the recording's thread is stopped between two instructions; no other
        // borrow of its runtime is live here.
        let rt_mut = unsafe { &mut vm::VmThread::from_thread(rec.st().th).rt };
        let droppable = thrown
            && js_runtime::trace_error_droppable(rt_mut, class).map_err(|_| Abort("exception"))?;
        let message = if insn.c == 2 {
            // A dropped construction keeps no helper to refuse a message that became an
            // object: the message's kind is guarded instead.
            let value = if droppable {
                rec.get(insn.b + 1)?
            } else {
                value_ref(rec, insn.b + 1)?
            };
            rec.boxed(value)?
        } else {
            kval(rec, Value::UNDEFINED)?
        };
        let inline = rec.inline_stack_locations(insn.pc)?;
        let mark = rec.ir().nins();
        let error = helpers::call(rec, helpers::constructors::JS_NEW_ERROR, &[class_ref, message, inline])?;
        rec.guard_accepted(error)?;
        if droppable {
            rec.constructed_exception(insn, mark, error);
        }
        rec.set(insn.a, error);
        return Ok(true);
    }
    if insn.c == 1 && let Some((class, wrapper, target)) = js_runtime::empty_collection_plan(rt, ctor) {
        let intrinsic_ref = value_ref(rec, callee_slot)?;
        guard_identity(rec, intrinsic_ref, intrinsic)?;
        let ctor_ref = value_ref(rec, insn.b)?;
        guard_identity(rec, ctor_ref, ctor)?;
        let class = guard_constructor_class(rec, class)?;
        let held = access::wrapped_callable(rec, wrapper)?;
        guard_identity(rec, held, target)?;
        helpers::guard_unobserved_allocs(rec)?;
        let instance = helpers::call(rec, helpers::constructors::JS_EMPTY_COLLECTION, &[class])?;
        rec.guard_accepted(instance)?;
        rec.set(insn.a, instance);
        return Ok(true);
    }
    let Some((plan, arity)) = js_runtime::js_new_plan(rt, ctor) else {
        return js_new_native(rec, insn, callee_slot, intrinsic, ctor);
    };
    if matches!(plan, JsNewPlan::Function(_))
        && js_runtime::js_new_function_proto(rt, ctor).is_none()
    {
        return Ok(false);
    }
    // A class extending `Error` allocates through its exception allocator, which keeps
    // every argument (at most three here).
    let exception = matches!(plan, JsNewPlan::Class(class, _) if class.layout().kind == Some(abi::ObjKind::Exception));
    if exception && insn.c > 4 {
        return Ok(false);
    }
    let (function, takes_receiver) = plan.body();
    let original_args = function.code().has_flags(CodeFlags::JS_ARGUMENTS);
    if original_args && (insn.c > 4 || rt.heap().alloc_observed()) {
        return Ok(false);
    }
    // A class constructor with a rest parameter binds through the interpreter's binder.
    if function.code().has_flags(CodeFlags::VARARGS) {
        return Ok(false);
    }
    // `JS_ARGC` code takes this call's count of explicit arguments after its parameters.
    let argc = function.code().has_flags(CodeFlags::JS_ARGC);
    let intrinsic_ref = value_ref(rec, callee_slot)?;
    guard_identity(rec, intrinsic_ref, intrinsic)?;
    let ctor_ref = value_ref(rec, insn.b)?;
    guard_identity(rec, ctor_ref, ctor)?;
    let function_ref = guard_function(rec, function)?;
    let function = function.value(rt);
    let bind = usize::from(takes_receiver);
    let copy = (insn.c - 1).min(arity - bind);
    let args = window_refs(rec, insn.b + 1..insn.b + 1 + copy)?;
    // No allocation can have become visible when this guard retries the whole `new`.
    if original_args { helpers::guard_unobserved_allocs(rec)?; }
    let receiver = match plan {
        JsNewPlan::Class(class, _) => {
            let class_ref = guard_constructor_class(rec, class)?;
            if exception {
                allocate_exception(rec, class_ref, insn.b + 1..insn.b + insn.c)?
            } else {
                allocate_class_instance(rec, class, class_ref)?
            }
        }
        JsNewPlan::Function(_) => {
            let ctor_ref = rec.boxed(ctor_ref)?;
            let receiver = helpers::call(rec, helpers::constructors::JS_NEW_RECEIVER, &[ctor_ref])?;
            rec.guard_accepted(receiver)?;
            receiver
        }
    };
    let arguments = if original_args {
        let mut window = [IrRef::NONE; 3];
        let count = insn.c - 1;
        for (offset, arg) in window[..count].iter_mut().enumerate() {
            *arg = value_ref(rec, insn.b + 1 + offset)?;
        }
        let n = rec.ki64(count as i64)?;
        let [a, b, c] = window;
        Some(helpers::call(rec, helpers::constructors::JS_ORIGINAL_ARGUMENTS, &[n, a, b, c])?)
    } else { None };
    let window = insn.b + 2;
    if takes_receiver {
        rec.set(window, receiver);
    }
    for (index, arg) in args.into_iter().enumerate() {
        rec.set(window + bind + index, arg);
    }
    let undefined = kval(rec, Value::UNDEFINED)?;
    for index in bind + copy..arity {
        rec.set(window + index, undefined);
    }
    if let Some(arguments) = arguments {
        rec.set(window + arity, arguments);
    }
    if argc {
        let count = kval(rec, vm::call::argc_value(insn.c - 1))?;
        rec.set(window + arity, count);
    }
    rec.push_js_new_frame(function, function_ref, window, arity + usize::from(original_args || argc), receiver)?;
    Ok(true)
}

/// `super(message?)` of a class extending `Error`: `CALL_METHOD_NATIVE` of `Error`'s
/// initializer on the receiver with at most a message whose conversion runs no code. The
/// callee's identity and definition guarded, one call of the leaf
/// ([`helpers::constructors::JS_INIT_ERROR`]) with the virtual frames' locations, which
/// the captured stack starts with; its decline leaves the trace before any effect.
/// `false`, with nothing emitted, otherwise.
fn error_init(rec: &mut Recorder, insn: &Insn, callee_slot: usize, callee: Value, receiver: Value) -> RecResult<bool> {
    if insn.form != Op::CALL_METHOD_NATIVE
        || insn.c > 1
        || receiver.is_no_self()
        || !vm::js_runtime::is_error_init(runtime(rec), callee)
        || (insn.c == 1 && !vm::js_runtime::trace_error_message(rec.value(insn.b + 1)))
    {
        return Ok(false);
    }
    let Some(def) = descr::native_def(callee) else { return Ok(false) };
    guard_target(rec, callee_slot, callee, def)?;
    let this = value_ref(rec, insn.b)?;
    let this = rec.boxed(this)?;
    let message = if insn.c == 1 {
        let message = value_ref(rec, insn.b + 1)?;
        rec.boxed(message)?
    } else {
        kval(rec, Value::UNDEFINED)?
    };
    let inline = rec.inline_stack_locations(insn.pc)?;
    let result = helpers::call(rec, helpers::constructors::JS_INIT_ERROR, &[this, message, inline])?;
    rec.guard_accepted(result)?;
    rec.set(insn.a, result);
    Ok(true)
}

/// `CALL_METHOD` of a native taking `this` first (an open class's prototype method, ADR
/// 0200) on a receiver, with up to three arguments, in the loop frame: the callee's identity
/// and definition guarded, then one call of the native ([`helpers::natives::JS_RECEIVER_CALL`])
/// with `this` first, as `call_this` passes it. `false`, with nothing emitted, otherwise.
fn receiver_native(
    rec: &mut Recorder,
    insn: &Insn,
    callee_slot: usize,
    callee: Value,
    receiver: Value,
) -> RecResult<bool> {
    let Some(NativeEntry::Bound { def, bound }) = descr::native_entry(callee) else {
        return Ok(false);
    };
    // Code the native runs may inspect the stack, where inlined frames exist only in the
    // snapshot.
    if !def.js_receiver || !bound.is_none() || receiver.is_no_self() || insn.c > 3 || rec.depth() != 0 {
        return Ok(false);
    }
    guard_target(rec, callee_slot, callee, def)?;
    let this = value_ref(rec, insn.b)?;
    let args = window_refs(rec, insn.b + 1..insn.b + 1 + insn.c)?;
    let callee = rec.constant(callee)?;
    let result = receiver_call(rec, callee, this, &args)?;
    rec.set(insn.a, result);
    Ok(true)
}

/// The call of the native `callee` taking `this` first with `args` (at most three), its
/// result guarded present (a tool watching calls leaves the trace before the call).
fn receiver_call(rec: &mut Recorder, callee: IrRef, this: IrRef, args: &[IrRef]) -> RecResult<IrRef> {
    let missing = kval(rec, Value::MISSING)?;
    let mut window = [missing; 3];
    window[..args.len()].copy_from_slice(args);
    let [a0, a1, a2] = window;
    let count = ki64(rec, i64::try_from(args.len()).unwrap_or(0))?;
    let result = helpers::call(rec, helpers::natives::JS_RECEIVER_CALL, &[callee, this, count, a0, a1, a2])?;
    rec.guard(IrOp::NE, result, missing)?;
    Ok(result)
}

/// `new C(...)` of a class whose initializer is a native taking `this`
/// (`vm::js_runtime::js_native_new_plan`: an open class, ADR 0200), with up to three arguments,
/// in the loop frame: the intrinsic's and the class's identity and versions guarded, the
/// instance allocated as for a class plan, then the initializer called on it
/// ([`receiver_call`]); an object it returns replaces the instance. `false` otherwise.
fn js_new_native(
    rec: &mut Recorder,
    insn: &Insn,
    callee_slot: usize,
    intrinsic: Value,
    ctor: Value,
) -> RecResult<bool> {
    let Some(class) = Gc::<Type>::downcast(ctor) else {
        return Ok(false);
    };
    let Some(init) = vm::js_runtime::js_native_new_plan(runtime(rec), class) else {
        return Ok(false);
    };
    if insn.c > 4 || rec.depth() != 0 {
        return Ok(false);
    }
    let intrinsic_ref = value_ref(rec, callee_slot)?;
    guard_identity(rec, intrinsic_ref, intrinsic)?;
    let ctor_ref = value_ref(rec, insn.b)?;
    guard_identity(rec, ctor_ref, ctor)?;
    let args = window_refs(rec, insn.b + 1..insn.b + insn.c)?;
    let class_ref = guard_constructor_class(rec, class)?;
    let receiver = allocate_class_instance(rec, class, class_ref)?;
    let init = rec.constant(init)?;
    let result = receiver_call(rec, init, receiver, &args)?;
    let result = js_new_result(rec, receiver, result)?;
    rec.set(insn.a, result);
    Ok(true)
}

/// Compiler intrinsic for the object result of a base constructor or `super()`; the unary
/// form guards the explicit return of a derived constructor, before the generic JS error.
fn constructor_result(
    rec: &mut Recorder,
    insn: &Insn,
    callee_slot: usize,
    callee: Value,
) -> RecResult<()> {
    let callee_ref = value_ref(rec, callee_slot)?;
    guard_identity(rec, callee_ref, callee)?;
    let result = if insn.c >= 2 {
        if insn.c == 3 {
            if rec.value(insn.b + 2) != Value::FALSE {
                return Err(Abort("super already called"));
            }
            let called = value_ref(rec, insn.b + 2)?;
            let called = rec.boxed(called)?;
            let false_value = kval(rec, Value::FALSE)?;
            rec.guard(IrOp::EQ, called, false_value)?;
        }
        let receiver = value_ref(rec, insn.b)?;
        let result = value_ref(rec, insn.b + 1)?;
        js_new_result(rec, receiver, result)?
    } else {
        let missing = kval(rec, Value::MISSING)?;
        let result = value_ref(rec, insn.b)?;
        let selected = js_new_result(rec, missing, result)?;
        let selected = rec.boxed(selected)?;
        rec.guard(IrOp::NE, selected, missing)?;
        result
    };
    rec.set(insn.a, result);
    Ok(())
}

/// Chooses the constructor result from the proven IR kind or from the live boxed value.
pub(super) fn js_new_result(rec: &mut Recorder, receiver: IrRef, result: IrRef) -> RecResult<IrRef> {
    let ty = rec.ir().ty(result).base();
    if matches!(ty, IrType::VAL | IrType::OBJ) {
        if ty == IrType::VAL
            && let Some(bits) = rec.ir().const_bits(result)
        {
            let object = vm::js_runtime::js_new_result(Value::NONE, Value::from_bits(bits));
            return Ok(if object.is_none() { receiver } else { result });
        }
        // A generic heap value can be a JavaScript BigInt or Symbol primitive.
        let receiver = rec.boxed(receiver)?;
        let result = rec.boxed(result)?;
        return helpers::call(rec, helpers::constructors::JS_NEW_RESULT, &[receiver, result]);
    }
    if ty.is_heap() && ty != IrType::STR && ty != IrType::BIGINT {
        return Ok(result);
    }
    Ok(receiver)
}

/// The interpreter's plain instance allocation, optionally followed by an inlined
/// `__init__`. For the latter the interpreter must use the same continuation window.
fn record_class_call(
    rec: &mut Recorder,
    insn: &Insn,
    callee_slot: usize,
    class: Gc<Type>,
) -> RecResult<bool> {
    use objects::typeops::{ClassCallPlan, class_call_plan};

    let rt = runtime(rec);
    if class.layout().kind != Some(ObjKind::Instance) || rt.heap().alloc_observed() {
        return Ok(false);
    }
    let init = match class_call_plan(rt, class) {
        ClassCallPlan::AllocateOnly { .. } if insn.c == 0 => None,
        ClassCallPlan::PythonInit {
            init,
            class_version,
            metatype_version,
        } if insn.op == Op::CALL => {
            let code = rec.code();
            let Some(site) = code.call_sites().get(insn.x as usize) else {
                return Ok(false);
            };
            if site.cached != class.value(rt)
                || site.class_version != class_version
                || site.version != metatype_version
                || site.init != init
            {
                return Ok(false);
            }
            let Some(function) = Gc::<Function>::exact(init) else {
                return Ok(false);
            };
            let Some(binding) = binds_positionally(function, insn.c + 1)
                .filter(|_| !function.code().is_resumable())
            else {
                return Ok(false);
            };
            Some((function, binding))
        }
        _ => return Ok(false),
    };
    let callee_ref = value_ref(rec, callee_slot)?;
    guard_identity(rec, callee_ref, class.value(rt))?;
    let class_ref = guard_constructor_class(rec, class)?;
    // NEWOBJ may sink. Observation can start after installation, including inside the loop.
    helpers::guard_unobserved_allocs(rec)?;
    let Some((init, (arity, fill))) = init else {
        let instance = allocate_class_instance(rec, class, class_ref)?;
        rec.set(insn.a, instance);
        return Ok(true);
    };
    let args = window_refs(rec, insn.b..insn.b + insn.c)?;
    let window = insn.b + 2;
    // A version miss must not allocate a finalizable receiver and then replay the call.
    let function_ref = guard_function(rec, init)?;
    fill_defaults(rec, init, window, insn.c + 1, fill)?;
    let instance = allocate_class_instance(rec, class, class_ref)?;
    rec.set(window, instance);
    for (index, arg) in args.into_iter().enumerate() {
        rec.set(window + 1 + index, arg);
    }
    rec.push_init_frame(init.value(rt), function_ref, window, arity, instance)?;
    Ok(true)
}

/// Bumps a small fixed view directly. Dynamic immediate lengths fill the geometry
/// of a valid empty allocation before it can escape; longer lengths replay the call.
fn new_inline_typed(
    rec: &mut Recorder, insn: &Insn, class: IrRef, kind: vm::js_runtime::buffers::ElemKind, length: IrRef,
) -> RecResult<Option<IrRef>> {
    use vm::js_runtime::buffers::{INLINE_TYPED_STORAGE_TAG, inline_typed_array_max, inline_typed_array_spec};

    if let Some(value) = rec.ir().const_bits(length).map(Value::from_bits) {
        let count = if value.is_undefined() {
            0
        } else if value.is_int() && let Ok(count) = usize::try_from(value.as_int()) {
            count
        } else {
            return Ok(None);
        };
        let Some(spec) = inline_typed_array_spec(kind, count) else { return Ok(None) };
        return rec.emit(IrOp::NEWTYPED, IrType::OBJ.guarded(), class.0, spec).map(Some);
    }
    let seen = rec.value(insn.b + 1);
    if !seen.is_int() || !usize::try_from(seen.as_int()).is_ok_and(|n| inline_typed_array_spec(kind, n).is_some()) {
        return Ok(None);
    }
    let count = rec.get(insn.b + 1)?;
    let count = access::widen(rec, count)?;
    let limit = ki64(rec, inline_typed_array_max(kind) as i64)?;
    rec.guard(IrOp::ULE, count, limit)?;
    let spec = inline_typed_array_spec(kind, 0).expect("empty view");
    let array = rec.emit(IrOp::NEWTYPED, IrType::OBJ.guarded(), class.0, spec)?;
    let bytes = if kind.shift() == 0 {
        count
    } else {
        let shift = ki64(rec, i64::from(kind.shift()))?;
        rec.emit(IrOp::BSHL, IrType::I64, count.0, shift.0)?
    };
    let shift = ki64(rec, 8)?;
    let capacity = rec.emit(IrOp::BSHL, IrType::I64, bytes.0, shift.0)?;
    let tag = ki64(rec, i64::from(INLINE_TYPED_STORAGE_TAG))?;
    let storage = rec.emit(IrOp::BOR, IrType::I64, capacity.0, tag.0)?;
    for (field, value) in [
        (Field::JsTaLength, count),
        (Field::JsTaByteEnd, bytes),
        (Field::JsTaInlineByteLength, bytes),
        (Field::JsTaInlineStorage, storage),
    ] {
        let address = rec.emit(IrOp::FREF, IrType::PTR, array.0, field as u16)?;
        rec.emit(IrOp::FSTORE, IrType::NIL, address.0, value.0)?;
    }
    Ok(Some(array))
}

/// Guards the class slots (including inherited slots) and metaclass `__call__` before
/// allocating a receiver. The identity check on the callable is the caller's.
fn guard_constructor_class(rec: &mut Recorder, class: Gc<Type>) -> RecResult<IrRef> {
    let rt = runtime(rec);
    let value = class.value(rt);
    let class_ref = rec.kobj(value)?;
    let version = class.version.get();
    crate::deps::guard_version(rec, value, class_ref, Field::TypeVersion, version, version)?;
    let metatype = class.ty();
    guard_type_is(rec, class_ref, metatype)?;
    let meta = metatype.value(rt);
    let meta_ref = rec.kobj(meta)?;
    let version = metatype.version.get();
    crate::deps::guard_version(rec, meta, meta_ref, Field::TypeVersion, version, version)?;
    Ok(class_ref)
}

/// The initialized header of a fresh ordinary instance, exposed to inline member stores.
/// Pin finalizable instances with `USE`: sinking or deleting them would skip `__del__`.
fn allocate_class_instance(
    rec: &mut Recorder,
    class: Gc<Type>,
    class_ref: IrRef,
) -> RecResult<IrRef> {
    let instance = rec.emit(IrOp::NEWOBJ, IrType::OBJ.guarded(), class_ref.0, 0)?;
    if class.has_flags(TypeFlags::HAS_FINALIZER) {
        rec.emit(IrOp::USE, IrType::NIL, instance.0, 0)?;
    }
    access::note_instance_shape(rec, class, class_ref);
    Ok(instance)
}

/// The receiver of a JS class extending `Error` (`class_ref`, guarded) for the arguments in
/// `args` (at most three): its exception allocator's instance holding them
/// ([`helpers::constructors::JS_NEW_EXCEPTION`]).
fn allocate_exception(rec: &mut Recorder, class_ref: IrRef, args: Range<usize>) -> RecResult<IrRef> {
    let args = window_refs(rec, args)?;
    let missing = kval(rec, Value::MISSING)?;
    let mut window = [missing; 3];
    window[..args.len()].copy_from_slice(&args);
    let [a0, a1, a2] = window;
    let count = ki64(rec, i64::try_from(args.len()).unwrap_or(0))?;
    let instance = helpers::call(rec, helpers::constructors::JS_NEW_EXCEPTION, &[class_ref, count, a0, a1, a2])?;
    rec.guard_accepted(instance)?;
    Ok(instance)
}

/// An exact `list.index` or `tuple.index` hit, without Python equality or bound conversion.
fn sequence_index(
    rec: &mut Recorder,
    insn: &Insn,
    callee_slot: usize,
    callee: Value,
    mut args: Range<usize>,
) -> RecResult<bool> {
    let Some(entry) = descr::native_entry(callee) else {
        return Ok(false);
    };
    let receiver_slot = match entry {
        NativeEntry::Unbound { def, owner } if def.intrinsic == Some(objects::Intrinsic::SequenceIndex) => {
            let Some(slot) = args.next() else {
                return Ok(false);
            };
            let receiver = rec.value(slot);
            if !matches!(receiver.kind(), Kind::List | Kind::Tuple)
                || runtime(rec).type_of(receiver) != owner
            {
                return Ok(false);
            }
            Some(slot)
        }
        NativeEntry::Bound { def, .. } if def.intrinsic == Some(objects::Intrinsic::SequenceIndex) => None,
        _ => return Ok(false),
    };
    if !(1..=3).contains(&args.len()) {
        return Ok(false);
    }
    let arg = |i| args.clone().nth(i).map_or(Value::MISSING, |s| rec.value(s));
    let receiver = receiver_slot.map_or(callee, |s| rec.value(s));
    if helpers::index_leaf(receiver, arg(0), arg(1), arg(2)).is_none() {
        return Ok(false);
    }

    let sequence = if let Some(slot) = receiver_slot {
        let function = value_ref(rec, callee_slot)?;
        guard_identity(rec, function, callee)?;
        rec.get(slot)?
    } else {
        // Guard the native callable's type, then let the helper check its definition and
        // extract its receiver. Don't root a transient method or its list just for the call.
        let function = rec.get(callee_slot)?;
        guard_type_is(rec, function, runtime(rec).type_of(callee))?;
        function
    };
    let missing = kval(rec, Value::MISSING)?;
    let mut refs = [missing; 3];
    for (arg, slot) in refs.iter_mut().zip(args) {
        *arg = value_ref(rec, slot)?;
    }
    let result = helpers::call(
        rec,
        helpers::SEQ_INDEX,
        &[sequence, refs[0], refs[1], refs[2]],
    )?;
    let index = rec.emit(IrOp::UNBOX, IrType::INT.guarded(), result.0, 0)?;
    rec.set(insn.a, index);
    Ok(true)
}

/// `object.__setattr__(obj, name, value)` called unbound with an exact `str` name (a frozen
/// dataclass's generated `__init__`): the callee and the name guarded, the store lowered as
/// [`access::object_setattr`] plans it (the class's own `__setattr__` bypassed), `None` to A.
/// `false` (the call's ordinary path) when that store has no lowering.
fn object_setattr(
    rec: &mut Recorder,
    insn: &Insn,
    callee_slot: usize,
    callee: Value,
    args: Range<usize>,
) -> RecResult<bool> {
    let setattr = matches!(
        descr::native_entry(callee),
        Some(NativeEntry::Unbound { def, .. })
            if def.intrinsic == Some(objects::Intrinsic::ObjectSetattr)
    );
    if !setattr || args.len() != 3 {
        return Ok(false);
    }
    let (receiver, name, value) = (args.start, args.start + 1, args.start + 2);
    let attribute = rec.value(name);
    if Gc::<Str>::exact(attribute).is_none() {
        return Ok(false);
    }
    let callee_ref = value_ref(rec, callee_slot)?;
    guard_identity(rec, callee_ref, callee)?;
    let name_ref = value_ref(rec, name)?;
    guard_identity(rec, name_ref, attribute)?;
    if !access::object_setattr(rec, access::StoreAt { receiver, value }, attribute)? {
        return Ok(false);
    }
    let none = kval(rec, Value::NONE)?;
    rec.set(insn.a, none);
    Ok(true)
}

/// Whether `callee(receiver, ...)` is `dict.get` on an exact dict, or on a dict subclass
/// instance whose type has a version (`dict.get` never consults a subclass's hooks).
fn is_dict_get(rt: &Rt, callee: Value, receiver: Value) -> bool {
    (receiver.is_kind(Kind::Dict)
        || Gc::<Dict>::downcast(receiver).is_some_and(|mapping| mapping.ty().version.get() != 0))
        && matches!(
            descr::native_entry(callee),
            Some(NativeEntry::Unbound { def, owner }) if def.name == "get" && owner == rt.ty(BuiltinType::Dict)
        )
}

/// `CALL_METHOD A, B, C` of `dict.get(key[, default])` on an exact dict or a dict subclass
/// instance (its type version guarded), when the key is decided without Python. An identity
/// hit and a provable miss use the same probe loop as subscription and update. Other hits
/// and misses use `dict_lookup`; a callback runs through `CALLG`.
fn dict_get(rec: &mut Recorder, insn: &Insn, callee_slot: usize) -> RecResult<()> {
    let rt = runtime(rec);
    let (mapping, key) = (rec.value(insn.b), rec.value(insn.b + 1));
    let Some(mapping) = Gc::<Dict>::downcast(mapping)
        .filter(|candidate| mapping.is_kind(Kind::Dict) || candidate.ty().version.get() != 0)
    else {
        return other_call(rec, insn, rec.value(callee_slot));
    };
    let Some(found) = dict::lookup_fast(rt, mapping, key) else {
        return other_call(rec, insn, rec.value(callee_slot));
    };
    let callee = rec.value(callee_slot);
    let callee_ref = value_ref(rec, callee_slot)?;
    guard_identity(rec, callee_ref, callee)?;
    if access::get_increment(rec, insn, mapping, found)? {
        return Ok(());
    }
    let receiver = access::guard_dict(rec, insn.b, mapping)?;
    if found.is_some()
        && let Some((at, _, _)) =
            access::first_probe(rec, mapping, receiver, key, Some(insn.b + 1), false)?
    {
        let value = rec.emit(IrOp::ALOAD, IrType::VAL, at.0, 0)?;
        rec.set(insn.a, value);
        return Ok(());
    }
    // A miss the same probe proves (an int, str or inline heap int key): the default.
    if found.is_none() && access::guard_dict_get_miss(rec, receiver, mapping, insn.b + 1)? {
        let value = if insn.c == 2 { value_ref(rec, insn.b + 2)? } else { IrRef::NONE };
        rec.set(insn.a, value);
        return Ok(());
    }
    let key = value_ref(rec, insn.b + 1)?;
    let result = helpers::call(rec, helpers::DICT_LOOKUP, &[receiver, key])?;
    let value = if found.is_some() {
        let missing = kval(rec, Value::MISSING)?;
        rec.guard(IrOp::NE, result, missing)?;
        let unbound = kval(rec, Value::UNBOUND)?;
        rec.guard(IrOp::NE, result, unbound)?;
        result
    } else {
        access::guard_absent(rec, result)?;
        if insn.c == 2 {
            value_ref(rec, insn.b + 2)?
        } else {
            IrRef::NONE
        }
    };
    rec.set(insn.a, value);
    Ok(())
}

/// Whether `callee(receiver, items)` is `str.join` of an exact str over an exact tuple or
/// list of at most [`helpers::JOIN_MAX`] exact strs (what the `str_join` helper joins).
fn is_str_join(rt: &Rt, callee: Value, receiver: Value, items: Value) -> bool {
    let join = matches!(
        descr::native_entry(callee),
        Some(NativeEntry::Unbound { def, owner }) if def.name == "join" && owner == rt.ty(BuiltinType::Str)
    );
    let parts =
        |values: &[Value]| values.len() <= helpers::JOIN_MAX && values.iter().all(|v| v.is_str());
    let shape = if let Some(tuple) = Gc::<Tuple>::exact(items) {
        parts(tuple::as_slice(&tuple))
    } else if let Some(items) = Gc::<list::List>::exact(items) {
        let count = list::len(items);
        count <= helpers::JOIN_MAX
            && (0..count).all(|index| list::item_at(items, index).is_some_and(|v| v.is_str()))
    } else {
        false
    };
    join && receiver.is_str() && shape
}

/// The exact Python function `__call__` of `callee`'s type when `callee` is an instance (not a
/// class, function, method or builtin) whose type has a version: what calling it runs.
fn python_call_method(rt: &Rt, callee: Value) -> Option<Value> {
    if Gc::<Type>::downcast(callee).is_some()
        || Gc::<Function>::exact(callee).is_some()
        || Gc::<BoundMethod>::downcast(callee).is_some()
        || Gc::<NativeFunction>::downcast(callee).is_some()
    {
        return None;
    }
    let ty = rt.type_of(callee);
    if ty.version.get() == 0 {
        return None;
    }
    let name = Gc::<Str>::exact(rt.name(Name::Call))?;
    let function = objects::mro::lookup_cached(rt, ty, name)?;
    Gc::<Function>::exact(function).map(|_| function)
}

/// The call of an instance whose type defines `__call__` as the exact Python function
/// `function`, with the values in `args` (`CALL`: B..B+C; `CALL_METHOD` with `NO_SELF`:
/// B+1..B+1+C): the instance's type version guarded (it fixes `__call__`), the instance bound
/// first, then `function`'s frame, in the interpreter's layout: at B with the values shifted
/// up one for `CALL`, at B (the free `NO_SELF` slot) for `CALL_METHOD`.
fn callable_instance(
    rec: &mut Recorder,
    insn: &Insn,
    callee_slot: usize,
    function: Value,
    args: Range<usize>,
) -> RecResult<()> {
    let Some(callable) = Gc::<Function>::exact(function) else {
        return refused("call into Python: callable object");
    };
    let given = args.len() + 1;
    let Some((arity, fill)) = binds_positionally(callable, given) else {
        return refused("call into Python: binder signature");
    };
    if callable.code().is_resumable() {
        return refused("call into Python: callable object");
    }
    let version = runtime(rec).type_of(rec.value(callee_slot)).version.get();
    let Some(object) = heap_ref(rec, callee_slot)? else {
        return refused("call into Python: callable object");
    };
    guard_type_version(rec, object, version)?;
    let window = insn.b;
    let mut values = Vec::with_capacity(args.len());
    for slot in args {
        values.push(value_ref(rec, slot)?);
    }
    rec.kobj(function)?;
    rec.set(window, object);
    for (index, value) in values.into_iter().enumerate() {
        rec.set(window + 1 + index, value);
    }
    bind_defaults(rec, function, window, given, fill)?;
    rec.push_frame(function, window, arity)
}

/// The builtin types whose construction from builtin containers runs no Python: their
/// `__name__`s (builtin types are immutable, and a non-heap type of that name is the one).
const CONTAINER_CONSTRUCTORS: [&str; 5] = ["enumerate", "zip", "reversed", "list", "tuple"];

/// The builtin types whose construction from one exact int (immediate or big), float or str
/// runs no Python (`str(3)`, `int("7")`, `float(2**70)`): their `__name__`s.
const SCALAR_CONSTRUCTORS: [&str; 3] = ["str", "int", "float"];

/// The argument slots of `insn` when it is a plain `CALL` (or `CALL_METHOD` with `NO_SELF`)
/// of one of [`CONTAINER_CONSTRUCTORS`] with one or two exact list, tuple, str or dict
/// arguments (`zip` two at most, the others one), or of one of [`SCALAR_CONSTRUCTORS`] with
/// one exact int, float or str.
fn container_constructor(rec: &Recorder, insn: &Insn, callee: Value) -> Option<Range<usize>> {
    let class =
        Gc::<Type>::downcast(callee).filter(|class| !class.has_flags(TypeFlags::HEAP_TYPE))?;
    let name = Gc::<Str>::exact(class.name.get())?;
    let zip = text_is(name, "zip");
    let scalar = SCALAR_CONSTRUCTORS
        .iter()
        .any(|&known| text_is(name, known));
    if !scalar {
        CONTAINER_CONSTRUCTORS
            .iter()
            .find(|&&known| text_is(name, known))?;
    }
    let first = match insn.op {
        Op::CALL => insn.b,
        Op::CALL_METHOD
            if rec.value(insn.b).is_no_self()
                && rec.code().call_kwnames(insn.x as usize).is_none() =>
        {
            insn.b + 1
        }
        _ => return None,
    };
    let args = first..first + insn.c;
    let shape = if zip {
        (1..=2).contains(&insn.c)
    } else {
        insn.c == 1
    };
    let containers = args.clone().all(|slot| {
        let kind = rec.value(slot).kind();
        if scalar {
            matches!(kind, Kind::Int | Kind::BigInt | Kind::Float | Kind::Str)
                || (rec.value(slot).is_bool() && callee == runtime(rec).ty(BuiltinType::Int).value(runtime(rec)))
        } else {
            matches!(kind, Kind::List | Kind::Tuple | Kind::Str | Kind::Dict)
        }
    });
    (shape && containers).then_some(args)
}

/// True when the `CALL` `insn` is a [`container_constructor`] call that makes a fresh
/// iterator (`enumerate`, `zip` or `reversed` of exact lists, tuples, strs or dicts): running
/// it again makes another one over the same sources, none of them advanced.
pub(super) fn fresh_iterator_call(rec: &Recorder, insn: &Insn) -> bool {
    let Some(callee_slot) = insn.b.checked_sub(2) else {
        return false;
    };
    let callee = rec.value(callee_slot);
    let iterator = Gc::<Type>::downcast(callee)
        .and_then(|class| Gc::<Str>::exact(class.name.get()))
        .is_some_and(|name| {
            ["enumerate", "zip", "reversed"]
                .iter()
                .any(|&known| text_is(name, known))
        });
    insn.op == Op::CALL && iterator && container_constructor(rec, insn, callee).is_some()
}

/// A [`container_constructor`] call: the callee's identity and each argument's kind guarded
/// (the kind tag of a typed read fixes an exact builtin container, whose iteration runs no
/// Python), then the `new_builtin` helper (`ERRCHK`), its result to A.
fn new_builtin(
    rec: &mut Recorder,
    insn: &Insn,
    callee: Value,
    args: Range<usize>,
) -> RecResult<()> {
    let callee_slot = insn
        .b
        .checked_sub(2)
        .ok_or(Abort("malformed call window"))?;
    let callee_ref = value_ref(rec, callee_slot)?;
    guard_identity(rec, callee_ref, callee)?;
    let count = args.len();
    let first = rec.value(args.start);
    let sequence = matches!(first.kind(), Kind::List | Kind::Tuple);
    let mut refs = [IrRef::NONE; 2];
    for (index, slot) in args.enumerate() {
        refs[index] = rec.get(slot)?;
    }
    // A recorded big integer must keep its box: later operations may load its payload.
    // Only specialize `int(float)` to a guarded immediate when the observed result fits.
    if count == 1 && callee == runtime(rec).ty(BuiltinType::Int).value(runtime(rec)) {
        match rec.ir().ty(refs[0]).base() {
            IrType::INT | IrType::BOOL | IrType::TRUE | IrType::FALSE => {
                let int = super::arith::to_int(rec, refs[0])?;
                rec.set(insn.a, int);
                return Ok(());
            }
            IrType::FLT if immediate_rounding(first, f64::trunc) => {
                let result = rounded_int(rec, refs[0], FPM_TRUNC)?;
                rec.set(insn.a, result);
                return Ok(());
            }
            _ => {}
        }
    }
    let ty = rec.kobj(callee)?;
    if count == 1
        && sequence
        && let Some(class) = enumerate_class(callee)
    {
        let it = new_enumerate(rec, class, ty, refs[0])?;
        rec.set(insn.a, it);
        return Ok(());
    }
    let nargs = ir_ok(rec.ir().ki64(i64::try_from(count).unwrap_or(0)))?;
    let result = helpers::call(rec, helpers::NEW_BUILTIN, &[ty, nargs, refs[0], refs[1]])?;
    rec.set(insn.a, result);
    Ok(())
}

/// The builtin `enumerate` type when `callee` is it: named `enumerate`, not a heap type, its
/// instances without inline values and with the source and count fields (0 and 1) that
/// `enumerate.__new__` sets.
fn enumerate_class(callee: Value) -> Option<Gc<Type>> {
    let class =
        Gc::<Type>::downcast(callee).filter(|class| !class.has_flags(TypeFlags::HEAP_TYPE))?;
    let layout = class.layout();
    let fits = text_is(Gc::<Str>::exact(class.name.get())?, "enumerate")
        && layout.kind == Some(ObjKind::Instance)
        && layout.fields >= 2
        && class.inline_capacity() == Some(0);
    fits.then_some(class)
}

/// `enumerate(x)` of an exact list or tuple `x`, built as `enumerate.__new__` builds it,
/// which runs no Python: `iter(x)` (`NEWITER`), the instance (`NEWOBJ`), its source in
/// field 0 and the count 0 in field 1. The sink pass removes it, its iterator and a fresh
/// tuple it iterates when the loop over it is unrolled into the trace and nothing else sees
/// them (nested sinking). The instance's ref.
///
/// # Errors
/// As [`Recorder::emit`].
fn new_enumerate(
    rec: &mut Recorder,
    class: Gc<Type>,
    class_ref: IrRef,
    sequence: IrRef,
) -> RecResult<IrRef> {
    let tuple = rec.ir().ty(sequence).base() == IrType::TUPLE;
    let source = iter::new_seq_iter(rec, sequence, tuple)?;
    let it = rec.emit(IrOp::NEWOBJ, IrType::OBJ.guarded(), class_ref.0, 0)?;
    access::note_instance_shape(rec, class, class_ref);
    let source_word = rec.emit(IrOp::IREF, IrType::PTR, it.0, 0)?;
    rec.emit(IrOp::ISTORE, IrType::NIL, source_word.0, source.0)?;
    let zero = ir_ok(rec.ir().kint(0))?;
    let count_word = rec.emit(IrOp::IREF, IrType::PTR, it.0, 1)?;
    rec.emit(IrOp::ISTORE, IrType::NIL, count_word.0, zero.0)?;
    rec.emit(IrOp::OBAR, IrType::NIL, it.0, 0)?;
    Ok(it)
}

/// A call of a callee that is neither inlined nor a leaf: a builtin function, method
/// descriptor or builtin type (`enumerate`, `zip`, `list`…, whose construction runs no
/// Python frame of its own) runs through `CALLG` (the interpreter's own path, the frame
/// written back, as introspecting builtins such as `locals()` need); anything else (a class
/// defined in Python, a bound method, a callable instance, all of which may run Python
/// frames) is a refused Python call. A native consumer (`''.join(<genexpr>)`, `sum`,
/// `sorted(xs, key=f)`) is a `CALLG` too: while recording, the generator or function runs as
/// nested frames under the recording dispatch, bounded by [`super::NESTED_MAX`]; the
/// compiled step runs it at full speed (a fed generator's loop trace included).
fn other_call(rec: &mut Recorder, insn: &Insn, callee: Value) -> RecResult<()> {
    if let Some(args) = container_constructor(rec, insn, callee) {
        return new_builtin(rec, insn, callee, args);
    }
    // An exception class, builtin or defined in Python (no Python step in its construction).
    if let Some(class) = native_construction(rec, insn, callee) {
        return construct_natively(rec, insn, class);
    }
    let builtin_type =
        Gc::<Type>::downcast(callee).is_some_and(|class| !class.has_flags(TypeFlags::HEAP_TYPE));
    if Gc::<NativeFunction>::downcast(callee).is_some() || builtin_type {
        return generic::callg(rec, insn);
    }
    refused("call into Python: callable object")
}

/// The class `callee` when `CALL` constructs it without running Python: a builtin exception
/// class or one defined in Python, whose metaclass is exactly `type` (`BaseException` and its
/// subclasses store their arguments and call nothing), with a version, whose `__new__` and
/// `__init__` both resolve to native callables, called with at most two arguments none of
/// which is a generator or Python callable.
fn native_construction(rec: &Recorder, insn: &Insn, callee: Value) -> Option<Gc<Type>> {
    let rt = runtime(rec);
    let class = Gc::<Type>::downcast(callee)?;
    let native = |slot: Slot| {
        class
            .slot(slot)
            .is_none_or(|value| Gc::<NativeFunction>::downcast(value).is_some())
    };
    let plain = insn.op == Op::CALL
        && insn.c <= 2
        && rt.type_of(callee) == rt.ty(BuiltinType::Type)
        && class.version.get() != 0
        && mro::is_subtype(class, rt.ty(BuiltinType::BaseException))
        && native(Slot::New)
        && native(Slot::Init)
        && !runs_python_through(rec, insn);
    plain.then_some(class)
}

/// Whether an elided raise of `class` (jit.md §11) may drop its instance, or never build it:
/// calling the class only allocates (`objects::exceptions::allocates_only`) and the class has
/// no `__del__`, which must run when the instance dies.
pub(super) fn droppable_exception(rt: &Rt, class: Gc<Type>) -> bool {
    objects::exceptions::allocates_only(rt, class) && !class.has_flags(TypeFlags::HAS_FINALIZER)
}

/// A [`native_construction`] call: the callee's identity and the class's own version guarded
/// (which fixes its `__new__` and `__init__`), then the `new_builtin` helper (`ERRCHK`) on
/// the arguments as they are, the instance to A. A [`droppable_exception`] instance is noted
/// for an elided raise right after ([`Recorder::constructed_exception`]).
fn construct_natively(rec: &mut Recorder, insn: &Insn, class: Gc<Type>) -> RecResult<()> {
    let rt = runtime(rec);
    let class_value = class.value(rt);
    let callee_slot = insn
        .b
        .checked_sub(2)
        .ok_or(Abort("malformed call window"))?;
    let callee_ref = value_ref(rec, callee_slot)?;
    guard_identity(rec, callee_ref, class_value)?;
    let class_ref = rec.kobj(class_value)?;
    let version = class.version.get();
    crate::deps::guard_version(
        rec,
        class_value,
        class_ref,
        Field::TypeVersion,
        version,
        version,
    )?;
    let none = kval(rec, Value::NONE)?;
    let mut refs = [none; 2];
    for (index, slot) in (insn.b..insn.b + insn.c).enumerate() {
        refs[index] = value_ref(rec, slot)?;
        refs[index] = rec.boxed(refs[index])?;
    }
    let nargs = ki64(rec, i64::try_from(insn.c).unwrap_or(0))?;
    if objects::typeops::direct_construct(runtime(rec), class).is_some() {
        // The direct constructor (an exception: the instance with its `args` tuple), no
        // generic call.
        let allocates = objects::exceptions::allocates_only(runtime(rec), class);
        let nargs = if allocates {
            let flagged = i64::try_from(insn.c).unwrap_or(0) | helpers::NEW_DIRECT_ALLOCATES;
            ki64(rec, flagged)?
        } else {
            nargs
        };
        let mark = rec.ir().nins();
        let result = helpers::call(
            rec,
            helpers::NEW_DIRECT,
            &[class_ref, nargs, refs[0], refs[1]],
        )?;
        let unbound = kval(rec, Value::UNBOUND)?;
        rec.guard(IrOp::NE, result, unbound)?;
        if droppable_exception(runtime(rec), class) {
            rec.constructed_exception(insn, mark, result);
        }
        rec.set(insn.a, result);
        return Ok(());
    }
    let result = helpers::call(
        rec,
        helpers::NEW_BUILTIN,
        &[class_ref, nargs, refs[0], refs[1]],
    )?;
    rec.set(insn.a, result);
    Ok(())
}

/// Whether an argument of the call `insn` (the receiver too, for `CALL_METHOD`) is a
/// generator or a Python function or bound method: a native callee that iterates or calls
/// it runs Python frames.
fn runs_python_through(rec: &Recorder, insn: &Insn) -> bool {
    let window = match insn.op {
        Op::CALL_METHOD => insn.b..insn.b + 1 + insn.c,
        _ => insn.b..insn.b + insn.c,
    };
    window.into_iter().any(|slot| {
        let value = rec.value(slot);
        AnyGen::downcast(value).is_some()
            || Gc::<Function>::exact(value).is_some()
            || Gc::<BoundMethod>::downcast(value).is_some()
    })
}

/// A Python call the recorder does not inline, for the reason `why` (an abort reason that
/// starts with `call into Python`): a trace never runs it as a nested interpreter activation,
/// so the recording stops there; stitching ends the trace at the call instead (jit.md
/// §"Stitching").
///
/// # Errors
/// Always: `why`.
const fn refused(why: &'static str) -> RecResult<()> {
    Err(Abort(why))
}

/// The exact builtin `String` conversion, with no user-defined coercion.
pub(super) fn string_conversion(rec: &Recorder, callee: Value, arg: usize) -> Option<Gc<Type>> {
    let class = Gc::<Type>::downcast(callee)?;
    (vm::js_runtime::builtin_string_conversion(runtime(rec), class)
        && vm::js_runtime::js_leaf_primitive(rec.value(arg)))
    .then_some(class)
}

/// A call of `callee` (in slot `callee_slot`) with the arguments in slots `args`: a leaf
/// when it is one for these arguments, an instance's Python `__call__` inlined, else
/// [`other_call`].
fn call_leaf(
    rec: &mut Recorder,
    insn: &Insn,
    callee_slot: usize,
    args: Range<usize>,
) -> RecResult<()> {
    let callee = rec.value(callee_slot);
    // String(x) on a guarded primitive has the same conversion as a template field.
    // Avoid an interpreter call barrier, so a later length-only template can be sunk.
    if insn.op == Op::CALL && args.len() == 1
        && let Some(class) = string_conversion(rec, callee, args.start)
    {
        rec.begin_run()?;
        let target = value_ref(rec, callee_slot)?;
        guard_identity(rec, target, callee)?;
        guard_constructor_class(rec, class)?;
        let operand = rec.get(args.start)?;
        let text = if rec.ty(operand).base() == IrType::STR {
            operand
        } else if let Some(cached) = access::cached_masked_int_str(rec, operand)? {
            cached
        } else {
            let boxed = rec.boxed(operand)?;
            let text = helpers::call(rec, helpers::JS_TO_STRING, &[boxed])?;
            rec.emit(IrOp::UNBOX, IrType::STR.guarded(), text.0, 0)?
        };
        rec.set(insn.a, text);
        return Ok(());
    }
    if let Some(class) = Gc::<Type>::downcast(callee)
        && record_class_call(rec, insn, callee_slot, class)?
    {
        return Ok(());
    }
    if sequence_index(rec, insn, callee_slot, callee, args.clone())? {
        return Ok(());
    }
    if object_setattr(rec, insn, callee_slot, callee, args.clone())? {
        return Ok(());
    }
    if insn.op == Op::CALL && native_call(rec, insn, callee_slot, callee, args.clone())? {
        return Ok(());
    }
    let rt = runtime(rec);
    let values: [Value; 3] = core::array::from_fn(|index| {
        args.clone()
            .nth(index)
            .map_or(Value::UNBOUND, |slot| rec.value(slot))
    });
    let count = args.len();
    let leaf = leaf_of(rt, rec.value(callee_slot))
        .filter(|&leaf| accepts(rec, leaf, &values[..count.min(3)], args.clone()))
        .filter(|&leaf| {
            leaf != Leaf::Len
                || native_len(rt, values[0]).is_none_or(|len| may_call_slot(rec, len, 0))
        });
    let Some(leaf) = leaf else {
        let callee = rec.value(callee_slot);
        if leaf_call(rec, insn, callee_slot, callee, args.clone())? {
            return Ok(());
        }
        if let Some(function) = python_call_method(rt, callee) {
            return callable_instance(rec, insn, callee_slot, function, args);
        }
        if trace_call(rec, insn, callee_slot, callee, args, Value::NONE)? {
            return Ok(());
        }
        return other_call(rec, insn, callee);
    };
    if let Some(def) = descr::native_def(callee) {
        guard_target(rec, callee_slot, callee, def)?;
    } else {
        let callee_ref = value_ref(rec, callee_slot)?;
        guard_identity(rec, callee_ref, callee)?;
    }
    let first = args.start;
    let result = emit_leaf(rec, leaf, args, &values[..count.min(3)])?;
    rec.set(insn.a, result);
    if leaf == Leaf::Range {
        // A `GET_ITER` of it right after makes the iterator without the range
        // (`iter::get_iter`).
        let count = u8::try_from(count).map_err(|_| Abort("too many arguments"))?;
        rec.set_fresh(
            result,
            insn.a,
            FreshKind::Range {
                callee: callee_slot,
                first,
                count,
            },
        );
    }
    Ok(())
}

/// Try a definition's inline lowering before registering a typed call-table row.
fn native_call(
    rec: &mut Recorder,
    insn: &Insn,
    callee_slot: usize,
    callee: Value,
    args: Range<usize>,
) -> RecResult<bool> {
    let Some(mut entry) = descr::native_entry(callee) else { return Ok(false) };
    if bind_call(rec, insn, callee_slot, callee, args.clone())? {
        return Ok(true);
    }
    if let NativeEntry::Bound { def, .. } = entry
        && def.intrinsic == Some(objects::Intrinsic::JsFunctionApply)
    {
        return apply::record(rec, insn, callee_slot, callee, def, args);
    }
    let original_slot = callee_slot;
    let (mut callee_slot, mut callee, mut args) = (callee_slot, callee, args);
    if let NativeEntry::Bound { def, .. } = entry
        && def.intrinsic == Some(objects::Intrinsic::JsFunctionCall)
    {
        let Some(target_slot) = args.next() else { return Ok(false) };
        let target = rec.value(target_slot);
        if matches!(insn.form, Op::CALL_METHOD | Op::CALL_METHOD_NATIVE)
            && target_slot == insn.b
            && let Some(function) = Gc::<Function>::exact(target)
            && let Some((shift, _)) = function.reference_window()
        {
            // The VM enters the resolved JS function in this same window. Guard
            // the native as well as the inner function's code: both can change.
            guard_target(rec, callee_slot, callee, def)?;
            let actual = rec.get(target_slot)?;
            let first = (target_slot + shift).min(args.end);
            inline_js(rec, function, actual, first, JsInputs::Window(args.end - first), shift == 1)?;
            return Ok(true);
        }
        let Some(inner @ NativeEntry::Bound { def: target_def, .. }) = descr::native_entry(target) else {
            return Ok(false);
        };
        if target_def.intrinsic.is_none() && target_def.sig.is_none() && vm::js_runtime::JsLeaf::of(target).is_none() {
            return Ok(false);
        }
        // A native prototype method gets `this` as its first argument, a static
        // ignores it. The inner native still guards its own identity and definition.
        if args.is_empty() || target_def.intrinsic == Some(objects::Intrinsic::JsFunctionCall) {
            return Ok(false);
        }
        guard_target(rec, callee_slot, callee, def)?;
        if !target_def.js_receiver {
            args.next();
        }
        (entry, callee_slot, callee) = (inner, target_slot, target);
    }
    let (def, owner) = match entry {
        NativeEntry::Bound { def, .. } => (def, None),
        NativeEntry::Unbound { def, owner } => (def, Some(owner)),
    };
    if vm::js_runtime::is_flat_map_writer(def)
        && let Some(result) = intrinsic::flatten_result(rec, callee_slot, callee, def, args.clone())?
    {
        rec.set(insn.a, result);
        return Ok(true);
    }
    if vm::js_runtime::is_new_result(def)
        && let Some(result) = intrinsic::new_result(rec, callee_slot, callee, def, args.clone())?
    {
        rec.set(insn.a, result);
        return Ok(true);
    }
    if let Some(kind) = def.intrinsic
        && let Some(result) = intrinsic::record(rec, callee_slot, callee, entry, kind, args.clone())?
    {
        rec.set(insn.a, result);
        return Ok(true);
    }
    // A leaf can expose indexed loads or eliminate its allocation with the next call
    // (split/join, slice/length). Only attempt these bytecode-window fusions for the
    // original call, not for an inner target unpacked from Function.prototype.call
    // (whose leaf is still recorded).
    if js_leaf::record(rec, insn, callee_slot, callee, args.clone(), callee_slot == original_slot)? {
        return Ok(true);
    }
    typed::record(rec, insn, callee_slot, callee, def, owner, args)
}

/// `target.bind(this, …)` (`args`: the target, then `this` and at most two bound arguments)
/// on a target with its built-in `name` and `length`: the bound function from a helper that
/// runs no JS ([`vm::js_runtime::bind_intrinsic`]). The helper declines (an exit) for a
/// target whose own `name` or `length` changed since.
fn bind_call(
    rec: &mut Recorder,
    insn: &Insn,
    callee_slot: usize,
    callee: Value,
    args: Range<usize>,
) -> RecResult<bool> {
    let Some(NativeEntry::Bound { def, .. }) = descr::native_entry(callee) else { return Ok(false) };
    // A method call: the target is the staged receiver, the window's first value.
    if !vm::js_runtime::is_function_bind(def)
        || !matches!(insn.form, Op::CALL_METHOD | Op::CALL_METHOD_NATIVE)
        || args.start != insn.b
        || rec.value(insn.b).is_no_self()
        || !(1..=4).contains(&args.len())
        || !vm::js_runtime::is_callable(runtime(rec), rec.value(args.start))
        || !vm::js_runtime::intrinsic_name_length(rec.value(args.start))
    {
        return Ok(false);
    }
    guard_target(rec, callee_slot, callee, def)?;
    let undefined = rec.kval(Value::UNDEFINED)?;
    let mut inputs = [undefined; 4];
    for (index, slot) in args.clone().enumerate() {
        inputs[index] = value_ref(rec, slot)?;
    }
    let count = rec.ki64(args.len().saturating_sub(2) as i64)?;
    let bound = helpers::call(rec, helpers::constructors::JS_BIND, &[count, inputs[0], inputs[1], inputs[2], inputs[3]])?;
    let missing = rec.kval(Value::MISSING)?;
    rec.guard(IrOp::NE, bound, missing)?;
    rec.set(insn.a, bound);
    Ok(true)
}

/// The call of the native `callee` (in `callee_slot`) with the values in `args` as a call of
/// its declared leaf body ([`declared::record`]): the last step before a generic call, after
/// every inline body, intrinsic and fusion producer declined.
fn leaf_call(rec: &mut Recorder, insn: &Insn, callee_slot: usize, callee: Value, args: Range<usize>) -> RecResult<bool> {
    let Some(entry) = descr::native_entry(callee) else { return Ok(false) };
    declared::record(rec, insn, callee_slot, callee, entry, args)
}

/// Guard a native callable and its replaceable definition word, shared by inline and typed calls.
pub(super) fn guard_target(rec: &mut Recorder, slot: usize, callee: Value, def: &objects::MethodDef) -> RecResult<()> {
    let target = value_ref(rec, slot)?;
    let function = guard_identity(rec, target, callee)?;
    guard_definition(rec, function, def)
}

pub(super) fn guard_definition(rec: &mut Recorder, function: IrRef, def: &objects::MethodDef) -> RecResult<()> {
    let current = rec.emit(IrOp::FLOAD, IrType::PTR, function.0, Field::NativeDef as u16)?;
    let expected = access::kptr(rec, core::ptr::from_ref(def).addr())?;
    rec.guard(IrOp::EQ, current, expected)
}

/// Whether `text` is exactly the ASCII string `expected`.
pub(super) fn text_is(text: Gc<Str>, expected: &str) -> bool {
    string::len(text) == expected.len()
        && string::code_points(text)
            .zip(expected.bytes())
            .all(|(point, byte)| point == u32::from(byte))
}

/// The module `__name__` and the name of `callee` when it is a function of a native module.
fn module_function(rt: &Rt, callee: Value) -> Option<(Gc<Str>, &'static str)> {
    let Some(NativeEntry::Bound { def, bound }) = descr::native_entry(callee) else {
        return None;
    };
    let module = Gc::<Module>::downcast(bound)?;
    let key = Gc::<Str>::exact(rt.name(Name::DunderName))?;
    let name = Gc::<Str>::exact(dict::get_str(module::namespace(module), key)?)?;
    Some((name, def.name))
}

/// `CALL A, B, 1` of the builtin `next` on an exact list, tuple or small range iterator that
/// is exhausted (and so raises `StopIteration()`): the callee's identity, the iterator's
/// exhaustion guards and release (as its step performs them), then the call itself through
/// `raised_by`, which hands back the exception the builtin raised (`UNBOUND`, an exit, if it
/// did not). `Ok(None)` for any other call.
pub(super) fn next_raising(rec: &mut Recorder, insn: &Insn) -> RecResult<Option<IrRef>> {
    let Some(callee_slot) = insn.b.checked_sub(2) else {
        return Ok(None);
    };
    let callee = rec.value(callee_slot);
    let is_next = matches!(descr::native_entry(callee), Some(NativeEntry::Bound { def, .. })
        if def.intrinsic == Some(objects::Intrinsic::Next));
    // The iterator as it was before the call ran (the call released it).
    let end = rec.call_arg_end();
    let (true, Op::CALL, 1, Some(end)) = (is_next, insn.op, insn.c, end) else {
        return Ok(None);
    };
    let callee_ref = value_ref(rec, callee_slot)?;
    guard_identity(rec, callee_ref, callee)?;
    let Some(it) = heap_ref(rec, insn.b)? else {
        return Ok(None);
    };
    iter::end_guard(rec, it, end)?;
    access::raised_by(rec, access::RAISED_BY_CALL, callee_ref, it).map(Some)
}

/// The name of `callee` when it is a function of the `builtins` module.
pub(super) fn builtin_name(rt: &Rt, callee: Value) -> Option<&'static str> {
    module_function(rt, callee)
        .and_then(|(module, function)| text_is(module, "builtins").then_some(function))
}


/// The leaf `callee` is: the `range` class, or a `builtins` or `math` function by name.
fn leaf_of(rt: &Rt, callee: Value) -> Option<Leaf> {
    if let Some(ty) = Gc::<Type>::downcast(callee) {
        if ty == rt.ty(BuiltinType::Range) {
            return Some(Leaf::Range);
        }
        if ty == rt.ty(BuiltinType::Type) {
            return Some(Leaf::Type);
        }
    }
    // Use the immutable native definition, not a module's writable __name__ (e.g.
    // cmath.sqrt and math.sqrt have different return types).
    let def = descr::native_def(callee)?;
    match (def.intrinsic, def.name) {
        (Some(objects::Intrinsic::IsInstance), _) => return Some(Leaf::IsInstance),
        (Some(objects::Intrinsic::Ord), _) => return Some(Leaf::Ord),
        (Some(objects::Intrinsic::Extremum), "min") => return Some(Leaf::Min),
        (Some(objects::Intrinsic::Extremum), "max") => return Some(Leaf::Max),
        (Some(objects::Intrinsic::Math), name) => {
            return match name {
                "fma" => Some(Leaf::Fma),
                "sqrt" => Some(Leaf::Sqrt),
                "sin" => Some(Leaf::Sin),
                "cos" => Some(Leaf::Cos),
                "floor" => Some(Leaf::Floor),
                "ceil" => Some(Leaf::Ceil),
                "trunc" => Some(Leaf::Trunc),
                "fabs" => Some(Leaf::Fabs),
                _ => None,
            };
        }
        _ => {}
    }
    let (name, def_name) = module_function(rt, callee)?;
    if text_is(name, "builtins") {
        match def_name {
            "len" => Some(Leaf::Len),
            "abs" => Some(Leaf::Abs),
            "sum" => Some(Leaf::Sum),
            "iter" => Some(Leaf::Iter),
            "next" => Some(Leaf::Next),
            _ => None,
        }
    } else if text_is(name, "_bisect") {
        match def_name {
            "bisect_left" => Some(Leaf::BisectLeft),
            "bisect_right" => Some(Leaf::BisectRight),
            _ => None,
        }
    } else {
        None
    }
}

/// True for an int (not a bool) or a float.
const fn is_number(value: Value) -> bool {
    value.is_kind(Kind::Int) || value.is_kind(Kind::Float)
}

/// Whether the observed argument rounds to an immediate Python int. Check the rounded
/// value: a fraction just outside either endpoint may still truncate into range.
fn immediate_rounding(value: Value, round: impl FnOnce(f64) -> f64) -> bool {
    value.is_int()
        || (value.is_float()
            && (Value::INT_MIN as f64..=Value::INT_MAX as f64).contains(&round(value.as_f64())))
}

/// Guard the same range on subsequent executions, including rejection of NaN and infinity.
fn rounded_int(rec: &mut Recorder, x: IrRef, operation: u16) -> RecResult<IrRef> {
    let rounded = rec.emit(IrOp::FPMATH, IrType::FLT, x.0, operation)?;
    rec.emit(
        IrOp::CONV,
        IrType::INT.guarded(),
        rounded.0,
        conv_mode(IrType::FLT, IrType::INT),
    )
}

/// True for an exact `set` or `frozenset`, whose element count is a field.
fn exact_set(rt: &Rt, value: Value) -> bool {
    rt.is_exact(value, BuiltinType::Set) || rt.is_exact(value, BuiltinType::FrozenSet)
}

/// Whether `leaf` on `slots` (`args` holds their first three values) is a supported IR path.
fn accepts(rec: &Recorder, leaf: Leaf, args: &[Value], slots: Range<usize>) -> bool {
    let rt = runtime(rec);
    let count = slots.len();
    match (leaf, args) {
        (Leaf::Len, [x]) => {
            matches!(x.kind(), Kind::List | Kind::Tuple | Kind::Dict | Kind::Str)
                || exact_set(rt, *x)
                || objects::bytes::exact_type(rt, *x).is_some()
                || access::dict_slot(rt, *x, Slot::Len).is_some()
                || native_len(rt, *x).is_some()
        }
        (Leaf::Iter, [x]) => {
            matches!(x.kind(), Kind::List | Kind::Tuple | Kind::Str | Kind::Dict)
                || rt.is_exact(*x, BuiltinType::Range)
        }
        (Leaf::Type, [_]) => true,
        (Leaf::Ord, [x]) => Gc::<Str>::exact(*x)
            .and_then(string::single_code_point)
            .is_some(),
        (Leaf::Abs | Leaf::Fabs, [x]) => is_number(*x),
        (Leaf::Floor, [x]) => immediate_rounding(*x, f64::floor),
        (Leaf::Ceil, [x]) => immediate_rounding(*x, f64::ceil),
        (Leaf::Trunc, [x]) => immediate_rounding(*x, f64::trunc),
        (Leaf::Min | Leaf::Max, [first, _, ..]) => {
            is_number(*first) && slots.skip(1).all(|slot| rec.value(slot).kind() == first.kind())
        }
        (Leaf::Min | Leaf::Max, [items]) if count == 1 => fold_kind(*items, false).is_some(),
        (Leaf::Sum, [items]) if count == 1 => fold_kind(*items, true).is_some(),
        (Leaf::Fma, _) => count == 3 && args.iter().all(|x| {
            x.is_kind(Kind::Int) || (x.is_kind(Kind::Float) && x.as_f64().is_finite())
        }),
        (Leaf::Sqrt, [x]) => {
            (x.is_kind(Kind::Float) && x.as_f64() >= 0.0)
                || (x.is_kind(Kind::Int) && x.as_int() >= 0)
        }
        (Leaf::Sin | Leaf::Cos, [x]) => {
            x.is_kind(Kind::Int) || (x.is_kind(Kind::Float) && x.as_f64().is_finite())
        }
        (Leaf::IsInstance, [x, class_value]) => {
            let ty = rt.type_of(*x);
            isinstance_classes(rt, *class_value).is_some()
                && (x.kind() != Kind::Obj || ty.version.get() != 0)
                && x.kind() != Kind::Special
                // A false MRO answer stands only where `x.__class__` is `type(x)` (fixed by
                // the type guard below); otherwise the native body consults `__class__`.
                && objects::typeops::isinstance_quick(rt, *x, *class_value).is_some()
        }
        (Leaf::Range, _) => {
            (1..=3).contains(&count) && args.iter().all(|arg| arg.is_kind(Kind::Int))
        }
        // Only a search the trace runs now (another item kind would exit at every call).
        (Leaf::BisectLeft | Leaf::BisectRight, [sequence, item]) if count == 2 => {
            bisect_plan(*sequence, *item, leaf == Leaf::BisectRight)
        }
        // A step that finds the end or raises is the interpreter's (`StopIteration`, a size
        // change): the trace's guard sends it there.
        (Leaf::Next, [it]) if count == 1 => {
            dict_key_or_value_iterator(rt, *it).is_some()
                && Gc::<dict::DictIter>::downcast(*it).and_then(dict::entry_ahead) == Some(false)
        }
        _ => false,
    }
}

/// The entry word an exact forward dict key (0) or value (1) iterator `it` yields.
fn dict_key_or_value_iterator(rt: &Rt, it: Value) -> Option<i64> {
    if rt.is_exact(it, BuiltinType::DictKeyIterator) {
        Some(0)
    } else if rt.is_exact(it, BuiltinType::DictValueIterator) {
        Some(1)
    } else {
        None
    }
}

/// Whether a trace can run `bisect_left`/`bisect_right` (`right`) of `item` in `sequence`
/// through the `bisect_scalar` helper now (recording only): a float or immediate int item,
/// which converts to a float exactly (immediate ints have at most 47 bits), and an exact list
/// or tuple whose probed items are floats or immediate ints.
fn bisect_plan(sequence: Value, item: Value, right: bool) -> bool {
    if !is_number(item) {
        return false;
    }
    let key = if item.is_float() {
        item.as_f64()
    } else {
        item.as_int() as f64
    };
    sequence_items(sequence).is_some_and(|items| float::bisect(&items, key, right).is_some())
}

/// The items of the exact list or tuple `sequence`, copied (recording only).
fn sequence_items(sequence: Value) -> Option<Vec<Value>> {
    if let Some(items) = Gc::<list::List>::exact(sequence) {
        // SAFETY: recording is synchronous with the interpreter stopped: nothing changes
        // the list before the copy is made.
        return Some(unsafe { list::items_slice(&items) }.to_vec());
    }
    Gc::<Tuple>::exact(sequence).map(|items| tuple::as_slice(&items).to_vec())
}

/// The most items of a list or tuple `min(xs)` / `max(xs)` compares in the IR.
const MAX_EXTREME_ITEMS: usize = 8;

/// The kind of the items of the exact list or tuple `items` when `min(items)`/`max(items)`
/// (`sum` false) or `sum(items)` (`sum` true) runs without Python in the `seq_fold` helper:
/// every item an int, or for `min`/`max` every item a float (at least one item); `sum` of no
/// items too (its kind `Int`). `sum` of an exact `dict_values` view of an exact dict whose
/// values are all ints too (the helper checks the view and its values at run time).
fn fold_kind(items: Value, sum: bool) -> Option<Kind> {
    if sum
        && let Some(view) = Gc::<objects::instance::Instance>::downcast(items)
        && view.ty().builtin.get() == Some(BuiltinType::DictValues)
    {
        let dict = Gc::<objects::dict::Dict>::exact(view.fields().get(0))?;
        let mut cursor = 0;
        while let Some((_, value)) = objects::dict::next_item(dict, &mut cursor) {
            if !value.is_int() {
                return None;
            }
        }
        return Some(Kind::Int);
    }
    let values: Vec<Value> = if let Some(list) = Gc::<objects::list::List>::exact(items) {
        (0..list::len(list))
            .map(|index| list::item_at(list, index))
            .collect::<Option<_>>()?
    } else {
        tuple::as_slice(&Gc::<Tuple>::exact(items)?).to_vec()
    };
    let Some(first) = values.first() else {
        return sum.then_some(Kind::Int);
    };
    let kind = first.kind();
    let accepted = if sum {
        kind == Kind::Int
    } else {
        matches!(kind, Kind::Int | Kind::Float)
    };
    (accepted && values.iter().all(|value| value.kind() == kind)).then_some(kind)
}

/// `min(xs)` / `max(xs)` / `sum(xs)` (`op`, a `helpers::SEQ_*`) of the list or tuple in slot
/// `slot` through the `seq_fold` helper (its `MISSING` guarded: items of another kind or an
/// int sum past the immediate range exit before the call), the result unboxed to `kind`.
fn emit_fold(rec: &mut Recorder, op: i64, slot: usize, kind: Kind) -> RecResult<IrRef> {
    let sequence = rec.get(slot)?;
    let op = ki64(rec, op)?;
    let folded = helpers::call(rec, helpers::SEQ_FOLD, &[sequence, op])?;
    rec.guard_accepted(folded)?;
    let t = if kind == Kind::Float {
        IrType::FLT
    } else {
        IrType::INT
    };
    rec.emit(IrOp::UNBOX, t.guarded(), folded.0, 0)
}

/// The kind of the items of `items` when `min(items)` / `max(items)` is a chain of `MIN`/`MAX`:
/// an exact list or tuple of 1 to [`MAX_EXTREME_ITEMS`] items, all ints or all floats.
fn extreme_kind(items: Value) -> Option<Kind> {
    let values: Vec<Value> = if let Some(list) = Gc::<objects::list::List>::exact(items) {
        (0..list::len(list).min(MAX_EXTREME_ITEMS + 1))
            .map(|index| list::item_at(list, index))
            .collect::<Option<_>>()?
    } else {
        tuple::as_slice(&Gc::<Tuple>::exact(items)?).to_vec()
    };
    let kind = values.first()?.kind();
    (values.len() <= MAX_EXTREME_ITEMS
        && matches!(kind, Kind::Int | Kind::Float)
        && values.iter().all(|value| value.kind() == kind))
    .then_some(kind)
}

/// `min(xs)` / `max(xs)` of the list or tuple in slot `slot` ([`extreme_kind`]): its length
/// guarded, each item loaded and guarded of the kind seen, then a chain of `op` (`MIN` or
/// `MAX`, the first of equal items winning as the builtin's).
fn emit_extreme(rec: &mut Recorder, op: IrOp, slot: usize, items: Value) -> RecResult<IrRef> {
    let kind = extreme_kind(items).ok_or(Abort("min/max items"))?;
    let t = if kind == Kind::Int {
        IrType::INT
    } else {
        IrType::FLT
    };
    let sequence = rec.get(slot)?;
    let (len_field, first_item) = if items.kind() == Kind::List {
        let base = rec.emit(
            IrOp::FLOAD,
            IrType::PTR,
            sequence.0,
            Field::ListItems as u16,
        )?;
        (Field::ListLen, base)
    } else {
        let base = rec.emit(
            IrOp::FREF,
            IrType::PTR,
            sequence.0,
            Field::TupleItem0 as u16,
        )?;
        (Field::TupleLen, base)
    };
    let count = if let Some(list) = Gc::<objects::list::List>::exact(items) {
        list::len(list)
    } else {
        Gc::<Tuple>::exact(items).map_or(0, tuple::len)
    };
    let len = rec.emit(IrOp::FLOAD, IrType::I64, sequence.0, len_field as u16)?;
    let expected = ki64(rec, i64::try_from(count).unwrap_or(0))?;
    rec.guard(IrOp::EQ, len, expected)?;
    let mut best: Option<IrRef> = None;
    for index in 0..count {
        let offset = ki64(rec, i64::try_from(index).unwrap_or(0))?;
        let at = aref(rec, first_item, offset)?;
        let item = rec.emit(IrOp::ALOAD, IrType::VAL, at.0, 0)?;
        let item = rec.emit(IrOp::UNBOX, t.guarded(), item.0, 0)?;
        best = Some(match best {
            Some(best) => rec.emit(op, t, best.0, item.0)?,
            None => item,
        });
    }
    best.ok_or(Abort("min/max of nothing"))
}

/// Guards that `r` is `value` and returns the rooted object constant.
pub(super) fn guard_identity(rec: &mut Recorder, r: IrRef, value: Value) -> RecResult<IrRef> {
    let constant = rec.kobj(value)?;
    let expected = if rec.ir().ty(r).base() == IrType::VAL {
        kval(rec, value)?
    } else {
        constant
    };
    if rec.ir().ty(r).base() != rec.ir().ty(expected).base() {
        return Err(Abort("callee of an unexpected type"));
    }
    rec.guard(IrOp::EQ, r, expected)?;
    Ok(constant)
}

/// The `flt` of the number ref `x` (an `int` converts exactly).
fn as_float(rec: &mut Recorder, x: IrRef) -> RecResult<IrRef> {
    if rec.ir().ty(x).base() == IrType::FLT {
        return Ok(x);
    }
    rec.emit(
        IrOp::CONV,
        IrType::FLT,
        x.0,
        conv_mode(IrType::INT, IrType::FLT),
    )
}

/// A `flt` constant.
fn kflt(rec: &mut Recorder, value: f64) -> RecResult<IrRef> {
    ir_ok(rec.ir().kflt(value))
}

/// Emits `leaf` on the argument slots `args` (runtime values `values`, accepted by
/// [`accepts`]); the result's ref.
fn emit_leaf(
    rec: &mut Recorder,
    leaf: Leaf,
    args: Range<usize>,
    values: &[Value],
) -> RecResult<IrRef> {
    let first = args.start;
    match leaf {
        Leaf::Type => {
            let value = value_ref(rec, first)?;
            helpers::call(rec, helpers::TYPE_OF, &[value])
        }
        Leaf::Len => {
            if let Some(fields) = super::fixed_dict::fields(rec, first) {
                return rec.kint(fields.len() as i64);
            }
            if let Some(len) = native_len(runtime(rec), values[0]) {
                return emit_native_len(rec, first, len);
            }
            if let Some(ty) = objects::bytes::exact_type(runtime(rec), values[0]) {
                // An exact `bytes` or `bytearray` (its type guarded): its length field.
                let object = heap_ref(rec, first)?.ok_or(Abort("len of an immediate"))?;
                guard_type_is(rec, object, runtime(rec).ty(ty))?;
                let len = access::bytes_len(rec, object, ty)?;
                return rec.emit(
                    IrOp::CONV,
                    IrType::INT.guarded(),
                    len.0,
                    conv_mode(IrType::I64, IrType::INT),
                );
            }
            if exact_set(runtime(rec), values[0]) {
                // The exact type guarded (a subclass may define `__len__`), its count read.
                let object = heap_ref(rec, first)?.ok_or(Abort("len of an immediate"))?;
                guard_type_is(rec, object, runtime(rec).type_of(values[0]))?;
                let len = rec.emit(IrOp::FLOAD, IrType::I64, object.0, Field::SetUsed as u16)?;
                return rec.emit(
                    IrOp::CONV,
                    IrType::INT.guarded(),
                    len.0,
                    conv_mode(IrType::I64, IrType::INT),
                );
            }
            let x = if values[0].kind() == Kind::Obj {
                let dict = access::dict_slot(runtime(rec), values[0], Slot::Len)
                    .ok_or(Abort("len without a matching dict slot"))?;
                access::guard_dict(rec, first, dict)?
            } else {
                rec.get(first)?
            };
            let base = rec.ir().ty(x).base();
            if base == IrType::STR
                && let Some(text) = super::join::known_text(rec, x)
            {
                // Immutable contents: the length is a constant.
                let len = i64::try_from(string::len(text)).map_err(|_| Abort("str too long"))?;
                return ir_ok(rec.ir().kint(len));
            }
            // A str's code-point count is a field; a `NEWSTR` reads it from its template.
            let len = if let Some(dict) = Gc::<Dict>::downcast(values[0]) {
                access::dict_len(rec, x, dict)?
            } else if base == IrType::STR
                && let Some(length) = super::format_length::inline_length(rec, x)?
            {
                // An f-string's length from its parts, so the string itself may be sunk.
                length
            } else {
                let (x, field) = match base {
                    IrType::STR => (super::join::contents(rec, x), Field::StrLength),
                    IrType::LIST => (x, Field::ListLen),
                    IrType::TUPLE => (x, Field::TupleLen),
                    _ => return Err(Abort("unsupported len receiver")),
                };
                rec.emit(IrOp::FLOAD, IrType::I64, x.0, field as u16)?
            };
            rec.emit(
                IrOp::CONV,
                IrType::INT.guarded(),
                len.0,
                conv_mode(IrType::I64, IrType::INT),
            )
        }
        Leaf::Iter => {
            // The container's kind (or `range`'s exact type) guarded, then `new_iter`.
            let source = values[0];
            let x = if source.kind() == Kind::Obj {
                let object = heap_ref(rec, first)?.ok_or(Abort("iter of an immediate"))?;
                guard_type_is(rec, object, runtime(rec).type_of(source))?;
                object
            } else {
                rec.get(first)?
            };
            // An exact list or tuple gets a fresh sequence iterator (`NEWITER`), which the
            // sink pass removes when the loop over it stays in the trace.
            match rec.ir().ty(x).base() {
                IrType::LIST => iter::new_seq_iter(rec, x, false),
                IrType::TUPLE => iter::new_seq_iter(rec, x, true),
                _ => iter::new_iter(rec, x),
            }
        }
        Leaf::Next => {
            // The iterator's exact type guarded, then the step: the address of the entry's
            // key word (its value word next), guarded to an entry. Exhaustion (sticky) and a
            // step that would raise (nothing moved) exit to the re-executed call.
            let word = dict_key_or_value_iterator(runtime(rec), values[0])
                .ok_or(Abort("next of another iterator"))?;
            let it = heap_ref(rec, first)?.ok_or(Abort("next of an immediate"))?;
            guard_type_is(rec, it, runtime(rec).type_of(values[0]))?;
            let mode = ki64(rec, 0)?;
            let slot = helpers::call(rec, helpers::DICT_ITER_NEXT, &[it, mode])?;
            let raises = access::kptr(rec, helpers::DICT_ITER_RAISES)?;
            rec.guard(IrOp::UGT, slot, raises)?;
            let offset = ki64(rec, word)?;
            let at = aref(rec, slot, offset)?;
            rec.emit(IrOp::ALOAD, IrType::VAL, at.0, 0)
        }
        Leaf::Ord => {
            let x = rec.get(first)?;
            if let Some(unit) = crate::opt::mem::table_char(rec.ir(), x) {
                return access::narrow(rec, unit);
            }
            let narrow =
                Gc::<Str>::exact(values[0]).is_some_and(|text| string::unit_width(text) == 1);
            if narrow && rec.ir().ty(x).base() == IrType::STR {
                // A one-character str of width 1: its unit (`str.length == 1`, the width
                // bits clear; wider strs and other lengths exit to the call).
                let len = rec.emit(IrOp::FLOAD, IrType::I64, x.0, Field::StrLength as u16)?;
                let one = ki64(rec, 1)?;
                rec.guard(IrOp::EQ, len, one)?;
                let state = rec.emit(IrOp::FLOAD, IrType::U32, x.0, Field::StrState as u16)?;
                let state = rec.emit(
                    IrOp::CONV,
                    IrType::I64,
                    state.0,
                    conv_mode(IrType::U32, IrType::I64),
                )?;
                let wide_mask = ki64(rec, 6)?;
                let wide = rec.emit(IrOp::BAND, IrType::I64, state.0, wide_mask.0)?;
                let zero = ki64(rec, 0)?;
                rec.guard(IrOp::EQ, wide, zero)?;
                let unit = rec.emit(IrOp::FLOAD, IrType::U8, x.0, Field::StrData as u16)?;
                let unit = rec.emit(
                    IrOp::CONV,
                    IrType::I64,
                    unit.0,
                    conv_mode(IrType::U8, IrType::I64),
                )?;
                return rec.emit(
                    IrOp::CONV,
                    IrType::INT.guarded(),
                    unit.0,
                    conv_mode(IrType::I64, IrType::INT),
                );
            }
            let point = helpers::call(rec, helpers::ORD, &[x])?;
            let missing = kval(rec, Value::MISSING)?;
            rec.guard(IrOp::NE, point, missing)?;
            Ok(point)
        }
        Leaf::Fabs => {
            let x = rec.get(first)?;
            let x = as_float(rec, x)?;
            rec.emit(IrOp::ABS, IrType::FLT, x.0, 0)
        }
        Leaf::Abs => {
            let x = rec.get(first)?;
            if rec.ir().ty(x).base() == IrType::INT {
                rec.emit(IrOp::ABS, IrType::INT.guarded(), x.0, 0)
            } else {
                rec.emit(IrOp::ABS, IrType::FLT, x.0, 0)
            }
        }
        Leaf::Min | Leaf::Max if args.len() == 1 && extreme_kind(values[0]).is_some() => {
            let op = if leaf == Leaf::Min {
                IrOp::MIN
            } else {
                IrOp::MAX
            };
            emit_extreme(rec, op, first, values[0])
        }
        Leaf::Sum => {
            let kind = fold_kind(values[0], true).ok_or(Abort("sum items"))?;
            emit_fold(rec, helpers::SEQ_SUM, first, kind)
        }
        Leaf::Min | Leaf::Max if args.len() == 1 => {
            let kind = fold_kind(values[0], false).ok_or(Abort("min/max items"))?;
            let op = if leaf == Leaf::Min {
                helpers::SEQ_MIN
            } else {
                helpers::SEQ_MAX
            };
            emit_fold(rec, op, first, kind)
        }
        Leaf::Min | Leaf::Max => {
            let mut best = rec.get(first)?;
            let t = rec.ty(best);
            let op = if leaf == Leaf::Min {
                IrOp::MIN
            } else {
                IrOp::MAX
            };
            for slot in args.skip(1) {
                let item = rec.get(slot)?;
                if rec.ty(item) != t {
                    return Err(Abort("min/max operands of different kinds"));
                }
                // Ties and unordered comparisons keep the earlier argument.
                best = rec.emit(op, t, best.0, item.0)?;
            }
            Ok(best)
        }
        Leaf::IsInstance => {
            let x = rec.get(first)?;
            let rt = runtime(rec);
            let class_value = values[1];
            let classes = isinstance_classes(rt, class_value).ok_or(Abort("isinstance classes"))?;
            let class_ref = value_ref(rec, first + 1)?;
            if Gc::<Type>::downcast(class_value).is_some() {
                guard_identity(rec, class_ref, class_value)?;
            } else {
                // A tuple of classes (often built afresh from globals): its length and each
                // item's identity.
                let tuple = rec.get(first + 1)?;
                let len = rec.emit(IrOp::FLOAD, IrType::I64, tuple.0, Field::TupleLen as u16)?;
                let expected = ki64(rec, i64::try_from(classes.len()).unwrap_or(0))?;
                rec.guard(IrOp::EQ, len, expected)?;
                let items = rec.emit(IrOp::FREF, IrType::PTR, tuple.0, Field::TupleItem0 as u16)?;
                for (index, &class) in classes.iter().enumerate() {
                    let offset = ki64(rec, i64::try_from(index).unwrap_or(0))?;
                    let at = aref(rec, items, offset)?;
                    let item = rec.emit(IrOp::ALOAD, IrType::VAL, at.0, 0)?;
                    guard_identity(rec, item, class.value(rt))?;
                }
            }
            let x_type = rec.ir().ty(x).base();
            if x_type == IrType::OBJ {
                let version = rt.type_of(values[0]).version.get();
                guard_type_version(rec, x, version)?;
            } else if x_type == IrType::VAL {
                return Err(Abort("isinstance of an untyped value"));
            }
            // The exact type is fixed now (its kind, or its version), and with it the MRO.
            let ty = rt.type_of(values[0]);
            let holds = classes.iter().any(|&class| mro::is_subtype(ty, class));
            Ok(if holds { IrRef::TRUE } else { IrRef::FALSE })
        }
        Leaf::BisectLeft | Leaf::BisectRight => {
            // The typed reads guard the sequence's kind and the item's.
            let right = leaf == Leaf::BisectRight;
            if !bisect_plan(values[0], values[1], right) {
                return Err(Abort("bisect operands of another kind"));
            }
            let sequence = rec.get(first)?;
            let item = rec.get(first + 1)?;
            if !matches!(rec.ir().ty(sequence).base(), IrType::LIST | IrType::TUPLE)
                || !matches!(rec.ir().ty(item).base(), IrType::FLT | IrType::INT)
            {
                return Err(Abort("bisect operands of another kind"));
            }
            let key = as_float(rec, item)?;
            let right = ki64(rec, i64::from(right))?;
            let index = helpers::call(rec, helpers::BISECT_SCALAR, &[sequence, key, right])?;
            let zero = ki64(rec, 0)?;
            rec.guard(IrOp::GE, index, zero)?;
            rec.emit(
                IrOp::CONV,
                IrType::INT.guarded(),
                index.0,
                conv_mode(IrType::I64, IrType::INT),
            )
        }
        Leaf::Fma => {
            let mut operands = [IrRef::NONE_OPERAND; 3];
            for (operand, slot) in operands.iter_mut().zip(args) {
                let x = rec.get(slot)?;
                *operand = as_float(rec, x)?;
            }
            let result = helpers::call(rec, helpers::FMA, &operands)?;
            // One ordered postcondition suffices: every invalid operation or overflow
            // produces a nonfinite result. Replay those and valid NaNs/infinities at CALL,
            // before its destination is set; the builtin distinguishes them.
            let magnitude = rec.emit(IrOp::ABS, IrType::FLT, result.0, 0)?;
            let infinity = kflt(rec, f64::INFINITY)?;
            rec.guard(IrOp::LT, magnitude, infinity)?;
            Ok(result)
        }
        Leaf::Sqrt => {
            let x = rec.get(first)?;
            let x = as_float(rec, x)?;
            // `math.sqrt` raises only below zero: NaN passes (`sqrt(nan)` is NaN).
            let zero = kflt(rec, 0.0)?;
            rec.guard(IrOp::UGE, x, zero)?;
            rec.emit(IrOp::FPMATH, IrType::FLT, x.0, FPM_SQRT)
        }
        Leaf::Sin | Leaf::Cos => {
            let x = rec.get(first)?;
            let x = as_float(rec, x)?;
            let magnitude = rec.emit(IrOp::ABS, IrType::FLT, x.0, 0)?;
            let infinity = kflt(rec, f64::INFINITY)?;
            rec.guard(IrOp::LT, magnitude, infinity)?;
            let id = if leaf == Leaf::Sin {
                helpers::SIN
            } else {
                helpers::COS
            };
            helpers::call(rec, id, &[x])
        }
        Leaf::Floor | Leaf::Ceil | Leaf::Trunc => {
            let x = rec.get(first)?;
            if rec.ir().ty(x).base() == IrType::INT {
                return Ok(x);
            }
            let operation = match leaf {
                Leaf::Ceil => FPM_CEIL,
                Leaf::Trunc => FPM_TRUNC,
                _ => FPM_FLOOR,
            };
            rounded_int(rec, x, operation)
        }
        Leaf::Range => {
            let mut parts = [IrRef::NONE_OPERAND; 3];
            for (part, slot) in parts.iter_mut().zip(args.clone()) {
                *part = rec.get(slot)?;
            }
            let zero = ir_ok(rec.ir().kint(0))?;
            let one = ir_ok(rec.ir().kint(1))?;
            let [start, stop, step] = match args.len() {
                1 => [zero, parts[0], one],
                2 => [parts[0], parts[1], one],
                _ => parts,
            };
            // No `ERRCHK` (a body of an inlined generator may make a range too): a failure
            // exits before the call, which the interpreter makes again and raises.
            let made = helpers::call(rec, helpers::RANGE_NEW, &[start, stop, step])?;
            rec.guard_accepted(made)?;
            Ok(made)
        }
    }
}

// ── operators defined in Python ─────────────────────────────────────────────────────────

/// An operand of an operator: its value at recording and its ref.
#[derive(Clone, Copy, Debug)]
pub(super) struct OperandRef {
    /// The value at recording.
    pub(super) value: Value,
    /// Its ref (typed or `val`).
    pub(super) r: IrRef,
}

/// `a <operator> b` (`insn` a binary, in-place or value-producing comparison instruction)
/// when the interpreter's first protocol step is a plain Python special method
/// (`vm::dunder::operator_step`, so the method, its arguments and the continuation flags are
/// exactly the interpreter's): each instance operand's type version guarded (a builtin kind's
/// tag already fixes its type), then the method inlined in the interpreter's
/// `CONT_OPERATOR` frame (`AboveResult::Operator`: its `RETURN` guards a result other than
/// `NotImplemented` and writes A). `Ok(false)` when the step is not a Python method: the
/// caller records the instruction as before.
pub(super) fn binary_dunder(
    rec: &mut Recorder,
    insn: &Insn,
    a: OperandRef,
    b: OperandRef,
    operator: vm::dunder::Operator,
) -> RecResult<bool> {
    let rt = runtime(rec);
    let Some(step) = vm::dunder::operator_step(rt, operator, a.value, b.value) else {
        return native_operator(rec, insn, a, b, operator);
    };
    let a_ref = operand_guard(rec, a)?;
    let b_ref = operand_guard(rec, b)?;
    // The step's arguments are the operands, possibly swapped (a reflected method).
    let (receiver, other) = if step.receiver == a.value && step.other == b.value {
        (a_ref, b_ref)
    } else if step.receiver == b.value && step.other == a.value {
        (b_ref, a_ref)
    } else {
        return Err(Abort("call into Python: operator arguments"));
    };
    let method = step.method.value(rt);
    let after = AboveResult::Operator {
        dst: insn.a,
        flags: step.flags,
        a: a_ref,
        b: b_ref,
    };
    rec.push_above_frame(method, &[receiver, other], after)?;
    Ok(true)
}

/// `a <operator> b` when the interpreter's first protocol step is a native special method
/// with a direct body ([`has_direct_slot`]: a typed entry over two values, or a leaf body),
/// such as `datetime.__add__`: both operands' types guarded, which fixes the step (the
/// subclass-first reflected call, the in-place method, the forward call or the reflected
/// call, `vm::dunder::native_operator_step`) and the slot it reads, then the body called
/// with the step's receiver and argument in its order. A result of `NotImplemented` leaves
/// the trace before the instruction (a declined exit), and the interpreter runs the protocol
/// from the start: a typed special method decides `NotImplemented` before any effect, so
/// running that step again is unobservable. `Ok(false)` when the step has no direct body,
/// an operand's type has no version, or an earlier exit of this site trained it away.
fn native_operator(
    rec: &mut Recorder,
    insn: &Insn,
    a: OperandRef,
    b: OperandRef,
    operator: vm::dunder::Operator,
) -> RecResult<bool> {
    let Some(result) = native_operator_call(rec, a, b, operator, false)? else { return Ok(false) };
    rec.set(insn.a, result);
    Ok(true)
}

/// The result of `a <operator> b` called as [`native_operator`] describes, without writing
/// it; `None` (nothing emitted) when the step does not qualify. With `rerun`, only a step
/// whose body neither writes, calls back nor releases the GIL qualifies: a branch on the
/// result exits before the instruction when the result is no `bool`, and the interpreter
/// then calls the body again.
pub(super) fn native_operator_call(
    rec: &mut Recorder,
    a: OperandRef,
    b: OperandRef,
    operator: vm::dunder::Operator,
    rerun: bool,
) -> RecResult<Option<IrRef>> {
    use objects::SigEffects;
    let rt = runtime(rec);
    let Some(step) = vm::dunder::native_operator_step(rt, operator, a.value, b.value) else {
        return Ok(None);
    };
    let typed = typed::takes_values(step.def, 2).filter(|sig| {
        rec.depth() == 0 || !typed::exposes_frames(sig)
    });
    if typed.is_none() && !declared::slot_callable(step.def, 1) {
        return Ok(None);
    }
    let effects = typed.map(|sig| sig.effects).or(step.def.leaf.map(|leaf| leaf.effects));
    let repeatable = effects.is_some_and(|effects| {
        !effects.contains(SigEffects::WRITES)
            && !effects.contains(SigEffects::CALLBACKS)
            && !effects.contains(SigEffects::YIELDS)
    });
    if rerun && !repeatable {
        return Ok(None);
    }
    let unversioned = [a.value, b.value]
        .into_iter()
        .any(|value| value.kind() == Kind::Obj && rt.type_of(value).version.get() == 0);
    if unversioned || !site_allows_native(rec) {
        return Ok(None);
    }
    let a_ref = operand_guard(rec, a)?;
    let b_ref = operand_guard(rec, b)?;
    let (receiver, other) = if step.receiver == a.value && step.other == b.value {
        (a_ref, b_ref)
    } else if step.receiver == b.value && step.other == a.value {
        (b_ref, a_ref)
    } else {
        return Err(Abort("native operator arguments"));
    };
    let result = direct_slot(rec, step.method, receiver, &[other])?
        .ok_or(Abort("native operator without a direct body"))?;
    if rec.ty(result).base() == IrType::VAL {
        guard_implemented(rec, result)?;
    }
    Ok(Some(result))
}

/// Guards that the special method call `result` did not return `NotImplemented`, with a
/// declined snapshot before the instruction (as [`Recorder::guard_accepted`]): the exit runs
/// the whole protocol in the interpreter, and no side trace grows there.
fn guard_implemented(rec: &mut Recorder, result: IrRef) -> RecResult<()> {
    let not_implemented = kval(rec, Value::NOT_IMPLEMENTED)?;
    rec.take_snapshot(rec.pc, crate::ir::snap::SNAP_DECLINED)?;
    rec.needsnap = false;
    rec.guard(IrOp::NE, result, not_implemented)?;
    rec.needsnap = true;
    Ok(())
}

/// The ref of operand `operand` with its type fixed: an instance (`obj`) unboxed if needed
/// and its type version guarded; any other kind keeps its ref (its kind's tag, guarded when
/// the ref was typed, fixes an exact builtin type).
fn operand_guard(rec: &mut Recorder, operand: OperandRef) -> RecResult<IrRef> {
    if operand.value.kind() != Kind::Obj {
        return Ok(operand.r);
    }
    let r = if rec.ir().ty(operand.r).base() == IrType::VAL {
        rec.emit(IrOp::UNBOX, IrType::OBJ.guarded(), operand.r.0, 0)?
    } else {
        operand.r
    };
    let version = runtime(rec).type_of(operand.value).version.get();
    if version == 0 {
        return Err(Abort("call into Python: operator on an unversioned type"));
    }
    guard_type_version(rec, r, version)?;
    Ok(r)
}
