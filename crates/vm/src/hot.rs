//! Hot counters (PLAN.md §2.10 item 4, Phase 9): one `u16` per code object for function
//! entry and one per loop header, counted down by `ENTER` and by every taken backward jump.
//!
//! **Layout.** The function-entry counter is a field of the K block header (`kbase[-8]`, bits
//! 32..48), so `ENTER`'s tick is one 16-bit load, decrement and store off the `KBASE` register
//! ([`tick_entry`]). A code object's loop counters ([`crate::code::Code::hot`]) are `P` slots,
//! `P` a power of two. The loop header at execution-copy address `pc` counts in slot
//! `(pc.addr() >> 2) & (P - 1)`. [`loop_slots`] picks the smallest `P` that gives every header
//! of the code its own slot, so the counters are exact, and a jump finds its counter without a
//! search: the K block header holds the slots' address and the mask (`kbase[-7]`, the low
//! half of `kbase[-8]`), so the tick is one paired load from the `KBASE` register's cache line,
//! an `and`, and a load, decrement and store of the counter ([`tick_loop`]).
//!
//! **Fast path.** `ENTER` ([`count_entry!`]) and `slow::poll_after!` (the backward-jump
//! safepoint) tick. A counter that reaches zero is handled like a pending poll: the fast
//! variant publishes `pc`/`base` and leaves with `slow::POLL_AFTER`, and the driver's
//! out-of-line continuation calls [`service`], which re-arms the counter, trips, then services
//! the poll bits. The backward jump tests the poll word and the counter in one branch, so a
//! loop iteration pays no second branch. The generic variants call [`service`] through
//! `slow!`.
//!
//! **Counter-free builds.** Built with `--cfg x2_no_hot` (`RUSTFLAGS="--cfg x2_no_hot"`),
//! [`tick_loop`] and [`tick_entry`] are constant `false`: the handlers contain no counter code,
//! nothing trips, and `--record` is refused at start-up. Gate 9 measures the counters' cost as
//! the default build against that one (docs/contracts/jit.md §2).
//!
//! **Trips.** A function-entry trip ([`VmConfig::hot_func`] entries) and a loop trip
//! ([`VmConfig::hot_loop`] back edges) count in [`HotState`]; under `--record` a loop trip
//! starts recording that loop ([`crate::record`]) and an entry trip notes the hot function
//! in the recording. Without `--record`, both trips go to the thread's JIT engine when one is
//! registered ([`crate::jit_api`]); with `--jit` the loop threshold is
//! [`VmConfig::jit_hotloop`]. `--no-hot` keeps the counters running but makes trips do
//! nothing (the counters re-arm at `u16::MAX`).

use core::hint::cold_path;

use abi::{Ins, Thread, Value};
use objects::{Gc, unit_to_abi};

use crate::code::{Code, entry_counter_at, kblock_header, running_code_at};
use crate::frame::kbase_of;
use crate::record::Recorder;
use crate::registry::StateKey;
use crate::state::{Baseline, Record, VmConfig, VmThread};

/// `--hot-loop` default: taken back edges of one loop header per trip.
pub const DEFAULT_HOT_LOOP: u16 = 1000;
/// `--hot-func` default: entries of one code object per trip.
pub const DEFAULT_HOT_FUNC: u16 = 3000;

/// The number of loop slots `P` (a power of two) for loop headers at word offsets `loops`.
///
/// It is the smallest `P >= max(1, loops.len())` under which the offsets are distinct modulo
/// `P`. The offsets are distinct, so `P` above the largest offset always works. `len` is the
/// number of offsets.
pub fn loop_slots(loops: impl Iterator<Item = u32> + Clone, len: usize) -> usize {
    if len < 2 {
        return 1;
    }
    let mut slots = len.next_power_of_two();
    // A mask covers up to 64 slots: the usual handful of loops allocates nothing (every
    // prepared code object with two loops or more asks).
    while slots <= 64 {
        let mut taken = 0_u64;
        let distinct = loops.clone().all(|header| {
            let bit = 1_u64 << (header as usize & (slots - 1));
            let fresh = taken & bit == 0;
            taken |= bit;
            fresh
        });
        if distinct {
            return slots;
        }
        slots *= 2;
    }
    let mut taken = Vec::new();
    loop {
        taken.clear();
        taken.resize(slots, false);
        let distinct = loops.clone().all(|header| {
            let slot = header as usize & (slots - 1);
            !core::mem::replace(&mut taken[slot], true)
        });
        if distinct {
            return slots;
        }
        slots *= 2;
    }
}

