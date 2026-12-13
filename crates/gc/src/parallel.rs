//! Parallel stop-the-world Green Tea major marking (with large-container edge oblets and
//! intra-span L1 drain) and parallel release-free full sweeping over `GtChunk`s.
//!
//! Follows the stop-the-world parallel design in `docs/contracts/gc.md`:
//! - The GIL owner keeps the mutator stopped for the entire parallel interval.
//! - Workers scan only kinds opted in via [`KindTable::set_parallel_safe`]; non-parallel kinds
//!   (`CObject`, `Native`) are returned to the GIL owner via `serial_defer`.
//! - Workers never write `GcHeader::gc`; young objects discovered during the interval are
//!   returned in `young_to_promote` and promoted serially after all workers join.
//! - Giant edge batches (e.g. a 500k-element `List` or `Dict`) are split into `OBLET_SIZE`
//!   chunks and shared across all workers so huge containers mark in parallel.
//! - A persistent, fork-safe worker pool avoids per-pause OS thread creation overhead, and
//!   `try_lock` falls back cleanly to serial execution if another heap holds the pool.

use alloc::collections::VecDeque;
use core::ptr::{self, NonNull};
use core::sync::atomic::{AtomicIsize, AtomicPtr, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;

use abi::{GcFlags, GcHeader, OpaqueType};

use crate::arena::{Bits, Census, ParallelArenaView};
use crate::kind::KindTable;
use crate::span::{FLAG_QUEUED, GtChunk, GtSpan, ParallelMark};
use crate::trace::Tracer;

extern crate alloc;

/// Minimum queued spans before waking the parallel worker pool (avoids thread-pool spawn
/// overhead on small startup major collections).
pub const PARALLEL_SPAN_THRESHOLD: usize = 96;

/// Minimum pending edges before waking the parallel worker pool for zero-copy oblet marking.
pub const PARALLEL_EDGE_THRESHOLD: usize = 16_384;

/// Number of edges per shared oblet slice when splitting large containers.
const OBLET_SIZE: usize = 4096;

/// Maximum total marking/sweeping threads (main thread + background workers).
const MAX_THREADS: usize = 8;

/// Wrapper allowing `NonNull<GtSpan>` to cross thread boundaries during a STW pause.
#[derive(Clone, Copy)]
struct SendSpan(NonNull<GtSpan>);
// SAFETY: `GtSpan`s are owned by `Arenas` and remain live and pinned for the entire STW pause.
unsafe impl Send for SendSpan {}

/// Wrapper allowing `NonNull<GcHeader>` to cross thread boundaries during a STW pause.
#[derive(Clone, Copy)]
struct SendHeader(NonNull<GcHeader>);
// SAFETY: objects are pinned and immutable for the entire STW pause.
unsafe impl Send for SendHeader {}

/// Wrapper allowing `*mut GtChunk` to cross thread boundaries during a STW parallel sweep.
#[repr(transparent)]
#[derive(Clone, Copy)]
struct SendChunk(*mut GtChunk);
// SAFETY: each chunk index is claimed exclusively by one worker via `AtomicUsize::fetch_add`.
unsafe impl Send for SendChunk {}
// SAFETY: same as `Send`.
unsafe impl Sync for SendChunk {}

/// Work returned by each thread when a parallel marking interval joins.
pub struct ParallelOutcome {
    /// Total fresh objects scanned across all participating threads.
    pub marked: usize,
    /// Young objects whose headers must receive `OLD | WATCH` serially on the GIL thread.
    pub young_to_promote: Vec<NonNull<GcHeader>>,
    /// Objects of non-parallel-safe kinds (`CObject`, `Native`) to trace on the GIL thread.
    pub serial_defer: Vec<NonNull<GcHeader>>,
    /// Medium-arena (`> 512 B`) and large-object edges to drain on the GIL thread.
    pub medium_defer: Vec<NonNull<GcHeader>>,
    /// Remaining Green Tea spans if slice budget expired.
    pub leftover_spans: Vec<NonNull<GtSpan>>,
    /// Remaining un-drained edges if slice budget expired.
    pub leftover_edges: Vec<NonNull<GcHeader>>,
    /// Worker-local tracers carrying ephemeron tables and buffer extents to merge.
    pub tracers: Vec<Tracer>,
}

struct WorkerOutput {
    marked: usize,
    young_to_promote: Vec<SendHeader>,
    serial_defer: Vec<SendHeader>,
    medium_defer: Vec<SendHeader>,
    leftover_spans: Vec<SendSpan>,
    leftover_edges: Vec<SendHeader>,
    tracer: Tracer,
}

struct SharedQueueState {
    spans: VecDeque<SendSpan>,
    oblets: VecDeque<Vec<SendHeader>>,
    active: usize,
    done: bool,
}

struct MarkJob {
    arenas: ParallelArenaView,
    kinds: *const KindTable,
    initial_edges: *const NonNull<GcHeader>,
    initial_edges_len: usize,
    next_initial_edge: AtomicUsize,
    record_extents: bool,
    has_budget: bool,
    budget: AtomicIsize,
    total_threads: usize,
    idle_threads: AtomicUsize,
    queue: Mutex<SharedQueueState>,
    work_cv: Condvar,
    results: Mutex<Vec<WorkerOutput>>,
}

struct SweepJob {
    chunks: *const SendChunk,
    len: usize,
    next: AtomicUsize,
    out: *mut (Census, u32),
}

#[expect(
    clippy::large_enum_variant,
    reason = "stack-allocated once per STW parallel pause; boxing adds heap churn"
)]
enum PoolJob {
    Mark(MarkJob),
    Sweep(SweepJob),
}

