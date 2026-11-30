//! Main-thread sampling profiler. A timer posts one coalescing eval-breaker bit. Only
//! the running VM reads the frame stack, at published safepoints (including restored JIT
//! exits); the timer never takes the GIL or looks at frames. Long native operations are
//! opaque, and loops are typically observed at their back edge rather than an arbitrary PC.
//!
//! While a capture runs, frame changes are safepoints for this bit too: the main thread's
//! dispatch table wraps the [`frame_change`] instructions and the entry anchor (D6,
//! `dispatch::profiled_entry`), and baseline code compiled meanwhile tests the bit at the
//! same instructions ([`active`]). Between two of them only one frame runs, so a sample
//! charges that frame ([`Charge`]) and a function without loops gets its own time. Traces
//! recorded meanwhile test it at the same instructions of their inlined frames and sample
//! those virtual frames without leaving ([`sample_inlined`]). The `match` driver has no
//! table: it samples at back edges and activations.

use std::collections::{BTreeMap, HashMap};
use std::io::{self, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use abi::{Ins, Op, Thread, Value};
use objects::Gc;
use objects::json::write_quoted;
use objects::string::{self, Str};

use crate::code::Code;
use crate::remote::Frames;
use crate::state::VmThread;

const INTERVAL: Duration = Duration::from_millis(1);

/// Whether a capture runs, from [`start`] to [`finish`] (or a fork).
static ACTIVE: AtomicBool = AtomicBool::new(false);

/// Whether a capture runs: the baseline tier then compiles the frame-change tests (module
/// docs), so code compiled meanwhile charges its frames' own time.
pub fn active() -> bool {
    ACTIVE.load(Ordering::Relaxed)
}

/// Where [`active`]'s flag lives, a byte compiled code reads (`js_runtime::window_observers`).
pub fn active_flag() -> *const bool {
    ACTIVE.as_ptr()
}

/// The frame a sample charges with the time since the previous safepoint, which ran in it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Charge {
    /// The innermost frame: a back edge, a return or yield, a switch to another frame.
    Running,
    /// Its caller: the innermost frame was just entered and has run nothing (`ENTER`, a
    /// nested activation). The innermost frame itself when it has none.
    Caller,
}

/// Whom a pending sample charges at `op` when `op` changes frames (module docs): `ENTER` its
/// caller; a return, `YIELD` or a generator resume by `ITER_NEXT_GEN` the frame running it.
/// `None` for the rest: `SEND` polls anyway, other calls reach the callee's `ENTER`.
pub const fn frame_change(op: Op) -> Option<Charge> {
    match op {
        Op::ENTER => Some(Charge::Caller),
        Op::RETURN | Op::RETURN_NONE | Op::YIELD | Op::ITER_NEXT_GEN => Some(Charge::Running),
        _ => None,
    }
}

/// Starts one capture on the main VM thread. Call before running user code while holding
/// the GIL. Neither compilation tier nor dispatch mode is changed; the thread's dispatch
/// table gains the frame-change hooks (module docs) until [`finish`].
///
/// # Errors
/// The thread is not the main thread, profiling already started, or the OS timer helper
/// could not be started.
pub fn start(vm: &mut VmThread) -> io::Result<()> {
    let state = vm.thread_state();
    if !vm.is_main_thread() || state != vm.threads().main() {
        return Err(io::Error::other("CPU profiling requires the main VM thread"));
    }
    // Project from the registered block, not a reborrow of the current activation.
    // SAFETY: `state` is registered until the sampler is stopped.
    let poll = unsafe { &raw const (*(*state).thread()).poll };
    // SAFETY: the GIL protects the sampler slot of the registered block. The block is
    // pinned and drops its sampler (joining the timer) before the poll word's owner.
    let slot = unsafe { &mut (*state).cpu_sampler };
    if slot.is_some() {
        return Err(io::Error::other("CPU profiler already running"));
    }
    // SAFETY: the timer is installed in the owning block below, or dropped locally on
    // unwind before returning. No other thread may unregister the block during setup.
    let timer = unsafe { Timer::start(poll, Thread::POLL_CPU_PROFILE, INTERVAL, "x2-cpu-prof")? };
    *slot = Some(Box::new(Sampler::new(timer)));
    ACTIVE.store(true, Ordering::Relaxed);
    vm.refresh_dispatch();
    // Short programs can finish before a timer tick. Record their first actual frame.
    vm.rt.th.request_poll(Thread::POLL_CPU_PROFILE);
    Ok(())
}

