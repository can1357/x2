//! Automatic nursery sizing from the bytes minor and major sweeps see.

use core::time::Duration;

use crate::arena::Census;

pub(super) const DEFAULT_BUDGET: usize = 2 << 20;
/// Default ceiling before a major measures live heap size or sustained promotion churn.
/// The nursery's unswept garbage is part of `heapUsed`: a small program keeps a small
/// budget, but not a budget shorter than one render frame. A streaming TUI promoted about
/// 17% of its allocation at 4 MiB; at 6 MiB most objects died young at the same average
/// `heapUsed`.
const SMALL_HEAP_CEILING: usize = 6 << 20;
pub(super) const DEFAULT_MAX_BUDGET: usize = 64 << 20;
/// Old bytes below which no major starts (unless the starting nursery is larger). Above it,
/// the growth policy alone paces majors; the floor only spares a small, growing old heap from
/// majors that would find little garbage.
pub(super) const MAJOR_FLOOR: usize = 16 << 20;
/// Automatic majors in a row freeing under an eighth of the old bytes that the collector
/// counts ([`super::Heap::major_limit`]): each after the first doubles the major growth, so
/// at the default 50% a cycle then starts at up to three times what the last major left,
/// while minors keep most young bytes.
pub(super) const MAJOR_BACKOFF_LIMIT: u32 = 3;
/// Minors in a row whose survivors are under an eighth of the young bytes they examined
/// that end a startup floor ([`super::Heap::set_startup_major_floor`]).
pub(super) const STARTUP_QUIET_MINORS: u32 = 16;
const MINOR_TARGET: Duration = Duration::from_millis(12);
/// Age fieldless arena survivors only when they are common: the 256K string ring kept
/// 46–70% of candidates alive, but the 1K ring kept less than 1%, too few to replay owners.
const AGING_SURVIVAL_DIVISOR: usize = 8;

pub(super) struct Nursery {
    pub(super) bytes: usize,
    minimum: usize,
    maximum: usize,
    ceiling: usize,
    /// Largest budget consistent with the latest byte-paced minor's measured pause.
    pause_ceiling: usize,
    promoted_since_major: usize,
    /// Young bytes the automatic minors since the last major examined.
    examined_since_major: usize,
    fieldless_survivors: usize,
    /// Whether recent byte-paced minors had enough fieldless survivors to age them.
    pub(super) age_leaves: bool,
    /// Consecutive samples that freed at least an eighth of their young bytes.
    streak: u8,
}

impl Nursery {
    pub(super) fn new(minimum: usize, maximum: usize) -> Self {
        Self {
            bytes: minimum,
            minimum,
            maximum: maximum.max(minimum),
            ceiling: maximum.min(SMALL_HEAP_CEILING).max(minimum),
            pause_ceiling: maximum.max(minimum),
            promoted_since_major: 0,
            examined_since_major: 0,
            fieldless_survivors: 0,
            age_leaves: false,
            streak: 0,
        }
    }

    /// Samples must fill the nursery with heap allocations, not just hit the object or
    /// external-memory cap, or consist largely of one pending allocation.
    pub(super) const fn byte_paced(&self, allocated: u64, external: u64, pending: usize) -> bool {
        self.minimum < self.maximum
            && allocated >= (self.bytes / 2) as u64
            && pending < self.bytes
            && allocated.saturating_add(external).saturating_add(pending as u64) > self.bytes as u64
    }

    /// Track actual old-space growth from every automatic minor, even if external
    /// allocations helped trigger it. Such an interval cannot train the byte-rate
    /// heuristic, but the next major's old deaths still include these promotions.
    pub(super) const fn note_promotions(&mut self, promoted: usize) {
        self.promoted_since_major = self.promoted_since_major.saturating_add(promoted);
    }

    /// Counts the young bytes an automatic minor examined: what it promoted, kept young
    /// and freed.
    pub(super) const fn note_examined(&mut self, young: usize) {
        self.examined_since_major = self.examined_since_major.saturating_add(young);
    }

    /// Whether the old generation grew since the last major because the minors kept most
    /// of what they examined (at least half its bytes): a retained structure being built,
    /// not short-lived objects promoted early.
    pub(super) const fn old_growth_survives(&self) -> bool {
        self.promoted_since_major != 0
            && self.promoted_since_major >= self.examined_since_major.div_ceil(2)
    }