// SAFETY: `PoolJob` lives on the coordinator's stack only while the coordinator blocks until
// `PoolInner::workers_remaining == 0`. All shared pointers are disjoint or atomic.
unsafe impl Sync for PoolJob {}

struct PoolInner {
    lock: Mutex<u64>,
    cv: Condvar,
    job: AtomicPtr<PoolJob>,
    workers_remaining: AtomicUsize,
    done_lock: Mutex<()>,
    done_cv: Condvar,
}

struct Pool {
    pid: u32,
    bg_workers: usize,
    inner: Arc<PoolInner>,
}

static POOL: Mutex<Option<Pool>> = Mutex::new(None);

fn desired_bg_workers() -> usize {
    let cpus = thread::available_parallelism().map_or(1, core::num::NonZeroUsize::get);
    cpus.min(MAX_THREADS).saturating_sub(1)
}

fn spawn_pool(bg_workers: usize) -> Pool {
    let inner = Arc::new(PoolInner {
        lock: Mutex::new(0),
        cv: Condvar::new(),
        job: AtomicPtr::new(ptr::null_mut()),
        workers_remaining: AtomicUsize::new(0),
        done_lock: Mutex::new(()),
        done_cv: Condvar::new(),
    });
    let mut spawned = 0;
    for idx in 0..bg_workers {
        let shared = Arc::clone(&inner);
        let builder = thread::Builder::new().name(format!("x2-gc-{idx}"));
        if builder.spawn(move || worker_main(&shared)).is_ok() {
            spawned += 1;
        }
    }
    Pool {
        pid: std::process::id(),
        bg_workers: spawned,
        inner,
    }
}

fn worker_main(inner: &PoolInner) {
    let mut seen_gen = 0_u64;
    loop {
        let guard = inner.lock.lock().unwrap_or_else(PoisonError::into_inner);
        let guard = inner
            .cv
            .wait_while(guard, |g| *g == seen_gen)
            .unwrap_or_else(PoisonError::into_inner);
        seen_gen = *guard;
        drop(guard);

        let job_ptr = inner.job.load(Ordering::Acquire);
        if !job_ptr.is_null() {
            // SAFETY: `job_ptr` stays live on the coordinator's stack until
            // `inner.workers_remaining` reaches 0 below.
            match unsafe { &*job_ptr } {
                PoolJob::Mark(job) => {
                    let output = run_mark_worker(job);
                    let mut results = job.results.lock().unwrap_or_else(PoisonError::into_inner);
                    results.push(output);
                }
                PoolJob::Sweep(job) => {
                    run_sweep_worker(job);
                }
            }
        }
        if inner.workers_remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
            let _done = inner.done_lock.lock().unwrap_or_else(PoisonError::into_inner);
            inner.done_cv.notify_one();
        }
    }
}

