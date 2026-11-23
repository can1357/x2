//! Precise register liveness: the collector scans only the first `live_top(pc)` slots of each
//! frame and of each suspended generator image, and clears the rest of the stack.

mod support;

use core::{hint, ptr};

use abi::{Ins, Op, Value};
use compiler::{CallSite, CodeFlags, CodeUnit};
use objects::typeops::{self, StaticTypeSpec};
use objects::weakref::{self, WeakKind, WeakRef};
use objects::{Gc, MethodDef, NativeFn, PyResult, Rt, Type, TypeFlags, descr, set};
use support::{config, function_unit, invoke, make_function, start_vm as start};
use vm::frame;
use vm::generator::{self, AnyGen, Sent};
use vm::{Driver, VmThread};

/// A stand-in for `_weakref.ref`: a static type with the weak-reference layout.
fn ref_type(vm: &mut VmThread) -> Gc<Type> {
    let spec = StaticTypeSpec {
        name: "ref",
        module: "_weakref",
        doc: None,
        layout: weakref::layout(),
        flags: TypeFlags::BASE_TYPE,
        methods: &[],
    };
    typeops::new_static_type(&mut vm.rt, &spec, &[]).expect("ref type")
}

/// Stores a fresh set in `slot` and returns only a weak reference to it, so once this call
/// has returned the set is reachable through `slot` alone.
#[inline(never)]
fn plant(vm: &mut VmThread, ty: Gc<Type>, slot: *mut Value) -> Gc<WeakRef> {
    let target = set::new(&mut vm.rt).expect("set");
    // SAFETY: the caller passes a slot of a pushed frame.
    unsafe { slot.write(target) };
    weakref::allocate(&mut vm.rt, ty, target, Value::NONE, WeakKind::Other).expect("weakref")
}

/// Overwrites the native stack below the caller with zeros, so stale copies of values a
/// returned helper held (in its dead stack frame) cannot keep them alive through the
/// collector's conservative native-stack scan.
#[inline(never)]
#[expect(
    clippy::large_stack_arrays,
    reason = "the buffer must occupy the native stack it overwrites"
)]
const fn scrub_native_stack() {
    let mut buffer = [0_u64; 8192];
    hint::black_box(&mut buffer);
}

/// A function with one parameter (`nlocals` 1, `framesize` 9) whose every word has live top
/// 1: only the parameter slot is live.
fn one_live_slot(name: &str) -> CodeUnit {
    let mut unit = function_unit(
        name,
        &["a"],
        vec![
            Ins::ad(Op::ENTER, 0, 0),
            Ins::ad(Op::NOP, 0, 0),
            Ins::ad(Op::NOP, 0, 0),
            Ins::ad(Op::RETURN_NONE, 0, 0),
        ],
    );
    unit.live_tops = vec![1; unit.code.len()];
    unit
}

#[test]
fn dead_registers_of_the_innermost_frame_are_not_roots() {
    let mut vm = start(config(Driver::Match, false, false));
    let ty = ref_type(&mut vm);
    let function = make_function(&mut vm, &one_live_slot("f"));
    let base = frame::push_entry(&mut vm, function, &[Value::NONE]).expect("push");
    let live = plant(&mut vm, ty, base);
    // SAFETY: slot 3 of the 9-slot frame.
    let dead_slot = unsafe { base.add(3) };
    let dead = plant(&mut vm, ty, dead_slot);
    vm.rt.th.pc = function.code().at(1);
    scrub_native_stack();
    vm.rt.collect();
    // SAFETY: as above.
    let dead_word = unsafe { dead_slot.read() };
    assert_eq!(dead_word, Value::NONE, "dead slots are cleared");
    assert!(live.target().is_some(), "slot 0 is below the live top");
    assert!(dead.target().is_none(), "slot 3 is above the live top");

    // A published PC outside the frame's code: the whole frame is scanned.
    let kept = plant(&mut vm, ty, dead_slot);
    vm.rt.th.pc = ptr::null();
    vm.rt.collect();
    assert!(kept.target().is_some(), "fallback to the frame's top");
    // SAFETY: `base` is the innermost frame.
    unsafe { frame::pop_entry(&mut vm, base) };
    vm.rt.heap().verify().expect("heap verifies");
}