/// `--jit-stress`'s hot threshold for loops and function entries.
pub const JIT_STRESS_THRESHOLD: u16 = 2;

/// The value a counter is armed with after a trip, and initially.
///
/// It is the threshold, or `u16::MAX` under `--no-hot`. With `--jit` the loop threshold is `--jit-hotloop`, and
/// `--jit-stress` makes both thresholds [`JIT_STRESS_THRESHOLD`].
pub const fn rearm(config: &VmConfig, loop_counter: bool) -> u16 {
    if !config.hot {
        u16::MAX
    } else if config.jit_stress {
        cold_path();
        JIT_STRESS_THRESHOLD
    } else if loop_counter {
        if config.jit {
            config.jit_hotloop
        } else {
            config.hot_loop
        }
    } else {
        let baseline = match config.baseline_hotfunc {
            Some(threshold) => threshold,
            None if matches!(config.baseline, Baseline::Always) => 1,
            None => crate::state::DEFAULT_BASELINE_HOTFUNC,
        };
        match config.baseline {
            Baseline::Off => config.hot_func,
            // First trip installs the floor. ENTER remains available to the tracing tier,
            // which starts after the remainder of its own warmup interval.
            Baseline::On if baseline < config.hot_func => baseline,
            Baseline::On => config.hot_func,
            Baseline::Always => baseline,
        }
    }
}

/// The factor hot thresholds are multiplied by (`Bun.unsafe.setJITPolicy`, JSC's startup
/// JIT deferral scale): a float, or unbound for 1.
static THRESHOLD_SCALE: StateKey = StateKey::new("hot.threshold_scale");

/// Multiplies every threshold counters are armed with from now on by `scale` (at least 1).
pub fn set_threshold_scale(vm: &mut VmThread, scale: f64) {
    vm.set_state(&THRESHOLD_SCALE, Value::from_f64(scale.max(1.0)));
}

/// `threshold` scaled by [`set_threshold_scale`]'s factor, saturating.
pub fn scaled(vm: &VmThread, threshold: u16) -> u16 {
    let scale = vm.state(&THRESHOLD_SCALE);
    if !scale.is_float() || threshold == u16::MAX {
        return threshold;
    }
    (f64::from(threshold) * scale.as_f64()).min(f64::from(u16::MAX)) as u16
}

/// Counts one taken back edge into the loop header `header` of the running code; true when
/// its counter reached zero (the caller then leaves through `slow::POLL_AFTER` or calls
/// [`service`]).
///
/// # Safety
/// `kbase` is the running frame's `KBASE` and `header` an instruction start in its code's
/// execution copy.
#[cfg(not(x2_no_hot))]
#[inline(always)]
pub unsafe fn tick_loop(kbase: *const Value, header: *const Ins) -> bool {
    // SAFETY: caller contract: `KBASE` belongs to the running code, whose K block header
    // points at its loop slots; the mask keeps the index inside them.
    unsafe {
        let block = kblock_header(kbase);
        let counter = block
            .hot
            .add((header.addr() >> 2) & block.hot_mask as usize);
        let left = *counter;
        *counter = left.wrapping_sub(1);
        left == 1
    }
}

/// The counter-free build's [`tick_loop`]: counts nothing, never trips.
///
/// # Safety
/// As the counting version.
#[cfg(x2_no_hot)]
#[inline(always)]
pub const unsafe fn tick_loop(_kbase: *const Value, _header: *const Ins) -> bool {
    false
}