    /// Accounts for fieldless arena objects that ordinary marking reached in this minor.
    pub(super) const fn note_fieldless(&mut self, survivors: usize) {
        self.fieldless_survivors += survivors;
    }

    /// Updates age eligibility on byte-paced minors; forced collections cannot train it.
    pub(super) fn sample_aging(&mut self, candidates: usize, byte_paced: bool) {
        let fieldless = core::mem::take(&mut self.fieldless_survivors);
        if byte_paced && candidates != 0 {
            // Hysteresis keeps a near-threshold workload from switching arms every minor.
            let divisor = AGING_SURVIVAL_DIVISOR * if self.age_leaves { 2 } else { 1 };
            self.age_leaves = fieldless >= candidates.div_ceil(divisor);
        }
    }

    /// Resizes the budget after a byte-paced minor that took `pause`.
    ///
    /// Growth reads byte counts only, so identical runs collect on identical schedules;
    /// the pause can only take budget away.
    pub(super) fn after_minor(&mut self, census: &Census, pause: Duration) {
        // Hysteresis avoids shrinking on a near-target sample or doubling just because a
        // pause was slightly under target.
        self.pause_ceiling = if pause > MINOR_TARGET {
            (self.bytes / 2).max(self.minimum)
        } else if pause > MINOR_TARGET / 2 {
            self.bytes
        } else {
            self.maximum
        };
        if self.bytes > self.pause_ceiling {
            self.bytes = self.pause_ceiling;
            self.streak = 0;
            return;
        }
        let freed = census.freed_bytes;
        let young = census.promoted_bytes + census.retained_bytes + freed;
        if young == 0 {
            return;
        }
        // Every minor pays its root scan and sweep whatever survives, and mixed survival
        // can mean premature promotion: both argue for fewer scans. Require actual
        // garbage; delaying a scan of an almost-live heap won't help.
        if freed >= young.div_ceil(8) {
            self.streak += 1;
            if self.streak == 2 {
                self.grow();
            }
        } else {
            self.streak = 0;
        }
    }

    /// Train on old deaths, not deaths among allocations made during marking. Holding
    /// onto one more nursery can prevent promotion of the objects the major just freed.
    pub(super) fn after_major(&mut self, sample: Option<&Census>) {
        let promoted = core::mem::take(&mut self.promoted_since_major);
        self.examined_since_major = 0;
        let Some(census) = sample else { return };
        let freed = census.freed_old_bytes;
        // Raise the small-heap ceiling only after the collector has exhausted it and
        // measured at least that much churn. A small nursery or a long-lived graph
        // that just died is not itself a reason to raise the limit.
        let churn = promoted.min(freed);
        let credit = if self.bytes >= SMALL_HEAP_CEILING && churn >= SMALL_HEAP_CEILING {
            churn
        } else {
            0
        };
        self.set_ceiling(census.bytes, credit);
        if promoted >= self.bytes && freed >= promoted.div_ceil(2) {
            self.grow();
        }
    }

    /// A large surviving heap or measured promotion churn can amortize longer nursery
    /// intervals. Spikes in allocations or external memory are not evidence of either.
    fn set_ceiling(&mut self, live: usize, churn: usize) {
        self.ceiling = SMALL_HEAP_CEILING
            .saturating_add(churn)
            .max(live / 4)
            .min(self.maximum)
            .max(self.minimum);
        self.bytes = self.bytes.min(self.ceiling);
    }

