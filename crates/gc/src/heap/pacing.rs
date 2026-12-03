//! Automatic nursery sizing from the bytes minor and major sweeps see.

use core::mem;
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
/// Promoted bytes below which a major neither confirms nor refutes premature promotion
/// ([`Nursery::after_major`]).
const PREMATURE_FLOOR: usize = 4 << 20;
/// Age fieldless arena survivors only when they are common: the 256K string ring kept
/// 46–70% of candidates alive, but the 1K ring kept less than 1%, too few to replay owners.
const AGING_SURVIVAL_DIVISOR: usize = 8;
/// Turn's-end checks in a row, after turns under half the turn-sized budget, that end it
/// ([`Nursery::turn_ended`]).
const TURN_FLOOR_TURNS: u8 = 4;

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
    /// The budget that holds a whole event-loop turn ([`Self::turn_ended`]), or zero: a
    /// floor under the ceiling.
    turn: usize,
    /// Turns in a row under half of `turn` or `head`.
    small_turns: u8,
    /// The budget that holds the burst a turn too long to hold opens with
    /// ([`Self::turn_ended`]), or zero: a floor under the ceiling, as `turn`.
    head: usize,
    /// The premature bytes `head` counts on: the measure, less what the pauses and the
    /// majors that found nothing promoted took from it ([`Self::after_major`]).
    head_burst: usize,
    /// Whether the next sample is a turn's first minor, the one `head` is for.
    armed: bool,
    /// Whether a first minor at the whole measure still kept most: the burst outlasts any
    /// budget the nursery may have, until a major measures more premature bytes.
    head_failed: bool,
    /// Bytes the minors promoted that the next major found dead again, as the latest
    /// majors measured them: a burst this long would have died young in a nursery that
    /// much larger ([`Self::limit`]).
    premature: usize,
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
            turn: 0,
            small_turns: 0,
            head: 0,
            head_burst: 0,
            armed: false,
            head_failed: false,
            premature: 0,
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
        if mem::take(&mut self.armed) && young != 0 {
            if !surviving {
                // The turn's opening burst died in the nursery. A long pause halves what
                // the next turn's first minor may hold.
                if pause > MINOR_TARGET {
                    self.head_burst /= 2;
                }
            } else if self.head_burst < self.premature {
                // A shrunken budget ended inside the burst: back to the whole measure.
                self.head_burst = self.premature;
            } else {
                self.head = 0;
                self.head_failed = true;
            }
        }
        if young != 0 && !surviving && self.surviving {
            self.surviving = false;
            self.bytes = self.bytes.min(self.ceiling.max(self.turn).max(self.head));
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
            // A turn-sized budget may pass the maximum: its minor runs at the turn's end.
            // So may the budget of a turn's first minor, which is as large already.
            self.maximum.max(self.turn).max(self.head)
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
            if self.premature == 0 {
                self.grow();
            } else {
                // Majors found such survivors dead: doubling would promote the rest of
                // the burst piecemeal, so the budget goes to what holds it at once.
                self.bytes = self.bytes.max(self.limit()).min(self.pause_ceiling);
                self.streak = 0;
            }
            return;
        }
        // Every minor pays its root scan and sweep whatever survives: fewer scans.
        self.streak += 1;
        if self.streak == 2 {
            self.grow();
        }
    }

    /// Notes the size of the event-loop turn that just ended. `kept` is whether a budget
    /// minor inside it kept most of what it examined: the budget ran out inside the turn's
    /// burst, whose objects die by the turn's end, where a collection frees them unmarked.
    /// The nursery then holds such a turn whole (its bytes and an eighth) as a floor under
    /// the ceiling, when that fits the live bytes plus the premature promotions the majors
    /// measured ([`Self::limit`]'s surviving reach). [`TURN_FLOOR_TURNS`] turn's-end checks
    /// in a row after turns under half the floor end it.
    ///
    /// A longer turn cannot be held, but the burst it opens with can, when majors found
    /// what its minors kept dead: the floor is then that reach itself, the live bytes plus
    /// the measure, so the turn's first minor comes after the burst died (pi's fan-out with
    /// a handler: a 576 MiB turn whose first 65 to 80 MiB hold 50k pending updates; a first
    /// minor at 30, 48 or 64 MiB promoted 21, 34 or 44 MiB of them, one at 80 MiB or later
    /// 0.6 MiB). The floor follows the live bytes and the measure at every turn's end. A
    /// first minor that still keeps most restores a shrunken measure, and at the whole
    /// measure ends the floor until a major measures more: no budget the nursery may have
    /// holds that burst, and the next turn starts at half the ceiling, where its first
    /// minor promotes less of it. A first minor past the pause target halves the share.
    pub(super) fn turn_ended(&mut self, turn: usize, kept: bool) {
        if self.minimum >= self.maximum {
            return;
        }
        let reach = self.maximum.saturating_mul(SURVIVING_BUDGET_FACTOR);
        if kept {
            let cap = self.live.saturating_add(self.premature).min(reach);
            let wanted = turn.saturating_add(turn / 8);
            if wanted > cap {
                self.turn = 0;
                if self.head == 0 && self.premature != 0 && !self.head_failed {
                    // Majors found what such minors kept dead: the next turn's first
                    // minor waits for the burst to die.
                    self.head = cap;
                    self.head_burst = self.premature;
                    self.small_turns = 0;
                } else if self.head == 0 && turn > self.bytes {
                    // No budget the nursery may have holds the burst: the next turn's first
                    // minor finds it live, and promotes less of it at half the ceiling. The
                    // samples inside the turn grow the budget back.
                    self.bytes = self.bytes.min((self.ceiling / 2).max(self.minimum));
                }
            } else if wanted > self.turn {
                self.turn = wanted;
                self.small_turns = 0;
                if self.head != 0 {
                    // The turns fit again: the turn-sized budget replaces the first minor's.
                    self.head = 0;
                    self.armed = false;
                    self.bytes = self.bytes.min(self.limit());
                }
                if wanted > self.bytes {
                    self.bytes = wanted;
                    self.streak = 0;
                }
            }
        } else if self.turn != 0 || self.head != 0 {
            if turn < self.turn.max(self.head) / 2 {
                self.small_turns += 1;
                if self.small_turns == TURN_FLOOR_TURNS {
                    self.turn = 0;
                    self.head = 0;
                    self.armed = false;
                    self.bytes = self.bytes.min(self.limit());
                }
            } else {
                self.small_turns = 0;
            }
        }
        if self.head != 0 {
            // The live bytes and the measure as they are now: the budget follows both down.
            let head = self.live.saturating_add(self.head_burst).min(reach);
            let shrank = head < self.head;
            self.head = head;
            self.armed = true;
            if head > self.bytes {
                self.bytes = head;
                self.streak = 0;
            } else if shrank {
                self.bytes = self.bytes.min(self.limit());
            }
        }
    }

    /// Drops the turn-sized budget: the program's turns are small again.
    pub(super) fn leave_bursts(&mut self) {
        self.head_failed = false;
        if self.turn != 0 || self.head != 0 {
            self.turn = 0;
            self.head = 0;
            self.armed = false;
            self.small_turns = 0;
            let limit = self.limit();
            if self.bytes > limit {
                self.bytes = limit;
            }
        }
    }

    /// Trains on the old deaths a major found, not deaths among allocations made during
    /// marking. Holding onto one more nursery can prevent promotion of the objects the
    /// major just freed.
    ///
    /// Every major, `automatic` or explicit, measures premature promotion: when at least
    /// half of the bytes the minors promoted since the previous major are dead already
    /// (in old bytes freed), the minors promoted garbage, and the largest such amount is
    /// remembered; a major that finds most of them live halves it. One after fewer than
    /// [`PREMATURE_FLOOR`] promoted bytes says nothing, and a smaller amount does not
    /// replace a larger: a nursery that holds the burst promotes little or none of it. An explicit major also refreshes the live size (the sizes
    /// below train on automatic cycles only: an explicit collection runs wherever the
    /// program asks, not where the limit put it).
    pub(super) fn after_major(&mut self, census: &Census, automatic: bool) {
        let promoted = core::mem::take(&mut self.promoted_since_major);
        self.examined_since_major = 0;
        let freed = census.freed_old_bytes;
        if promoted >= PREMATURE_FLOOR {
            let before = self.premature;
            self.premature = if freed >= promoted.div_ceil(2) {
                self.premature.max(promoted.min(freed))
            } else {
                self.premature / 2
            };
            if self.premature > before {
                self.head_failed = false;
            }
            self.head_burst = self.head_burst.min(self.premature);
        } else if automatic && self.head != 0 {
            // Nothing says the burst is still there: a nursery that holds it promotes as
            // little as one that has none to hold. The budget gives an eighth of the
            // measure back per such major, and a first minor that then keeps most again
            // restores the whole.
            self.head_burst -= self.head_burst / 8;
        }
        if self.head != 0 && self.head_burst < PREMATURE_FLOOR {
            self.head = 0;
            self.armed = false;
            self.bytes = self.bytes.min(self.limit());
        }
        if !automatic {
            self.live = census.bytes;
            return;
        }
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
    /// burst of retained objects no larger than that is then never marked young) plus the
    /// premature promotions the latest majors measured, less what the minors promoted
    /// since the last major (that part of the burst is old already, so old and young
    /// bytes together stay within twice the live size plus the measure), within
    /// [`SURVIVING_BUDGET_FACTOR`] times the maximum. Such a nursery holds mostly live
    /// objects, so it adds less garbage to the peak than a quarter of the live heap that
    /// mostly dies. Twice the live heap cost binary_trees 1.7% of its instructions.
    fn limit(&self) -> usize {
        let limit = if self.surviving {
            let reach = self.maximum.saturating_mul(SURVIVING_BUDGET_FACTOR);
            let burst = self.premature.saturating_sub(self.promoted_since_major);
            self.ceiling.max(self.live.saturating_add(burst).min(reach))
        } else {
            self.ceiling
        };
        limit.max(self.turn).max(self.head)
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
        nursery.after_major(&Census {
            bytes: DEFAULT_MAX_BUDGET * 4,
            freed_old_bytes: freed,
            ..Census::default()
        }, true);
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
        nursery.after_major(&census, true);
        nursery.grow();
        nursery.grow();
        nursery.grow();
        assert_eq!(nursery.bytes, cap, "a small nursery earns no credit");
        nursery.note_promotions(2 * cap);
        nursery.after_major(&census, true);
        assert_eq!(nursery.bytes, 2 * cap);
        nursery.after_major(&census, true);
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

    /// A burst that minors promote and the next major finds dead should have died young.
    #[test]
    fn majors_that_free_what_minors_promoted_let_a_surviving_nursery_hold_the_burst() {
        const MB: usize = 1 << 20;
        let live = 48 * MB;
        let major = |nursery: &mut Nursery, promoted: usize, freed: usize| {
            nursery.note_promotions(promoted);
            nursery.after_major(&Census {
                bytes: live,
                freed_old_bytes: freed,
                ..Census::default()
            }, false);
        };
        // The budget after a minor that frees most, then one that keeps most.
        let burst_budget = |nursery: &mut Nursery, promoted: usize| {
            sample(nursery, 0, 0, 4 * MB);
            nursery.note_promotions(promoted);
            nursery.after_minor(&Census {
                promoted_bytes: 3 * MB,
                freed_bytes: MB,
                ..Census::default()
            }, super::Duration::ZERO);
            nursery.bytes
        };
        let mut nursery = Nursery::new(DEFAULT_BUDGET, DEFAULT_MAX_BUDGET);
        major(&mut nursery, 0, 0);
        assert_eq!(burst_budget(&mut nursery, 3 * MB), 2 * DEFAULT_BUDGET, "doubles");

        major(&mut nursery, 40 * MB, 40 * MB);
        assert_eq!(burst_budget(&mut nursery, 10 * MB), live + 30 * MB, "the rest of the burst");
        // The 10 MB that burst promoted died too: less than the measure, which stays.
        major(&mut nursery, 0, 10 * MB);
        assert_eq!(burst_budget(&mut nursery, 0), live + 40 * MB, "a held burst promotes less");
        major(&mut nursery, MB, 0);
        assert_eq!(burst_budget(&mut nursery, 0), live + 40 * MB, "few promotions say nothing");
        major(&mut nursery, 40 * MB, MB);
        assert_eq!(burst_budget(&mut nursery, 0), live + 20 * MB, "the promotions stayed live");
        major(&mut nursery, 400 * MB, 400 * MB);
        assert_eq!(burst_budget(&mut nursery, 0), 4 * DEFAULT_MAX_BUDGET, "within the reach");
    }

    /// A turn whose burst a budget minor found live is held whole, but only when it fits
    /// the live bytes plus the premature promotions the majors measured.
    #[test]
    fn a_turn_is_held_only_within_the_live_bytes_and_measured_premature_promotion() {
        const MB: usize = 1 << 20;
        let mut nursery = Nursery::new(DEFAULT_BUDGET, DEFAULT_MAX_BUDGET);
        let major = |nursery: &mut Nursery, promoted: usize, freed: usize| {
            nursery.note_promotions(promoted);
            nursery.after_major(&Census {
                bytes: 48 * MB,
                freed_old_bytes: freed,
                ..Census::default()
            }, false);
        };
        major(&mut nursery, 0, 0);
        nursery.turn_ended(64 * MB, true);
        assert_eq!(nursery.bytes, DEFAULT_BUDGET, "no major found promotions dead");
        nursery.turn_ended(40 * MB, true);
        assert_eq!(nursery.bytes, 45 * MB, "within the live bytes: the turn and an eighth");
        major(&mut nursery, 40 * MB, 40 * MB);
        nursery.turn_ended(64 * MB, true);
        assert_eq!(nursery.bytes, 72 * MB);
        nursery.turn_ended(32 * MB, true);
        assert_eq!(nursery.bytes, 72 * MB, "a shorter turn takes nothing away");
        major(&mut nursery, 0, 0);
        assert_eq!(nursery.bytes, 72 * MB, "a major's ceiling leaves the held turn");
        nursery.turn_ended(80 * MB, true);
        assert_eq!(nursery.bytes, 88 * MB, "too long: what holds the burst it opens with");
        nursery.after_major(&Census { bytes: 48 * MB, ..Census::default() }, true);
        assert_eq!(nursery.bytes, 88 * MB, "a major's ceiling leaves that floor too");

        nursery.turn_ended(64 * MB, true);
        assert_eq!(nursery.bytes, 72 * MB);
        for _ in 1..super::TURN_FLOOR_TURNS {
            nursery.turn_ended(MB, false);
        }
        nursery.turn_ended(64 * MB, false);
        for _ in 1..super::TURN_FLOOR_TURNS {
            nursery.turn_ended(MB, false);
        }
        assert_eq!(nursery.bytes, 72 * MB, "a turn of its size keeps the floor");
        nursery.turn_ended(MB, false);
        assert_eq!(nursery.bytes, 12 * MB, "the turns shrank");
        let mut fixed = Nursery::new(DEFAULT_BUDGET, DEFAULT_BUDGET);
        fixed.turn_ended(DEFAULT_BUDGET * 2, true);
        assert_eq!(fixed.bytes, DEFAULT_BUDGET, "a fixed nursery keeps its size");
    }

    const MB: usize = 1 << 20;
    const LIVE: usize = 48 * MB;

    fn major(nursery: &mut Nursery, promoted: usize, freed: usize, automatic: bool) {
        nursery.note_promotions(promoted);
        nursery.after_major(
            &Census { bytes: LIVE, freed_old_bytes: freed, ..Census::default() },
            automatic,
        );
    }

    /// A byte-paced minor's sample; returns the budget it leaves.
    fn minor(nursery: &mut Nursery, promoted: usize, freed: usize, ms: u64) -> usize {
        nursery.after_minor(
            &Census { promoted_bytes: promoted, freed_bytes: freed, ..Census::default() },
            super::Duration::from_millis(ms),
        );
        nursery.bytes
    }

    /// A nursery whose automatic major left [`LIVE`] bytes and whose next major found
    /// 40 MB of promotions dead.
    fn measured() -> Nursery {
        let mut nursery = Nursery::new(DEFAULT_BUDGET, DEFAULT_MAX_BUDGET);
        major(&mut nursery, 0, 0, true);
        assert_eq!(nursery.ceiling, LIVE / 4);
        major(&mut nursery, 40 * MB, 40 * MB, false);
        nursery
    }

    /// A turn too long to hold opens the next one above the burst the majors measured,
    /// every turn, until a first minor shows that no budget holds it.
    #[test]
    fn a_long_turn_opens_the_next_above_its_measured_burst() {
        let mut nursery = Nursery::new(DEFAULT_BUDGET, DEFAULT_MAX_BUDGET);
        major(&mut nursery, 0, 0, true);
        nursery.bytes = 8 * MB;
        nursery.turn_ended(500 * MB, true);
        assert_eq!(nursery.bytes, LIVE / 8, "no major found promotions dead: half the ceiling");

        major(&mut nursery, 40 * MB, 40 * MB, false);
        nursery.turn_ended(500 * MB, true);
        assert_eq!(nursery.bytes, LIVE + 40 * MB, "the live bytes and the measure");
        assert_eq!(minor(&mut nursery, MB, 87 * MB, 1), LIVE + 40 * MB, "the burst died young");
        assert_eq!(minor(&mut nursery, 80 * MB, 8 * MB, 1), LIVE + 40 * MB, "a later minor is not the first");
        assert_eq!(minor(&mut nursery, MB, 87 * MB, 1), LIVE + 40 * MB, "the floor holds");
        nursery.turn_ended(500 * MB, false);
        assert_eq!(nursery.bytes, LIVE + 40 * MB, "every turn's end restores it");

        // The first minor still kept most at the whole measure: nothing holds the burst.
        assert_eq!(minor(&mut nursery, 80 * MB, 8 * MB, 1), LIVE + 40 * MB);
        nursery.turn_ended(500 * MB, true);
        assert_eq!(nursery.bytes, LIVE / 8, "half the ceiling again");
        major(&mut nursery, 30 * MB, 30 * MB, false);
        nursery.turn_ended(500 * MB, true);
        assert_eq!(nursery.bytes, LIVE / 8, "no larger measure, no new attempt");
        major(&mut nursery, 80 * MB, 80 * MB, false);
        nursery.turn_ended(500 * MB, true);
        assert_eq!(nursery.bytes, LIVE + 80 * MB, "a larger burst measured");
    }

    /// What ends or shrinks the budget of a turn's first minor: its pause, majors after
    /// which nothing says the burst is still there, promotions that stayed live, small
    /// turns, and the end of burst mode.
    #[test]
    fn the_first_minor_budget_shrinks_without_evidence_and_restores_on_a_kept_burst() {
        let mut nursery = measured();
        nursery.turn_ended(500 * MB, true);
        minor(&mut nursery, MB, 87 * MB, 13);
        nursery.turn_ended(500 * MB, false);
        assert_eq!(nursery.bytes, LIVE + 20 * MB, "a first minor past the pause target");
        minor(&mut nursery, 60 * MB, 8 * MB, 1);
        nursery.turn_ended(500 * MB, true);
        assert_eq!(nursery.bytes, LIVE + 40 * MB, "inside the burst: the whole measure again");

        minor(&mut nursery, MB, 87 * MB, 1);
        major(&mut nursery, MB, MB, false);
        nursery.turn_ended(500 * MB, false);
        assert_eq!(nursery.bytes, LIVE + 40 * MB, "an explicit major takes nothing");
        major(&mut nursery, MB, MB, true);
        nursery.turn_ended(500 * MB, false);
        assert_eq!(nursery.bytes, LIVE + 35 * MB, "an eighth per automatic major");
        major(&mut nursery, 40 * MB, MB, true);
        nursery.turn_ended(500 * MB, false);
        assert_eq!(nursery.bytes, LIVE + 20 * MB, "the promotions stayed live");
        major(&mut nursery, 40 * MB, MB, true);
        major(&mut nursery, 40 * MB, MB, true);
        nursery.turn_ended(500 * MB, false);
        assert_eq!(nursery.bytes, LIVE + 5 * MB);
        major(&mut nursery, 40 * MB, MB, true);
        assert_eq!(nursery.bytes, LIVE / 4, "under the floor of the measure: the ceiling");

        let mut nursery = measured();
        nursery.turn_ended(500 * MB, true);
        for _ in 1..super::TURN_FLOOR_TURNS {
            nursery.turn_ended(MB, false);
        }
        assert_eq!(nursery.bytes, LIVE + 40 * MB);
        nursery.turn_ended(MB, false);
        assert_eq!(nursery.bytes, LIVE / 4, "the turns shrank");

        nursery.turn_ended(500 * MB, true);
        assert_eq!(nursery.bytes, LIVE + 40 * MB);
        nursery.leave_bursts();
        assert_eq!(nursery.bytes, LIVE / 4, "burst mode ended");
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
        nursery.after_major(&Census::default(), false);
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