/// Counts one entry into the running code (`ENTER`); true when its counter reached zero.
///
/// # Safety
/// `kbase` is the running frame's `KBASE`.
#[cfg(not(x2_no_hot))]
#[inline(always)]
pub unsafe fn tick_entry(kbase: *const Value) -> bool {
    // SAFETY: caller contract: the entry counter is a field of the K block header.
    unsafe {
        let counter = entry_counter_at(kbase);
        let left = *counter;
        *counter = left.wrapping_sub(1);
        left == 1
    }
}

/// The counter-free build's [`tick_entry`]: counts nothing, never trips.
///
/// # Safety
/// As the counting version.
#[cfg(x2_no_hot)]
#[inline(always)]
pub const unsafe fn tick_entry(_kbase: *const Value) -> bool {
    false
}

/// True when this binary was built with hot counters (without `--cfg x2_no_hot`).
pub const COUNTERS: bool = !cfg!(x2_no_hot);

/// The function-entry tick at the end of `ENTER` (after its effects): on a trip the fast
/// variant publishes the instruction and leaves with `slow::POLL_AFTER`, the generic variant
/// calls [`service`] through `slow!`. `ENTER` reads no poll word: [`service`] services the
/// poll bits at every trip (counters re-arm, so every code object trips periodically), which
/// is where recursion-only code hands the GIL over (docs/design/threads.md §4.4).
macro_rules! count_entry {
    ($st:ident, $o:ident) => {
        // SAFETY: handler bodies run with the running frame's `KBASE`.
        if unsafe { $crate::hot::tick_entry($st.kbase) } {
            if $o.fast() {
                // SAFETY: handler bodies receive the running thread in `st.th`.
                unsafe { $crate::slow::publish(&*$st, $o) };
                return ::abi::Ctl::Exit($crate::slow::POLL_AFTER);
            }
            let _ = $crate::slow::slow!($st, $o, $crate::hot::service($st.th, $st.pc));
        }
    };
}

#[allow(
    clippy::redundant_pub_crate,
    reason = "macro_rules macros cannot be re-exported as pub; whether the lint fires on `use` items varies"
)]
pub(crate) use count_entry;

/// Services what a completed instruction left pending: a hot counter at zero, then the poll
/// bits (D5).
///
/// The counter is the function-entry counter of the running code or the loop slot of `pc`.
/// `pc` is the next instruction (a loop header after a back edge); on entry `th.pc` is the
/// completed instruction (the back edge, or `ENTER`: the loop's latch) and `th.base` its
/// frame. The instruction is complete, so everything this runs (trips, the recorder, the
/// poll service and any collection they cause) sees the frame at `pc`: `th.pc` is `pc` while
/// it runs, so the collector reports the live registers of the next instruction, the
/// registers the completed one wrote included (a fused `ITER_NEXT_NATIVE` row's targets). A
/// raise leaves `th.pc` at the completed instruction again, where the exception is located
/// and handled; otherwise it stays `pc`. Returns `NONE`, or `ERR` when the poll service
/// raised.
///
/// # Safety
/// `th` is the running thread with `pc` and `base` published, and `pc` is an instruction
/// start in the code of the frame at `th.base`.
#[cold]
#[inline(never)]
pub unsafe extern "C" fn service(th: *mut Thread, pc: *const Ins) -> u64 {
    // SAFETY: caller contract; nothing else borrows the interpreter state during the call.
    let vm = unsafe { VmThread::from_thread(th) };
    let (base, latch) = (vm.rt.th.base, vm.rt.th.pc);
    vm.rt.th.pc = pc;
    // SAFETY: the published frame runs code, whose K block holds the counters. The header
    // fields are copied out, so no reference to the header outlives this block.
    let (kbase, slots, mask, code) = unsafe {
        let kbase = kbase_of(base);
        let block = kblock_header(kbase);
        (
            kbase,
            block.hot,
            block.hot_mask as usize,
            running_code_at(kbase),
        )
    };
    // SAFETY: the counters live in the code's K block header and table (see
    // `tick_entry`/`tick_loop`).
    unsafe {
        let entry = entry_counter_at(kbase);
        if *entry == 0 {
            *entry = scaled(vm, rearm(vm.config(), false));
            if vm.config().hot {
                entry_trip(vm, code, base);
            }
        }
        let counter = slots.add((pc.addr() >> 2) & mask);
        if *counter == 0 {
            *counter = scaled(vm, rearm(vm.config(), true));
            if vm.config().hot {
                loop_trip(vm, code, pc, latch, base);
            }
        }
    }
    if vm.rt.th.pending_poll() == 0 {
        return Value::NONE.to_bits();
    }
    let result = vm.service_eval_breaker();
    if result.is_err() {
        vm.rt.th.pc = latch;
    }
    unit_to_abi(result)
}

