//! Leaving a trace (docs/contracts/jit-ir.md §5.3, §5.4, §7.3).
//!
//! This is the register state the exit handler saves, and [`x2_jit_exit`], which restores
//! the snapshot into x2 frames and selects a native continuation or driver exit word.
//!
//! **Sunk allocations** (jit-ir.md §5.6) are materialised first: every
//! [`crate::trace::SunkRecord`] of the snapshot is allocated (rooted), its stores are replayed
//! and the write barrier runs on it; entries at [`Loc::Sunk`] then restore the object.
//!
//! **Restore** (the `--step-reenter` property): for a guard or raise exit,
//! every [`RestoreEntry`] of the snapshot is boxed from its register, spill slot or constant
//! and stored into its slot of the loop frame (BASE = the pinned BASE register at the exit);
//! each inlined frame gets the four header words `frame::enter_py` writes; `th.depth` counts
//! the inlined frames and the stack's high-water mark covers the snapshot's top; then the
//! resume point is published: `th.pc` = the snapshot pc in the innermost frame's code,
//! `th.base` = the innermost frame. A sync exit (after a generic interpreter step) restores
//! nothing: the step already published the boundary. Restoring never allocates and never runs
//! Python.
//!
//! **Afterwards** an ordinary exit counts and a hot exit can start a side trace. Pending poll
//! bits are serviced before resuming (`EXIT_RAISE` if the poll raised). A loop or link poll
//! does not count and can resume at a guarded entry without leaving the native frame.

use core::mem::MaybeUninit;
use core::ptr::{NonNull, with_exposed_provenance_mut};

use abi::{CALLER_BASE_SLOT, CallerBase, FRAME_HEADER_SLOTS, FUNC_SLOT, FrameInfo, FrameRet, INFO_SLOT, Ins, Op, RET_SLOT, Thread, Value, Wide};
use abi::{GcHeader, RootRange};
use objects::list::{self, List};
use objects::tuple::{self, Tuple};
use objects::{BuiltinType, Exc, Gc, Rt, Type, instance, seqiter};
use vm::VmThread;
use vm::code::Code;
use vm::frame::note_top;
use vm::function::Function;
use vm::generator::AnyGen;

use crate::ir::FieldKind;
use crate::ir::sunk::SunkTarget;
use crate::trace::{BoxType, ExitSnapshot, GenRecord, Loc, RestoreEntry, SunkKind, SunkRecord};

/// The register state at an exit, stored by the exit handler on the native stack
/// (docs/contracts/jit-ir.md §7.3).
///
/// arm64: `gpr[i]` = `x_i` for i in 0..=30 (x16, x17 and x30 are exit-stub scratch),
/// `gpr[31]` = the trace's sp; `fpr[i]` = `d_i`. x86-64: `gpr[i]` = the register with hardware
/// number `i` in 0..=15, `gpr[4]` = the trace's rsp before the stub's pushes; `fpr[i]` = the
/// low 64 bits of `xmm_i` in 0..=15. The trace's sp is the spill base: spill slot `i` is the
/// word at `sp + 8*i`.
#[repr(C, align(16))]
#[derive(Clone, Copy, Debug)]
pub struct ExitState {
    /// General registers, by contract register number.
    pub gpr: [u64; 32],
    /// Floating-point registers (raw bits), by number minus 32.
    pub fpr: [u64; 32],
}

/// Bytes of an [`ExitState`].
pub const EXIT_STATE_SIZE: usize = 512;
const _: () = assert!(size_of::<ExitState>() == EXIT_STATE_SIZE);

/// The `gpr` index holding the trace's sp (the spill base).
#[cfg(target_arch = "aarch64")]
pub const SP_INDEX: usize = 31;
/// The `gpr` index holding the trace's sp (the spill base).
#[cfg(target_arch = "x86_64")]
pub const SP_INDEX: usize = 4;

/// The `gpr` index of the pinned BASE register (x19).
#[cfg(target_arch = "aarch64")]
pub const BASE_INDEX: usize = 19;
/// The `gpr` index of the pinned BASE register (rbx).
#[cfg(target_arch = "x86_64")]
pub const BASE_INDEX: usize = 3;

impl ExitState {
    /// An all-zero state (for tests and for building states by hand).
    pub const fn zeroed() -> Self {
        Self {
            gpr: [0; 32],
            fpr: [0; 32],
        }
    }

    /// The trace's spill base.
    pub const fn spill_base(&self) -> *const u64 {
        with_exposed_provenance_mut::<u64>(self.gpr[SP_INDEX] as usize).cast_const()
    }

    /// The loop frame's BASE (the pinned BASE register).
    pub const fn base(&self) -> *mut Value {
        with_exposed_provenance_mut(self.gpr[BASE_INDEX] as usize)
    }

    /// The raw word at `loc`.
    ///
    /// # Safety
    /// A [`Loc::Spill`] slot lies inside the trace's spill area, which the exit handler's
    /// caller frame still holds.
    pub unsafe fn raw(&self, loc: Loc) -> u64 {
        match loc {
            Loc::Gpr(index) => self.gpr[usize::from(index) % 32],
            Loc::Fpr(index) => self.fpr[usize::from(index) % 32],
            // SAFETY: caller contract.
            Loc::Spill(slot) => unsafe { self.spill_base().add(usize::from(slot)).read() },
            Loc::Const(bits) => bits,
            // A sunk object is no raw word: `restore` materialises it.
            Loc::Sunk(_) => 0,
        }
    }
}

/// Boxes the raw word `raw` of type `ty` (docs/contracts/jit-ir.md §2).
pub fn box_value(raw: u64, ty: BoxType) -> Value {
    match ty {
        BoxType::Value => Value::from_bits(raw),
        // Every 64-bit word shifted right by 17 is in the immediate range.
        BoxType::Int => Value::int((raw as i64) >> 17).unwrap_or(Value::NONE),
        BoxType::I32 => Value::int(i64::from(raw as i32)).unwrap_or(Value::NONE),
        BoxType::Float => Value::from_f64(f64::from_bits(raw)),
        BoxType::Bool => Value::from_bool(raw != 0),
        BoxType::Ptr(kind) => Value::heap(kind, with_exposed_provenance_mut::<u8>(raw as usize)),
        // Only the immediate range: `restore` allocates the big ints beyond it.
        BoxType::Wide => Value::int(raw as i64).unwrap_or(Value::NONE),
    }
}

/// `len` copies of `fill` in `inline` when they fit, else in a vector made in `heap`: an exit's
/// rooted objects and big-int words, which are rarely more than a few.
fn few<'a, T: Copy>(
    inline: &'a mut [MaybeUninit<T>],
    heap: &'a mut Option<Vec<T>>,
    fill: T,
    len: usize,
) -> &'a mut [T] {
    match inline.get_mut(..len) {
        Some(slots) => {
            slots.fill(MaybeUninit::new(fill));
            // SAFETY: every element of `slots` was just initialised.
            unsafe { &mut *(&raw mut *slots as *mut [T]) }
        }
        None => heap.insert(vec![fill; len]),
    }
}

/// Sorts `values` and returns its distinct ones, moved to its front.
fn dedup_sorted(values: &mut [i64]) -> &[i64] {
    values.sort_unstable();
    let mut kept = 0;
    for index in 0..values.len() {
        if kept == 0 || values[kept - 1] != values[index] {
            values[kept] = values[index];
            kept += 1;
        }
    }
    &values[..kept]
}

/// The most distinct big ints [`restore_values`] makes.
const FEW_BIG: usize = 4;

/// [`restore`] of the common exit, into the loop frame alone (no inlined frames, generators,
/// sunk objects or delayed stores), with at most [`FEW_BIG`] distinct big ints: those are made
/// first, then each slot is written straight from its location. `None`, having done nothing,
/// for any other exit.
///
/// # Safety
/// As [`restore`], for a snapshot without frames, generators, sunk objects or stores.
unsafe fn restore_values(
    th: *mut Thread,
    code: Gc<Code>,
    base: *mut Value,
    state: &ExitState,
    snapshot: &ExitSnapshot,
) -> Option<bool> {
    let mut big = [0_i64; FEW_BIG];
    let mut count = 0;
    for entry in &snapshot.entries {
        let raw = match entry.loc {
            Loc::Sunk(_) => return None,
            // SAFETY: caller contract: the exit's spill area is live.
            loc if entry.ty == BoxType::Wide => (unsafe { state.raw(loc) }) as i64,
            _ => continue,
        };
        if Value::int(raw).is_none() && !big[..count].contains(&raw) {
            *big.get_mut(count)? = raw;
            count += 1;
        }
    }
    let mut objects = [Value::NONE; FEW_BIG];
    let objects_at = objects.as_mut_ptr();
    let mut made = true;
    // SAFETY: caller contract: every slot written lies below `base + top`, inside the value
    // stack; `roots` covers `objects`, unlinked before anything else allocates.
    unsafe {
        if count != 0 {
            publish_loop_frame(th, code, base, snapshot);
            let mut roots = RootRange::new(objects_at.cast_const(), count);
            (*th).link_roots(&raw mut roots);
            let vm = VmThread::from_thread(th);
            for (index, &raw) in big[..count].iter().enumerate() {
                let Ok(value) = objects::int::from_i64(&mut vm.rt, raw) else {
                    made = false;
                    break;
                };
                objects_at.add(index).write(value);
            }
            (*th).unlink_roots(&raw mut roots);
        }
        for entry in &snapshot.entries {
            let raw = state.raw(entry.loc);
            let value = if entry.ty == BoxType::Wide {
                Value::int(raw as i64).unwrap_or_else(|| {
                    big[..count]
                        .iter()
                        .position(|&big| big == raw as i64)
                        .map_or(Value::NONE, |index| objects_at.add(index).read())
                })
            } else {
                box_value(raw, entry.ty)
            };
            base.add(entry.slot as usize).write(value);
        }
        let thread = &mut *th;
        note_top(thread, base.add(snapshot.top as usize));
        thread.pc = code.at(snapshot.pc);
        thread.base = base;
    }
    Some(made)
}