fn run_sweep_worker(job: &SweepJob) {
    const BATCH: usize = 4;
    loop {
        let start = job.next.fetch_add(BATCH, Ordering::Relaxed);
        if start >= job.len {
            break;
        }
        let end = (start + BATCH).min(job.len);
        for i in start..end {
            // SAFETY: index `i` is exclusively claimed by this worker; `chunks[i]` is a
            // distinct release-free `GtChunk` and `out[i]` is its disjoint result slot.
            unsafe {
                let gt_ptr = (*job.chunks.add(i)).0;
                let res = (*gt_ptr).sweep_full_release_free();
                job.out.add(i).write(res);
            }
        }
    }
}

fn run_mark_worker(job: &MarkJob) -> WorkerOutput {
    let mut local_spans: VecDeque<SendSpan> = VecDeque::with_capacity(64);
    let mut local_tracer = Tracer::new();
    local_tracer.record_buffer_extents(job.record_extents);
    local_tracer.begin_shared_owner_dedup();
    let mut last_types = [ptr::null_mut::<OpaqueType>(); 32];
    let mut last_leaf_type = ptr::null_mut::<OpaqueType>();
    let mut young_to_promote = Vec::new();
    let mut serial_defer = Vec::new();
    let mut medium_defer = Vec::new();
    let mut total_marked = 0_usize;
    // SAFETY: `kinds` is immutable for the STW interval.
    let kinds = unsafe { &*job.kinds };

    loop {
        if job.has_budget && job.budget.load(Ordering::Relaxed) <= 0 {
            break;
        }

        if local_spans.is_empty() {
            // Lock-free, zero-copy oblet slice from the coordinator's initial edge buffer.
            if job.initial_edges_len != 0 {
                let start = job.next_initial_edge.fetch_add(OBLET_SIZE, Ordering::Relaxed);
                if start < job.initial_edges_len {
                    let end = (start + OBLET_SIZE).min(job.initial_edges_len);
                    // SAFETY: `initial_edges[start..end]` is immutable during the STW interval.
                    let slice = unsafe {
                        core::slice::from_raw_parts(job.initial_edges.add(start), end - start)
                    };
                    let mut oblet_marked = 0_usize;
                    for &target in slice {
                        match job.arenas.mark_gt_parallel(target.addr().get()) {
                            None => medium_defer.push(SendHeader(target)),
                            Some(ParallelMark::AlreadySeen | ParallelMark::MarkedOnly) => {}
                            Some(ParallelMark::NoscanOld) => {
                                oblet_marked += 1;
                            }
                            Some(ParallelMark::NoscanYoung) => {
                                oblet_marked += 1;
                                young_to_promote.push(SendHeader(target));
                            }
                            Some(ParallelMark::EnqueueSpan(sp)) => {
                                local_spans.push_back(SendSpan(sp));
                            }
                        }
                    }
                    total_marked += oblet_marked;
                    if job.has_budget && oblet_marked != 0 {
                        let prev_budget = job
                            .budget
                            .fetch_sub(oblet_marked as isize, Ordering::Relaxed);
                        if prev_budget <= oblet_marked as isize {
                            let mut state = job.queue.lock().unwrap_or_else(PoisonError::into_inner);
                            state.done = true;
                            job.work_cv.notify_all();
                            break;
                        }
                    }
                    continue;
                }
            }

            let mut oblet: Option<Vec<SendHeader>> = None;
            {
                let mut state = job.queue.lock().unwrap_or_else(PoisonError::into_inner);
                loop {
                    if state.done || (job.has_budget && job.budget.load(Ordering::Relaxed) <= 0) {
                        state.done = true;
                        job.work_cv.notify_all();
                        break;
                    }
                    if let Some(edges) = state.oblets.pop_front() {
                        oblet = Some(edges);
                        break;
                    }
                    if !state.spans.is_empty() {
                        let take = (state.spans.len() / job.total_threads).clamp(1, 16);
                        for _ in 0..take {
                            if let Some(sp) = state.spans.pop_front() {
                                local_spans.push_back(sp);
                            }
                        }
                        break;
                    }
                    state.active -= 1;
                    if state.active == 0 {
                        state.done = true;
                        job.work_cv.notify_all();
                        break;
                    }
                    job.idle_threads.fetch_add(1, Ordering::Relaxed);
                    state = job
                        .work_cv
                        .wait_while(state, |s| !s.done && s.spans.is_empty() && s.oblets.is_empty())
                        .unwrap_or_else(PoisonError::into_inner);
                    job.idle_threads.fetch_sub(1, Ordering::Relaxed);
                    if state.done {
                        break;
                    }
                    state.active += 1;
                }
            }

            if let Some(edges) = oblet {
                let mut oblet_marked = 0_usize;
                for SendHeader(target) in edges {
                    match job.arenas.mark_gt_parallel(target.addr().get()) {
                        None => medium_defer.push(SendHeader(target)),
                        Some(ParallelMark::AlreadySeen | ParallelMark::MarkedOnly) => {}
                        Some(ParallelMark::NoscanOld) => {
                            oblet_marked += 1;
                        }
                        Some(ParallelMark::NoscanYoung) => {
                            oblet_marked += 1;
                            young_to_promote.push(SendHeader(target));
                        }
                        Some(ParallelMark::EnqueueSpan(sp)) => {
                            local_spans.push_back(SendSpan(sp));
                        }
                    }
                }
                total_marked += oblet_marked;
                if job.has_budget && oblet_marked != 0 {
                    let prev_budget = job
                        .budget
                        .fetch_sub(oblet_marked as isize, Ordering::Relaxed);
                    if prev_budget <= oblet_marked as isize {
                        let mut state = job.queue.lock().unwrap_or_else(PoisonError::into_inner);
                        state.done = true;
                        job.work_cv.notify_all();
                        break;
                    }
                }
                continue;
            }

            if local_spans.is_empty() {
                break;
            }
        }

        let SendSpan(span_ptr) = local_spans.pop_front().expect("non-empty local_spans");
        // SAFETY: `span_ptr` points into a live `GtChunk` owned by `Arenas`.
        let span = unsafe { span_ptr.as_ref() };
        let words = span.word_count();
        let sub = span.sub_index();
        let chunk = span.chunk_ref();
        let base = span.base();
        let slot_size = span.slot_size();
        let mut span_marked = 0_usize;

        // Clear `FLAG_QUEUED` with `SeqCst` BEFORE reading `seen` (pairs with `mark_seen_parallel`).
        span.flags.fetch_and(!FLAG_QUEUED, Ordering::SeqCst);

        for word in 0..words {
            let seen = chunk.seen[sub][word].load(Ordering::SeqCst);
            let scanned = chunk.scanned[sub][word].load(Ordering::Relaxed);
            let delta = seen & !scanned;
            if delta == 0 {
                continue;
            }
            let prev = chunk.scanned[sub][word].fetch_or(delta, Ordering::AcqRel);
            let claimed = delta & !prev;
            if claimed == 0 {
                continue;
            }
            let old_bits = chunk.old[sub][word];
            for bit_idx in Bits(claimed) {
                let bit = 1_u64 << bit_idx;
                let slot = word * 64 + bit_idx;
                // SAFETY: `slot < slot_count` inside this span's `8 KiB` memory.
                let obj = unsafe { base.add(slot * slot_size) }.cast::<GcHeader>();
                span_marked += 1;
                if (old_bits & bit) == 0 {
                    young_to_promote.push(SendHeader(obj));
                }
                // SAFETY: allocated live object; immutable during STW parallel marking.
                let header = unsafe { obj.as_ref() };
                let ty = header.ty();
                let fieldless = header.flags().contains(GcFlags::NO_FIELDS);
                if fieldless {
                    if ty != last_leaf_type {
                        local_tracer.object(ty);
                        last_leaf_type = ty;
                    }
                    continue;
                }
                let kind = header.kind();
                let type_slot = kind as usize & (last_types.len() - 1);
                let last = &mut last_types[type_slot];
                if ty != *last {
                    local_tracer.object(ty);
                    *last = ty;
                }
                if let Some(trace_fn) = kinds.parallel_trace(kind) {
                    // SAFETY: kind opted into concurrent read-only STW parallel tracing.
                    unsafe { trace_fn(obj, &mut local_tracer) };
                } else if kinds.has_trace(kind) {
                    serial_defer.push(SendHeader(obj));
                }
            }
        }

        // If tracing a huge container emitted a giant edge batch (e.g. 500k-element List),
        // split excess edges into `OBLET_SIZE` chunks and share them with peer workers.
        if local_tracer.pending_mut().len() >= OBLET_SIZE * 2 {
            let pending = local_tracer.pending_mut();
            let mut donated = Vec::new();
            while pending.len() >= OBLET_SIZE * 2 {
                let split = pending.len() - OBLET_SIZE;
                let chunk_edges: Vec<SendHeader> = pending.drain(split..).map(SendHeader).collect();
                donated.push(chunk_edges);
            }
            if !donated.is_empty() {
                let mut state = job.queue.lock().unwrap_or_else(PoisonError::into_inner);
                state.oblets.extend(donated);
                if !state.done {
                    job.work_cv.notify_all();
                }
            }
        }

        // Drain our remaining emitted edges into `GtChunk` atomic bitmaps (Go Green Tea FIFO).
        while let Some(target) = local_tracer.pop() {
            match job.arenas.mark_gt_parallel(target.addr().get()) {
                None => medium_defer.push(SendHeader(target)),
                Some(ParallelMark::AlreadySeen | ParallelMark::MarkedOnly) => {}
                Some(ParallelMark::NoscanOld) => {
                    span_marked += 1;
                }
                Some(ParallelMark::NoscanYoung) => {
                    span_marked += 1;
                    young_to_promote.push(SendHeader(target));
                }
                Some(ParallelMark::EnqueueSpan(sp)) => {
                    local_spans.push_back(SendSpan(sp));
                }
            }
        }

        total_marked += span_marked;
        if job.has_budget && span_marked != 0 {
            let prev_budget = job
                .budget
                .fetch_sub(span_marked as isize, Ordering::Relaxed);
            if prev_budget <= span_marked as isize {
                let mut state = job.queue.lock().unwrap_or_else(PoisonError::into_inner);
                state.done = true;
                job.work_cv.notify_all();
                break;
            }
        }

        // Donate half our local spans only when at least one peer thread is parked idle.
        if local_spans.len() >= 4 && job.idle_threads.load(Ordering::Relaxed) > 0 {
            let donate = local_spans.len() / 2;
            let mut state = job.queue.lock().unwrap_or_else(PoisonError::into_inner);
            if !state.done {
                for _ in 0..donate {
                    if let Some(sp) = local_spans.pop_back() {
                        state.spans.push_back(sp);
                    }
                }
                job.work_cv.notify_all();
            }
        }
    }

    let leftover_edges: Vec<SendHeader> = local_tracer
        .pending_mut()
        .drain(..)
        .map(SendHeader)
        .collect();
    local_tracer.end_shared_owner_dedup();
    WorkerOutput {
        marked: total_marked,
        young_to_promote,
        serial_defer,
        medium_defer,
        leftover_spans: local_spans.into_iter().collect(),
        leftover_edges,
        tracer: local_tracer,
    }
}