#[test]
fn a_caller_suspended_at_a_call_keeps_only_its_live_registers() {
    let mut vm = start(config(Driver::Match, false, false));
    let ty = ref_type(&mut vm);
    let caller = make_function(&mut vm, &one_live_slot("caller"));
    let callee = make_function(&mut vm, &one_live_slot("callee"));
    let caller_base = frame::push_entry(&mut vm, caller, &[Value::NONE]).expect("push caller");
    let live = plant(&mut vm, ty, caller_base);
    // SAFETY: slot 5 of the caller's 9-slot frame.
    let dead_slot = unsafe { caller_base.add(5) };
    let dead = plant(&mut vm, ty, dead_slot);
    vm.rt.th.pc = caller.code().at(2);
    let callee_base = frame::push_entry(&mut vm, callee, &[Value::NONE]).expect("push callee");
    vm.rt.th.pc = callee.code().at(1);
    scrub_native_stack();
    vm.rt.collect();
    // SAFETY: as above.
    let dead_word = unsafe { dead_slot.read() };
    assert_eq!(dead_word, Value::NONE, "the caller's dead slot is cleared");
    assert!(live.target().is_some());
    assert!(dead.target().is_none());
    // SAFETY: both frames were pushed above, innermost first.
    unsafe {
        frame::pop_entry(&mut vm, callee_base);
        frame::pop_entry(&mut vm, caller_base);
    }
    vm.rt.th.pc = ptr::null();
    vm.rt.heap().verify().expect("heap verifies");
}

/// The suspended generator keeps only the YIELD's live slots in its image:
///
/// ```text
/// 0 ENTER
/// 1 RESUME   r1
/// 2 BUILD_LIST r3, r0, 0     a temporary list, dead at the YIELD
/// 3 LOAD_NONE r2
/// 4 YIELD    r2, r2, 0       live top 3
/// 5 RETURN_NONE
/// ```
#[test]
fn a_suspended_generator_image_drops_dead_registers() {
    for (driver, step) in support::MODES {
        let mut vm = start(config(driver, step, true));
        let mut unit = function_unit(
            "producer",
            &[".generator", "sent"],
            vec![
                Ins::ad(Op::ENTER, 0, 0),
                Ins::ad(Op::RESUME, 1, 0),
                Ins::abc(Op::BUILD_LIST, 3, 0, 0),
                Ins::ad(Op::LOAD_NONE, 2, 0),
                Ins::abc(Op::YIELD, 2, 2, 0),
                Ins::ad(Op::RETURN_NONE, 0, 0),
            ],
        );
        unit.flags |= CodeFlags::GENERATOR;
        unit.argcount = 0;
        unit.live_tops = vec![2, 2, 4, 4, 3, 2];
        let function = make_function(&mut vm, &unit);
        let object = invoke(&mut vm, function, &[], &[]).expect("a call creates the generator");
        let suspended = AnyGen::downcast(object).expect("a generator");
        assert_eq!(
            generator::send(&mut vm, suspended, Value::NONE),
            Ok(Sent::Yielded(Value::NONE))
        );
        // The YIELD's live top is 3: the dead temporary in slot 3 is above the image's
        // initialised (traced) prefix.
        assert_eq!(
            suspended.image_top(),
            3,
            "the dead temporary is not kept in the image"
        );
        assert_eq!(
            generator::send(&mut vm, suspended, Value::NONE),
            Ok(Sent::Returned(Value::NONE))
        );
        vm.rt.heap().verify().expect("heap verifies");
    }
}