/// Restores `snapshot` of a trace starting in `code` from `state` and publishes the resume
/// point; see the module docs.
///
/// The values go into the frames above the loop frame at `base`. Sunk objects are
/// materialised first (jit-ir.md §5.6). False when that raised (a failed allocation): the
/// exception is pending at the published resume point, and the slots of objects not made
/// hold `None`.
///
/// # Safety
/// `th` is the running thread; `base` is the loop frame of the exiting trace with room for
/// `snapshot.top` slots (checked at entry); `state` was saved by the exit handler of that
/// trace (its spill area still on the native stack, where the collector's conservative scan
/// covers the values still in registers and spill slots).
pub unsafe fn restore(
    th: *mut Thread,
    code: Gc<Code>,
    base: *mut Value,
    state: &ExitState,
    snapshot: &ExitSnapshot,
) -> bool {
    if snapshot.frames.is_empty()
        && snapshot.generators.is_empty()
        && snapshot.sunk.is_empty()
        && snapshot.stores.is_empty()
        // SAFETY: caller contract.
        && let Some(made) = unsafe { restore_values(th, code, base, state, snapshot) }
    {
        return made;
    }
    // Wide ints beyond the immediate range (jit-ir.md §2.1) become big ints, made after the
    // sunk objects into the same rooted array, one per distinct value.
    let big_raw = |entry: &RestoreEntry| {
        // SAFETY: caller contract: the exit's spill area is live.
        let raw = (entry.ty == BoxType::Wide).then(|| unsafe { state.raw(entry.loc) } as i64);
        raw.filter(|&raw| Value::int(raw).is_none())
    };
    let generator_slots = || {
        snapshot
            .generators
            .iter()
            .flat_map(|generator| generator.slots.iter())
    };
    let big_count = snapshot.entries.iter().filter_map(big_raw).count()
        + generator_slots().filter_map(big_raw).count();
    let mut big_inline = [const { MaybeUninit::uninit() }; 8];
    let mut big_heap = None;
    let big = few(&mut big_inline, &mut big_heap, 0, big_count);
    if big_count != 0 {
        let raws = snapshot
            .entries
            .iter()
            .chain(generator_slots())
            .filter_map(big_raw);
        for (word, raw) in big.iter_mut().zip(raws) {
            *word = raw;
        }
    }
    let wides = dedup_sorted(big);
    let sunk = snapshot.sunk.len();
    // The coroutines of inline async bodies that nothing could observe on the trace are
    // made here, after the sunk objects (a body's function may be one) and the big ints.
    let lazy = snapshot.frames.iter().filter(|frame| frame.eager_lazy()).count();
    let count = sunk + wides.len() + lazy;
    let mut objects_inline = [const { MaybeUninit::uninit() }; 8];
    let mut objects_heap = None;
    let objects_at = few(&mut objects_inline, &mut objects_heap, Value::NONE, count).as_mut_ptr();
    let mut roots = RootRange::new(objects_at.cast_const(), count);
    let mut made = if count == 0 {
        true
    } else {
        // SAFETY: caller contract.
        unsafe { publish_loop_frame(th, code, base, snapshot) };
        // SAFETY: `roots` covers the objects' array, which is neither moved nor resized while
        // linked; it is unlinked below before the array goes away.
        unsafe { (*th).link_roots(&raw mut roots) };
        // SAFETY: caller contract; `objects_at` has one slot per sunk record first.
        let mut made = sunk == 0 || unsafe { materialise(th, state, &snapshot.sunk, objects_at) };
        if made {
            // SAFETY: caller contract; nothing else borrows the interpreter state here.
            let vm = unsafe { VmThread::from_thread(th) };
            for (index, &raw) in wides.iter().enumerate() {
                let Ok(value) = objects::int::from_i64(&mut vm.rt, raw) else {
                    made = false;
                    break;
                };
                // SAFETY: `sunk + index` is inside `objects`; the slot is rooted.
                unsafe { objects_at.add(sunk + index).write(value) };
            }
        }
        if made && lazy != 0 {
            // SAFETY: caller contract; nothing else borrows the interpreter state here.
            let vm = unsafe { VmThread::from_thread(th) };
            let mut index = sunk + wides.len();
            for frame in snapshot.frames.iter().filter(|frame| frame.eager_lazy()) {
                // The body's function: the frame's constant, or the value of its header entry.
                let function = frame.function.constant().or_else(|| {
                    let header = i64::from(frame.base_slot) + FUNC_SLOT as i64;
                    let entry = snapshot.entries.iter().find(|entry| i64::from(entry.slot) == header)?;
                    Some(match entry.loc {
                        // SAFETY: a sunk index names a materialised, rooted object.
                        Loc::Sunk(at) if usize::from(at) < sunk => unsafe {
                            objects_at.add(usize::from(at)).read()
                        },
                        Loc::Sunk(_) => Value::NONE,
                        // SAFETY: caller contract: the exit's spill area is live.
                        loc => box_value(unsafe { state.raw(loc) }, entry.ty),
                    })
                });
                let object = function
                    .and_then(Gc::<Function>::exact)
                    .and_then(|function| vm::jit_api::alloc_traced_eager(vm, function).ok());
                let Some(object) = object else {
                    made = false;
                    break;
                };
                // SAFETY: `index` is inside `objects`; the slot is rooted.
                unsafe { objects_at.add(index).write(object.value()) };
                index += 1;
            }
        }
        made
    };
    // SAFETY: caller contract: every slot written lies below `base + top`, inside the value
    // stack, and the header words of inlined frames lie above the loop frame's live slots.
    unsafe {
        let value_of = |entry: &RestoreEntry| match entry.loc {
            _ if entry.ty == BoxType::Wide => {
                let raw = state.raw(entry.loc) as i64;
                Value::int(raw).unwrap_or_else(|| {
                    wides
                        .binary_search(&raw)
                        .map_or(Value::NONE, |index| objects_at.add(sunk + index).read())
                })
            }
            Loc::Sunk(index) if usize::from(index) < sunk => {
                objects_at.add(usize::from(index)).read()
            }
            Loc::Sunk(_) => Value::NONE,
            loc => box_value(state.raw(loc), entry.ty),
        };
        // The stores the trace delayed to its exits (jit-ir.md §5.10), before the slots.
        for store in &snapshot.stores {
            if !delayed_store(th, state, store, objects_at, sunk) {
                made = false;
            }
        }
        // A running exit (ADR 0117) writes its stack entries after it pushed the generators'
        // frames, whose image copies cover the call windows of the frames above them.
        let running = snapshot.running();
        if !running {
            for entry in &snapshot.entries {
                base.add(entry.slot as usize).write(value_of(entry));
            }
        }
        for generator in &snapshot.generators {
            if !restore_generator(th, generator, value_of) {
                made = false;
            }
        }
        let mut caller_base = base;
        let mut caller_code = code;
        let mut pushed = false;
        if running {
            // Nothing allocates from the pushes to the end: no collection sees a running
            // generator before its frame and the frames above it are complete. (After a
            // failed materialisation the frames are built all the same, and the exit raises in
            // the innermost one, as for function frames.)
            if let Some((innermost, innermost_code)) =
                push_generators(th, code, base, snapshot, value_of)
            {
                caller_base = innermost;
                caller_code = innermost_code;
                pushed = true;
            } else {
                made = false;
            }
        }
        if running {
            for entry in &snapshot.entries {
                base.add(entry.slot as usize).write(value_of(entry));
            }
        }
        let mut frame_count = 0;
        let mut resume = snapshot.pc;
        let mut lazy_index = sunk + wides.len();
        for frame in &snapshot.frames {
            if running && !pushed {
                // (No frame above a generator that is not running: the exit raises at the
                // consumer, published below.)
                break;
            }
            let callee = base.add(frame.base_slot as usize);
            if let Some(function) = frame.function.constant() {
                callee.offset(FUNC_SLOT).write(function);
            } else if !made && Gc::<Function>::exact(callee.offset(FUNC_SLOT).read()).is_none() {
                // The allocation of this frame's function failed. Raise at the call in
                // its caller, never publish a frame with None as its function.
                resume = frame.ret_pc.saturating_sub(1);
                break;
            }
            callee
                .offset(CALLER_BASE_SLOT)
                .write(CallerBase::new(caller_base).to_value());
            // An inlined `__init__` returns through a continuation frame (jit-ir.md §5.7).
            // The body of an inline JS async call is the `GEN` frame the call's in-driver
            // start pushes (`vm::generator::resume_for_js_call`).
            let eager = frame.eager();
            let made_here = if frame.eager_lazy() {
                let coroutine = objects_at.add(lazy_index).read();
                lazy_index += 1;
                if AnyGen::downcast(coroutine).is_none() {
                    // Its allocation failed: raise at the call in its caller, as for a
                    // frame without its function.
                    resume = frame.ret_pc.saturating_sub(1);
                    break;
                }
                Some(coroutine)
            } else {
                None
            };
            let (kind, info) = frame.header();
            callee
                .offset(RET_SLOT)
                .write(FrameRet::new(caller_code.at(frame.ret_pc), kind).to_value());
            callee.offset(INFO_SLOT).write(info.to_value());
            if let Some(coroutine) = made_here {
                // As `resume_for_js_call` leaves them: slot 0 and the call window's saved
                // word (the call's core word and X word end at the resume pc, after a
                // `WIDE` prefix when the frame's flags say so).
                callee.write(coroutine);
                let canon = caller_code.canon();
                let wide = frame.flags & vm::generator::INFO_ITER_WIDE != 0;
                let at = (frame.ret_pc as usize).saturating_sub(2 + usize::from(wide));
                let window = match (wide, canon.get(at), canon.get(at + 1)) {
                    (true, Some(first), Some(second)) => Some(Wide::new(*first, *second).b()),
                    (false, Some(word), _) => Some(word.b()),
                    _ => None,
                };
                if let Some(window) = window {
                    let slot = vm::generator::task_saved_slot(window, usize::from(frame.ret_dst));
                    caller_base.add(slot).write(coroutine);
                }
            }
            if eager && let Some(object) = AnyGen::downcast(callee.read()) {
                // Slot 0 is the body's coroutine (made by the trace and among the entries
                // written above, or made here): running, its handled-exception entry
                // linked above its caller's.
                vm::jit_api::adopt_traced_eager(VmThread::from_thread(th), object);
            }
            caller_base = callee;
            frame_count += 1;
            if let Some(code) = frame.function.code() {
                caller_code = code;
            }
        }
        // An asyncio task step's coroutine (ADR 0121), consumed by the `CALL_EX` of the
        // innermost function frame (inlined, or the loop frame): the step is undone, and the
        // interpreter runs the `CALL_EX` again, which resumes the coroutine at its suspend pc.
        // (Generator bodies above inlined function frames are only ever such coroutines.)
        let stepped = snapshot.generators.first().filter(|generator| {
            !running
                && usize::try_from(frame_count).ok() == Some(snapshot.frames.len())
                && (!snapshot.frames.is_empty()
                    || generator.flags & vm::generator::INFO_TASK_RESUMER != 0)
        });
        if let Some(generator) = stepped {
            abandon_task_step(th, caller_code, caller_base, generator);
        }
        let thread = &mut *th;
        if !running || pushed {
            thread.depth += frame_count;
        }
        note_top(thread, base.add(snapshot.top as usize));
        thread.pc = caller_code.at(resume);
        thread.base = caller_base;
        if let Some(generator) = stepped {
            thread.pc = caller_code.at(generator.resume);
        } else if let Some(generator) = snapshot.generators.first()
            && !pushed && (snapshot.frames.is_empty() || running)
        {
            // The exit leaves inside inlined generator bodies: the interpreter re-executes the
            // loop frame's `ITER_NEXT`, which resumes the outermost generator at its suspend
            // pc, and so on down the chain to the exit pc. (A running exit whose push failed
            // raises there.)
            thread.pc = code.at(generator.resume);
            thread.base = base;
        }
        if count != 0 {
            thread.unlink_roots(&raw mut roots);
        }
    }
    made
}

