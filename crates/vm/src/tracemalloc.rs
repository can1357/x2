//! The allocation traces behind `_tracemalloc` and `PyTraceMalloc_Track` (ADR 0024).
//!
//! While tracing, the heap's allocation observer ([`gc::AllocObserver`]) reports every
//! allocation, inlined fast paths included, and the sweep reports the death of every object
//! allocated meanwhile. Each allocation records its size and the traceback of the published
//! Python frames (`th.base`/`th.pc`, walked without allocating), at most the configured number
//! of frames, innermost first, as CPython's `_tracemalloc` stores them. Tracebacks and
//! filenames are interned. Traces are keyed by `(domain, address)`: Python objects are domain
//! 0 at their header's address; `PyMem_Raw*` blocks are also in domain 0, and
//! `PyTraceMalloc_Track` adds blocks in any domain.
//!
//! Current and peak are exact for what is traced: an allocation adds its size (and raises the
//! peak), a death reported by the sweep subtracts it. Memory counts as freed when a
//! collection frees it, not at `del`. Without tracing the heap has no observer: the
//! allocation fast path is unchanged and the slow path tests one `Option`.

use core::cell::RefCell;
use core::fmt::Write;
use core::ptr::NonNull;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use abi::{FUNC_SLOT, GcHeader, Thread, Value};
use gc::AllocObserver;
use objects::string::Str;
use objects::{Gc, Rt};

use crate::frame;
use crate::function::Function;

/// The domain of Python objects (CPython's `DEFAULT_DOMAIN`).
pub const DEFAULT_DOMAIN: u32 = 0;

/// CPython's `MAX_NFRAME`: the most frames a traceback counts.
const MAX_NFRAME: usize = 65535;

/// One frame of a traceback: the code's filename and the line executing.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub struct Frame {
    /// `co_filename`, or `<unknown>`.
    pub filename: Rc<str>,
    /// The line, 0 when unknown.
    pub line: u32,
}

/// An allocation's traceback: up to the limit's frames, innermost first, and the number of
/// frames the stack had.
#[derive(PartialEq, Eq, Hash, Debug)]
pub struct Traceback {
    /// The recorded frames, innermost first.
    pub frames: Box<[Frame]>,
    /// The frames on the stack when the allocation happened.
    pub total: usize,
}

/// One traced block.
struct Trace {
    size: usize,
    traceback: Rc<Traceback>,
}

/// The tracing state of the interpreter on this thread.
struct State {
    /// The interpreter thread whose published frames tracebacks are taken from.
    th: *const Thread,
    /// The most frames a traceback records.
    limit: usize,
    traces: HashMap<(u32, usize), Trace>,
    current: usize,
    peak: usize,
    tracebacks: HashSet<Rc<Traceback>>,
    filenames: HashSet<Rc<str>>,
    /// Filename text by the bits of the filename object, so a frame costs one lookup.
    by_object: HashMap<u64, Rc<str>>,
    /// The traceback of allocations made with no Python frame.
    unknown: Rc<Traceback>,
    /// Reused while formatting a filename.
    text: String,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

impl State {
    fn new(th: *const Thread, limit: usize) -> Self {
        let unknown = Rc::new(Traceback {
            frames: Box::new([Frame {
                filename: Rc::from("<unknown>"),
                line: 0,
            }]),
            total: 1,
        });
        let mut tracebacks = HashSet::new();
        tracebacks.insert(Rc::clone(&unknown));
        Self {
            th,
            limit,
            traces: HashMap::new(),
            current: 0,
            peak: 0,
            tracebacks,
            filenames: HashSet::new(),
            by_object: HashMap::new(),
            unknown,
            text: String::new(),
        }
    }