/// Stops sampling, joins the helper, and returns a capture independent of the VM. Call
/// on the same main VM thread as [`start`]. An inherited profiler is not active after fork.
pub fn finish(vm: &mut VmThread) -> Option<CpuProfile> {
    // SAFETY: the registered block's sampler slot is accessed only under the GIL.
    let mut sampler = unsafe { (*vm.thread_state()).cpu_sampler.take()? };
    sampler.profile.end = sampler.clock.micros().max(sampler.profile.samples.last().map_or(0, |s| s.at));
    let Sampler { timer, profile, .. } = *sampler;
    drop(timer);
    ACTIVE.store(false, Ordering::Relaxed);
    vm.refresh_dispatch();
    vm.rt.th.clear_poll(Thread::POLL_CPU_PROFILE);
    Some(profile)
}

pub(crate) fn discard_after_fork(vm: &mut VmThread) {
    // SAFETY: only the forking thread survives; the timer's Drop detects the child PID.
    drop(unsafe { (*vm.thread_state()).cpu_sampler.take() });
    ACTIVE.store(false, Ordering::Relaxed);
    vm.refresh_dispatch();
    vm.rt.th.clear_poll(Thread::POLL_CPU_PROFILE);
}

/// Takes the sample the timer asked for at a frame change of compiled code or a dispatch
/// hook: clears the request and records the frames from `pc` in the frame at `base`
/// outwards, charging `charge`'s.
///
/// # Safety
/// `th` is the running thread, holding the GIL; the frame at `base`, its `pc` (an
/// instruction start of its code) and its callers are complete.
pub unsafe fn sample_requested(th: *mut Thread, base: *mut Value, pc: *const Ins, charge: Charge) {
    // SAFETY: caller contract.
    unsafe {
        (*th).clear_poll(Thread::POLL_CPU_PROFILE);
        sample(&mut *VmThread::from_thread_ptr(th), base, pc, charge);
    }
}

/// Takes the sample the timer asked for in trace code, whose frames above the loop frame are
/// virtual: `inlined` (innermost first: each frame's code and word offset), then the loop
/// frame at `base` at `pc` and its callers. Charges the innermost frame.
///
/// # Safety
/// As [`sample_requested`] for the loop frame; the codes are live.
pub unsafe fn sample_inlined(
    th: *mut Thread,
    inlined: &[(Gc<Code>, u32)],
    base: *mut Value,
    pc: *const Ins,
) {
    // SAFETY: caller contract.
    unsafe {
        (*th).clear_poll(Thread::POLL_CPU_PROFILE);
        let frames = inlined.iter().copied().chain(walk(base, pc));
        record(&mut *VmThread::from_thread_ptr(th), frames, Charge::Running);
    }
}

/// `base` and `pc` describe the currently published instruction boundary under the GIL.
///
/// # Safety
/// If non-null, the frame, its PC and the chain of callers must be live and consistent.
pub(crate) unsafe fn sample(vm: &mut VmThread, base: *mut Value, pc: *const Ins, charge: Charge) {
    // SAFETY: caller contract.
    record(vm, unsafe { walk(base, pc) }, charge);
}

/// The frames from `pc` in the frame at `base` outwards: each one's code and word offset.
///
/// # Safety
/// As [`Frames::from_active`]; no collection or user code runs while the walk goes on.
unsafe fn walk(base: *mut Value, pc: *const Ins) -> impl Iterator<Item = (Gc<Code>, u32)> {
    // SAFETY: caller contract.
    unsafe { Frames::from_active(base, pc) }.map(|frame| (frame.function.code(), frame.offset))
}

/// Records one sample of `frames` (innermost first), charging `charge`'s frame.
fn record(vm: &mut VmThread, frames: impl Iterator<Item = (Gc<Code>, u32)>, charge: Charge) {
    // SAFETY: the VM owns the GIL; the sampler slot is disjoint from the VM context.
    let Some(sampler) = (unsafe { &mut (*vm.thread_state()).cpu_sampler }) else { return };
    let at = sampler.clock.micros();
    sampler.capture(at, frames, charge);
    if sampler.profile.samples.is_empty() {
        vm.rt.th.request_poll(Thread::POLL_CPU_PROFILE);
    }
}

/// A posted bit is the timer's entire interface to the VM. The helper may be woken only
/// in its originating process: pthread state for vanished threads is unusable after fork.
/// Also drives [`crate::stack_sampler`] with its own bit and interval.
pub(crate) struct Timer {
    pid: u32,
    mode: Arc<AtomicU8>,
    handle: Option<JoinHandle<()>>,
}

const RUNNING: u8 = 0;
const IDLE: u8 = 1;
const PARKED: u8 = 2;
const STOPPED: u8 = 3;