/// What [`x2_jit_step_frames`] returns when its step ended in the driver at another boundary
/// than the recorded one: the frames stay real, the trace leaves through its step exit and
/// the engine continues the driver at the published `(th.pc, th.base)`.
pub const STEP_ELSEWHERE: u64 = u64::MAX - 7;

/// Bit of [`x2_jit_step_frames`]'s `frames` word from which the `GEN` frames are marked: bit
/// `STEP_GEN_SHIFT + n` for the `n`th frame counted from the innermost.
pub const STEP_GEN_SHIFT: u32 = 8;
/// Bit of [`x2_jit_step_frames`]'s `frames` word: one of the frames is a `CONT` frame.
pub const STEP_CONT: u64 = 1 << 24;
/// Most frames [`x2_jit_step_frames`] makes real (the marks above have room for them).
pub const STEP_FRAMES_MAX: usize = 16;
const _: () = assert!(crate::record::MAX_INLINE_DEPTH <= STEP_FRAMES_MAX);

/// [`vm::jit_api::x2_jit_step`] of the instruction at `pc` in the innermost of the frames a
/// trace inlined above its loop frame: the trace wrote their headers and live slots as its
/// exit there would restore them (the `CALLG` of an inlined frame, jit-ir.md §5.5). The low
/// byte of `frames` is their number, the bits above say which are `GEN` frames (the bodies of
/// inline async calls: [`STEP_GEN_SHIFT`]) and whether one is a `CONT` frame ([`STEP_CONT`]);
/// `top` is the innermost frame's top.
///
/// For the step the frames are real: the recursion depth and the high-water mark cover them
/// and the coroutine of every inline async body has its handled-exception entry linked,
/// outermost first. When the step ends at `next` in the same frame they are the trace's
/// again (entries unlinked, the depth back) and [`vm::jit_api::STEP_EXIT`] returns; at any
/// other boundary in the driver, or when the step made a frame object for one of them
/// (`sys._getframe`, a traceback entry, `cr_frame`: it reads its frame on the stack), they
/// stay and [`STEP_ELSEWHERE`] returns; a driver exit word returns as it is.
///
/// # Safety
/// As [`vm::jit_api::x2_jit_step`]; the frames from `base` are complete and of the kinds
/// `frames` says, slot 0 of each `GEN` one is its running coroutine, and the recursion limit
/// and the value stack have room for them up to `top` (the trace's entry check).
pub unsafe extern "C" fn x2_jit_step_frames(
    th: *mut Thread,
    pc: *const Ins,
    base: *mut Value,
    next: *const Ins,
    frames: u64,
    top: *mut Value,
) -> u64 {
    use vm::frame::{INFO_FRAME_OBJECT, header};
    let count = ((frames & 0xff) as usize).min(STEP_FRAMES_MAX);
    let marks = frames >> STEP_GEN_SHIFT;
    // The frames that are no async body, and the coroutines of those that are, both from the
    // innermost out.
    let mut plain = [MaybeUninit::<*mut Value>::uninit(); STEP_FRAMES_MAX];
    let mut bodies = [MaybeUninit::<AnyGen>::uninit(); STEP_FRAMES_MAX];
    let (mut plains, mut running) = (0, 0);
    // SAFETY: caller contract; the arrays are read up to what the walk wrote.
    unsafe {
        let vm = VmThread::from_thread(th);
        let mut at = base;
        for n in 0..count {
            if marks >> n & 1 == 0 {
                plain[plains].write(at);
                plains += 1;
            } else {
                bodies[running].write(vm::generator::running(at));
                running += 1;
            }
            at = CallerBase::from_value(header(at, CALLER_BASE_SLOT)).base();
        }
        let plain = core::slice::from_raw_parts(plain.as_ptr().cast::<*mut Value>(), plains);
        let bodies = core::slice::from_raw_parts(bodies.as_ptr().cast::<AnyGen>(), running);
        for body in bodies.iter().rev() {
            vm.push_handled(body.exc());
        }
        (*th).depth += count as u32;
        note_top(&mut *th, top);
        let word = vm::jit_api::x2_jit_step(th, pc, base);
        if word != vm::jit_api::STEP_EXIT {
            return word;
        }
        let vm = VmThread::from_thread(th);
        let mut observed = (*th).pc != next
            || (*th).base != base
            || (frames & STEP_CONT != 0 && vm::traceback::has_cont_frame_objects(vm));
        for &at in plain {
            observed |= FrameInfo::from_value(header(at, INFO_SLOT)).flags() & INFO_FRAME_OBJECT != 0;
        }
        for body in bodies {
            observed |= !body.frame().is_none();
        }
        if observed {
            return STEP_ELSEWHERE;
        }
        for body in bodies {
            vm.pop_handled(body.exc());
        }
        (*th).depth -= count as u32;
        vm::jit_api::STEP_EXIT
    }
}

/// Undoes the entry of the asyncio task step whose coroutine `generator` the frame at `base`
/// (running `code`) consumes with its `CALL_EX` at `generator.resume` (ADR 0121): the task
/// leaves and the context exits back to the previous one, which the call's saved register
/// holds ([`vm::generator::task_saved_slot`]). Nothing for any other consumer.
///
/// # Safety
/// `th` is the running thread; `base` is a restored frame running `code`, its slots written.
unsafe fn abandon_task_step(
    th: *mut Thread,
    code: Gc<Code>,
    base: *mut Value,
    generator: &GenRecord,
) {
    if generator.flags & vm::generator::INFO_TASK_RESUMER == 0 {
        return;
    }
    let canon = code.canon();
    let at = generator.resume as usize;
    let window = match canon.get(at).and_then(|word| word.op()) {
        Some(Op::WIDE) => canon
            .get(at + 1)
            .map(|second| Wide::new(canon[at], *second).b()),
        Some(_) => Some(canon[at].b()),
        None => None,
    };
    // SAFETY: caller contract; nothing else borrows the interpreter state here.
    let vm = unsafe { VmThread::from_thread(th) };
    let (Some(window), Some(hooks)) = (window, vm.task_step_hooks()) else {
        return;
    };
    let slot = vm::generator::task_saved_slot(window, usize::from(generator.ret_dst));
    // SAFETY: caller contract: the slot is one of the frame's restored registers.
    let previous = unsafe { base.add(slot).read() };
    (hooks.abandon)(vm, previous);
}

