//! Automatic nursery sizing from the bytes minor and major sweeps see.

use crate::arena::Census;

pub(super) const DEFAULT_BUDGET: usize = 2 << 20;
// Only churn-driven adaptation reaches this ceiling; the starting budget stays small.
pub(super) const DEFAULT_MAX_BUDGET: usize = 16 << 20;
pub(super) const MAJOR_FLOOR: usize = 32 << 20;

pub(super) struct Nursery {
    pub(super) bytes: usize,
    minimum: usize,
    maximum: usize,
    promoted_since_major: usize,
    /// Positive for consecutive high-survival samples, negative for low ones.
    streak: i8,
}

impl Nursery {
    pub(super) fn new(minimum: usize, maximum: usize) -> Self {
        Self {
            bytes: minimum,
            minimum,
            maximum: maximum.max(minimum),
            promoted_since_major: 0,
            streak: 0,
        }
    }

    /// Samples must fill the nursery with heap allocations, not just hit the object or
    /// external-memory cap, or consist largely of one pending allocation.
    pub(super) const fn byte_paced(&self, allocated: u64, pending: usize) -> bool {
        self.minimum < self.maximum
            && allocated >= (self.bytes / 2) as u64
            && pending < self.bytes
            && allocated.saturating_add(pending as u64) > self.bytes as u64
    }

    pub(super) fn after_minor(&mut self, census: &Census, costly: bool) {
        let (promoted, freed) = (census.promoted_bytes, census.freed_bytes);
        let surviving = promoted + census.retained_bytes;
        let young = surviving + freed;
        if young == 0 {
            return;
        }
        self.promoted_since_major = self.promoted_since_major.saturating_add(promoted);
        let eighth = young.div_ceil(8);
        if (promoted >= eighth || costly) && freed >= eighth {
            // Mixed survival can mean premature promotion. Even with few survivors the
            // root scan and sweep have a fixed cost: don't shrink a busy allocator's
            // nursery while minor pauses are consuming its execution time. Require actual
            // garbage in either case; delaying a scan of an almost-live heap won't help.
            self.streak = self.streak.max(0) + 1;
            if self.streak == 2 {
                self.grow();
            }
        } else if surviving < eighth {
            self.streak = self.streak.min(0) - 1;
            if self.streak == -16 {
                self.bytes = (self.bytes / 2).max(self.minimum);
                self.streak = 0;
            }
        } else {
            self.streak = 0;
        }
    }

    /// Use old deaths as a proxy for premature promotions, not deaths among the young
    /// allocations made during marking. No per-object promotion epoch is needed.
    pub(super) fn after_major(&mut self, freed_old_bytes: Option<usize>) {
        let promoted = core::mem::take(&mut self.promoted_since_major);
        if let Some(freed) = freed_old_bytes
            && promoted != 0
            && promoted >= self.bytes
            && freed >= promoted.div_ceil(2)
        {
            self.grow();
        }
    }