/// The registered block is pinned until the helper is joined. Never used for a non-atomic
/// access or after the block is freed.
struct PollTarget(*const AtomicU32, u32);
// SAFETY: only the atomic post crosses threads, and Timer::start's lifetime contract
// keeps the target alive even if the VM unwinds before it finishes profiling.
unsafe impl Send for PollTarget {}

impl PollTarget {
    fn post(&self) {
        // SAFETY: see the Send implementation and Timer::start.
        unsafe { &*self.0 }.fetch_or(self.1, Ordering::Relaxed);
    }
}

impl Timer {
    /// Posts `bit` to `poll` every `interval` from a helper thread named `name`.
    ///
    /// # Safety
    /// `poll` is at a stable address and remains live until this timer is dropped.
    pub(crate) unsafe fn start(
        poll: *const AtomicU32,
        bit: u32,
        interval: Duration,
        name: &str,
    ) -> io::Result<Self> {
        let mode = Arc::new(AtomicU8::new(RUNNING));
        let worker = Arc::clone(&mode);
        let target = PollTarget(poll, bit);
        let handle = thread::Builder::new().name(name.into()).spawn(move || {
            loop {
                thread::park_timeout(interval);
                match worker.load(Ordering::Acquire) {
                    RUNNING => target.post(),
                    STOPPED => break,
                    _ => {
                        if worker.compare_exchange(IDLE, PARKED, Ordering::AcqRel, Ordering::Acquire).is_ok() {
                            while worker.load(Ordering::Acquire) == PARKED {
                                thread::park();
                            }
                        }
                        if worker.load(Ordering::Acquire) == STOPPED {
                            break;
                        }
                    }
                }
            }
        })?;
        Ok(Self { pid: std::process::id(), mode, handle: Some(handle) })
    }
    /// A JS host wait cannot contribute a stack sample. Let the next tick put the
    /// helper to sleep; a wait shorter than the interval needs no thread wakeup.
    pub(crate) fn enter_idle(&self) {
        self.mode.store(IDLE, Ordering::Release);
    }

    pub(crate) fn leave_idle(&self) {
        if self.mode.swap(RUNNING, Ordering::AcqRel) == PARKED {
            self.handle.as_ref().expect("running timer").thread().unpark();
        }
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            if self.pid == std::process::id() {
                self.mode.store(STOPPED, Ordering::Release);
                handle.thread().unpark();
                let _ = handle.join();
            } else {
                // Neither join nor detach an inherited OS handle. There is no thread in
                // this process that can access the block anymore.
                std::mem::forget(handle);
            }
        }
    }
}

// On supported native hosts a sleeping thread consumes no time. Else use a monotonic
// elapsed clock (labelled accordingly in Markdown), never mix the two clocks' epochs.
enum Clock {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Cpu(u64),
    Wall(Instant),
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn cpu_micros() -> Option<u64> {
    let mut time = std::mem::MaybeUninit::<libc::timespec>::uninit();
    // SAFETY: this clock refers to the calling thread, and success initializes `time`.
    if unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, time.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: clock_gettime succeeded.
    let time = unsafe { time.assume_init() };
    Some(time.tv_sec as u64 * 1_000_000 + time.tv_nsec as u64 / 1000)
}

impl Clock {
    fn new() -> Self {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(start) = cpu_micros() {
            return Self::Cpu(start);
        }
        Self::Wall(Instant::now())
    }

    fn micros(&self) -> u64 {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Cpu(start) => cpu_micros().unwrap_or(*start).saturating_sub(*start),
            Self::Wall(start) => start.elapsed().as_micros() as u64,
        }
    }
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
struct Function {
    name: usize,
    file: usize,
    line: u32,
}

struct Node {
    function: usize,
    parent: usize,
    children: Vec<usize>,
    hits: usize,
    lines: BTreeMap<u32, usize>,
}

impl Node {
    fn new(function: usize, parent: usize) -> Self {
        Self { function, parent, children: Vec::new(), hits: 0, lines: BTreeMap::new() }
    }
}

struct Sample {
    node: usize,
    at: u64,
}

/// A completed profile. Names, positions and times are owned; serializing it does not
/// require the GIL, and both output formats describe the same samples.
pub struct CpuProfile {
    strings: Vec<Arc<str>>,
    functions: Vec<Function>,
    nodes: Vec<Node>,
    samples: Vec<Sample>,
    wall_clock: bool,
    end: u64,
}

pub(crate) struct Sampler {
    timer: Timer,
    clock: Clock,
    profile: CpuProfile,
    names: HashMap<Arc<str>, usize>,
    functions: HashMap<Function, usize>,
    paths: HashMap<(usize, usize), usize>,
    text: String,
    stack: Vec<usize>,
}

impl Sampler {
    fn new(timer: Timer) -> Self {
        let clock = Clock::new();
        let root = Function { name: 1, file: 0, line: 0 };
        let strings: Vec<Arc<str>> = vec![Arc::from(""), Arc::from("(root)")];
        let names = strings.iter().enumerate().map(|(i, s)| (Arc::clone(s), i)).collect();
        Self {
            timer,
            profile: CpuProfile {
                strings,
                functions: vec![root],
                nodes: vec![Node::new(0, 0)],
                samples: Vec::new(),
                wall_clock: matches!(clock, Clock::Wall(_)),
                end: 0,
            },
            clock,
            names,
            functions: HashMap::new(),
            paths: HashMap::new(),
            text: String::new(),
            stack: Vec::new(),
        }
    }