/// Writes the inlined generator frame `generator` of an exit back into its object.
///
/// That is (jit-ir.md §5.8) the image slots (`value_of` gives each entry's value), the write
/// barrier, then a suspension at [`GenRecord::suspend`] without a sent value. False, with
/// `SystemError` pending, when the object is no generator or a slot is outside its image
/// (corrupt snapshots only).
///
/// # Safety
/// `th` is the running thread; `value_of` reads the exit's saved state.
unsafe fn restore_generator(
    th: *mut Thread,
    generator: &GenRecord,
    value_of: impl Fn(&RestoreEntry) -> Value,
) -> bool {
    // SAFETY: caller contract; nothing else borrows the interpreter state here.
    let vm = unsafe { VmThread::from_thread(th) };
    let object = value_of(&generator.object);
    let Some(core) = AnyGen::downcast(object) else {
        let _ = vm
            .rt
            .raise(Exc::SystemError, "x2: generator exit without a generator");
        return false;
    };
    if generator
        .slots
        .iter()
        .any(|entry| entry.slot as usize >= core.image_capacity())
    {
        let _ = vm.rt.raise(
            Exc::SystemError,
            "x2: generator exit slot outside the image",
        );
        return false;
    }
    // Raising the initialised top exposes image slots nobody may have written since the
    // allocation (or a deeper suspension's stale words): the record lists every slot below its
    // top that was dead at the body's start (the recorder seeds them), so it covers the gap.
    debug_assert!(
        (core.image_top()..(generator.image_top as usize).min(core.image_capacity())).all(|slot| {
            generator
                .slots
                .iter()
                .any(|entry| entry.slot as usize == slot)
        }),
        "a generator exit raises the image top from {} to {} over slots its record does not \
         write",
        core.image_top(),
        generator.image_top
    );
    // SAFETY: every recorded slot is inside the backing image (checked above);
    // nothing allocates until the barrier.
    unsafe {
        let image = core.slots();
        for entry in &generator.slots {
            image.add(entry.slot as usize).write(value_of(entry));
        }
    }
    vm.rt.barrier_object(core.header_ptr());
    core.suspend_at(generator.suspend, generator.image_top as usize);
    true
}

/// The address of image slot `slot` of the generator `generator` records, its object read
/// from `saved`; `None` for no generator or a slot outside its image (corrupt records only).
///
/// # Safety
/// `saved` is an exit's saved state with its spill area live.
unsafe fn image_slot(saved: &ExitState, generator: &GenRecord, slot: usize) -> Option<*mut Value> {
    // SAFETY: caller contract.
    let raw = unsafe { saved.raw(generator.object.loc) };
    let core = AnyGen::downcast(box_value(raw, generator.object.ty))?;
    // SAFETY: the capacity check keeps `slot` inside the backing image.
    (slot < core.image_capacity()).then(|| unsafe { core.slots().add(slot) })
}

/// Pushes the generators of a running exit (ADR 0117) above the loop frame at `base` (running
/// `code`), outermost first, each as the `GEN` frame its consumer's `SEND`/`ITER_NEXT` resume
/// pushes ([`vm::generator::push_traced`]: image copied, header, handled-exception entry,
/// `Running`, depth); returns the innermost one's frame and code. The first push checks the
/// room and the recursion depth of the whole chain and of the function frames above it, which
/// the trace's entry check already guarantees: when they do not fit, nothing is pushed and
/// `None` returns with `SystemError` pending.
///
/// # Safety
/// `th` is the running thread; `base` is the loop frame of the exiting trace, a live frame
/// running `code`; the generators' images are written ([`restore_generator`]).
unsafe fn push_generators(
    th: *mut Thread,
    code: Gc<Code>,
    base: *mut Value,
    snapshot: &ExitSnapshot,
    value_of: impl Fn(&RestoreEntry) -> Value,
) -> Option<(*mut Value, Gc<Code>)> {
    // SAFETY: caller contract; nothing else borrows the interpreter state here.
    let vm = unsafe { VmThread::from_thread(th) };
    let first_base = code.framesize() + FRAME_HEADER_SLOTS;
    let room = (snapshot.top as usize).saturating_sub(first_base);
    let mut pending = (snapshot.generators.len() + snapshot.frames.len()) as u32;
    let mut caller = base;
    let mut caller_code = code;
    for (index, generator) in snapshot.generators.iter().enumerate() {
        pending -= 1;
        let Some(object) = AnyGen::downcast(value_of(&generator.object)) else {
            let _ = vm
                .rt
                .raise(Exc::SystemError, "x2: generator exit without a generator");
            return None;
        };
        // The consuming instruction's core and X word follow any widening prefix.
        let prefix = caller_code
            .canon()
            .get(generator.resume as usize)
            .map_or(0, |word| word.prefix_words());
        let ret = caller_code.at(generator.resume + 2 + prefix as u32);
        let (room, frames) = if index == 0 {
            (room, pending)
        } else {
            (object.nslots(), 0)
        };
        // SAFETY: caller contract: `caller` is the innermost frame (the loop frame, then the
        // generator frame just pushed) with its header words; the object is suspended (its
        // image written) and has no frame object (an inlined body's never does); `ret` is the
        // word after the consuming instruction in the caller's execution copy.
        let frame = unsafe {
            vm::generator::push_traced(
                vm,
                object,
                caller,
                ret,
                generator.ret_dst,
                generator.flags,
                room,
                frames,
            )
        };
        if frame.is_null() {
            let _ = vm.rt.raise(
                Exc::SystemError,
                "x2: no room for the generator frames of a trace exit",
            );
            return None;
        }
        caller = frame;
        caller_code = object.func().code();
    }
    Some((caller, caller_code))
}

/// Writes one store a trace delayed to its exits (jit-ir.md §5.10) into its live object, then
/// runs the write barrier on it; false (with `SystemError` pending) for a target it cannot
/// address (corrupt snapshots only). `objects` holds the exit's `sunk` materialised objects,
/// which `Loc::Sunk` object and value locations name.
///
/// # Safety
/// `th` is the running thread; `state` is the exit handler's; `store.object` holds the
/// address (or the boxed value) of a live object whose layout has `store.target`.
unsafe fn delayed_store(
    th: *mut Thread,
    state: &ExitState,
    store: &crate::trace::StoreRecord,
    objects: *const Value,
    sunk: usize,
) -> bool {
    let sunk_value = |loc: Loc| match loc {
        Loc::Sunk(index) if usize::from(index) < sunk => {
            // SAFETY: `index` is below the count of materialised objects (caller contract).
            Some(unsafe { objects.add(usize::from(index)).read() })
        }
        _ => None,
    };
    let object = sunk_value(store.object).map_or_else(
        // SAFETY: caller contract: the exit's spill area is live.
        || unsafe { state.raw(store.object) },
        Value::to_bits,
    ) & Value::PAYLOAD_MASK;
    // SAFETY: caller contract.
    let raw =
        sunk_value(store.value).map_or_else(|| unsafe { state.raw(store.value) }, Value::to_bits);
    let bits = match (sunk_value(store.value), store.ty) {
        (None, Some(ty)) => box_value(raw, ty).to_bits(),
        _ => raw,
    };
    let at = with_exposed_provenance_mut::<u8>(object as usize);
    // SAFETY: caller contract: the object is live and its layout has the target.
    unsafe {
        match store.target {
            SunkTarget::DictKey(_) => {
                let _ = Rt::from_thread(th).raise(Exc::SystemError, "x2: deferred dictionary entry");
                return false;
            }
            SunkTarget::Field(field) => {
                let at = at.add(field.offset() as usize);
                match field.kind() {
                    FieldKind::Val | FieldKind::U64 | FieldKind::Ptr => {
                        at.cast::<u64>().write_unaligned(bits);
                    }
                    FieldKind::U32 => at.cast::<u32>().write_unaligned(raw as u32),
                    FieldKind::U16 => at.cast::<u16>().write_unaligned(raw as u16),
                    FieldKind::U8 => at.write(raw as u8),
                }
            }
            SunkTarget::Inline(index) => {
                let offset = crate::ir::field::inline_value_offset(index) as usize;
                at.add(offset).cast::<u64>().write_unaligned(bits);
            }
            SunkTarget::DictInline(slot) => {
                let offset = objects::dict::Dict::INLINE_VALUES_OFFSET + 8 * usize::from(slot);
                at.add(offset).cast::<u64>().write_unaligned(bits);
            }
            SunkTarget::DictWord(word) => {
                let entries = at
                    .add(crate::ir::Field::DictEntries.offset() as usize)
                    .cast::<*mut u64>()
                    .read_unaligned();
                entries.add(usize::from(word)).write_unaligned(bits);
            }
            // Generator image slot `k` (jit-ir.md §11.4): the image follows the core inline.
            // The slot lies below the image top (at most the generator's slot count), so the
            // collector traces the value.
            SunkTarget::Item(slot) => {
                let top = at
                    .add(crate::ir::Field::GenImageTop.offset() as usize)
                    .cast::<u32>()
                    .read_unaligned();
                let Some(slot) = usize::try_from(slot)
                    .ok()
                    .filter(|slot| *slot < top as usize)
                else {
                    let _ = Rt::from_thread(th)
                        .raise(Exc::SystemError, "x2: delayed store to a bad image slot");
                    return false;
                };
                let offset = crate::ir::Field::GenImage.offset() as usize + slot * 8;
                at.add(offset).cast::<u64>().write_unaligned(bits);
            }
        }
        if store.needs_barrier()
            && (store.ty.is_none() || Value::from_bits(bits).is_heap())
            && let Some(header) = NonNull::new(at.cast::<GcHeader>())
        {
            Rt::from_thread(th).barrier_object(header);
        }
    }
    true
}

