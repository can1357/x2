//! Delay CLEAR until control leaves the region. This is not dead-local elimination:
//! a guard, debugger or poll must still see *every* boxed slot at its original PC.
use super::{At, Inst, Plan};

/// Apply to native homes before the ordinary restore. `clear_changed` tests the
/// ORIGINAL marker in the native home, never the (possibly uninitialized) VM slot.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Ord, PartialOrd)]
pub(super) struct Recipe {
    pub(super) clear: u64,
    pub(super) clear_changed: u64,
}

#[derive(Clone, Copy, Default)]
struct Point {
    keep: u64,
    before: Recipe,
    after: Recipe,
}

pub(super) struct ColdSlots(Vec<Point>);

/// May-facts projected onto slots that have CLEAR in this region. The third set
/// is physical: can the home still be ORIGINAL if *all* hot CLEARs were omitted?
/// The logical state is original, number, or cleared. We only need to track the
/// first two: the last pass tracks exactly where an omitted clear can arrive.
#[derive(Clone, Copy, Default, PartialEq)]
struct May {
    original: u64,
    number: u64,
    marker: u64,
}

#[derive(Clone, Copy)]
struct Op {
    next: [Option<usize>; 2],
    clear: u64,
    write: u64,
}

impl May {
    fn after(self, op: Op) -> Self {
        Self {
            original: self.original & !op.write,
            number: (self.number & !op.write) | (op.write & !op.clear),
            marker: self.marker & !(op.write & !op.clear),
        }
    }

    fn join(&mut self, other: Self) -> bool {
        let old = *self;
        self.number |= other.number;
        self.original |= other.original;
        self.marker |= other.marker;
        *self != old
    }

    fn recipe(self, deferred: u64) -> Recipe {
        // If a number can reach this point, backward demand kept the CLEAR hot.
        debug_assert_eq!(deferred & self.number, 0);
        Recipe {
            clear: deferred & !self.original,
            clear_changed: deferred & self.original,
        }
    }
}

impl ColdSlots {
    pub(super) fn new(p: &Plan) -> Self {
        Self::analyze(&p.ops, p.inputs)
    }

    fn analyze(ops: &[At], inputs: u64) -> Self {
        let clear = |ins| match ins {
            Inst::Clear(m) => m,
            _ => 0,
        };
        let slots = ops.iter().fold(0, |m, at| m | clear(at.ins));
        if slots == 0 {
            return Self(Vec::new());
        }
        let ops: Vec<_> = ops
            .iter()
            .map(|at| Op {
                next: at
                    .ins
                    .successors(at.next)
                    .map(|t| t.and_then(|t| ops.binary_search_by_key(&t, |at| at.pc).ok())),
                write: at.ins.uses().1 & slots,
                clear: clear(at.ins),
            })
            .collect();

        // Include fresh bind as a predecessor of the header, even with backedges.
        // No assumption about the previous activation's exit, or about the value
        // of a lexical local before the loop's first iteration, is needed.
        let mut may = vec![May::default(); ops.len()];
        may[0] = May {
            original: slots & !inputs,
            number: slots & inputs,
            marker: slots & !inputs,
        };
        loop {
            let mut changed = false;
            for (i, &op) in ops.iter().enumerate() {
                let after = may[i].after(op);
                for j in op.next.into_iter().flatten() {
                    changed |= may[j].join(after);
                }
            }
            if !changed {
                break;
            }
        }

        // At a number/clear join we need the real CLEARED marker. At an
        // original/clear join a non-ORIGINAL home suffices, but *only* if every
        // incoming clear path is known to have replaced ORIGINAL. Propagate these
        // two obligations backwards until the reaching definition (including CLEAR).
        // Consider every instruction observable: new pre-write guards remain safe.
        let mut demand = vec![(0, 0); ops.len()];
        let mut points = vec![Point::default(); ops.len()];
        loop {
            let mut changed = false;
            for (i, &op) in ops.iter().enumerate().rev() {
                let (number, original) = op
                    .next
                    .into_iter()
                    .flatten()
                    .fold((0, 0), |(n, o), j| (n | demand[j].0, o | demand[j].1));
                points[i].keep = op.clear & (number | (original & may[i].marker));
                let before = (
                    may[i].number | (number & !op.write),
                    may[i].original | (original & !op.write),
                );
                changed |= demand[i] != before;
                demand[i] = before;
            }
            if !changed {
                break;
            }
        }

        // Only repair homes on exits that an omitted definition can actually
        // reach. A successful overwrite kills the old obligation; a failing guard
        // still uses `before`. Outside edges use `after` of their particular source.
        let mut deferred = vec![0; ops.len()];
        loop {
            let mut changed = false;
            for (i, &op) in ops.iter().enumerate() {
                let after = (deferred[i] & !op.write) | (op.clear & !points[i].keep);
                points[i].before = may[i].recipe(deferred[i]);
                points[i].after = may[i].after(op).recipe(after);
                for j in op.next.into_iter().flatten() {
                    let merged = deferred[j] | after;
                    changed |= deferred[j] != merged;
                    deferred[j] = merged;
                }
            }
            if !changed {
                break;
            }
        }
        Self(points)
    }

