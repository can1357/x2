//! A thread's stack sampler: the engine of `bun:jsc`'s sampling profiler (lib/ts/bun/jsc.ts,
//! natives in `js_runtime::jsc`).
//!
//! A timer ([`cpu_profile::Timer`]) posts [`Thread::POLL_STACK_SAMPLE`] every interval; the
//! thread records its whole stack at its next published safepoint
//! ([`VmThread::service_poll`]): for each frame, innermost first, its function (name, file,
//! first line), the position of the instruction it runs and that instruction's offset, with
//! the time. The timer never takes the GIL or reads frames, so a sample costs the thread one
//! frame walk. [`take`] hands over the samples recorded since the previous call and forgets
//! them, as JSC's `stackTracesAsJSON` does; [`pause`] stops the timer and drops them.
//!
//! JSC samples only while JS runs. A request posted while the JS host waits for events is
//! dropped ([`leave_idle`]); during a longer wait the timer parks. A long native call or another
//! blocking wait records one sample when it returns (the bit coalesces), and the sample shows
//! the next safepoint (typically a loop's back edge) rather than an arbitrary instruction.

use fast_hash::FastMap;
use std::io;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use abi::{Ins, Thread, Value};
use objects::Gc;
use objects::string::Str;

use crate::cpu_profile::{Timer, text};
use crate::remote::Frames;
use crate::state::VmThread;

/// JSC's default interval.
const DEFAULT_INTERVAL: Duration = Duration::from_micros(1000);

/// One frame of a sample: indices into [`Samples::functions`], positions as the code has them.
#[derive(Clone, Copy)]
pub struct Frame {
    /// The function it runs.
    pub function: u32,
    /// The instruction's first line; 0 when the code has none.
    pub line: u32,
    /// Its zero-based column.
    pub column: u32,
    /// Its word offset in the code.
    pub offset: u32,
}

/// A sampled function: indices into [`Samples::strings`] and its code's first line.
#[derive(Clone, Copy, Eq, Hash, PartialEq)]
pub struct Function {
    /// Its code's name.
    pub name: u32,
    /// Its code's file name.
    pub file: u32,
    /// Its code's first line.
    pub first_line: u32,
}

/// The samples one [`take`] hands over, oldest first. Sample `i` is the frames from the end
/// of sample `i - 1` to `ends[i]`, innermost first; `times` are monotonic seconds from a
/// process-wide origin.
#[derive(Default)]
pub struct Samples {
    /// The sampling interval in seconds.
    pub interval: f64,
    /// The names and file names the functions use.
    pub strings: Vec<Arc<str>>,
    /// The functions the frames run.
    pub functions: Vec<Function>,
    /// Every sample's frames, sample after sample.
    pub frames: Vec<Frame>,
    /// Each sample's time.
    pub times: Vec<f64>,
    /// Each sample's end in `frames`.
    pub ends: Vec<u32>,
}

/// The sampler of one thread, owned by its registered block (`ThreadState::stack_sampler`),
/// which drops it, joining the timer, before the poll word it posts to.
pub(crate) struct StackSampler {
    /// Running while some; paused otherwise.
    timer: Option<Timer>,
    interval: Duration,
    samples: Samples,
    string_ids: FastMap<Arc<str>, u32>,
    function_ids: FastMap<Function, u32>,
    text: String,
}

/// Starts the calling thread's sampler, or resumes it, with `interval` (the current one when
/// `None`: JSC's 1000 µs for a new sampler). Recorded samples are kept.
///
/// # Errors
/// The thread has no registered block or the timer thread could not be started.
pub fn start(vm: &mut VmThread, interval: Option<Duration>) -> io::Result<()> {
    let state = vm.thread_state();
    if state.is_null() {
        return Err(io::Error::other("the stack sampler needs a registered thread"));
    }
    // SAFETY: the GIL protects the registered block's sampler slot; the block is pinned and
    // drops its sampler (joining the timer) before the poll word's owner.
    let (slot, poll) = unsafe { (&mut (*state).stack_sampler, &raw const (*(*state).thread()).poll) };
    let sampler = slot.get_or_insert_with(|| {
        Box::new(StackSampler {
            timer: None,
            interval: DEFAULT_INTERVAL,
            samples: Samples::default(),
            string_ids: FastMap::default(),
            function_ids: FastMap::default(),
            text: String::new(),
        })
    });
    let interval = interval.unwrap_or(sampler.interval);
    if sampler.timer.is_some() && sampler.interval == interval {
        return Ok(());
    }
    sampler.timer = None;
    sampler.interval = interval;
    // SAFETY: as above; the timer lives in the block's slot.
    sampler.timer = Some(unsafe { Timer::start(poll, Thread::POLL_STACK_SAMPLE, interval, "x2-stack-sampler")? });
    Ok(())
}