    // Never use a GC address as a persistent key: the heap may collect and reuse it
    // between two observations. Borrow ASCII directly, reuse a conversion buffer otherwise.
    fn intern(&mut self, value: Value) -> usize {
        let Some(name) = Gc::<Str>::downcast(value) else { return 0 };
        let name = text(&name, &mut self.text);
        if let Some(&id) = self.names.get(name) {
            return id;
        }
        let id = self.profile.strings.len();
        let name: Arc<str> = name.into();
        self.names.insert(Arc::clone(&name), id);
        self.profile.strings.push(name);
        id
    }

    fn capture(&mut self, at: u64, frames: impl Iterator<Item = (Gc<Code>, u32)>, charge: Charge) {
        self.stack.clear();
        let mut leaf_line = 0;
        let mut frames = frames.peekable();
        let entered = if charge == Charge::Caller { frames.next() } else { None };
        let entered = entered.filter(|_| frames.peek().is_none());
        for (code, offset) in entered.into_iter().chain(frames) {
            if self.stack.is_empty() {
                leaf_line = code.location(offset).line;
            }
            let function = Function {
                name: self.intern(code.qualname()),
                file: self.intern(code.filename()),
                line: code.first_line(),
            };
            let id = *self.functions.entry(function).or_insert_with(|| {
                let id = self.profile.functions.len();
                self.profile.functions.push(function);
                id
            });
            self.stack.push(id);
        }
        if self.stack.is_empty() { return }
        let mut node = 0;
        for &function in self.stack.iter().rev() {
            node = *self.paths.entry((node, function)).or_insert_with(|| {
                let id = self.profile.nodes.len();
                self.profile.nodes[node].children.push(id);
                self.profile.nodes.push(Node::new(function, node));
                id
            });
        }
        let leaf = &mut self.profile.nodes[node];
        leaf.hits += 1;
        if leaf_line != 0 {
            *leaf.lines.entry(leaf_line).or_default() += 1;
        }
        let at = self.profile.samples.last().map_or(at, |last| last.at.max(at));
        self.profile.samples.push(Sample { node, at });
    }
}

/// The text of `name`: its bytes when ASCII, else converted into `buffer`.
pub(crate) fn text<'a>(name: &'a Gc<Str>, buffer: &'a mut String) -> &'a str {
    if string::is_ascii(*name) && let Some(bytes) = string::narrow_units(name) {
        // SAFETY: the string is ASCII and these are its one-byte code units.
        unsafe { std::str::from_utf8_unchecked(bytes) }
    } else {
        buffer.clear();
        buffer.extend(string::code_points(*name).map(|c| char::from_u32(c).unwrap_or('\u{fffd}')));
        buffer.as_str()
    }
}

impl CpuProfile {
    /// Writes a Chrome DevTools CPU profile, with one-based node IDs, zero-based function
    /// locations, one-based position ticks and microsecond deltas. `startTime` is the
    /// capture's monotonic time origin, not a Unix timestamp.
    ///
    /// # Errors
    /// Propagates failures from `out`.
    pub fn write_json(&self, out: &mut (impl Write + ?Sized)) -> io::Result<()> {
        out.write_all(b"{\"nodes\":[")?;
        for (i, node) in self.nodes.iter().enumerate() {
            comma(out, i)?;
            let function = self.functions[node.function];
            write!(out, "{{\"id\":{},\"callFrame\":{{\"functionName\":", i + 1)?;
            write_quoted(out, &self.strings[function.name])?;
            write!(out, ",\"scriptId\":\"{}\",\"url\":", function.file)?;
            write_quoted(out, &self.strings[function.file])?;
            write!(out, ",\"lineNumber\":{},\"columnNumber\":-1}},\"hitCount\":{},\"children\":[", i64::from(function.line) - 1, node.hits)?;
            for (j, id) in node.children.iter().enumerate() {
                comma(out, j)?;
                write!(out, "{}", id + 1)?;
            }
            out.write_all(b"],\"positionTicks\":[")?;
            for (j, (line, ticks)) in node.lines.iter().enumerate() {
                comma(out, j)?;
                write!(out, "{{\"line\":{line},\"ticks\":{ticks}}}")?;
            }
            out.write_all(b"]}")?;
        }
        write!(out, "],\"startTime\":0,\"endTime\":{},\"samples\":[", self.end)?;
        for (i, sample) in self.samples.iter().enumerate() {
            comma(out, i)?;
            write!(out, "{}", sample.node + 1)?;
        }
        out.write_all(b"],\"timeDeltas\":[")?;
        let mut previous = 0;
        for (i, sample) in self.samples.iter().enumerate() {
            comma(out, i)?;
            write!(out, "{}", sample.at - previous)?;
            previous = sample.at;
        }
        out.write_all(b"]}\n")
    }