    /// The interned text of the filename object `filename`.
    fn filename(&mut self, filename: Value) -> Rc<str> {
        if let Some(found) = self.by_object.get(&filename.to_bits()) {
            return Rc::clone(found);
        }
        self.text.clear();
        match Gc::<Str>::downcast(filename) {
            Some(text) => {
                let _ = write!(self.text, "{}", *text);
            }
            None => self.text.push_str("<unknown>"),
        }
        let interned = if let Some(found) = self.filenames.get(self.text.as_str()) {
            Rc::clone(found)
        } else {
            let made: Rc<str> = Rc::from(self.text.as_str());
            self.filenames.insert(Rc::clone(&made));
            made
        };
        self.by_object
            .insert(filename.to_bits(), Rc::clone(&interned));
        interned
    }

    /// The traceback of the published Python frames.
    fn capture(&mut self) -> Rc<Traceback> {
        // SAFETY: `th` is the runtime's thread state, which lives as long as the runtime that
        // installed this state; the two published words are plain reads.
        let (mut base, mut pc) = unsafe { ((*self.th).base, (*self.th).pc) };
        if pc.is_null() {
            return Rc::clone(&self.unknown);
        }
        let mut frames = Vec::new();
        let mut total = 0;
        while total < MAX_NFRAME {
            // SAFETY: `base` is the published frame or a caller reached through its header.
            let function = unsafe { frame::header(base, FUNC_SLOT) };
            let Some(function) = Gc::<Function>::exact(function) else {
                break;
            };
            total += 1;
            if frames.len() < self.limit {
                let code = function.code();
                let line = code
                    .offset_of(pc)
                    .map_or(0, |offset| code.location(offset).line);
                let filename = self.filename(code.filename());
                frames.push(Frame { filename, line });
            }
            // SAFETY: as above.
            match unsafe { frame::caller_of(base) } {
                Some((caller, caller_pc)) => (base, pc) = (caller, caller_pc),
                None => break,
            }
        }
        if frames.is_empty() {
            return Rc::clone(&self.unknown);
        }
        let traceback = Traceback {
            frames: frames.into_boxed_slice(),
            total,
        };
        if let Some(found) = self.tracebacks.get(&traceback) {
            return Rc::clone(found);
        }
        let made = Rc::new(traceback);
        self.tracebacks.insert(Rc::clone(&made));
        made
    }

    /// Records a block (replacing a trace at the same key).
    fn add(&mut self, key: (u32, usize), size: usize) {
        let traceback = self.capture();
        if let Some(previous) = self.traces.insert(key, Trace { size, traceback }) {
            self.current -= previous.size;
        }
        self.current += size;
        self.peak = self.peak.max(self.current);
    }

    /// Forgets a block; whether it was traced.
    fn remove(&mut self, key: (u32, usize)) -> bool {
        match self.traces.remove(&key) {
            Some(trace) => {
                self.current -= trace.size;
                true
            }
            None => false,
        }
    }
}

/// The observer's allocation report.
fn allocated(object: NonNull<GcHeader>, size: usize) {
    STATE.with(|state| {
        if let Ok(mut state) = state.try_borrow_mut()
            && let Some(state) = state.as_mut()
        {
            state.add((DEFAULT_DOMAIN, object.addr().get()), size);
        }
    });
}

/// The observer's death report.
fn freed(object: NonNull<GcHeader>) {
    STATE.with(|state| {
        if let Ok(mut state) = state.try_borrow_mut()
            && let Some(state) = state.as_mut()
        {
            state.remove((DEFAULT_DOMAIN, object.addr().get()));
        }
    });
}

const OBSERVER: AllocObserver = AllocObserver { allocated, freed };

/// Runs `f` on the tracing state, if tracing.
fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    STATE.with(|state| state.borrow_mut().as_mut().map(f))
}

/// `tracemalloc.start(nframe)`: starts tracing (traces from now on) or, already tracing,
/// changes the frame limit for new traces.
pub fn start(rt: &mut Rt, limit: usize) {
    let th = &raw const rt.th;
    let started = STATE.with(|state| {
        let mut state = state.borrow_mut();
        if let Some(state) = state.as_mut() {
            state.limit = limit;
            false
        } else {
            *state = Some(State::new(th, limit));
            true
        }
    });
    if started {
        rt.heap_mut().set_alloc_observer(Some(OBSERVER));
    }
}