/// A call in progress keeps its window's callee, self and arguments but not the two header
/// words only a pushed callee writes: here `CALL r0, r5, #0` with a stale temporary in `r1`
/// (`B - 4`), as left by `e['k'] = C()` before `gc.collect()` (the native callee runs while
/// this frame is innermost).
#[test]
fn a_call_in_progress_does_not_keep_its_window_header_words() {
    let mut vm = start(config(Driver::Match, false, false));
    let ty = ref_type(&mut vm);
    let mut unit = function_unit(
        "f",
        &["e"],
        vec![
            Ins::ad(Op::ENTER, 0, 0),
            Ins::abc(Op::CALL, 0, 5, 0),
            Ins::from_bits(0),
            Ins::ad(Op::RETURN_NONE, 0, 0),
        ],
    );
    unit.live_tops = vec![7; unit.code.len()];
    let function = make_function(&mut vm, &unit);
    let base = frame::push_entry(&mut vm, function, &[Value::NONE]).expect("push");
    let local = plant(&mut vm, ty, base);
    // SAFETY: slots 1 (`B - 4`) and 3 (`B - 2`, the callee) of the 9-slot frame.
    let (stale_slot, callee_slot) = unsafe { (base.add(1), base.add(3)) };
    let stale = plant(&mut vm, ty, stale_slot);
    let callee = plant(&mut vm, ty, callee_slot);
    vm.rt.th.pc = function.code().at(1);
    scrub_native_stack();
    vm.rt.collect();
    // SAFETY: as above.
    let stale_word = unsafe { stale_slot.read() };
    assert_eq!(stale_word, Value::NONE, "the header word is cleared");
    assert!(stale.target().is_none(), "the stale temporary is collected");
    assert!(local.target().is_some(), "locals stay live");
    assert!(callee.target().is_some(), "the callee slot stays live");
    // SAFETY: `base` is the innermost frame.
    unsafe { frame::pop_entry(&mut vm, base) };
    vm.rt.th.pc = ptr::null();
    vm.rt.heap().verify().expect("heap verifies");
}

/// Records whether the innermost driver's native floor lies above this native function's
/// frame (the explicit collection skips the frames in between).
#[expect(clippy::unnecessary_wraps, reason = "the native function signature")]
fn observe_floor(rt: &mut Rt, _this: Value) -> PyResult<Value> {
    // SAFETY: native functions run on the runtime of a `VmThread`.
    let vm = unsafe { VmThread::from_rt(rt) };
    let floor = vm.driver_native_sp();
    let here = 0_u8;
    let below = hint::black_box(&raw const here).addr() < floor.addr();
    Ok(Value::from_bool(!floor.is_null() && below))
}

static OBSERVE_FLOOR: MethodDef =
    MethodDef::method("observe_floor", NativeFn::NoArgs(observe_floor));

#[test]
fn a_native_call_sees_the_driver_floor_above_it() {
    let mut vm = start(config(Driver::Threaded, false, false));
    assert!(vm.driver_native_sp().is_null(), "no driver runs");
    let mut unit = function_unit(
        "f",
        &["g"],
        vec![
            Ins::ad(Op::ENTER, 0, 0),
            Ins::ad(Op::MOVE, 3, 0),
            Ins::abc(Op::CALL, 1, 5, 0),
            Ins::from_bits(0),
            Ins::ad(Op::RETURN, 1, 0),
        ],
    );
    unit.sites.call = vec![CallSite { kwnames: None }];
    let function = make_function(&mut vm, &unit);
    let native = descr::new_native_function(&mut vm.rt, &OBSERVE_FLOOR, Value::NONE)
        .expect("native function");
    assert_eq!(invoke(&mut vm, function, &[native], &[]), Ok(Value::TRUE));
    assert!(
        vm.driver_native_sp().is_null(),
        "restored after the nested run"
    );
}

/// Hides a referent's bits so that no word of the test's frames points at it.
const HIDE: u64 = 0x5a5a_5a5a_5a5a_5a5a;

/// The referent of `weak`, hidden ([`HIDE`]), or 0.
#[inline(never)]
fn hidden_target(weak: Gc<WeakRef>) -> u64 {
    weak.target().map_or(0, |value| value.to_bits() ^ HIDE)
}

/// The conservative roots of the last collection that resolved to the hidden object: where
/// each word was found, the word, and the object start it resolved to (debug builds; the
/// heap records none in release).
#[cfg(not(debug_assertions))]
fn retainers(_: &VmThread, _: u64) -> Vec<String> {
    Vec::new()
}