/// Runs the write barrier on the objects the caller of [`x2_jit_unsink`] writes after it
/// returns: every generator whose image the snapshot writes back, and the object of every
/// delayed store that may add an edge and names no sunk object.
///
/// A fast exit block tests those barriers after its unsink call (which may collect) and
/// leaves through the exit handler when one is armed. The handler materialises the
/// snapshot's sunk objects again, so the ones the call just made would be dropped unused,
/// which a finalizer shows: an `async_generator_asend` awaitable dropped before its first
/// step warns that it was never awaited. With the barriers taken here those tests find
/// nothing armed (`Heap::barrier` may precede its store, and nothing allocates in between).
///
/// # Safety
/// `th` is the running thread; `saved` is the exit's saved state with its spill area live;
/// `snapshot` is that exit's, whose generator and store locations hold live objects.
unsafe fn barrier_written(th: *mut Thread, saved: &ExitState, snapshot: &ExitSnapshot) {
    // SAFETY: the running thread's runtime; nothing else borrows it here.
    let rt = unsafe { Rt::from_thread(th) };
    for generator in &snapshot.generators {
        // SAFETY: caller contract.
        let raw = unsafe { saved.raw(generator.object.loc) };
        if let Some(core) = AnyGen::downcast(box_value(raw, generator.object.ty)) {
            rt.barrier_object(core.header_ptr());
        }
    }
    let stores = snapshot
        .stores
        .iter()
        .filter(|store| store.needs_barrier() && !store.names_sunk());
    for store in stores {
        // SAFETY: caller contract.
        let object = unsafe { saved.raw(store.object) } & Value::PAYLOAD_MASK;
        if let Some(header) = NonNull::new(with_exposed_provenance_mut::<GcHeader>(object as usize))
        {
            rt.barrier_object(header);
        }
    }
}

/// Publishes the loop frame at `base` (running `code`) as the thread's innermost frame, at
/// the loop-frame pc of `snapshot` (its resume pc, the outermost inlined call, or the
/// consumer's `ITER_NEXT` of inlined generator bodies), before an exit or a side trace's head
/// allocates (docs/contracts/jit.md §10.4): the collector walks the frames from `th.base`,
/// and what a trace last published (or the interpreter, before the trace was entered) may
/// be a frame that has returned since. Inlined frames stay unpublished: their values are in
/// the exit's registers and spill slots, which the conservative scan covers.
///
/// # Safety
/// `th` is the running thread; `base` is the loop frame of the exiting trace, a live frame
/// running `code`; `snapshot` belongs to that trace.
unsafe fn publish_loop_frame(
    th: *mut Thread,
    code: Gc<Code>,
    base: *mut Value,
    snapshot: &ExitSnapshot,
) {
    let pc = match (snapshot.generators.first(), snapshot.frames.first()) {
        // Generator bodies over the loop frame (a running exit's frames are above them).
        (Some(generator), frame) if frame.is_none() || snapshot.running() => generator.resume,
        // Inside the call instruction (its X word), as `Asm::publish_pc`.
        (_, Some(frame)) => frame.ret_pc.saturating_sub(1),
        (_, None) => snapshot.pc,
    };
    // SAFETY: caller contract.
    unsafe {
        (*th).base = base;
        (*th).pc = code.at(pc);
    }
    #[cfg(debug_assertions)]
    {
        // SAFETY: caller contract: `base` is a live frame with its header words.
        let function = unsafe { base.offset(FUNC_SLOT).read() };
        debug_assert!(
            Gc::<Function>::exact(function).is_some_and(|function| function.code() == code),
            "an exit or a head allocates without a published frame running its code"
        );
    }
}

/// Makes the sunk fused output of record `index` (`SunkKind::FusedInt`) and every later one of
/// the same region with the same operands, by running the exit site once on them (the
/// interpreter's kernels node by node when it declines); writes each into `objects`.
///
/// # Safety
/// As for [`materialise`].
#[expect(clippy::too_many_arguments, reason = "one record's fields and the exit's state")]
unsafe fn materialise_fused(
    th: *mut Thread,
    rt: &mut Rt,
    state: &ExitState,
    records: &[SunkRecord],
    objects: *mut Value,
    index: usize,
    site: usize,
    output: u8,
    node: u8,
) -> bool {
    // The region's call succeeded on these operands (the record's stores, in order): exact
    // ints, rooted by the saved state and the conservative scan across the allocations.
    let args = &records[index].stores;
    let mut values = [Value::NONE; objects::int::fused::MAX_VALUES];
    for (slot, arg) in values.iter_mut().zip(args) {
        // SAFETY: caller contract; only value locations, never other sunk objects.
        *slot = box_value(unsafe { state.raw(arg.loc) }, arg.ty.unwrap_or(BoxType::Value));
    }
    // SAFETY: the exiting trace owns the exit site through its own (`Trace::fused`).
    let exit_site = unsafe { &*(site as *const crate::helpers::bigint::FusedSite) };
    let count = usize::from(exit_site.compiled.shape.values);
    let operands = &values[..count.min(values.len())];
    // SAFETY: caller contract; an exit site is no trace's own.
    if let Some(outputs) = unsafe { crate::helpers::bigint::run_exit(th, exit_site, operands) }
        && outputs.get(usize::from(output)).is_some_and(|&value| value != objects::int::fused::EMPTY)
    {
        // Every record of the same region and operands, before anything else allocates.
        for (at, record) in records.iter().enumerate().skip(index) {
            if let SunkKind::FusedInt { site: s, output: o, .. } = record.kind
                && s == site
                && record.stores == *args
                && let Some(&value) = outputs.get(usize::from(o))
                && value != objects::int::fused::EMPTY
            {
                // SAFETY: `at` is below the records' count (caller contract).
                unsafe { objects.add(at).write(value) };
            }
        }
        return true;
    }
    let bits = crate::fused_exit::node_value(rt, &exit_site.compiled.shape, operands, node);
    if bits == Value::ERR.to_bits() {
        return false;
    }
    if bits == Value::UNBOUND.to_bits() {
        let _ = rt.raise(Exc::SystemError, "x2: invalid virtual fused int on exit");
        return false;
    }
    // SAFETY: `index` is below the records' count (caller contract).
    unsafe { objects.add(index).write(Value::from_bits(bits)) };
    true
}