/// Runs parallel STW Green Tea major marking across `initial_spans` and `initial_edges`,
/// returning `None` if no background workers are available or another heap holds the pool.
pub fn mark_parallel(
    arenas: ParallelArenaView,
    kinds: &KindTable,
    initial_spans: &mut VecDeque<NonNull<GtSpan>>,
    initial_edges: &mut Vec<NonNull<GcHeader>>,
    record_extents: bool,
    budget: usize,
) -> Option<ParallelOutcome> {
    let bg_wanted = desired_bg_workers();
    if bg_wanted == 0 {
        return None;
    }
    let Ok(mut pool_guard) = POOL.try_lock() else {
        return None;
    };
    let pid = std::process::id();
    let needs_init = match pool_guard.as_ref() {
        Some(p) => p.pid != pid,
        None => true,
    };
    if needs_init {
        *pool_guard = Some(spawn_pool(bg_wanted));
    }
    let pool = pool_guard.as_ref().expect("initialized pool");
    if pool.bg_workers == 0 {
        return None;
    }

    let bg = pool.bg_workers;
    let total_threads = bg + 1;
    let spans: VecDeque<SendSpan> = initial_spans.drain(..).map(SendSpan).collect();
    let has_budget = budget < usize::MAX;
    let job = PoolJob::Mark(MarkJob {
        arenas,
        kinds: ptr::from_ref(kinds),
        initial_edges: initial_edges.as_ptr(),
        initial_edges_len: initial_edges.len(),
        next_initial_edge: AtomicUsize::new(0),
        record_extents,
        has_budget,
        budget: AtomicIsize::new(budget.min(isize::MAX as usize) as isize),
        total_threads,
        idle_threads: AtomicUsize::new(0),
        queue: Mutex::new(SharedQueueState {
            spans,
            oblets: VecDeque::new(),
            active: total_threads,
            done: false,
        }),
        work_cv: Condvar::new(),
        results: Mutex::new(Vec::with_capacity(total_threads)),
    });

    pool.inner.workers_remaining.store(bg, Ordering::Release);
    pool.inner
        .job
        .store(ptr::from_ref(&job).cast_mut(), Ordering::Release);
    {
        let mut generation = pool.inner.lock.lock().unwrap_or_else(PoisonError::into_inner);
        *generation = generation.wrapping_add(1);
        pool.inner.cv.notify_all();
    }

    let PoolJob::Mark(ref mark_job) = job else {
        unreachable!()
    };
    let main_out = run_mark_worker(mark_job);

    {
        let guard = pool
            .inner
            .done_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let _guard = pool
            .inner
            .done_cv
            .wait_while(guard, |()| {
                pool.inner.workers_remaining.load(Ordering::Acquire) != 0
            })
            .unwrap_or_else(PoisonError::into_inner);
    }
    pool.inner.job.store(ptr::null_mut(), Ordering::Release);
    drop(pool_guard);

    let PoolJob::Mark(mark_job) = job else {
        unreachable!()
    };
    let consumed = mark_job
        .next_initial_edge
        .load(Ordering::Relaxed)
        .min(initial_edges.len());
    initial_edges.drain(..consumed);

    let mut outcome = ParallelOutcome {
        marked: main_out.marked,
        young_to_promote: main_out.young_to_promote.into_iter().map(|h| h.0).collect(),
        serial_defer: main_out.serial_defer.into_iter().map(|h| h.0).collect(),
        medium_defer: main_out.medium_defer.into_iter().map(|h| h.0).collect(),
        leftover_spans: main_out.leftover_spans.into_iter().map(|s| s.0).collect(),
        leftover_edges: main_out.leftover_edges.into_iter().map(|h| h.0).collect(),
        tracers: vec![main_out.tracer],
    };

    let worker_results = mark_job
        .results
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    for out in worker_results {
        outcome.marked += out.marked;
        outcome
            .young_to_promote
            .extend(out.young_to_promote.into_iter().map(|h| h.0));
        outcome
            .serial_defer
            .extend(out.serial_defer.into_iter().map(|h| h.0));
        outcome
            .medium_defer
            .extend(out.medium_defer.into_iter().map(|h| h.0));
        outcome
            .leftover_spans
            .extend(out.leftover_spans.into_iter().map(|s| s.0));
        outcome
            .leftover_edges
            .extend(out.leftover_edges.into_iter().map(|h| h.0));
        outcome.tracers.push(out.tracer);
    }
    let shared_leftover = mark_job
        .queue
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    outcome
        .leftover_spans
        .extend(shared_leftover.spans.into_iter().map(|s| s.0));
    for oblet in shared_leftover.oblets {
        outcome.leftover_edges.extend(oblet.into_iter().map(|h| h.0));
    }

    Some(outcome)
}

