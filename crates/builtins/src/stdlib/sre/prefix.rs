//! Search prefixes for one-byte subjects. Only executable instructions determine what
//! can be skipped: `_sre.compile` callers can supply structurally valid but false INFO.

use core::ops::Range;
use objects::PyResult;
use vm::VmThread;

use regex::analysis::NibbleSieve;
use super::{Code, Subject, engine};

/// Starts that a scan reads before its first sieve step. Where prefixes lie this
/// close together, reading up to the next one costs less than a vector step.
const LEAD: usize = 16;

/// A necessary, equal-width prefix from every possible leading arm.
pub(super) struct Prefix {
    probe: Probe,
    // Rules out blocks of starts for `probe`, which reads them one byte at a time.
    sieve: Option<NibbleSieve>,
    width: usize,
    // Every alternative ends here, with no captures or continuation to execute.
    exact: bool,
}

enum Probe {
    Literal(Box<[u8]>),
    Set([u64; 4]),
    // Shift-And: bit i means that the prefix ending at pattern position i matched.
    // Each arm occupies a contiguous lane. Its first bit is seeded on every byte.
    Parallel {
        mask: Box<[u64; 256]>,
        first: u64,
        last: u64,
    },
}

// Restrict compilation to static predicates. In particular, a locale category can
// occur inside an ordinary IN, and must observe the locale at match time.
fn atom_end(code: Code<'_>, pc: usize) -> Option<usize> {
    match code.get(pc)? {
        2 | 3 => Some(pc + 1),
        16 | 20 => Some(pc + 2),
        13 => {
            let end = pc + 1 + code.get(pc + 1)? as usize;
            let mut item = pc + 2;
            while item < end {
                item += match code.get(item)? {
                    0 | 21 => 1,
                    16 => 2,
                    22 | 42 => 3,
                    9 => 9,
                    10 => 66 + 8 * code.get(item + 1)? as usize,
                    8 if !matches!(code.get(item + 1), Some(8 | 9)) => 2,
                    _ => return None,
                };
            }
            Some(end)
        }
        _ => None,
    }
}

fn leading_units(code: Code<'_>, arm: &Range<usize>) -> (Range<usize>, bool) {
    let mut pc = arm.start;
    while pc < arm.end && code.get(pc) == Some(17) {
        pc += 2;
    }
    if pc < arm.end
        && matches!(code.get(pc), Some(24 | 26 | 29))
        && code.get(pc + 2).is_some_and(|min| min != 0)
    {
        // A nonoptional REPEAT_ONE must consume its body at least once. Leave the
        // actual repeat (including bounds, greediness and continuation) to the VM.
        let body = pc + 4;
        return (body..pc + code.get(pc + 1).unwrap() as usize, false);
    }
    (pc..arm.end, true)
}

fn members(code: Code<'_>, pc: usize, mut insert: impl FnMut(u8)) {
    if code.get(pc) == Some(16) {
        if let Ok(byte) = u8::try_from(code.0[pc + 1]) {
            insert(byte);
        }
    } else {
        for byte in 0..=u8::MAX {
            if engine::unit(code, pc, u32::from(byte)) == Some(true) {
                insert(byte);
            }
        }
    }
}

impl Probe {
    /// Index of the unit that completes the leftmost prefix in `bytes`. `active` is
    /// the Shift-And state before `bytes`: zero, or as left by a call on the bytes
    /// just before them. A literal keeps no state and reads each window whole.
    fn resume(&self, active: &mut u64, bytes: &[u8]) -> Option<usize> {
        match self {
            Self::Literal(literal) => {
                Some(xutf::find::<xutf::Utf8>(bytes, literal)? + literal.len() - 1)
            }
            Self::Set(set) => bytes
                .iter()
                .position(|&b| set[usize::from(b / 64)] & (1 << (b % 64)) != 0),
            Self::Parallel { mask, first, last } => {
                let mut state = *active;
                let found = bytes.iter().position(|&b| {
                    state = ((state << 1) | *first) & mask[usize::from(b)];
                    state & *last != 0
                });
                *active = state;
                found
            }
        }
    }
}