/// Materialises the sunk objects `records` into `objects` (jit-ir.md §5.6 steps 1-3):
/// allocates every object (iterators last, over their sequence), replays its stores (values
/// boxed like restored slots, raw fields raw, another sunk object as itself, so references
/// between them and cycles come out right), then runs the write barrier on each. False when
/// an allocation raised, or (corrupt snapshots only) a store does not fit its object, with
/// the exception pending.
///
/// # Safety
/// `th` is the running thread; `objects` holds one rooted slot per record; `state` is the
/// exit handler's.
unsafe fn materialise(
    th: *mut Thread,
    state: &ExitState,
    records: &[SunkRecord],
    objects: *mut Value,
) -> bool {
    // SAFETY: the running thread's runtime; nothing else borrows it during an exit.
    let rt = unsafe { Rt::from_thread(th) };
    // A store or a sequence at `Loc::Sunk(i)` is object `i` itself, once made.
    let sunk_raw = |loc: Loc| -> Option<u64> {
        match loc {
            Loc::Sunk(other) if usize::from(other) < records.len() => {
                // SAFETY: `other` is below the records' count; every slot is rooted and
                // holds `None` or its object.
                Some(unsafe { objects.add(usize::from(other)).read() }.to_bits())
            }
            _ => None,
        }
    };
    // Iterators last: their sequence may be another sunk object (never an iterator).
    for (index, record) in records.iter().enumerate() {
        let made = match record.kind {
            SunkKind::Iter { .. } => continue,
            SunkKind::RangeIter => objects::range::exhausted_iter(rt),
            SunkKind::Format { plan, args } => {
                // A successful length guard proved every input an exact scalar. No Python
                // runs, and the conservative scan keeps both the saved state and array live.
                let values = args.map(|arg| {
                    // SAFETY: caller contract; only value locations, never other sunk objects.
                    box_value(unsafe { state.raw(arg.loc) }, arg.ty)
                });
                let Some(result) = Gc::<Tuple>::exact(plan).and_then(|plan| {
                    objects::format::build_plan(rt, tuple::as_slice(&plan), &values)
                }) else {
                    let _ = rt.raise(Exc::SystemError, "x2: invalid virtual string on exit");
                    return false;
                };
                result
            }
            SunkKind::FusedInt { site, output, node } => {
                // Made already with another output of its region (no int is `None`).
                // SAFETY: `index` is below the records' count (caller contract).
                if unsafe { objects.add(index).read() } != Value::NONE {
                    continue;
                }
                // SAFETY: caller contract (as for `state`, `records` and `objects`).
                if !unsafe { materialise_fused(th, rt, state, records, objects, index, site, output, node) } {
                    return false;
                }
                continue;
            }
            SunkKind::Method(function) => {
                objects::descr::new_bound_method(rt, function, Value::NONE)
            }
            SunkKind::Match { payload, subject, last_index } => {
                // The subject and `lastIndex` are values (the sink pass keeps the recipe's
                // arguments real), rooted by the saved state and the conservative scan.
                // SAFETY: caller contract; only value locations, never other sunk objects.
                let subject = box_value(unsafe { state.raw(subject.loc) }, subject.ty);
                // SAFETY: as above.
                let last_index = box_value(unsafe { state.raw(last_index.loc) }, last_index.ty);
                vm::js_runtime::regexp_match_array_at(rt, payload, subject, last_index)
            }
            SunkKind::Function { code, spec, args } => {
                // The arguments are values (the sink pass keeps call arguments real), rooted
                // by the saved state and the conservative scan across the allocation.
                let [parent, w0, w1] = args.map(|arg| {
                    // SAFETY: caller contract; only value locations, never other sunk objects.
                    box_value(unsafe { state.raw(arg.loc) }, arg.ty)
                });
                // SAFETY: the running thread with the loop frame published (restore order);
                // `code` is the trace's code constant and `parent` the frame's function, as
                // `MAKE_FUNCTION` recorded them.
                let bits = unsafe {
                    crate::helpers::make_function_at_exit(th, code, spec, parent, w0, w1)
                };
                if bits == Value::ERR.to_bits() {
                    return false;
                }
                Ok(Value::from_bits(bits))
            }
            SunkKind::String(template) => match Gc::<objects::string::Str>::exact(template) {
                Some(text) => objects::string::fresh_copy(rt, text),
                None => Err(rt.raise(Exc::SystemError, "x2: invalid sunk string template")),
            },
            SunkKind::Dict => objects::dict::new(rt),
            SunkKind::Cell => vm::cell::new(rt, Value::UNBOUND).map(|cell| cell.value(rt)),
            SunkKind::CompactDict(template) => match Gc::<objects::dict::FrozenDict>::downcast(template) {
                Some(template) => objects::dict::blank_literal(rt, template),
                None => Err(rt.raise(Exc::SystemError, "invalid compact dict template")),
            },
            SunkKind::Tuple(count) => {
                tuple::new_uninitialized(rt, usize::from(count)).map(|tuple| tuple.value(rt))
            }
            SunkKind::List(count) => list::from_slice(rt, &vec![Value::NONE; usize::from(count)]),
            SunkKind::BigInt(class) => match Gc::<Type>::downcast(class) {
                // Zero inline: the replayed payload stores write the value.
                Some(ty) => objects::int::new_zero_inline(rt, ty),
                None => Err(rt.raise(Exc::SystemError, "x2: sunk integer of a non-type")),
            },
            SunkKind::JoinedString(spec) => objects::string::alloc_inline_join(rt, spec),

            SunkKind::TypedArray { class, spec } => match Gc::<Type>::downcast(class) {
                // SAFETY: this is the rooted native class and layout from the guarded NEWTYPED.
                Some(ty) => unsafe { vm::js_runtime::buffers::alloc_inline_typed_array(rt, ty, spec) },
                None => Err(rt.raise(Exc::SystemError, "x2: sunk typed array of a non-type")),
            },
            SunkKind::Object { class, .. } => match Gc::<Type>::downcast(class) {
                Some(ty) => instance::new(rt, ty),
                None => Err(rt.raise(Exc::SystemError, "x2: sunk object of a non-type")),
            },
        };
        match made {
            // SAFETY: `index` is below the records' count (caller contract).
            Ok(object) => unsafe { objects.add(index).write(object) },
            Err(_) => return false,
        }
    }
    for (index, record) in records.iter().enumerate() {
        let SunkKind::Iter { tuple, sequence } = record.kind else {
            continue;
        };
        let sequence = match sequence.loc {
            Loc::Sunk(other)
                if records
                    .get(usize::from(other))
                    .is_some_and(|other| matches!(other.kind, SunkKind::Iter { .. })) =>
            {
                let _ = rt.raise(Exc::SystemError, "x2: sunk iterator over an iterator");
                return false;
            }
            loc => match sunk_raw(loc) {
                Some(raw) => Value::from_bits(raw),
                // SAFETY: caller contract.
                None => box_value(unsafe { state.raw(loc) }, sequence.ty),
            },
        };
        let ty = rt.ty(if tuple {
            BuiltinType::TupleIterator
        } else {
            BuiltinType::ListIterator
        });
        match seqiter::new(rt, ty, sequence) {
            // SAFETY: `index` is below the records' count (caller contract).
            Ok(object) => unsafe { objects.add(index).write(object) },
            Err(_) => return false,
        }
    }
    // Dict insertion can grow its table and collect. Finish every allocating write
    // with its normal barriers before replaying any raw tuple/list/instance stores.
    let is_dict = |record: &SunkRecord| matches!(record.kind, SunkKind::Dict | SunkKind::CompactDict(_));
    for (index, record) in records.iter().enumerate().filter(|(_, r)| is_dict(r)) {
        // SAFETY: the shell is rooted in this slot and every other shell exists now.
        let object = unsafe { objects.add(index).read() };
        let Some(mapping) = Gc::<objects::dict::Dict>::exact(object) else {
            let _ = rt.raise(Exc::SystemError, "x2: invalid sunk dictionary");
            return false;
        };
        for write in &record.stores {
            let value = if let Some(raw) = sunk_raw(write.loc) {
                Value::from_bits(raw)
            } else {
                let Some(ty) = write.ty else {
                    let _ = rt.raise(Exc::SystemError, "x2: raw dictionary value");
                    return false;
                };
                // SAFETY: this recipe's value is in the saved state.
                box_value(unsafe { state.raw(write.loc) }, ty)
            };
            let key = match (record.kind, write.target) {
                (SunkKind::Dict, SunkTarget::DictKey(bits)) => Value::from_bits(bits),
                (SunkKind::CompactDict(template), SunkTarget::DictInline(slot)) => {
                    // Shell creation and earlier replay can allocate. Recheck the current
                    // owner before every direct store, and publish its edge before any
                    // subsequent allocation. A materialized shell is restored by key.
                    if mapping.shape.get() != 0 && objects::dict::inline_key_owner(mapping) == Some(template)
                        && usize::from(slot) < objects::dict::len(mapping) && !rt.is_lazy_import(value)
                    {
                        // SAFETY: the guarded template is still the shell's live layout.
                        unsafe { objects::dict::set_value_at(rt, mapping, u32::from(slot), value) };
                        continue;
                    }
                    let Some(keys) = objects::dict::frozen_storage(template)
                        .filter(|&keys| usize::from(slot) < objects::dict::len(keys)) else {
                        let _ = rt.raise(Exc::SystemError, "x2: invalid compact dictionary slot");
                        return false;
                    };
                    // SAFETY: a prepared literal's immutable table is dense, and slot is in range.
                    unsafe { objects::dict::key_at(keys, u32::from(slot)) }
                }
                _ => {
                    let _ = rt.raise(Exc::SystemError, "x2: invalid sunk dictionary entry");
                    return false;
                }
            };
            if objects::dict::setitem(rt, mapping, key, value).is_err() {
                return false;
            }
        }
    }
    // (A fused output's "stores" are its operands, read when it was made.)
    let replays = |record: &SunkRecord| !is_dict(record) && !matches!(record.kind, SunkKind::FusedInt { .. });
    for (index, record) in records.iter().enumerate().filter(|(_, r)| replays(r)) {
        // SAFETY: written above.
        let object = unsafe { objects.add(index).read() };
        // The record lists the stores in replay order (`asm::snap::sunk_record`): inline
        // values by index (`instance::set_inline_value` appends them in order), then the
        // field stores (the `hdr.aux` counts the appends raise).
        for write in &record.stores {
            // Another sunk object is stored as itself.
            let (raw, ty) = match sunk_raw(write.loc) {
                Some(raw) => (raw, None),
                // SAFETY: caller contract.
                None => (unsafe { state.raw(write.loc) }, write.ty),
            };
            // SAFETY: the object was just made by its kind's constructor.
            if !unsafe { replay(rt, record.kind, object, write.target, raw, ty) } {
                let _ = rt.raise(Exc::SystemError, "x2: sunk store outside its object");
                return false;
            }
        }
    }
    for index in 0..records.len() {
        // SAFETY: written above; a heap object's address is not null. (A fused output may be
        // an immediate int.)
        let object = unsafe { objects.add(index).read() };
        if object.is_heap()
            && let Some(header) = NonNull::new(object.as_ptr::<GcHeader>())
        {
            rt.barrier_object(header);
        }
    }
    true
}