/// The conservative roots of the last collection that resolved to the hidden object: where
/// each word was found, the word, and the object start it resolved to.
#[cfg(debug_assertions)]
fn retainers(vm: &VmThread, hidden: u64) -> Vec<String> {
    let address = Value::from_bits(hidden ^ HIDE).addr();
    vm.rt
        .heap()
        .conservative_hits()
        .iter()
        .filter(|hit| hit.object == address)
        .map(|hit| {
            let place = if hit.register { "register" } else { "stack" };
            format!("{place} {:#x}: word {:#x}", hit.location, hit.word)
        })
        .collect()
}

/// Resumes `object` and returns only a weak reference to what it yielded, so once this call
/// has returned the item is reachable through the generator's image alone.
#[inline(never)]
fn yield_weakly(vm: &mut VmThread, ty: Gc<Type>, object: AnyGen) -> Gc<WeakRef> {
    let Ok(Sent::Yielded(item)) = generator::send(vm, object, Value::NONE) else {
        panic!("the generator yields");
    };
    weakref::allocate(&mut vm.rt, ty, item, Value::NONE, WeakKind::Other).expect("weakref")
}

/// A suspended generator does not keep an item it yielded from a temporary that is dead at
/// the resume point, but keeps one yielded from a named local (as CPython's frame does):
///
/// ```text
/// 0 ENTER
/// 1 RESUME     r1
/// 2 BUILD_SET  r3, r0, 0     a temporary set (sets take weak references, lists do not)
/// 3 YIELD      r3, r1, 0     live top 4; r3 is dead at 4
/// 4 BUILD_SET  r2, r0, 0     the local `kept`
/// 5 YIELD      r2, r1, 0
/// 6 RETURN_NONE
/// ```
#[test]
fn a_suspended_generator_image_drops_the_item_it_yielded_from_a_temporary() {
    for (driver, step) in support::MODES {
        yielded_temporary_case(driver, step);
        // Each case's heap may be mapped where the previous case's was and allocate the same
        // objects at the same addresses: stale words its frame left would then keep this
        // case's temporary alive through the conservative scan.
        scrub_native_stack();
    }
}

/// One mode of [`a_suspended_generator_image_drops_the_item_it_yielded_from_a_temporary`].
#[inline(never)]
fn yielded_temporary_case(driver: Driver, step: bool) {
    let mut vm = start(config(driver, step, false));
    let ty = ref_type(&mut vm);
    let mut unit = function_unit(
        "producer",
        &[".generator", "sent", "kept"],
        vec![
            Ins::ad(Op::ENTER, 0, 0),
            Ins::ad(Op::RESUME, 1, 0),
            Ins::abc(Op::BUILD_SET, 3, 0, 0),
            Ins::abc(Op::YIELD, 3, 1, 0),
            Ins::abc(Op::BUILD_SET, 2, 0, 0),
            Ins::abc(Op::YIELD, 2, 1, 0),
            Ins::ad(Op::RETURN_NONE, 0, 0),
        ],
    );
    unit.flags |= CodeFlags::GENERATOR;
    unit.argcount = 0;
    unit.live_tops = vec![3, 3, 4, 4, 3, 3, 3];
    let function = make_function(&mut vm, &unit);
    let object = invoke(&mut vm, function, &[], &[]).expect("a call creates the generator");
    let suspended = AnyGen::downcast(object).expect("a generator");
    let temporary = yield_weakly(&mut vm, ty, suspended);
    let hidden = hidden_target(temporary);
    scrub_native_stack();
    vm.rt.collect();
    assert!(
        temporary.target().is_none(),
        "the image does not keep the yielded temporary; conservative roots: {:?}",
        retainers(&vm, hidden)
    );
    let local = yield_weakly(&mut vm, ty, suspended);
    scrub_native_stack();
    vm.rt.collect();
    assert!(
        local.target().is_some(),
        "the image keeps the yielded local"
    );
    assert_eq!(
        generator::send(&mut vm, suspended, Value::NONE),
        Ok(Sent::Returned(Value::NONE))
    );
    vm.rt.heap().verify().expect("heap verifies");
}