    pub(super) fn clear(&self, i: usize) -> u64 {
        self.0.get(i).map_or(0, |p| p.keep)
    }
    pub(super) fn before(&self, i: usize) -> Recipe {
        self.0.get(i).map_or(Recipe::default(), |p| p.before)
    }
    pub(super) fn after(&self, i: usize) -> Recipe {
        self.0.get(i).map_or(Recipe::default(), |p| p.after)
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Arg, Cond};
    use super::*;

    fn cfg(ins: &[Inst]) -> Vec<At> {
        ins.iter()
            .enumerate()
            .map(|(pc, &ins)| At {
                pc,
                next: pc + 1,
                ins,
            })
            .collect()
    }

    // Distinguish the VM's opaque entry bits (which need not be a Value at all)
    // from the marker carried in the initialized native home. Numeric writes at
    // different PCs are distinguishable too, so keeping an older value fails.
    #[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
    enum Word {
        Original,
        Opaque,
        Number(usize),
        Cleared,
    }

    fn restored(entry: Word, home: Word, recipe: Recipe, bit: u64) -> Word {
        if recipe.clear & bit != 0 || (recipe.clear_changed & bit != 0 && home != Word::Original) {
            Word::Cleared
        } else if home == Word::Original {
            entry
        } else {
            home
        }
    }

    /// Compare every reachable pre-guard and outgoing edge to eager interpreter
    /// writes, including taking a poll, restoring, and binding fresh at the header.
    fn compare(ops: &[At], slots: &ColdSlots, bit: u64, input: bool) {
        use std::collections::BTreeSet;
        let entry = if input {
            Word::Number(usize::MAX)
        } else {
            Word::Opaque
        };
        let bind = |entry| if input { entry } else { Word::Original };
        let mut work = vec![(0, entry, bind(entry), entry)];
        let mut seen = BTreeSet::new();
        while let Some(state @ (i, entry, mut home, mut expected)) = work.pop() {
            if !seen.insert(state) {
                continue;
            }
            let at = &ops[i];
            assert_eq!(
                restored(entry, home, slots.before(i), bit),
                expected,
                "guard/poll at {i}"
            );
            if let Inst::Clear(mask) = at.ins {
                if mask & bit != 0 {
                    expected = Word::Cleared;
                }
                if slots.clear(i) & bit != 0 {
                    home = Word::Cleared;
                }
            } else if at.ins.uses().1 & bit != 0 {
                expected = Word::Number(i);
                home = expected;
            }
            let boxed = restored(entry, home, slots.after(i), bit);
            assert_eq!(boxed, expected, "edge from {i}");
            for next in at.ins.successors(at.next).into_iter().flatten() {
                // A writable scalar input must pass the fresh integer bind.
                if next == 0 && (!input || matches!(boxed, Word::Number(_))) {
                    work.push((0, boxed, bind(boxed), boxed));
                }
                if next < ops.len() {
                    work.push((next, entry, home, expected));
                }
            }
        }
    }

    #[test]
    fn scoped_definition_on_one_arm_and_poll_reentry() {
        use Inst::*;
        let x = 1 << 3;
        let y = 1 << 4;
        let a = Arg::K(0);
        let ops = cfg(&[
            Load(2, 1, a),
            Branch(Arg::R(2), a, Cond::Eq, 6),
            Copy(3, a),
            Clear(x | y),
            Load(2, 1, a),
            Jump(7),
            Load(2, 1, a),
            Branch(Arg::R(2), a, Cond::Ne, 0),
        ]);
        let slots = ColdSlots::analyze(&ops, 0);
        // x has a numeric home whenever this clear executes. y might still
        // have its ORIGINAL marker; dropping that sentinel write loses the clear.
        assert_eq!(slots.clear(3), y);
        assert_eq!(slots.before(0).clear_changed & x, x);
        for bit in [x, y] {
            compare(&ops, &slots, bit, false);
        }
    }

    #[test]
    fn numeric_clear_join_preserves_overwritten_input() {
        use Inst::*;
        let x = 1 << 3;
        let a = Arg::K(0);
        let ops = cfg(&[
            Branch(Arg::R(2), a, Cond::Eq, 4),
            Copy(3, a),
            Clear(x),
            Load(2, 1, a),
            Load(2, 1, a),
            Branch(Arg::R(2), a, Cond::Ne, 0),
        ]);
        let slots = ColdSlots::analyze(&ops, x | (1 << 2));
        // The skipped arm retains a live Number, not ORIGINAL. No mask-only
        // repair can distinguish it from the stale numeric home of the clear arm.
        assert_eq!(slots.clear(2), x);
        compare(&ops, &slots, x, true);
    }

    #[test]
    fn failed_overwrite_restores_the_pre_instruction_clear() {
        use Inst::*;
        let x = 1 << 3;
        let a = Arg::K(0);
        let ops = cfg(&[Clear(x), Load(3, 1, a), Exit]);
        let slots = ColdSlots::analyze(&ops, 0);
        assert_eq!(slots.clear(0), 0);
        assert_eq!(slots.before(1).clear, x);
        compare(&ops, &slots, x, false);
    }
}
