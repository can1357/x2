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
/// The pause past which a minor that kept most of what it examined stops the budget's
/// growth: its survivors are marked once at any budget, so a longer interval concentrates
/// the same marking rather than adding to it.
const SURVIVING_TARGET: Duration = Duration::from_millis(24);
/// How far past `max_budget_bytes` the budget may grow while minors keep most of what they
/// examine ([`Nursery::limit`]).
const SURVIVING_BUDGET_FACTOR: usize = 4;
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
    /// Bytes the last automatic major left live.
    live: usize,
    /// Whether the latest byte-paced minor kept more than half of the young bytes it
    /// examined: the budget may then pass the ceiling ([`Self::limit`]).
    surviving: bool,
    promoted_since_major: usize,
    /// Young bytes the automatic minors since the last major examined.
    examined_since_major: usize,
    fieldless_survivors: usize,
    /// Whether recent byte-paced minors had enough fieldless survivors to age them.
    pub(super) age_leaves: bool,
    /// Consecutive samples that freed at least half of their young bytes.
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
            live: 0,
            surviving: false,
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
        let freed = census.freed_bytes;
        let young = census.promoted_bytes + census.retained_bytes + freed;
        let surviving = young != 0 && freed < young.div_ceil(2);
        if young != 0 && !surviving && self.surviving {
            self.surviving = false;
            self.bytes = self.bytes.min(self.ceiling);
        }
        self.pause_ceiling = if surviving {
            // A minor that keeps most of what it examines marks the same survivors at any
            // budget: half the budget would repeat the marking sooner, not shorten it, so a
            // long pause only stops the growth.
            if pause > SURVIVING_TARGET { self.bytes } else { usize::MAX }
        } else if pause > MINOR_TARGET {
            (self.bytes / 2).max(self.minimum)
        } else if pause > MINOR_TARGET / 2 {
            // Hysteresis avoids shrinking on a near-target sample or doubling just because
            // a pause was slightly under target.
            self.bytes
        } else {
            self.maximum
        };
        if self.bytes > self.pause_ceiling {
            self.bytes = self.pause_ceiling;
            self.streak = 0;
            return;
        }
        if young == 0 {
            return;
        }
        if surviving {
            // The survivors are marked once whatever the budget, and those that die before
            // a later minor are then never marked: 50k pending async calls that settle
            // after the burst took four minors promoting 585k objects, one promoting 358k
            // with the budget held to 64 MiB, and none at the live heap's size.
            self.surviving = true;
            self.grow();
            return;
        }
        // Every minor pays its root scan and sweep whatever survives: fewer scans.
        self.streak += 1;
        if self.streak == 2 {
            self.grow();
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
        self.live = live;
        self.bytes = self.bytes.min(self.limit());
    }

    /// The largest budget growth may reach: the ceiling, or while minors keep most of what
    /// they examine the live heap's size (JSC's eden for a small heap is as large, and a
    /// burst of retained objects no larger than that is then never marked young), within
    /// [`SURVIVING_BUDGET_FACTOR`] times the maximum. Such a nursery holds mostly live
    /// objects, so it adds less garbage to the peak than a quarter of the live heap that
    /// mostly dies. Twice the live heap cost binary_trees 1.7% of its instructions.
    fn limit(&self) -> usize {
        if self.surviving {
            let reach = self.maximum.saturating_mul(SURVIVING_BUDGET_FACTOR);
            self.ceiling.max(self.live.min(reach))
        } else {
            self.ceiling
        }
    }

    fn grow(&mut self) {
        self.bytes = self.bytes.saturating_mul(2).min(self.limit()).min(self.pause_ceiling);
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
        sample(&mut nursery, 25, 0, 75);
        assert_eq!(nursery.bytes, 2 * DEFAULT_BUDGET);
        for _ in 0..12 {
            sample(&mut nursery, 25, 0, 75);
        }
        assert_eq!(nursery.bytes, DEFAULT_MAX_BUDGET);
    }

    #[test]
    fn mostly_surviving_minors_double_the_budget_up_to_the_live_heap_and_fall_back() {
        let mut nursery = Nursery::new(DEFAULT_BUDGET, DEFAULT_MAX_BUDGET);
        nursery.set_ceiling(32 << 20, 0);
        sample(&mut nursery, 51, 0, 49);
        assert_eq!(nursery.bytes, 2 * DEFAULT_BUDGET, "at once");
        let census = Census { promoted_bytes: 75, freed_bytes: 25, ..Census::default() };
        nursery.after_minor(&census, super::SURVIVING_TARGET * 2);
        assert_eq!(nursery.bytes, 2 * DEFAULT_BUDGET, "a long pause stops the growth, no more");
        for _ in 0..8 {
            sample(&mut nursery, 100, 0, 0);
        }
        assert_eq!(nursery.bytes, 32 << 20, "the live heap, past the 8 MiB ceiling");
        nursery.after_minor(&census, super::MINOR_TARGET * 2);
        assert_eq!(nursery.bytes, 32 << 20, "half the budget would mark the same sooner");
        nursery.set_ceiling(16 << 20, 0);
        assert_eq!(nursery.bytes, 16 << 20, "the live heap shrank");
        nursery.set_ceiling(1 << 30, 0);
        for _ in 0..8 {
            sample(&mut nursery, 100, 0, 0);
        }
        assert_eq!(nursery.bytes, 4 * DEFAULT_MAX_BUDGET, "never past four times the maximum");
        nursery.set_ceiling(16 << 20, 0);
        sample(&mut nursery, 50, 0, 50);
        assert_eq!(nursery.bytes, super::SMALL_HEAP_CEILING, "half died: back to the ceiling");
        sample(&mut nursery, 0, 10, 90);
        assert_eq!(nursery.bytes, super::SMALL_HEAP_CEILING, "few survivors cannot pass it");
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
        nursery.note_promotions(DEFAULT_BUDGET - 1);
        major_sample(&mut nursery, DEFAULT_BUDGET);
        assert_eq!(nursery.bytes, DEFAULT_BUDGET, "too few promotions");
        nursery.note_promotions(DEFAULT_BUDGET);
        nursery.after_major(None);
        major_sample(&mut nursery, DEFAULT_BUDGET);
        assert_eq!(
            nursery.bytes, DEFAULT_BUDGET,
            "forced sweep reset the sample"
        );
        nursery.note_promotions(DEFAULT_BUDGET);
        major_sample(&mut nursery, DEFAULT_BUDGET / 2 - 1);
        assert_eq!(nursery.bytes, DEFAULT_BUDGET, "mostly retained promotions");
        nursery.note_promotions(DEFAULT_BUDGET);
        major_sample(&mut nursery, DEFAULT_BUDGET / 2);
        assert_eq!(nursery.bytes, 2 * DEFAULT_BUDGET);
    }
}