/// Replays one sunk store of `raw` (boxed by `ty`, raw when `None`) into `object` of `kind`;
/// false when the target is outside the object.
///
/// # Safety
/// `object` was made by `kind`'s constructor and is still private to the exit.
unsafe fn replay(
    rt: &Rt,
    kind: SunkKind,
    object: Value,
    target: SunkTarget,
    raw: u64,
    ty: Option<BoxType>,
) -> bool {
    let value = ty.map_or_else(|| Value::from_bits(raw), |ty| box_value(raw, ty));
    match (target, kind) {
        (SunkTarget::Item(item), SunkKind::Tuple(count)) => {
            let Some(tuple) = Gc::<Tuple>::exact(object) else {
                return false;
            };
            match usize::try_from(item) {
                Ok(item) if item < usize::from(count) => {
                    // SAFETY: the tuple is construction-private and `item` is in range.
                    unsafe { tuple::set_initial_item(rt, tuple, item, value) };
                    true
                }
                _ => false,
            }
        }
        (SunkTarget::Item(item), SunkKind::List(count)) => {
            let Some(items) = Gc::<List>::exact(object) else {
                return false;
            };
            match usize::try_from(item) {
                Ok(item) if item < usize::from(count) => {
                    // SAFETY: the list has `count` items and is private to the exit.
                    unsafe { list::set_item_unchecked(rt, items, item, value) };
                    true
                }
                _ => false,
            }
        }
        (SunkTarget::Inline(slot), SunkKind::Object { class, .. }) => {
            let Some(ty) = Gc::<Type>::downcast(class) else {
                return false;
            };
            // Past the inline values, trailing word `slot` is a field (an `enumerate`'s source
            // and count, a `__slots__` member).
            match u32::from(slot).checked_sub(u32::from(instance::capacity(rt, ty))) {
                Some(field) if field < instance::trailing_fields(ty.layout()) as u32 => {
                    instance::set_field(rt, object, field, value);
                    true
                }
                Some(_) => false,
                None => instance::set_inline_value(rt, object, u32::from(slot), value),
            }
        }
        (SunkTarget::Field(field), _) => {
            let at = object.as_ptr::<u8>().wrapping_add(field.offset() as usize);
            // SAFETY: the field lies inside the object (its kind's layout, jit-ir.md §4).
            unsafe {
                match field.kind() {
                    FieldKind::Val | FieldKind::U64 | FieldKind::Ptr => {
                        at.cast::<u64>().write_unaligned(value.to_bits());
                    }
                    FieldKind::U32 => at.cast::<u32>().write_unaligned(raw as u32),
                    FieldKind::U16 => at.cast::<u16>().write_unaligned(raw as u16),
                    FieldKind::U8 => at.write(raw as u8),
                }
            }
            true
        }
        _ => false,
    }
}

/// The slow exit's result in `x0`/`x1` or `rax`/`rdx`.
#[repr(C)]
pub struct ExitResult {
    /// The driver word, used only when there is no native continuation.
    word: u64,
    /// The guarded entry to jump to with the existing native frame, or null to leave it.
    resume: *const u8,
}

/// The exit handler's Rust half (docs/contracts/jit-ir.md §7.4): restores exit `exitno` of
/// trace `trace` from `state` and returns the continuation or driver word.
///
/// An exit of a trace the thread's engine does not know (only corrupt state gets there)
/// raises `SystemError` at the anchor the trace was entered from.
///
/// # Safety
/// Called by the exit handler only: `th` is the running thread (the trace's TH), `state` the
/// handler's saved registers, `trace`/`exitno` decoded from the exit stub.
pub unsafe extern "C" fn x2_jit_exit(
    th: *mut Thread,
    state: *const ExitState,
    trace: u32,
    exitno: u32,
) -> ExitResult {
    let mut resume = core::ptr::null();
    // SAFETY: caller contract; the engine lives as long as the thread.
    let engine = unsafe { vm::jit_api::engine(th) }
        .and_then(|engine| engine.as_any().downcast_ref::<crate::Engine>());
    // SAFETY: caller contract.
    let state = unsafe { &*state };
    let word = if let Some(engine) = engine {
        // SAFETY: caller contract.
        unsafe { engine.exit(th, state, trace, exitno, &mut resume) }
    } else {
        // SAFETY: caller contract; nothing else borrows the thread's state here.
        let vm = unsafe { VmThread::from_thread(th) };
        let _ = vm
            .rt
            .raise(Exc::SystemError, "x2: JIT exit without a JIT engine");
        vm::jit_api::EXIT_RAISE
    };
    ExitResult { word, resume }
}

/// The flag a side trace's head sets in the exit number it passes `x2_jit_unsink_handler`
/// when its value-stack room or frame check failed.
///
/// The check is `asm::Input::room_check`; the handler
/// takes that parent exit at once ([`x2_jit_unsink`]).
pub const HEAD_ROOM: u32 = 1 << 31;

/// The Rust half of `x2_jit_unsink_handler` (docs/contracts/jit.md §10.4).
///
/// A side trace's head materialises the sunk objects of its parent exit `exitno` of trace `trace` from the
/// parent's registers in `state` (jit-ir.md §5.6 steps 1-3) and boxes its wide ints (an
/// immediate, or a big int beyond the immediate range, jit-ir.md §2.1), and stores each into
/// its slot relative to the BASE in `state`; the head stores the other values after this
/// returns ([`ExitSnapshot::unsinks`] says when the head calls it).
///
/// Returns 0 when done. When an allocation fails it takes the parent exit instead
/// ([`x2_jit_exit`], which materialises again and raises `MemoryError` if that fails too)
/// and returns that exit's word, with which the handler leaves the trace.
///
/// # Safety
/// Called by `x2_jit_unsink_handler` only: `th` is the running thread (the trace's TH),
/// `state` holds the parent's registers saved at the head, with its spill area live.
pub unsafe extern "C" fn x2_jit_unsink(
    th: *mut Thread,
    state: *const ExitState,
    trace: u32,
    exitno: u32,
) -> u64 {
    if exitno & HEAD_ROOM != 0 {
        // The head's room check failed: the parent exit, before anything was written.
        // SAFETY: caller contract.
        return unsafe { x2_jit_exit(th, state, trace, exitno & !HEAD_ROOM) }.word;
    }
    // SAFETY: caller contract; the engine lives as long as the thread.
    let engine = unsafe { vm::jit_api::engine(th) }
        .and_then(|engine| engine.as_any().downcast_ref::<crate::Engine>());
    let parent = engine
        .and_then(|engine| engine.trace(trace))
        .filter(|parent| (exitno as usize) < parent.snapshots.len());
    let Some(parent) = parent else {
        // SAFETY: caller contract.
        return unsafe { x2_jit_exit(th, state, trace, exitno) }.word;
    };
    // SAFETY: caller contract.
    let saved = unsafe { &*state };
    let snapshot = &parent.snapshots[exitno as usize];
    let made = match unsafe { unsink_values(th, &parent, exitno, saved, snapshot) } {
        Some(made) => made,
        // SAFETY: caller contract.
        None => unsafe { unsink_slots(th, &parent, exitno, saved, snapshot) },
    };
    if made {
        if let Some(engine) = engine {
            // SAFETY: caller contract; the running attachment's counters are read locally.
            let vm = unsafe { VmThread::from_thread_ref(th) };
            engine.note_unsink(vm, &parent, exitno);
        }
        return 0;
    }
    drop(parent);
    // SAFETY: caller contract; nothing else borrows the interpreter state here.
    unsafe { VmThread::from_thread(th) }.rt.clear_exception();
    // SAFETY: caller contract.
    unsafe { x2_jit_exit(th, state, trace, exitno) }.word
}

/// The most sunk objects [`unsink_values`] makes.
const FEW_SUNK: usize = 4;

/// The most slots [`unsink_values`] writes: entries naming a sunk object or holding a wide int.
const FEW_WRITES: usize = 8;

/// [`x2_jit_unsink`] of the common head, whose parent exit `exitno` of `parent` (its
/// `snapshot`) has no generators or delayed stores, at most [`FEW_SUNK`] sunk objects, at
/// most [`FEW_BIG`] big ints and at most [`FEW_WRITES`] entries naming either or a wide
/// int, found in one pass over its entries. `None`, having done nothing, for any other exit.
/// (Its barriers are the materialised objects' own.)
///
/// # Safety
/// As [`x2_jit_unsink`]; `saved` is its state.
unsafe fn unsink_values(
    th: *mut Thread,
    parent: &crate::trace::Trace,
    exitno: u32,
    saved: &ExitState,
    snapshot: &ExitSnapshot,
) -> Option<bool> {
    let sunk = snapshot.sunk.len();
    if !snapshot.generators.is_empty() || !snapshot.stores.is_empty() || sunk > FEW_SUNK {
        return None;
    }
    // SAFETY: caller contract: the parent's spill area is live.
    let wide = |entry: &RestoreEntry| unsafe { saved.raw(entry.loc) } as i64;
    let mut big = [0_i64; FEW_BIG];
    let mut count = 0;
    // Each slot to write: an index into the made objects (the sunk ones, then the big ints in
    // entry order), or `NONE_OBJECT` and the immediate int to store.
    const NONE_OBJECT: usize = usize::MAX;
    let mut writes = [(0_u32, NONE_OBJECT, Value::NONE); FEW_WRITES];
    let mut nwrites = 0;
    for entry in &snapshot.entries {
        let write = match entry.loc {
            Loc::Sunk(index) if usize::from(index) < sunk => (entry.slot, usize::from(index), Value::NONE),
            _ if entry.ty == BoxType::Wide => {
                let raw = wide(entry);
                if let Some(value) = Value::int(raw) {
                    (entry.slot, NONE_OBJECT, value)
                } else {
                    *big.get_mut(count)? = raw;
                    count += 1;
                    (entry.slot, sunk + count - 1, Value::NONE)
                }
            }
            _ => continue,
        };
        *writes.get_mut(nwrites)? = write;
        nwrites += 1;
    }
    let writes = &writes[..nwrites];
    let base = saved.base();
    let mut made = true;
    if sunk + count != 0 {
        let mut objects = [Value::NONE; FEW_SUNK + FEW_BIG];
        let objects_at = objects.as_mut_ptr();
        let mut roots = RootRange::new(objects_at.cast_const(), sunk + count);
        // A return link's tail snapshot lies in the caller's code (§14.1).
        let code = if parent.tail.get() == Some(exitno) {
            parent.tail_code.get().unwrap_or(parent.code)
        } else {
            parent.code
        };
        // SAFETY: `roots` covers `objects`, unlinked below before it goes away; the head runs
        // in the parent's loop frame at `base` (caller contract), and the engine checked the
        // stack room for the parent's snapshots at entry, so the slots lie inside the value
        // stack.
        unsafe {
            (*th).link_roots(&raw mut roots);
            publish_loop_frame(th, code, base, snapshot);
            made = sunk == 0 || materialise(th, saved, &snapshot.sunk, objects_at);
            if made {
                let vm = VmThread::from_thread(th);
                for (index, &raw) in big[..count].iter().enumerate() {
                    let Ok(value) = objects::int::from_i64(&mut vm.rt, raw) else {
                        made = false;
                        break;
                    };
                    objects_at.add(sunk + index).write(value);
                }
            }
            if made {
                for &(slot, object, _) in writes {
                    if object != NONE_OBJECT {
                        base.add(slot as usize).write(objects_at.add(object).read());
                    }
                }
            }
            (*th).unlink_roots(&raw mut roots);
        }
    }
    if made {
        // The wide ints in the immediate range (the head stores no wide entry).
        for &(slot, object, value) in writes {
            if object == NONE_OBJECT {
                // SAFETY: as above.
                unsafe { base.add(slot as usize).write(value) };
            }
        }
    }
    Some(made)
}

