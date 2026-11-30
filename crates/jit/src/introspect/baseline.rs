//! Baseline records and the tiers of the next call or of the running caller.

use abi::{Value, rooted};
use objects::{Gc, MethodDef, PyResult, Rt};
use vm::VmThread;
use vm::binding::{Fault, IntoReturn, Language, Object, native};
use vm::code::{self, Code};
use vm::jit_api::{AnchorKind, patch_anchor, unpatch_anchor};

use crate::baseline::{Inspection, Tier};
use crate::engine::{AnchorEntry, BASELINE_ANCHOR, Engine};
use crate::trace::Trace;

use super::{busy, code_arg, engine};

/// The Python baseline and tier natives.
pub(super) const PY: &[MethodDef] = &[
    baseline::PY,
    tier::PY,
    tier_here::PY,
    compile_baseline::PY,
    drop_baseline::PY,
];

/// The JavaScript baseline and tier natives.
pub(super) const JS: &[MethodDef] = &[
    baseline::JS,
    tier::JS,
    tier_here::JS,
    compile_baseline::JS,
    drop_baseline::JS,
];

impl<L: Language> IntoReturn<L> for Inspection {
    fn into_return(self, rt: &mut Rt) -> PyResult<Value> {
        rooted(rt, 1, |rt, roots| {
            let report = Object::<L>::new(rt)?;
            roots.set(0, report.value());
            report.set(rt, "address", self.address)?;
            report.set(rt, "bytes", self.bytes)?;
            report.set(rt, "map", self.map)?;
            report.set(rt, "hot", self.hot)?;
            report.set(rt, "pool", self.pool)?;
            report.set(rt, "generic", self.generic)?;
            report.set(rt, "misses", self.misses)?;
            report.set(rt, "recompiles", self.recompiles)?;
            report.set(rt, "reentry", self.reentry)?;
            Ok(report.value())
        })
    }
}

/// Returns the installed baseline record and its machine code, if any.
#[native]
fn baseline(rt: &mut Rt, function: Value) -> Result<Option<Inspection>, Fault> {
    let engine = engine(rt)?;
    let code = code_arg(rt, function)?;
    let Some(tier) = engine.baseline() else {
        return Ok(None);
    };
    tier.inspect_code(code).map_err(|_| busy())
}

/// Returns the tier available for the next call to the code.
#[native]
fn tier(rt: &mut Rt, function: Value) -> Result<&'static str, Fault> {
    let engine = engine(rt)?;
    let code = code_arg(rt, function)?;
    let entry = engine
        .state
        .try_borrow()
        .map_err(|_| busy())?
        .anchors
        .get(&code.at(0).addr())
        .map_or(0, |entry| entry.trace);
    Ok(match entry {
        0 => "interp",
        BASELINE_ANCHOR => "baseline",
        _ => "trace",
    })
}

enum ActiveTier {
    Interp,
    Baseline,
    Trace(u32),
}

impl<L: Language> IntoReturn<L> for ActiveTier {
    fn into_return(self, rt: &mut Rt) -> PyResult<Value> {
        match self {
            Self::Interp => IntoReturn::<L>::into_return("interp", rt),
            Self::Baseline => IntoReturn::<L>::into_return("baseline", rt),
            Self::Trace(id) => IntoReturn::<L>::into_return(format!("trace {id}"), rt),
        }
    }
}

/// Returns the caller's running tier, including the id of a running trace.
///
/// If the host's native unwinder cannot reach the generated frame, uses the tier
/// supported by the guest frame instead of guessing a trace id.
#[native]
fn tier_here(rt: &mut Rt) -> Result<ActiveTier, Fault> {
    let engine = engine(rt)?;
    // SAFETY: native bodies receive the Rt prefix of their executing VM thread.
    let vm = unsafe { VmThread::from_rt_ref(rt) };
    let Some(caller) = vm.python_frames().next() else {
        return Ok(ActiveTier::Interp);
    };
    let code = caller.function.code();
    if let Some(id) = running_trace(engine, vm, code)? {
        return Ok(ActiveTier::Trace(id));
    }
    if let Some(tier) = engine.baseline()
        && tier.has_running_activation()
        && tier.try_is_compiled(code).map_err(|_| busy())?
    {
        return Ok(ActiveTier::Baseline);
    }
    Ok(ActiveTier::Interp)
}