    /// Writes self and inclusive sample counts and times per function. Recursive frames
    /// count only once per sample toward a function's inclusive total.
    ///
    /// # Errors
    /// Propagates failures from `out`.
    pub fn write_markdown(&self, out: &mut (impl Write + ?Sized)) -> io::Result<()> {
        #[derive(Clone, Copy, Default)]
        struct Hotspot { hits: usize, micros: u64, total_hits: usize, total_micros: u64, seen: usize }
        let mut rows = vec![Hotspot::default(); self.functions.len()];
        for (i, sample) in self.samples.iter().enumerate() {
            let mut node = sample.node;
            let micros = self.samples.get(i + 1).map_or(self.end, |s| s.at) - sample.at;
            let leaf = &mut rows[self.nodes[node].function];
            leaf.hits += 1;
            leaf.micros += micros;
            while node != 0 {
                let row = &mut rows[self.nodes[node].function];
                if row.seen != i + 1 {
                    row.seen = i + 1;
                    row.total_hits += 1;
                    row.total_micros += micros;
                }
                node = self.nodes[node].parent;
            }
        }
        let mut order: Vec<_> = (1..rows.len()).collect();
        order.sort_unstable_by_key(|&i| (std::cmp::Reverse(rows[i].micros), std::cmp::Reverse(rows[i].hits), i));
        let clock = if self.wall_clock { "elapsed" } else { "main-thread CPU" };
        writeln!(out, "# CPU Profile\n\n{} stack samples; {:.3} ms {clock} time. Requested interval: 1 ms.\n\nSamples are taken at VM safepoints; native operations are not unwound. Time before the first sample is not attributed.\n\n## Hot Functions (Self Time)\n\n| Function | Location | Self samples | Self (ms) | Inclusive samples | Inclusive (ms) |\n| --- | --- | ---: | ---: | ---: | ---: |", self.samples.len(), self.end as f64 / 1000.0)?;
        for id in order {
            let function = self.functions[id];
            let row = rows[id];
            out.write_all(b"| ")?;
            cell(out, &self.strings[function.name])?;
            out.write_all(b" | ")?;
            cell(out, &self.strings[function.file])?;
            if function.line != 0 { write!(out, ":{}", function.line)?; }
            writeln!(out, " | {} | {:.3} | {} | {:.3} |", row.hits, row.micros as f64 / 1000.0, row.total_hits, row.total_micros as f64 / 1000.0)?;
        }
        Ok(())
    }
}

fn comma(out: &mut (impl Write + ?Sized), index: usize) -> io::Result<()> {
    if index != 0 { out.write_all(b",")?; }
    Ok(())
}

// Names and paths are user input: neither embed HTML nor allow new table rows/cells.
fn cell(out: &mut (impl Write + ?Sized), text: &str) -> io::Result<()> {
    let mut start = 0;
    for (i, b) in text.bytes().enumerate() {
        let escaped: &[u8] = match b {
            b'|' => b"&#124;", b'&' => b"&amp;", b'<' => b"&lt;", b'>' => b"&gt;",
            b'`' => b"&#96;", b'\\' => b"&#92;", b'*' => b"&#42;",
            b'[' => b"&#91;", b']' => b"&#93;", 0..=31 | 127 => b" ", _ => continue,
        };
        out.write_all(&text.as_bytes()[start..i])?;
        out.write_all(escaped)?;
        start = i + 1;
    }
    out.write_all(&text.as_bytes()[start..])
}