impl Prefix {
    /// Extract a bounded scanner from validated executable code, if none of the
    /// alternatives can bypass its prefix. Always leave capture updates to the VM.
    pub(super) fn compile(code: Code<'_>, groups: usize) -> Option<Self> {
        let mut entry = code.entry();
        while code.get(entry) == Some(17) {
            entry += 2;
        }
        let single = entry..code.len() - 1;
        let mut branches = Vec::new();
        let mut exact = groups == 0;
        let arms = if code.get(entry) == Some(7) {
            let mut pc = entry + 1;
            while code.0[pc] != 0 {
                let next = pc + code.0[pc] as usize;
                if branches.len() == u64::BITS as usize {
                    return None;
                }
                branches.push(pc + 1..next - 2); // Exclude the validated common jump.
                pc = next;
            }
            exact &= pc + 1 == code.len() - 1;
            branches.as_slice()
        } else {
            core::slice::from_ref(&single)
        };
        let cap = (u64::BITS as usize).checked_div(arms.len())?;
        let mut width = cap;
        let mut longest = 0;
        for arm in arms {
            let (units, complete) = leading_units(code, arm);
            let mut pc = units.start;
            let mut count = 0;
            while pc < units.end && count < cap {
                let Some(next) = atom_end(code, pc) else {
                    break;
                };
                pc = next;
                count += 1;
                if !complete {
                    break; // Only the first unit of the repeat is mandatory.
                }
            }
            if count == 0 {
                return None; // Includes empty alternatives; never skip their positions.
            }
            width = width.min(count);
            longest = longest.max(count);
            exact &= complete && pc == units.end;
        }
        exact &= width == longest;
        if arms.len() == 1 {
            let start = leading_units(code, &arms[0]).0.start;
            let pcs = (0..width).map(|i| start + 2 * i);
            if pcs
                .clone()
                .all(|pc| code.get(pc) == Some(16) && code.0[pc + 1] <= 255)
            {
                let literal = pcs.map(|pc| code.0[pc + 1] as u8).collect();
                return Some(Self {
                    probe: Probe::Literal(literal),
                    sieve: None,
                    width,
                    exact,
                });
            }
        }
        let probe = if width == 1 {
            let mut set = [0; 4];
            for arm in arms {
                members(code, leading_units(code, arm).0.start, |b| {
                    set[usize::from(b / 64)] |= 1 << (b % 64);
                });
            }
            Probe::Set(set)
        } else {
            let mut mask = Box::new([0; 256]);
            let mut first = 0;
            let mut last = 0;
            for (i, arm) in arms.iter().enumerate() {
                let mut pc = leading_units(code, arm).0.start;
                first |= 1 << (i * width);
                last |= 1 << ((i + 1) * width - 1);
                for offset in 0..width {
                    let bit = 1 << (i * width + offset);
                    members(code, pc, |b| mask[usize::from(b)] |= bit);
                    pc = atom_end(code, pc).expect("examined prefix unit");
                }
            }
            Probe::Parallel { mask, first, last }
        };
        let sieve = match &probe {
            Probe::Literal(_) => None,
            Probe::Set(set) => NibbleSieve::build(1, 1, |b| (set[usize::from(b / 64)] >> (b % 64)) & 1),
            Probe::Parallel { mask, .. } => NibbleSieve::build(arms.len(), width, |b| mask[usize::from(b)]),
        };
        Some(Self {
            probe,
            sieve,
            width,
            exact,
        })
    }

    /// Rust heap storage attributable to the owning Pattern.
    pub(super) fn external_bytes(&self) -> usize {
        match &self.probe {
            Probe::Literal(bytes) => bytes.len(),
            Probe::Set(_) => 0,
            Probe::Parallel { mask, .. } => size_of_val(&**mask),
        }
    }

    fn possible_first(&self, ch: u32) -> bool {
        // The table was generated for one-byte units. A wide unit might match a
        // negated class, large literal, etc.; let the VM decide in that case.
        let Ok(b) = u8::try_from(ch) else {
            return true;
        };
        match &self.probe {
            Probe::Literal(literal) => b == literal[0],
            Probe::Set(set) => set[usize::from(b / 64)] & (1 << (b % 64)) != 0,
            Probe::Parallel { mask, first, .. } => mask[usize::from(b)] & *first != 0,
        }
    }

    /// Offset of the leftmost prefix lying within `window`.
    fn scan(&self, window: &[u8]) -> Option<usize> {
        // The probe has read `window[..done]`. A stretch that it resumes inside is
        // not read again, so that the sieve adds no more than its own blocks.
        let mut done = 0;
        let mut active = 0;
        if let Some(sieve) = &self.sieve {
            done = window.len().min(LEAD + self.width - 1);
            if let Some(last) = self.probe.resume(&mut active, &window[..done]) {
                return Some(last + 1 - self.width);
            }
            let mut at = (done + 1).saturating_sub(self.width);
            while let Some(span) = sieve.next_span(window, &mut at, self.width) {
                if done < span.start {
                    done = span.start;
                    active = 0;
                }
                if let Some(last) = self.probe.resume(&mut active, &window[done..span.end]) {
                    return Some(done + last + 1 - self.width);
                }
                done = span.end;
            }
            // The sieve has not examined the starts from `at` on.
            if done < at {
                done = at;
                active = 0;
            }
        }
        let last = self.probe.resume(&mut active, &window[done..])?;
        Some(done + last + 1 - self.width)
    }

    /// Leftmost candidate and, only if already proved, its complete match width.
    pub(super) fn find(
        &self,
        vm: &mut VmThread,
        subject: &Subject,
        mut start: usize,
        end: usize,
        steps: &mut usize,
    ) -> PyResult<Option<(usize, Option<usize>)>> {
        if end - start < self.width {
            return Ok(None);
        }
        let stop = end - self.width + 1;
        while start < stop {
            let limit = (start + (4096 - (*steps & 4095))).min(stop);
            let narrow = subject.narrow(&vm.rt);
            let complete = (self.exact && narrow.is_some()).then_some(self.width);
            // Overlap by width - 1 so a candidate can cross a poll boundary.
            let offset = if let Some(bytes) = narrow {
                self.scan(&bytes[start..limit + self.width - 1])
            } else {
                (start..limit).position(|pos| self.possible_first(subject.at(pos)))
            };
            *steps += offset.map_or(limit - start, |i| i + 1);
            if *steps & 4095 == 0 {
                vm.service_poll()?;
            }
            if let Some(offset) = offset {
                return Ok(Some((start + offset, complete)));
            }
            start = limit;
        }
        Ok(None)
    }
}