fn running_trace(engine: &Engine, vm: &VmThread, code: Gc<Code>) -> Result<Option<u32>, Fault> {
    let state = engine.state.try_borrow().map_err(|_| busy())?;
    let retired = engine.retired.try_borrow().map_err(|_| busy())?;
    let current = engine.generation.try_borrow().map_err(|_| busy())?;
    // As in has_running_trace, ignore other attachments' parked entries. Bound the walk
    // by the actual driver floor rather than its recorded count in JitLocal: the number
    // of parked entries can change while this attachment releases the GIL.
    let running = current.running.get()
        + retired.iter().map(|old| old.generation.running.get()).sum::<u32>();
    if running <= engine.parked.get() {
        return Ok(None);
    }
    let floor = vm.driver_native_sp().addr();
    if floor == 0 {
        return Ok(None);
    }
    let trace = search_native_stack(floor, |pc| {
        state
            .traces
            .iter()
            .chain(retired.iter().flat_map(|old| &old.traces))
            .find(|trace| contains_native_pc(trace, pc))
    });
    Ok(trace
        .filter(|trace| {
            trace.code == code
                || trace.snapshots.iter().any(|snap| {
                    snap.frames.iter().any(|frame| frame.function.code() == Some(code))
                })
        })
        .map(|trace| trace.id))
}

fn contains_native_pc(trace: &Trace, pc: usize) -> bool {
    pc.wrapping_sub(trace.start.addr()) < trace.len
        || trace.fast_slots.get().is_some_and(|slots| {
            slots.iter().any(|slot| {
                let (start, len) = slot.block.get();
                slot.tail.get() != 0 && pc.wrapping_sub(start) < len
            })
        })
}

/// Walks native return addresses only as far as the caller's driver. Apple ABIs keep
/// frame records, unlike Apple's CFI unwinder, which drops the first unregistered PC.
#[cfg(target_vendor = "apple")]
#[inline(never)]
fn search_native_stack<T>(floor: usize, mut find: impl FnMut(usize) -> Option<T>) -> Option<T> {
    let (mut fp, sp): (usize, usize);
    // SAFETY: reads this function's live stack and frame pointers without changing state.
    unsafe {
        #[cfg(target_arch = "aarch64")]
        core::arch::asm!("mov {fp}, x29", "mov {sp}, sp", fp = out(reg) fp, sp = out(reg) sp,
            options(nomem, nostack, preserves_flags));
        #[cfg(target_arch = "x86_64")]
        core::arch::asm!("mov {fp}, rbp", "mov {sp}, rsp", fp = out(reg) fp, sp = out(reg) sp,
            options(nomem, nostack, preserves_flags));
    }
    while fp >= sp
        && fp <= floor.saturating_sub(size_of::<[usize; 2]>())
        && fp.is_multiple_of(align_of::<usize>())
    {
        // SAFETY: Apple native frames link monotonically within this live stack range and
        // store the previous frame pointer followed by the return address.
        let [outer, ret] = unsafe { core::ptr::with_exposed_provenance::<[usize; 2]>(fp).read() };
        // ARM64 return addresses can carry pointer authentication bits.
        if let Some(found) = find((ret & 0x0000_ffff_ffff_ffff).wrapping_sub(1)) {
            return Some(found);
        }
        if outer <= fp {
            break;
        }
        fp = outer;
    }
    None
}

/// Walks CFI on hosts whose Rust builds need not keep frame pointers. The GCC unwinder
/// visits the first frame without an FDE (generated code); another unwinder may stop earlier.
#[cfg(not(target_vendor = "apple"))]
fn search_native_stack<F, T>(floor: usize, find: F) -> Option<T>
where
    F: FnMut(usize) -> Option<T>,
{
    use core::ffi::{c_int, c_void};

    unsafe extern "C" {
        #[link_name = "_Unwind_Backtrace"]
        fn backtrace(
            visit: unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int,
            data: *mut c_void,
        ) -> c_int;
        #[link_name = "_Unwind_GetCFA"]
        fn frame_address(context: *mut c_void) -> usize;
        #[link_name = "_Unwind_GetIP"]
        fn return_address(context: *mut c_void) -> usize;
    }

    struct Search<F, T> {
        floor: usize,
        find: F,
        found: Option<T>,
    }

    unsafe extern "C" fn visit<F, T>(context: *mut c_void, data: *mut c_void) -> c_int
    where
        F: FnMut(usize) -> Option<T>,
    {
        // SAFETY: the synchronous unwinder passed its live context and the Search below.
        let search = unsafe { &mut *data.cast::<Search<F, T>>() };
        // SAFETY: the context is valid for the duration of this callback.
        let (cfa, ip) = unsafe { (frame_address(context), return_address(context)) };
        if cfa >= search.floor {
            return 5; // _URC_END_OF_STACK
        }
        let pc = ip.wrapping_sub(1);
        search.found = (search.find)(pc);
        if search.found.is_some() { 5 } else { 0 }
    }

    let mut search = Search { floor, find, found: None };
    // SAFETY: the ABI callback below uses data only for this synchronous walk.
    unsafe { backtrace(visit::<F, T>, (&raw mut search).cast()) };
    search.found
}