/// The general [`x2_jit_unsink`] of exit `exitno` of `parent` (its `snapshot`): materialises
/// the sunk objects, boxes the wide ints and makes the delayed stores that name a sunk object,
/// with their barriers. False when an allocation raised.
///
/// # Safety
/// As [`x2_jit_unsink`]; `saved` is its state.
unsafe fn unsink_slots(
    th: *mut Thread,
    parent: &crate::trace::Trace,
    exitno: u32,
    saved: &ExitState,
    snapshot: &ExitSnapshot,
) -> bool {
    let sunk = snapshot.sunk.len();
    // SAFETY: caller contract: the parent's spill area is live.
    let raw_of = |entry: &RestoreEntry| unsafe { saved.raw(entry.loc) } as i64;
    // The wide ints: the exit's slots first, then its generators' image slots (a seeded side
    // trace's head, §11 step C, writes neither).
    let wides = || {
        snapshot
            .entries
            .iter()
            .map(|entry| (None, entry))
            .chain(snapshot.generators.iter().flat_map(|generator| {
                generator
                    .slots
                    .iter()
                    .map(move |entry| (Some(generator), entry))
            }))
            .filter(|(_, entry)| entry.ty == BoxType::Wide)
    };
    // The ones beyond the immediate range get a big int each, after the sunk objects.
    let big = wides()
        .filter(|(_, entry)| Value::int(raw_of(entry)).is_none())
        .count();
    let base = saved.base();
    let mut made = if sunk + big == 0 {
        true
    } else {
        // Most exits sink a few objects: those are rooted in a local array, not a heap
        // vector.
        let mut few = [Value::NONE; 8];
        let mut many = Vec::new();
        let objects: &mut [Value] = if sunk + big <= few.len() {
            &mut few[..sunk + big]
        } else {
            many.resize(sunk + big, Value::NONE);
            &mut many
        };
        let objects_at = objects.as_mut_ptr();
        let mut roots = RootRange::new(objects_at.cast_const(), sunk + big);
        // SAFETY: `roots` covers `objects`, which is neither moved nor resized while linked;
        // it is unlinked below before it goes away.
        unsafe { (*th).link_roots(&raw mut roots) };
        // A return link's tail snapshot lies in the caller's code (§14.1).
        let code = if parent.tail.get() == Some(exitno) {
            parent.tail_code.get().unwrap_or(parent.code)
        } else {
            parent.code
        };
        // SAFETY: caller contract: the head runs in the parent's loop frame at the BASE in
        // `state`.
        unsafe { publish_loop_frame(th, code, base, snapshot) };
        // SAFETY: caller contract; `objects_at` has one rooted slot per sunk record first.
        let mut made = unsafe { materialise(th, saved, &snapshot.sunk, objects_at) };
        if made {
            // SAFETY: caller contract; nothing else borrows the interpreter state here.
            let vm = unsafe { VmThread::from_thread(th) };
            let mut next = sunk;
            for (_, entry) in wides() {
                let raw = raw_of(entry);
                if Value::int(raw).is_some() {
                    continue;
                }
                let Ok(value) = objects::int::from_i64(&mut vm.rt, raw) else {
                    made = false;
                    break;
                };
                // SAFETY: `next < sunk + big`, inside `objects`; the slot is rooted.
                unsafe { objects_at.add(next).write(value) };
                next += 1;
            }
        }
        if made {
            let mut next = sunk;
            for entry in &snapshot.entries {
                let value = match entry.loc {
                    Loc::Sunk(index) if usize::from(index) < sunk => {
                        // SAFETY: `index` is in range.
                        unsafe { objects_at.add(usize::from(index)).read() }
                    }
                    _ if entry.ty == BoxType::Wide && Value::int(raw_of(entry)).is_none() => {
                        next += 1;
                        // SAFETY: the big ints are in entry order, below `sunk + big`.
                        unsafe { objects_at.add(next - 1).read() }
                    }
                    _ => continue,
                };
                // SAFETY: the engine checked the stack room for the parent's snapshots at
                // entry, so the slot lies inside the value stack.
                unsafe { base.add(entry.slot as usize).write(value) };
            }
            // The big ints of generator image slots, in the same order (above the image top
            // they may be: the head raises it next, and nothing allocates before).
            for (generator, entry) in wides().filter_map(|(generator, entry)| {
                generator
                    .filter(|_| Value::int(raw_of(entry)).is_none())
                    .map(|generator| (generator, entry))
            }) {
                next += 1;
                // SAFETY: as above.
                let value = unsafe { objects_at.add(next - 1).read() };
                // SAFETY: caller contract: the parent's state is live.
                let Some(at) = (unsafe { image_slot(saved, generator, entry.slot as usize) })
                else {
                    made = false;
                    break;
                };
                // SAFETY: a slot of the generator's image.
                unsafe { at.write(value) };
            }
            // The delayed stores that name a materialised object (the head makes the others
            // after this returns), with their barriers.
            for store in snapshot.stores.iter().filter(|store| store.names_sunk()) {
                // SAFETY: caller contract; `objects_at` holds the materialised objects first.
                if !unsafe { delayed_store(th, saved, store, objects_at, sunk) } {
                    made = false;
                    break;
                }
            }
        }
        // SAFETY: linked above.
        unsafe { (*th).unlink_roots(&raw mut roots) };
        made
    };
    if made {
        // The wide ints in the immediate range (the head stores no wide entry).
        for (generator, entry) in wides() {
            let Some(value) = Value::int(raw_of(entry)) else {
                continue;
            };
            let at = match generator {
                // SAFETY: as above.
                None => Some(unsafe { base.add(entry.slot as usize) }),
                // SAFETY: caller contract: the parent's state is live.
                Some(generator) => unsafe { image_slot(saved, generator, entry.slot as usize) },
            };
            let Some(at) = at else {
                made = false;
                break;
            };
            // SAFETY: a slot of the frame or of the generator's image.
            unsafe { at.write(value) };
        }
    }
    if made {
        // SAFETY: caller contract.
        unsafe { barrier_written(th, saved, snapshot) };
    }
    made
}

#[cfg(test)]
mod tests {
    use abi::{Kind, Value};

    use super::{ExitState, box_value};
    use crate::trace::{BoxType, Loc};

    #[test]
    fn values_box_by_type() {
        assert_eq!(
            box_value(42 << 17, BoxType::Int),
            Value::int(42).expect("int")
        );
        assert_eq!(
            box_value((-5_i64 << 17) as u64, BoxType::Int),
            Value::int(-5).expect("int")
        );
        assert_eq!(
            box_value(1.5_f64.to_bits(), BoxType::Float),
            Value::from_f64(1.5)
        );
        let nan = box_value(0x7ff0_0000_0000_0001, BoxType::Float);
        assert_eq!(nan.to_bits(), Value::CANON_NAN, "NaNs are canonicalised");
        assert_eq!(box_value(1, BoxType::Bool), Value::TRUE);
        assert_eq!(box_value(0, BoxType::Bool), Value::FALSE);
        assert_eq!(
            box_value(Value::NONE.to_bits(), BoxType::Value),
            Value::NONE
        );
        let boxed = box_value(0x1000, BoxType::Ptr(Kind::List));
        assert!(boxed.is_list() && boxed.addr() == 0x1000);
        // A wide int is unshifted; beyond the immediate range only `restore` can box it.
        assert_eq!(
            box_value((-7_i64) as u64, BoxType::Wide),
            Value::int(-7).expect("int")
        );
        assert_eq!(box_value(1 << 60, BoxType::Wide), Value::NONE);
    }

    #[test]
    fn locations_read_registers_spills_and_constants() {
        let spill = [0_u64, 11, 22, 33];
        let mut state = ExitState::zeroed();
        state.gpr[5] = 55;
        state.fpr[3] = 1.0_f64.to_bits();
        state.gpr[super::SP_INDEX] = spill.as_ptr().addr() as u64;
        // SAFETY: the spill base points at `spill`, which has slot 2.
        unsafe {
            assert_eq!(state.raw(Loc::Gpr(5)), 55);
            assert_eq!(state.raw(Loc::Fpr(3)), 1.0_f64.to_bits());
            assert_eq!(state.raw(Loc::Spill(2)), 22);
            assert_eq!(state.raw(Loc::Const(7)), 7);
        }
    }
}
