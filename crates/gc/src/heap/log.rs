//! The per-generation log of past collections that `_remote_debugging.get_gc_stats` reports
//! (CPython 3.15's `struct gc_stats`): fixed rings of running totals, one record written at
//! the end of every collection, always on and never allocating.
//!
//! Minor collections are generation 0; a major collection is generation 2, or the generation
//! the embedder names for an explicit collection ([`super::Heap::set_major_generation`]).

use core::time::Duration;

/// Records kept for generation 0 (CPython's `GC_YOUNG_STATS_SIZE`).
pub const YOUNG_RECORDS: usize = 11;
/// Records kept for each of generations 1 and 2 (CPython's `GC_OLD_STATS_SIZE`).
pub const OLD_RECORDS: usize = 3;

/// One generation's running totals as of one of its collections (CPython's
/// `gc_generation_stats`); an unused slot is all zero.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CollectionRecord {
    /// [`perf_counter_ns`] when the collection started.
    pub ts_start: i64,
    /// [`perf_counter_ns`] when the collection finished.
    pub ts_stop: i64,
    /// Collections of the generation so far.
    pub collections: u64,
    /// Objects they freed.
    pub collected: u64,
    /// Objects they found uncollectable: always 0 for this collector.
    pub uncollectable: u64,
    /// Objects they examined (the `candidates` of `gc.get_stats()`).
    pub candidates: u64,
    /// Live objects when this collection started.
    pub heap_size: u64,
    /// Seconds they took.
    pub duration: f64,
}

/// What one collection did, as [`CollectionLog::record`] adds it to its generation's totals.
pub(super) struct Collection {
    /// [`perf_counter_ns`] at its end.
    pub ts_stop: i64,
    /// How long it took (a major's marking slices included).
    pub duration: Duration,
    /// Objects it freed.
    pub collected: u64,
    /// Objects it examined.
    pub candidates: u64,
    /// Live objects when it started.
    pub heap_size: u64,
}

/// The rings of [`CollectionRecord`]s: generation 0's and those of generations 1 and 2.
#[derive(Clone, Copy, Debug, Default)]
pub struct CollectionLog {
    young: [CollectionRecord; YOUNG_RECORDS],
    young_index: usize,
    old: [[CollectionRecord; OLD_RECORDS]; 2],
    old_index: [usize; 2],
}

impl CollectionLog {
    /// The records of `generation` (0, 1 or 2) in slot order, unused slots included, as
    /// CPython reports them; empty for any other generation.
    pub const fn records(&self, generation: usize) -> &[CollectionRecord] {
        match generation {
            0 => &self.young,
            1 | 2 => &self.old[generation - 1],
            _ => &[],
        }
    }

    /// Adds `collection` to `generation`'s totals in the ring's next slot (CPython's
    /// `add_stats`).
    pub(super) fn record(&mut self, generation: usize, collection: &Collection) {
        let (slots, index): (&mut [CollectionRecord], &mut usize) = match generation {
            0 => (&mut self.young, &mut self.young_index),
            1 | 2 => (
                &mut self.old[generation - 1],
                &mut self.old_index[generation - 1],
            ),
            _ => return,
        };
        let previous = slots[*index];
        *index = (*index + 1) % slots.len();
        let nanos = i64::try_from(collection.duration.as_nanos()).unwrap_or(i64::MAX);
        slots[*index] = CollectionRecord {
            ts_start: collection.ts_stop.saturating_sub(nanos),
            ts_stop: collection.ts_stop,
            collections: previous.collections + 1,
            collected: previous.collected + collection.collected,
            uncollectable: previous.uncollectable,
            candidates: previous.candidates + collection.candidates,
            heap_size: collection.heap_size,
            duration: previous.duration + collection.duration.as_secs_f64(),
        };
    }
}

/// The perf-counter clock in nanoseconds, the one `time.perf_counter_ns()` reads:
/// `CLOCK_UPTIME_RAW` on macOS, `CLOCK_MONOTONIC` elsewhere.
pub fn perf_counter_ns() -> i64 {
    #[cfg(target_os = "macos")]
    const CLOCK: libc::clockid_t = libc::CLOCK_UPTIME_RAW;
    #[cfg(not(target_os = "macos"))]
    const CLOCK: libc::clockid_t = libc::CLOCK_MONOTONIC;
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `now` is a valid `timespec` to write; the clock exists on every supported
    // target, so the call cannot fail.
    unsafe { libc::clock_gettime(CLOCK, &raw mut now) };
    now.tv_sec
        .saturating_mul(1_000_000_000)
        .saturating_add(now.tv_nsec)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collection(ts_stop: i64, collected: u64) -> Collection {
        Collection {
            ts_stop,
            duration: Duration::from_nanos(10),
            collected,
            candidates: 5,
            heap_size: 7,
        }
    }

    #[test]
    fn records_accumulate_per_generation_in_rings() {
        let mut log = CollectionLog::default();
        assert_eq!(log.records(0).len(), YOUNG_RECORDS);
        assert_eq!(log.records(2).len(), OLD_RECORDS);
        assert!(log.records(3).is_empty());
        for round in 1..=4 {
            log.record(2, &collection(100 * round, 1));
        }
        let old = log.records(2);
        // Slot 0 is written last: the fourth record wraps around a three-slot ring.
        assert_eq!(old[0].collections, 3);
        assert_eq!(old[1].collections, 4);
        assert_eq!(old[1].collected, 4);
        assert_eq!(old[1].candidates, 20);
        assert_eq!(old[1].ts_stop, 400);
        assert_eq!(old[1].ts_start, 390);
        assert_eq!(old[1].heap_size, 7);
        assert!((old[1].duration - 40e-9).abs() < 1e-15);
        assert_eq!(log.records(0)[1], CollectionRecord::default());
        assert_eq!(log.records(1)[1], CollectionRecord::default());
        log.record(0, &collection(1, 2));
        assert_eq!(log.records(0)[1].collections, 1);
        assert_eq!(log.records(0)[0], CollectionRecord::default());
    }
}