/// Compiles a function for baseline execution, without applying the cost verdict.
#[native]
fn compile_baseline(rt: &mut Rt, function: Value) -> Result<(), Fault> {
    let engine = engine(rt)?;
    let code = code_arg(rt, function)?;
    let tier = engine.baseline().ok_or_else(|| Fault::runtime("baseline tier disabled"))?;
    rooted(rt, 1, |rt, roots| {
        roots.set(0, code.value(rt));
        engine.abort_for_introspection(rt)?;
        // SAFETY: this native runs in the executing VM, whose prefix is rt.
        let vm = unsafe { VmThread::from_rt(rt) };
        code::prepare(vm, code)?;
        code::materialise(vm, code)?;
        engine.abort_for_introspection(rt)?;
        require_repatch(engine, tier, code)?;
        if engine.flush_pending.get() {
            return Err(Fault::runtime("cannot compile baseline while a JIT flush is pending"));
        }
        engine.note_code(code);
        let slot = tier
            .compile_now(engine, code)
            .ok_or_else(|| Fault::runtime("cannot compile baseline"))?;
        let pc = code.at(0).addr();
        let published = {
            let mut state = engine.state.try_borrow_mut().map_err(|_| busy())?;
            if let std::collections::hash_map::Entry::Vacant(entry) = state.anchors.entry(pc) {
                let saved = patch_anchor(code, 0, AnchorKind::Entry)
                    .map_err(|_| Fault::runtime("cannot anchor baseline entry"))?;
                entry.insert(AnchorEntry {
                    trace: BASELINE_ANCHOR,
                    code,
                    offset: 0,
                    saved,
                });
                true
            } else {
                false
            }
        };
        if published {
            engine.forget_anchor(pc);
            code.set_jit_entry(slot);
        }
        engine.baseline_reentry(tier, code);
        Ok(())
    })
}

/// Unpublishes a function's baseline record and its entry, loop and return slots.
#[native]
fn drop_baseline(rt: &mut Rt, function: Value) -> Result<(), Fault> {
    let engine = engine(rt)?;
    let code = code_arg(rt, function)?;
    let Some(tier) = engine.baseline() else {
        return Ok(());
    };
    engine.abort_for_introspection(rt)?;
    require_repatch(engine, tier, code)?;
    if !tier.try_is_compiled(code).map_err(|_| busy())? {
        return Ok(());
    }
    let anchors: Vec<_> = engine
        .state
        .try_borrow_mut()
        .map_err(|_| busy())?
        .anchors
        .extract_if(|_, entry| entry.code == code && entry.trace == BASELINE_ANCHOR)
        .collect();
    for &(pc, entry) in &anchors {
        engine.forget_anchor(pc);
        unpatch_anchor(code, entry.offset, entry.saved);
    }
    let mut tables = engine.loop_slots.try_borrow_mut().map_err(|_| busy())?;
    let key = code.as_ptr().addr();
    if let Some((_, table)) = tables.get(&key) {
        for (_, entry) in anchors {
            if entry.offset != 0 {
                table[code.jit_slot_index(code.at(entry.offset))].set(core::ptr::null());
            }
        }
        if table.iter().all(|cell| cell.get().is_null()) {
            code.set_jit_loops(core::ptr::null(), 0);
            tables.remove(&key);
        }
    }
    drop(tables);
    tier.drop_record(code).map_err(|_| busy())
}

fn require_repatch(engine: &Engine, tier: &Tier, code: Gc<Code>) -> Result<(), Fault> {
    drop(engine.state.try_borrow_mut().map_err(|_| busy())?);
    drop(engine.anchor_cache.try_borrow_mut().map_err(|_| busy())?);
    drop(engine.loop_slots.try_borrow_mut().map_err(|_| busy())?);
    if !tier.can_repatch(code.as_ptr().addr()) {
        return Err(busy());
    }
    Ok(())
}