/// Stops the calling thread's sampler and drops its samples (JSC's `pause` and `clearData`);
/// [`start`] resumes it.
pub fn pause(vm: &mut VmThread) {
    // SAFETY: the GIL protects the registered block's sampler slot.
    if let Some(sampler) = unsafe { vm.thread_state().as_mut() }.and_then(|state| state.stack_sampler.as_mut()) {
        sampler.timer = None;
        sampler.clear();
    }
    vm.rt.th.clear_poll(Thread::POLL_STACK_SAMPLE);
}

/// The samples the calling thread's sampler recorded since the previous call, which it
/// forgets; `None` when the thread never started one.
pub fn take(vm: &mut VmThread) -> Option<Samples> {
    // SAFETY: the GIL protects the registered block's sampler slot.
    let sampler = unsafe { vm.thread_state().as_mut() }?.stack_sampler.as_mut()?;
    let interval = sampler.interval.as_secs_f64();
    let samples = std::mem::take(&mut sampler.samples);
    sampler.clear();
    Some(Samples { interval, ..samples })
}

fn timer(vm: &VmThread) -> Option<&Timer> {
    // SAFETY: the calling VM thread owns its registered block's sampler under the GIL.
    unsafe { vm.thread_state().as_ref() }?.stack_sampler.as_ref()?.timer.as_ref()
}

/// Stop ticking during a JS event wait without throwing away the capture.
pub(crate) fn enter_idle(vm: &VmThread) {
    if let Some(timer) = timer(vm) {
        timer.enter_idle();
    }
}

/// A tick racing the start of the wait does not represent JS execution. Drop it before
/// the next safepoint, then allow ticks again.
pub(crate) fn leave_idle(vm: &VmThread) {
    vm.rt.th.clear_poll(Thread::POLL_STACK_SAMPLE);
    if let Some(timer) = timer(vm) {
        timer.leave_idle();
    }
}

/// The forking thread's sampler: its timer thread exists only in the parent.
pub(crate) fn discard_after_fork(vm: &mut VmThread) {
    // SAFETY: only the forking thread survives; the timer's Drop detects the child PID.
    drop(unsafe { (*vm.thread_state()).stack_sampler.take() });
    vm.rt.th.clear_poll(Thread::POLL_STACK_SAMPLE);
}

/// Takes the sample the timer asked for: the frames from `pc` in the frame at `base` outwards.
///
/// # Safety
/// `base` and `pc` are the running thread's published instruction boundary, under the GIL:
/// if non-null, the frame, its PC and its callers are live and consistent.
pub(crate) unsafe fn sample(vm: &mut VmThread, base: *mut Value, pc: *const Ins) {
    // SAFETY: the GIL protects the registered block's sampler slot.
    let Some(sampler) = (unsafe { &mut (*vm.thread_state()).stack_sampler }) else { return };
    if sampler.timer.is_none() {
        return;
    }
    let time = monotonic();
    // SAFETY: caller contract; no collection or user code runs during the walk.
    let frames = unsafe { Frames::from_active(base, pc) };
    let start = sampler.samples.frames.len();
    for frame in frames {
        let code = frame.function.code();
        let function = Function {
            name: sampler.intern(code.name()),
            file: sampler.intern(code.filename()),
            first_line: code.first_line(),
        };
        let functions = &mut sampler.samples.functions;
        let function = *sampler.function_ids.entry(function).or_insert_with(|| {
            functions.push(function);
            (functions.len() - 1) as u32
        });
        let location = code.location(frame.offset);
        sampler.samples.frames.push(Frame {
            function,
            line: location.line,
            column: location.col,
            offset: frame.offset,
        });
    }
    let end = sampler.samples.frames.len();
    if end > start {
        sampler.samples.times.push(time);
        sampler.samples.ends.push(end as u32);
    }
}

/// Seconds since the first sample of the process, from the monotonic clock.
fn monotonic() -> f64 {
    static ORIGIN: LazyLock<Instant> = LazyLock::new(Instant::now);
    ORIGIN.elapsed().as_secs_f64()
}

impl StackSampler {
    fn clear(&mut self) {
        self.samples = Samples::default();
        self.string_ids.clear();
        self.function_ids.clear();
    }

    /// The index of `value`'s text in the samples' strings; the empty string's for a
    /// non-string. Keyed by text, never by address: the heap may reuse an address.
    fn intern(&mut self, value: Value) -> u32 {
        let name = Gc::<Str>::downcast(value);
        let text = name.as_ref().map_or("", |name| text(name, &mut self.text));
        if let Some(&id) = self.string_ids.get(text) {
            return id;
        }
        let id = self.samples.strings.len() as u32;
        let text: Arc<str> = text.into();
        self.string_ids.insert(Arc::clone(&text), id);
        self.samples.strings.push(text);
        id
    }
}