    fn grow(&mut self) {
        self.bytes = self.bytes.saturating_mul(2).min(self.ceiling).min(self.pause_ceiling);
        self.streak = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::{Census, DEFAULT_BUDGET, DEFAULT_MAX_BUDGET, Nursery};

    fn adaptive() -> Nursery {
        let mut nursery = Nursery::new(DEFAULT_BUDGET, DEFAULT_MAX_BUDGET);
        nursery.set_ceiling(DEFAULT_MAX_BUDGET * 4, 0);
        nursery
    }

    #[test]
    fn large_nursery_needs_a_large_live_heap_and_contracts_after_a_spike() {
        let mut nursery = Nursery::new(DEFAULT_BUDGET, DEFAULT_MAX_BUDGET);
        for _ in 0..8 { nursery.grow(); }
        assert_eq!(nursery.bytes, super::SMALL_HEAP_CEILING, "no major measured the live heap");
        nursery.set_ceiling(32 << 20, 0);
        for _ in 0..8 { nursery.grow(); }
        assert_eq!(nursery.bytes, 8 << 20, "a quarter of the live heap");
        nursery.set_ceiling(128 << 20, 0);
        nursery.grow();
        nursery.grow();
        assert_eq!(nursery.bytes, 32 << 20);
        nursery.set_ceiling(12 << 20, 0);
        assert_eq!(nursery.bytes, super::SMALL_HEAP_CEILING);
    }

    #[test]
    fn aging_requires_a_byte_paced_sample_with_many_fieldless_survivors() {
        let mut nursery = adaptive();
        nursery.note_fieldless(120);
        nursery.sample_aging(120, false);
        nursery.sample_aging(120, true);
        assert!(!nursery.age_leaves, "forced collections cannot enable aging");
        nursery.note_fieldless(14);
        nursery.sample_aging(120, true);
        assert!(!nursery.age_leaves);
        nursery.note_fieldless(15);
        nursery.sample_aging(120, true);
        assert!(nursery.age_leaves);
        nursery.note_fieldless(8);
        nursery.sample_aging(120, true);
        assert!(nursery.age_leaves, "avoid flapping near the activation threshold");
        nursery.note_fieldless(7);
        nursery.sample_aging(120, true);
        assert!(!nursery.age_leaves, "stop when the survivor pressure ends");
    }

    fn major_sample(nursery: &mut Nursery, freed: usize) {
        nursery.after_major(Some(&Census {
            bytes: DEFAULT_MAX_BUDGET * 4,
            freed_old_bytes: freed,
            ..Census::default()
        }));
    }

    #[test]
    fn old_churn_funds_a_larger_nursery_until_it_stops() {
        let mut nursery = Nursery::new(DEFAULT_BUDGET, DEFAULT_MAX_BUDGET);
        let cap = super::SMALL_HEAP_CEILING;
        let census = Census {
            bytes: 12 << 20,
            freed_old_bytes: 2 * cap,
            ..Census::default()
        };
        nursery.note_promotions(2 * cap);
        nursery.after_major(Some(&census));
        nursery.grow();
        nursery.grow();
        nursery.grow();
        assert_eq!(nursery.bytes, cap, "a small nursery earns no credit");
        nursery.note_promotions(2 * cap);
        nursery.after_major(Some(&census));
        assert_eq!(nursery.bytes, 2 * cap);
        nursery.after_major(Some(&census));
        assert_eq!(nursery.bytes, cap, "old deaths alone do not justify growth");
    }

    fn sample(nursery: &mut Nursery, promoted: usize, rescued: usize, freed: usize) {
        nursery.note_promotions(promoted);
        nursery.after_minor(&Census {
            promoted_bytes: promoted,
            retained_bytes: rescued,
            freed_bytes: freed,
            ..Census::default()
        }, super::Duration::ZERO);
    }

    #[test]
    fn externally_paced_minors_contribute_promotions_without_training_survival() {
        let mut nursery = adaptive();
        nursery.note_promotions(DEFAULT_BUDGET);
        assert_eq!(nursery.bytes, DEFAULT_BUDGET);
        major_sample(&mut nursery, DEFAULT_BUDGET);
        assert_eq!(nursery.bytes, 2 * DEFAULT_BUDGET);
    }

    #[test]
    fn samples_only_heap_byte_paced_minors_and_never_a_fixed_nursery() {
        let fixed = Nursery::new(DEFAULT_BUDGET, DEFAULT_BUDGET);
        assert!(!fixed.byte_paced(DEFAULT_BUDGET as u64, 0, 16));
        let nursery = adaptive();
        assert!(!nursery.byte_paced(DEFAULT_BUDGET as u64 - 16, 0, 16));
        assert!(!nursery.byte_paced(16, 0, DEFAULT_BUDGET));
        assert!(!nursery.byte_paced((DEFAULT_BUDGET / 2 - 1) as u64, DEFAULT_BUDGET as u64, 16));
        assert!(nursery.byte_paced(DEFAULT_BUDGET as u64 - 15, 0, 16));
        assert!(nursery.byte_paced((DEFAULT_BUDGET / 2) as u64, (DEFAULT_BUDGET / 2) as u64, 16));
    }

    #[test]
    fn persistent_mixed_survival_doubles_the_budget_up_to_the_cap() {
        let mut nursery = adaptive();
        sample(&mut nursery, 25, 0, 75);
        assert_eq!(nursery.bytes, DEFAULT_BUDGET);
        sample(&mut nursery, 100, 0, 0);
        sample(&mut nursery, 25, 0, 75);
        assert_eq!(nursery.bytes, DEFAULT_BUDGET, "streak was interrupted");
        sample(&mut nursery, 25, 0, 75);
        assert_eq!(nursery.bytes, 2 * DEFAULT_BUDGET);
        for _ in 0..12 {
            sample(&mut nursery, 25, 0, 75);
        }
        assert_eq!(nursery.bytes, DEFAULT_MAX_BUDGET);
    }

    #[test]
    fn an_eighth_of_garbage_grows_but_near_total_survival_alone_does_not() {
        let mut nursery = adaptive();
        for _ in 0..4 {
            sample(&mut nursery, 100, 0, 0);
        }
        assert_eq!(nursery.bytes, DEFAULT_BUDGET);
        sample(&mut nursery, 88, 0, 12);
        sample(&mut nursery, 88, 0, 12);
        assert_eq!(nursery.bytes, DEFAULT_BUDGET, "less than an eighth died");
        sample(&mut nursery, 87, 0, 13);
        sample(&mut nursery, 87, 0, 13);
        assert_eq!(nursery.bytes, 2 * DEFAULT_BUDGET);
        sample(&mut nursery, 0, 0, 100);
        sample(&mut nursery, 0, 10, 90);
        assert_eq!(nursery.bytes, 4 * DEFAULT_BUDGET, "few survivors still pay the scan and sweep");
    }

    #[test]
    fn a_long_pause_overrides_churn_until_a_short_sample_allows_growth() {
        let mut nursery = adaptive();
        nursery.grow();
        nursery.grow();
        let census = Census { promoted_bytes: 25, freed_bytes: 75, ..Census::default() };
        nursery.after_minor(&census, super::MINOR_TARGET * 2);
        assert_eq!(nursery.bytes, 2 * DEFAULT_BUDGET);
        nursery.note_promotions(nursery.bytes);
        let promoted = nursery.bytes;
        major_sample(&mut nursery, promoted);
        assert_eq!(nursery.bytes, 2 * DEFAULT_BUDGET, "major cannot undo the pause limit");
        nursery.after_minor(&census, super::MINOR_TARGET);
        nursery.after_minor(&census, super::MINOR_TARGET);
        assert_eq!(nursery.bytes, 2 * DEFAULT_BUDGET);
        sample(&mut nursery, 25, 0, 75);
        sample(&mut nursery, 25, 0, 75);
        assert_eq!(nursery.bytes, 4 * DEFAULT_BUDGET);
    }

    #[test]
    fn majors_only_grow_on_substantial_old_deaths_since_the_previous_major() {
        let mut nursery = adaptive();
        sample(&mut nursery, DEFAULT_BUDGET - 1, 0, 0);
        major_sample(&mut nursery, DEFAULT_BUDGET);
        assert_eq!(nursery.bytes, DEFAULT_BUDGET, "too few promotions");
        sample(&mut nursery, DEFAULT_BUDGET, 0, 0);
        nursery.after_major(None);
        major_sample(&mut nursery, DEFAULT_BUDGET);
        assert_eq!(
            nursery.bytes, DEFAULT_BUDGET,
            "forced sweep reset the sample"
        );
        sample(&mut nursery, DEFAULT_BUDGET, 0, 0);
        major_sample(&mut nursery, DEFAULT_BUDGET / 2 - 1);
        assert_eq!(nursery.bytes, DEFAULT_BUDGET, "mostly retained promotions");
        sample(&mut nursery, DEFAULT_BUDGET, 0, 0);
        major_sample(&mut nursery, DEFAULT_BUDGET / 2);
        assert_eq!(nursery.bytes, 2 * DEFAULT_BUDGET);
    }
}
