/// Maps source offsets to binding and function indices. Values fit in a `u32`,
/// leaving each probe just eight bytes even on 64-bit hosts.
#[derive(Clone, Debug, Default)]
pub struct SpanMap {
    slots: Vec<(u32, u32)>,
    len: usize,
}

impl SpanMap {
    const EMPTY: (u32, u32) = (0, u32::MAX);

    // Source positions are often clustered, even when they span synthetic JSX text.
    const fn bucket(key: u32, mask: usize) -> usize {
        let hash = (key ^ (key >> 16)).wrapping_mul(0x9e37_79b9);
        (hash ^ (hash >> 16)) as usize & mask
    }

    const fn slot(slots: &[(u32, u32)], key: u32) -> usize {
        let mask = slots.len() - 1;
        let mut index = Self::bucket(key, mask);
        loop {
            let (stored, value) = slots[index];
            if value == Self::EMPTY.1 || stored == key {
                return index;
            }
            index = (index + 1) & mask;
        }
    }

    /// The index stored for `offset`, if any.
    pub fn get(&self, offset: u32) -> Option<usize> {
        if self.len == 0 {
            return None;
        }
        let value = self.slots[Self::slot(&self.slots, offset)].1;
        (value != Self::EMPTY.1).then_some(value as usize)
    }

    pub(crate) fn at(&self, offset: u32) -> usize {
        self.get(offset).expect("a recorded scope offset")
    }

    pub(crate) fn contains_key(&self, offset: u32) -> bool {
        self.get(offset).is_some()
    }

    pub(super) fn insert(&mut self, offset: u32, value: usize) {
        let value = u32::try_from(value).expect("scope indices fit a u32");
        assert_ne!(value, Self::EMPTY.1);
        if self.len >= self.slots.len() * 3 / 4 {
            self.grow((self.slots.len() * 2).max(8));
        }
        let index = Self::slot(&self.slots, offset);
        self.len += usize::from(self.slots[index].1 == Self::EMPTY.1);
        self.slots[index] = (offset, value);
    }

    pub(super) fn reserve(&mut self, entries: usize) {
        if entries > self.slots.len() * 3 / 4 {
            self.grow((entries + entries.div_ceil(3)).next_power_of_two().max(8));
        }
    }

    pub(super) fn recycle(&mut self, max_slots: usize) -> Self {
        let mut map = std::mem::take(self);
        if map.slots.len() > max_slots {
            return Self::default();
        }
        if map.len != 0 {
            map.slots.fill(Self::EMPTY);
            map.len = 0;
        }
        map
    }

    fn grow(&mut self, count: usize) {
        let old = std::mem::replace(&mut self.slots, vec![Self::EMPTY; count]);
        for (offset, value) in old {
            if value != Self::EMPTY.1 {
                let index = Self::slot(&self.slots, offset);
                self.slots[index] = (offset, value);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::SpanMap;

    #[test]
    fn growth_replacement_and_reuse_preserve_keys() {
        let mut spans = SpanMap::default();
        for index in 0..1000 {
            spans.insert(index * 23, index as usize);
        }
        spans.insert(0, 123);
        spans.insert(u32::MAX, 456);
        assert_eq!(spans.get(0), Some(123));
        assert_eq!(spans.get(u32::MAX), Some(456));
        assert_eq!(spans.get(1), None);
        for index in 1..1000 {
            assert_eq!(spans.get(index * 23), Some(index as usize));
        }
        let mut recycled = spans.recycle(2048);
        assert_eq!(recycled.get(0), None);
        assert_eq!(recycled.get(u32::MAX), None);
        recycled.insert(23, 42);
        assert_eq!(recycled.get(23), Some(42));
    }
}