/// A function-entry trip of `code`, running in the frame at `base`: noted by the `--record`
/// recorder, else handed to the JIT engine when one is registered.
fn entry_trip(vm: &mut VmThread, code: Gc<Code>, base: *mut Value) {
    vm.shared_mut().hot.entry_trips += 1;
    if vm.interpreter().hot.recorder.is_some() {
        crate::record::note_hot_function(vm, code);
    } else if let Some(engine) = vm.jit_engine_ptr() {
        // SAFETY: a registered engine lives as long as the thread; its methods take `&self`
        // and may be called with the thread borrowed (`jit_api` module docs).
        unsafe { engine.as_ref() }.entry_trip(vm, code, base);
    }
}

/// A loop trip of the header `header` (closed by the back edge at `latch`) in the frame at
/// `base` running `code`: starts recording the loop under `--record` (unless a recording or
/// a tracing function is active or the loop was recorded before), else hands the trip to
/// the JIT engine when one is registered ([`crate::jit_api::JitEngine::loop_trip`]).
fn loop_trip(
    vm: &mut VmThread,
    code: Gc<Code>,
    header: *const Ins,
    latch: *const Ins,
    base: *mut Value,
) {
    vm.shared_mut().hot.loop_trips += 1;
    if vm.interpreter().hot.recorder.is_some() {
        if !vm.local.trace.active() {
            crate::record::start(vm, code, header, latch, base);
        }
    } else if let Some(engine) = vm.jit_engine_ptr() {
        // SAFETY: as in `entry_trip`.
        unsafe { engine.as_ref() }.loop_trip(vm, code, header, latch, base);
    }
}

/// Per-thread hot-counter state: trip counts and the `--record` recorder.
#[derive(Debug)]
pub struct HotState {
    /// Loop trips so far.
    pub loop_trips: u64,
    /// Function-entry trips so far.
    pub entry_trips: u64,
    /// The recorder, under `--record`.
    pub recorder: Option<Box<Recorder>>,
}

impl HotState {
    /// The state for `config`: a recorder when `config.record` asks for one.
    pub fn new(config: &VmConfig) -> Self {
        Self {
            loop_trips: 0,
            entry_trips: 0,
            recorder: (config.record != Record::Off)
                .then(|| Box::new(Recorder::new(config.record))),
        }
    }

    /// True while a loop is being recorded.
    pub fn recording(&self) -> bool {
        self.recorder
            .as_ref()
            .is_some_and(|recorder| recorder.active())
    }
}

#[cfg(test)]
mod tests {
    use super::loop_slots;

    #[test]
    fn loop_slots_are_the_smallest_collision_free_power_of_two() {
        assert_eq!(loop_slots([7].into_iter(), 1), 1);
        assert_eq!(loop_slots([1, 2].into_iter(), 2), 2);
        // 0 and 4 share a slot modulo 2 and 4.
        assert_eq!(loop_slots([0, 4].into_iter(), 2), 8);
        // Past the 64 slots a mask covers: 0 and 64 share every smaller modulus.
        assert_eq!(loop_slots([0, 64].into_iter(), 2), 128);
        assert_eq!(loop_slots([0, 64, 256].into_iter(), 3), 512);
    }
}