    fn grow(&mut self) {
        self.bytes = self.bytes.saturating_mul(2).min(self.maximum);
        self.streak = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::{Census, DEFAULT_BUDGET, DEFAULT_MAX_BUDGET, Nursery};

    fn adaptive() -> Nursery {
        Nursery::new(DEFAULT_BUDGET, DEFAULT_MAX_BUDGET)
    }

    fn sample(nursery: &mut Nursery, promoted: usize, rescued: usize, freed: usize) {
        nursery.after_minor(&Census {
            promoted_bytes: promoted,
            retained_bytes: rescued,
            freed_bytes: freed,
            ..Census::default()
        }, false);
    }

    #[test]
    fn samples_only_heap_byte_paced_minors_and_never_a_fixed_nursery() {
        let fixed = Nursery::new(DEFAULT_BUDGET, DEFAULT_BUDGET);
        assert!(!fixed.byte_paced(DEFAULT_BUDGET as u64, 16));
        let nursery = adaptive();
        assert!(!nursery.byte_paced(DEFAULT_BUDGET as u64 - 16, 16));
        assert!(!nursery.byte_paced(16, DEFAULT_BUDGET));
        assert!(!nursery.byte_paced((DEFAULT_BUDGET / 2 - 1) as u64, DEFAULT_BUDGET - 1));
        assert!(nursery.byte_paced(DEFAULT_BUDGET as u64 - 15, 16));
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
        for _ in 0..8 {
            sample(&mut nursery, 25, 0, 75);
        }
        assert_eq!(nursery.bytes, DEFAULT_MAX_BUDGET);
    }

    #[test]
    fn mixed_churn_grows_but_near_total_survival_alone_does_not() {
        let mut nursery = adaptive();
        for _ in 0..4 {
            sample(&mut nursery, 100, 0, 0);
        }
        assert_eq!(nursery.bytes, DEFAULT_BUDGET);
        sample(&mut nursery, 12, 0, 88);
        sample(&mut nursery, 12, 0, 88);
        assert_eq!(nursery.bytes, DEFAULT_BUDGET);
        sample(&mut nursery, 13, 0, 87);
        sample(&mut nursery, 13, 0, 87);
        assert_eq!(nursery.bytes, 2 * DEFAULT_BUDGET);
    }

    #[test]
    fn costly_minor_pauses_grow_only_a_churning_nursery() {
        let mut nursery = adaptive();
        let mut sample = Census { promoted_bytes: 100, ..Census::default() };
        for _ in 0..3 {
            nursery.after_minor(&sample, true);
        }
        assert_eq!(nursery.bytes, DEFAULT_BUDGET);
        sample.promoted_bytes = 0;
        sample.freed_bytes = 100;
        nursery.after_minor(&sample, true);
        nursery.after_minor(&sample, true);
        assert_eq!(nursery.bytes, 2 * DEFAULT_BUDGET);
    }

    #[test]
    fn only_sustained_low_survival_shrinks_and_never_below_the_start() {
        let mut nursery = adaptive();
        nursery.grow();
        nursery.grow();
        nursery.grow();
        for _ in 0..15 {
            sample(&mut nursery, 0, 0, 80);
        }
        assert_eq!(nursery.bytes, DEFAULT_MAX_BUDGET);
        sample(&mut nursery, 0, 10, 70);
        sample(&mut nursery, 0, 0, 80);
        assert_eq!(nursery.bytes, DEFAULT_MAX_BUDGET, "rescued bytes survived");
        for _ in 0..15 {
            sample(&mut nursery, 0, 0, 80);
        }
        assert_eq!(nursery.bytes, DEFAULT_MAX_BUDGET / 2);
        for _ in 0..32 {
            sample(&mut nursery, 0, 0, 80);
        }
        assert_eq!(nursery.bytes, DEFAULT_BUDGET);
    }

    #[test]
    fn majors_only_grow_on_substantial_old_deaths_since_the_previous_major() {
        let mut nursery = adaptive();
        sample(&mut nursery, DEFAULT_BUDGET - 1, 0, 0);
        nursery.after_major(Some(DEFAULT_BUDGET));
        assert_eq!(nursery.bytes, DEFAULT_BUDGET, "too few promotions");
        sample(&mut nursery, DEFAULT_BUDGET, 0, 0);
        nursery.after_major(None);
        nursery.after_major(Some(DEFAULT_BUDGET));
        assert_eq!(
            nursery.bytes, DEFAULT_BUDGET,
            "forced sweep reset the sample"
        );
        sample(&mut nursery, DEFAULT_BUDGET, 0, 0);
        nursery.after_major(Some(DEFAULT_BUDGET / 2 - 1));
        assert_eq!(nursery.bytes, DEFAULT_BUDGET, "mostly retained promotions");
        sample(&mut nursery, DEFAULT_BUDGET, 0, 0);
        nursery.after_major(Some(DEFAULT_BUDGET / 2));
        assert_eq!(nursery.bytes, 2 * DEFAULT_BUDGET);
    }
}
