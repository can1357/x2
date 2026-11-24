//! Definite assignment of fast locals, tracked along the emitted control flow.
//!
//! `UNBOUND` never reaches Python code, so reading a local the compiler cannot prove bound
//! takes a checked `LOAD_LOCAL`; a proven one is used in place as an operand. The state is a
//! set of bound slots, intersected where control flow merges. Back edges reach only loop
//! labels, whose state is limited to *stable* slots, the ones no statement of the unit can
//! unbind (`del`, `except … as`, comprehension variables), so a back edge can never bring in
//! a slot that is unbound at the header.

/// A fixed-size set of frame slots.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct SlotSet {
    /// Slots `0 .. 64`.
    low: u64,
    /// Slots from 64 up, 64 per word: empty, so never allocated, for at most 64 slots.
    high: Vec<u64>,
    len: u32,
}

impl SlotSet {
    /// No slot of `0 .. len`.
    pub fn empty(len: u32) -> Self {
        Self {
            low: 0,
            high: vec![0; len.div_ceil(64).saturating_sub(1) as usize],
            len,
        }
    }

    /// The word holding `slot`, which is below the length.
    fn word_mut(&mut self, slot: u32) -> &mut u64 {
        match (slot / 64).checked_sub(1) {
            None => &mut self.low,
            Some(index) => &mut self.high[index as usize],
        }
    }

    /// Every slot of `0 .. len`.
    pub fn full(len: u32) -> Self {
        let mut set = Self::empty(len);
        set.insert_range(0, len);
        set
    }

    /// Whether `slot` is in the set; slots at or above the length never are.
    pub fn contains(&self, slot: u32) -> bool {
        if slot >= self.len {
            return false;
        }
        let word = match (slot / 64).checked_sub(1) {
            None => self.low,
            Some(index) => self.high[index as usize],
        };
        word & (1 << (slot % 64)) != 0
    }

    /// Adds `slot`; slots at or above the length are ignored.
    pub fn insert(&mut self, slot: u32) {
        if slot < self.len {
            *self.word_mut(slot) |= 1 << (slot % 64);
        }
    }

    /// Removes `slot`.
    pub fn remove(&mut self, slot: u32) {
        if slot < self.len {
            *self.word_mut(slot) &= !(1 << (slot % 64));
        }
    }

    /// Adds `start .. start + count`.
    pub fn insert_range(&mut self, start: u32, count: u32) {
        self.set_range(start, count, true);
    }

    /// Removes `start .. start + count`.
    pub fn remove_range(&mut self, start: u32, count: u32) {
        self.set_range(start, count, false);
    }

    fn set_range(&mut self, start: u32, count: u32, set: bool) {
        let end = start.saturating_add(count).min(self.len);
        if end <= start {
            return;
        }
        let last = end - 1;
        let mut word = start / 64;
        let mut mask = u64::MAX << (start % 64);
        loop {
            if word == last / 64 {
                mask &= u64::MAX >> (63 - last % 64);
            }
            let bits = self.word_mut(word * 64);
            if set {
                *bits |= mask;
            } else {
                *bits &= !mask;
            }
            if word == last / 64 {
                break;
            }
            word += 1;
            mask = u64::MAX;
        }
    }

    /// Keeps only slots also in `other`.
    pub fn intersect(&mut self, other: &Self) {
        self.low &= other.low;
        for (word, other) in self.high.iter_mut().zip(&other.high) {
            *word &= other;
        }
    }
}

/// Merges an edge's state into a label's incoming state (`None` = no edge yet).
pub fn merge(incoming: &mut Option<SlotSet>, edge: &SlotSet) {
    match incoming {
        Some(state) => state.intersect(edge),
        None => *incoming = Some(edge.clone()),
    }
}

/// Bound-slot state at the current emission point.
#[derive(Clone, Debug)]
pub struct Flow {
    bound: SlotSet,
    stable: SlotSet,
    reachable: bool,
}

impl Flow {
    /// Entry state: `bound` holds the parameters, `stable` the slots nothing unbinds.
    pub const fn new(bound: SlotSet, stable: SlotSet) -> Self {
        Self {
            bound,
            stable,
            reachable: true,
        }
    }

    /// The number of fixed slots covered by the bound and stable sets.
    pub(crate) const fn nlocals(&self) -> u32 {
        self.bound.len
    }

    /// Whether `slot` holds a value here. In unreachable code everything counts as bound.
    pub fn is_bound(&self, slot: u32) -> bool {
        !self.reachable || self.bound.contains(slot)
    }

    /// Whether the current point can execute.
    pub const fn is_reachable(&self) -> bool {
        self.reachable
    }

    /// Records a single register write; temporaries beyond the fixed locals are ignored.
    pub fn bind_slot(&mut self, slot: u32) {
        self.bound.insert(slot);
    }

    /// Records a write to `start .. start + count`.
    pub fn bind(&mut self, start: u32, count: u32) {
        self.bound.insert_range(start, count);
    }

    /// Records that `start .. start + count` became unbound.
    pub fn unbind(&mut self, start: u32, count: u32) {
        self.bound.remove_range(start, count);
    }

    /// The state an edge leaving here carries; `None` when the point is unreachable.
    pub const fn edge(&self) -> Option<&SlotSet> {
        if self.reachable {
            Some(&self.bound)
        } else {
            None
        }
    }

    /// The edge state limited to stable slots: what an exception edge or loop entry carries.
    pub fn stable_edge(&self) -> Option<SlotSet> {
        self.edge().map(|bound| {
            let mut state = bound.clone();
            state.intersect(&self.stable);
            state
        })
    }

    /// Limits `state` to the stable slots.
    pub fn stabilise(&self, state: &mut SlotSet) {
        state.intersect(&self.stable);
    }

    /// Control does not fall through the last instruction.
    pub const fn stop(&mut self) {
        self.reachable = false;
    }

    /// Continues at a label whose merged state is `state` (`None`: nothing reaches it).
    pub fn resume(&mut self, state: Option<SlotSet>) {
        match state {
            Some(state) => {
                self.bound = state;
                self.reachable = true;
            }
            None => self.reachable = false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Flow, SlotSet, merge};

    #[test]
    fn partial_ranges_cross_word_boundaries() {
        let mut slots = SlotSet::empty(132);
        slots.insert_range(63, u32::MAX);
        slots.remove_range(65, 65);
        for slot in 0..140 {
            assert_eq!(slots.contains(slot), matches!(slot, 63 | 64 | 130 | 131));
        }
    }

    #[test]
    fn sets_and_merges() {
        let mut a = SlotSet::empty(70);
        a.insert_range(0, 70);
        assert!(a.contains(69) && !a.contains(70));
        a.remove(65);
        let mut incoming = None;
        merge(&mut incoming, &a);
        merge(&mut incoming, &SlotSet::full(70));
        assert_eq!(incoming.as_ref(), Some(&a));
        let mut flow = Flow::new(SlotSet::empty(4), SlotSet::full(4));
        assert!(!flow.is_bound(1));
        flow.bind(1, 1);
        assert!(flow.is_bound(1));
        flow.stop();
        assert!(flow.is_bound(2), "unreachable code sees everything bound");
        flow.resume(Some(SlotSet::empty(4)));
        assert!(!flow.is_bound(1));
    }
}