/// `tracemalloc.stop()`: stops tracing and forgets every trace.
pub fn stop(rt: &mut Rt) {
    rt.heap_mut().set_alloc_observer(None);
    let state = STATE.with(|state| state.borrow_mut().take());
    drop(state);
}

/// Whether allocations are being traced.
pub fn is_tracing() -> bool {
    STATE.with(|state| state.borrow().is_some())
}

/// `tracemalloc.clear_traces()`: forgets every trace and zeroes current and peak.
pub fn clear_traces() {
    with_state(|state| {
        state.traces.clear();
        state
            .tracebacks
            .retain(|traceback| Rc::ptr_eq(traceback, &state.unknown));
        state.current = 0;
        state.peak = 0;
    });
}

/// `(current, peak)` traced bytes; zeros when not tracing.
pub fn traced_memory() -> (usize, usize) {
    with_state(|state| (state.current, state.peak)).unwrap_or((0, 0))
}

/// `tracemalloc.reset_peak()`: the peak becomes the current size.
pub fn reset_peak() {
    with_state(|state| state.peak = state.current);
}

/// `tracemalloc.get_tracemalloc_memory()`: the bytes the trace tables use.
pub fn memory_usage() -> usize {
    with_state(|state| {
        let entry = size_of::<((u32, usize), Trace)>() + size_of::<u64>();
        let traces = state.traces.capacity() * entry;
        let tracebacks: usize = state
            .tracebacks
            .iter()
            .map(|traceback| {
                size_of::<Traceback>()
                    + 2 * size_of::<usize>()
                    + traceback.frames.len() * size_of::<Frame>()
            })
            .sum();
        let filenames: usize = state
            .filenames
            .iter()
            .map(|name| name.len() + 2 * size_of::<usize>())
            .sum();
        let by_object = state.by_object.capacity() * (size_of::<u64>() + size_of::<Rc<str>>());
        size_of::<State>() + traces + tracebacks + filenames + by_object
    })
    .unwrap_or(0)
}

/// Every trace as `(domain, size, traceback)`; empty when not tracing.
pub fn traces() -> Vec<(u32, usize, Rc<Traceback>)> {
    with_state(|state| {
        state
            .traces
            .iter()
            .map(|(&(domain, _), trace)| (domain, trace.size, Rc::clone(&trace.traceback)))
            .collect()
    })
    .unwrap_or_default()
}

/// The traceback of the Python object `value` if its allocation was traced.
pub fn object_traceback(value: Value) -> Option<Rc<Traceback>> {
    let object = objects::object_of(value)?;
    with_state(|state| {
        state
            .traces
            .get(&(DEFAULT_DOMAIN, object.addr().get()))
            .map(|trace| Rc::clone(&trace.traceback))
    })
    .flatten()
}

/// Records a successful `PyMem_Raw*` allocation, resize or free in domain 0. A zero address
/// means absent. Failed allocations and resizes must not call this hook.
pub fn raw_block(old: usize, new: usize, size: usize) {
    // The RAW allocator can run on a native thread without an interpreter or after its
    // thread-local destructors. Only trace allocations on the active tracing thread.
    let _ = STATE.try_with(|state| {
        if let Ok(mut state) = state.try_borrow_mut()
            && let Some(state) = state.as_mut()
        {
            if old != 0 && old != new {
                state.remove((DEFAULT_DOMAIN, old));
            }
            if new != 0 {
                state.add((DEFAULT_DOMAIN, new), size);
            }
        }
    });
}

/// `PyTraceMalloc_Track`: traces `size` bytes at `ptr` in `domain` with the current
/// traceback (replacing a trace there); false when not tracing.
pub fn track(domain: u32, ptr: usize, size: usize) -> bool {
    with_state(|state| state.add((domain, ptr), size)).is_some()
}

/// `PyTraceMalloc_Untrack`: forgets the trace at `ptr` in `domain`; false when not tracing.
pub fn untrack(domain: u32, ptr: usize) -> bool {
    with_state(|state| {
        state.remove((domain, ptr));
    })
    .is_some()
}