/// Sweeps release-free `GtChunk`s in parallel across the worker pool; falls back to serial
/// sweep if no background workers are available or another heap holds the pool.
pub fn sweep_gt_chunks_parallel(chunks: &[*mut GtChunk]) -> Vec<(Census, u32)> {
    let bg_wanted = desired_bg_workers();
    let Ok(mut pool_guard) = POOL.try_lock() else {
        return chunks
            .iter()
            .map(|&gt_ptr| {
                // SAFETY: disjoint live `GtChunk`.
                unsafe { (*gt_ptr).sweep_full_release_free() }
            })
            .collect();
    };
    if bg_wanted == 0 {
        drop(pool_guard);
        return chunks
            .iter()
            .map(|&gt_ptr| {
                // SAFETY: disjoint live `GtChunk`.
                unsafe { (*gt_ptr).sweep_full_release_free() }
            })
            .collect();
    }
    let pid = std::process::id();
    let needs_init = match pool_guard.as_ref() {
        Some(p) => p.pid != pid,
        None => true,
    };
    // Avoid spawning OS threads solely to sweep a small heap; reuse an already-warm pool
    // starting at 24 chunks (~6 MiB) and spawn cold only for >= 96 chunks (~24 MiB).
    if needs_init && chunks.len() < 96 {
        drop(pool_guard);
        return chunks
            .iter()
            .map(|&gt_ptr| {
                // SAFETY: disjoint live `GtChunk`.
                unsafe { (*gt_ptr).sweep_full_release_free() }
            })
            .collect();
    }
    if needs_init {
        *pool_guard = Some(spawn_pool(bg_wanted));
    }
    let pool = pool_guard.as_ref().expect("initialized pool");
    if pool.bg_workers == 0 {
        drop(pool_guard);
        return chunks
            .iter()
            .map(|&gt_ptr| {
                // SAFETY: disjoint live `GtChunk`.
                unsafe { (*gt_ptr).sweep_full_release_free() }
            })
            .collect();
    }

    let bg = pool.bg_workers;
    let mut results = vec![(Census::default(), 0_u32); chunks.len()];
    let job = PoolJob::Sweep(SweepJob {
        chunks: chunks.as_ptr().cast::<SendChunk>(),
        len: chunks.len(),
        next: AtomicUsize::new(0),
        out: results.as_mut_ptr(),
    });

    pool.inner.workers_remaining.store(bg, Ordering::Release);
    pool.inner
        .job
        .store(ptr::from_ref(&job).cast_mut(), Ordering::Release);
    {
        let mut generation = pool.inner.lock.lock().unwrap_or_else(PoisonError::into_inner);
        *generation = generation.wrapping_add(1);
        pool.inner.cv.notify_all();
    }

    let PoolJob::Sweep(ref sweep_job) = job else {
        unreachable!()
    };
    run_sweep_worker(sweep_job);

    {
        let guard = pool
            .inner
            .done_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let _guard = pool
            .inner
            .done_cv
            .wait_while(guard, |()| {
                pool.inner.workers_remaining.load(Ordering::Acquire) != 0
            })
            .unwrap_or_else(PoisonError::into_inner);
    }
    pool.inner.job.store(ptr::null_mut(), Ordering::Release);
    drop(pool_guard);
    results
}
