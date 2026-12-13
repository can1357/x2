//! A kernel runs one or two independently stateful operations, connected by register updates.
//! Both front ends get the same transitions. Only the observations and feedback registers
//! are 31-bit: the operations themselves use each language's objects and protocols.

mod async_ops;
mod call;
mod consumer;
mod core;
mod flow;
mod generator;
mod heap;
mod number;
mod text;

use std::array;
use std::fmt::Write;

use super::Language::{self, Py, Ts};

const MASK: u32 = 0x7fff_ffff;
const NAMES: [&str; 5] = ["x", "y", "z", "v", "i"];

#[derive(Clone, Copy)]
struct Input {
    x: u32,
    y: u32,
    z: u32,
    i: u32,
    pivot: u32,
    salt: u32,
}

/// Each source pair is (setup, body). Bodies assign `v`; the evaluator returns its value.
/// Each operation gets its own persistent state, initialized to zero at function entry.
struct Family {
    name: &'static str,
    py: (&'static str, &'static str),
    ts: (&'static str, &'static str),
    eval: fn(Input, &mut [u32; 8]) -> u32,
}

impl Family {
    const fn source(&self, lang: Language) -> (&'static str, &'static str) {
        match lang {
            Py => self.py,
            Ts => self.ts,
        }
    }
}

const GROUPS: &[(&str, &[Family])] = &[
    ("generators", generator::FAMILIES),
    ("async", async_ops::FAMILIES),
    ("calls", call::FAMILIES),
    ("heap", heap::FAMILIES),
    ("flow", flow::FAMILIES),
    ("numbers", number::FAMILIES),
    ("core", core::FAMILIES),
    ("strings", text::FAMILIES),
    ("consumers", consumer::FAMILIES),
];

/// A contiguous selection from the catalogue. Consecutive seeds visit every selected
/// family once before repeating, independent of how the campaign is batched.
#[derive(Clone, Copy)]
pub(super) struct Selection {
    start: usize,
    len: usize,
    matrix_start: Option<u64>,
}

impl Selection {
    /// Default catalogue: cycle primary families and mix in independent secondary operations.
    pub(super) const ALL: Self = Self {
        start: 0,
        matrix_start: None,
        len: {
            let mut n = 0;
            let mut index = 0;
            while index < GROUPS.len() {
                n += GROUPS[index].1.len();
                index += 1;
            }
            n
        },
    };

    /// Resolve a group or a single operation for a focused campaign.
    pub(super) fn named(name: &str) -> Option<Self> {
        let mut start = 0;
        for &(group, families) in GROUPS {
            if group == name {
                return Some(Self {
                    start,
                    len: families.len(),
                    matrix_start: None,
                });
            }
            if let Some(index) = families.iter().position(|f| f.name == name) {
                return Some(Self {
                    start: start + index,
                    len: 1,
                    matrix_start: None,
                });
            }
            start += families.len();
        }
        None
    }

    /// Show every valid filter, including the individual operations.
    pub(super) fn list() {
        for &(group, families) in GROUPS {
            print!("{group}:");
            for family in families {
                print!(" {}", family.name);
            }
            println!();
        }
    }

    /// Enumerate each isolated family once in every loop form, even across seed wraparound.
    pub(super) const fn exhaust(&mut self, first_seed: u64) -> usize {
        self.matrix_start = Some(first_seed);
        self.len * Form::ALL.len()
    }

    /// The matrix is indexed by distance from the campaign start, never batch boundaries.
    pub(super) fn matrix_form(self, seed: u64) -> Option<&'static str> {
        self.form(seed).map(Form::name)
    }

    fn form(self, seed: u64) -> Option<Form> {
        let offset = seed.wrapping_sub(self.matrix_start?);
        Some(Form::ALL[(offset / self.len as u64) as usize % Form::ALL.len()])
    }

    fn primary(self, seed: u64) -> (usize, &'static Family) {
        let offset = seed.wrapping_sub(self.matrix_start.unwrap_or(0));
        let mut index = self.start + (offset % self.len as u64) as usize;
        for (group, &(_, families)) in GROUPS.iter().enumerate() {
            if let Some(family) = families.get(index) {
                return (group, family);
            }
            index -= families.len();
        }
        unreachable!("selection outside catalogue")
    }

    /// Alternate isolated and paired rounds. For each primary, rotate through *all*
    /// other namespaces before repeating a secondary. Families in a group share locals.
    fn partner(self, seed: u64, group: usize) -> Option<(usize, &'static Family)> {
        if self.matrix_start.is_some() || self.len != Self::ALL.len {
            return None;
        }
        let round = seed / self.len as u64;
        let primary = seed % self.len as u64;
        if (round ^ primary) & 1 == 0 {
            return None;
        }
        let eligible = self.len - GROUPS[group].1.len();
        let rotation = Random(primary).next() as usize % eligible;
        let mut index = ((round / 2) as usize % eligible + rotation) % eligible;
        for (other, &(_, families)) in GROUPS.iter().enumerate() {
            if group != other {
                if let Some(family) = families.get(index) {
                    return Some((other, family));
                }
                index -= families.len();
            }
        }
        unreachable!("partner outside catalogue")
    }

    /// All eligible primary families, including those a short campaign never generated.
    pub(super) const fn len(self) -> usize {
        self.len
    }

    /// The family associated with this seed for per-kernel trace accounting.
    pub(super) fn name(self, seed: u64) -> &'static str {
        self.primary(seed).1.name
    }
}

/// `SplitMix64` gives adjacent case seeds independent streams, including seed zero.
struct Random(u64);

impl Random {
    const fn next(&mut self) -> u32 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let z = (self.0 ^ (self.0 >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        let z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        (z ^ (z >> 31)) as u32
    }

    const fn initial(&mut self) -> u32 {
        match self.next() % 8 {
            0 => 0,
            1 => 1,
            2 => MASK,
            3 => 1 << 30,
            _ => self.next() & MASK,
        }
    }
}

#[derive(Clone, Copy)]
enum Op {
    Add,
    Sub,
    Mul,
    Xor,
    Or,
    And,
    Left(u32),
    Right(u32),
    Rem,
    Select(u32),
}

#[derive(Clone, Copy)]
struct Step {
    dst: usize,
    src: usize,
    op: Op,
}

impl Step {
    const fn draw(rng: &mut Random, index: usize) -> Self {
        let dst = (rng.next() % 3) as usize;
        let src = if index == 0 {
            3 // Feed each operation's result into the recurrence.
        } else {
            (dst + 1 + (rng.next() % 4) as usize) % NAMES.len()
        };
        let op = match rng.next() % 10 {
            0 => Op::Add,
            1 => Op::Sub,
            2 => Op::Mul,
            3 => Op::Xor,
            4 => Op::Or,
            5 => Op::And,
            6 => Op::Left(rng.next() % 31 + 1),
            7 => Op::Right(rng.next() % 31 + 1),
            8 => Op::Rem,
            _ => Op::Select(1 << (rng.next() % 31)),
        };
        Self { dst, src, op }
    }

    const fn eval(self, regs: &mut [u32; 5]) {
        let a = regs[self.dst];
        let b = regs[self.src];
        let value = match self.op {
            Op::Add => a + b,
            Op::Sub => a.wrapping_sub(b),
            Op::Mul => a.wrapping_mul(b),
            Op::Xor => a ^ b,
            Op::Or => a | b,
            Op::And => a & b,
            Op::Left(n) => (a << n) ^ b,
            Op::Right(n) => (a >> n) ^ b,
            Op::Rem => a % (b | 1),
            Op::Select(bit) => {
                if a & bit != 0 {
                    b
                } else {
                    a + 1
                }
            }
        };
        regs[self.dst] = value & MASK;
    }

    fn emit(self, lang: Language, out: &mut String) {
        let a = NAMES[self.dst];
        let b = NAMES[self.src];
        out.push_str(match lang {
            Py => "        ",
            Ts => "    ",
        });
        write!(out, "{a} = (").unwrap();
        match self.op {
            Op::Add => write!(out, "{a} + {b}"),
            Op::Sub => write!(out, "{a} - {b}"),
            Op::Mul if lang == Ts => write!(out, "Math.imul({a}, {b})"),
            Op::Mul => write!(out, "{a} * {b}"),
            Op::Xor => write!(out, "{a} ^ {b}"),
            Op::Or => write!(out, "{a} | {b}"),
            Op::And => write!(out, "{a} & {b}"),
            Op::Left(n) => write!(out, "({a} << {n}) ^ {b}"),
            Op::Right(n) => write!(out, "({a} >> {n}) ^ {b}"),
            Op::Rem => write!(out, "{a} % ({b} | 1)"),
            Op::Select(bit) if lang == Ts => write!(out, "({a} & {bit}) ? {b} : {a} + 1"),
            Op::Select(bit) => write!(out, "{b} if {a} & {bit} else {a} + 1"),
        }
        .unwrap();
        out.push_str(match lang {
            Py => ") & 2147483647\n",
            Ts => ") & 2147483647;\n",
        });
    }
}

/// A suspended kernel yields observations to its caller, which sends new input back. This
/// puts arbitrary operations (including other generators) across a real suspension point.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Form {
    Loop,
    While,
    Iterator,
    Suspend,
}

impl Form {
    const ALL: [Self; 4] = [Self::Loop, Self::While, Self::Iterator, Self::Suspend];

    const fn name(self) -> &'static str {
        match self {
            Self::Loop => "loop",
            Self::While => "while",
            Self::Iterator => "iterator",
            Self::Suspend => "suspend",
        }
    }
}

/// A hot loop and its late transition, independent of the batch and the worker running it.
pub(super) struct Kernel {
    seed: u64,
    initial: [u32; 3],
    count: u32,
    pivot: u32,
    salt: u32,
    form: Form,
    asynchronous: bool,
    primary: &'static Family,
    secondary: Option<&'static Family>,
    steps: [Step; 6],
    split: usize,
    len: usize,
}

impl Kernel {
    /// Expand a seed into a bounded program. Focused runs isolate one operation per kernel.
    pub(super) fn new(seed: u64, selection: Selection) -> Self {
        let mut rng = Random(seed);
        let count = 80 + rng.next() % 160;
        let pivot = count / 2 + rng.next() % (count / 2 - 1);
        let (group, primary) = selection.primary(seed);
        let partner = selection.partner(seed, group);
        let asynchronous = GROUPS[group].0 == "async"
            || partner.is_some_and(|(other, _)| GROUPS[other].0 == "async");
        let secondary = partner.map(|(_, family)| family);
        let form = selection
            .form(seed)
            .unwrap_or_else(|| Form::ALL[rng.next() as usize % Form::ALL.len()]);
        let split = 1 + rng.next() as usize % 3;
        let len = split + 1 + rng.next() as usize % 3;
        Self {
            seed,
            initial: [rng.initial(), rng.initial(), rng.initial()],
            count,
            pivot,
            salt: 1 + rng.next() % 31,
            form,
            asynchronous,
            primary,
            secondary,
            split,
            len,
            steps: array::from_fn(|j| Step::draw(&mut rng, if j < split { j } else { j - split })),
        }
    }

    fn phases(&self) -> impl Iterator<Item = (&'static Family, &[Step])> {
        let (first, rest) = self.steps[..self.len].split_at(if self.secondary.is_some() {
            self.split
        } else {
            self.len
        });
        [(Some(self.primary), first), (self.secondary, rest)]
            .into_iter()
            .filter_map(|(family, steps)| Some((family?, steps)))
    }

    /// Fold every observed effect before the register recurrence can discard or mask it.
    pub(super) fn expected(&self, out: &mut String) {
        let [x, y, z] = self.initial;
        let mut regs = [x, y, z, 0, 0];
        let mut states = [[0; 8]; 2];
        let mut hash = 0_u32;
        let mut events = 0_u32;
        let pivot = self.pivot;
        let salt = self.salt;
        for i in 0..self.count {
            regs[4] = i;
            for ((family, steps), state) in self.phases().zip(&mut states) {
                let [x, y, z, ..] = regs;
                let v = (family.eval)(
                    Input {
                        x,
                        y,
                        z,
                        i,
                        pivot,
                        salt,
                    },
                    state,
                );
                debug_assert!(v <= MASK, "{} returned {v}", family.name);
                regs[3] = v;
                events = events.wrapping_mul(131).wrapping_add(v) & MASK;
                for step in steps {
                    step.eval(&mut regs);
                }
            }
            let [x, y, z, v, _] = regs;
            hash = (hash.wrapping_mul(33).wrapping_add(x) ^ y.wrapping_mul(17).wrapping_add(z) ^ v)
                & MASK;
            if self.form == Form::Suspend && i & 3 == 0 {
                regs[1] ^= ((hash ^ events) + salt) & MASK;
            }
        }
        let [x, y, z, _, _] = regs;
        writeln!(out, "{} {events} {hash} {x} {y} {z}", self.seed).unwrap();
    }

    /// Append a standalone function and its invocation. A seed is text even above 2^53.
    pub(super) fn emit(&self, lang: Language, out: &mut String) {
        let seed = self.seed;
        let marker = if lang == Py { "#" } else { "//" };
        write!(
            out,
            "{marker} seed={seed} form={} family={}",
            self.form.name(),
            self.primary.name
        )
        .unwrap();
        if let Some(second) = self.secondary {
            write!(out, "+{}", second.name).unwrap();
        }
        out.push('\n');
        if self.asynchronous {
            out.push_str("async ");
        }
        let [x, y, z] = self.initial;
        let pivot = self.pivot;
        let salt = self.salt;
        let count = self.count;
        let (local, inner) = match lang {
            Py => {
                writeln!(
                    out,
                    "def k{seed}():
    x, y, z, h, events = {x}, {y}, {z}, 0, 0
    pivot, salt = {pivot}, {salt}"
                )
                .unwrap();
                if self.asynchronous {
                    out.push_str(
                        "    class A_Pause:
        def __init__(self, value): self.value = value
        def __await__(self): return (yield self.value)\n",
                    );
                }
                ("    ", "        ")
            }
            Ts => {
                let (star, result) = match (self.asynchronous, self.form) {
                    (true, Form::Suspend) => ("*", "AsyncGenerator<number, void, number>"),
                    (false, Form::Suspend) => ("*", "Generator<number, void, number>"),
                    (true, _) => ("", "Promise<void>"),
                    (false, _) => ("", "void"),
                };
                writeln!(
                    out,
                    "function{star} k{seed}(): {result} {{
  let x: number = {x}, y = {y}, z = {z}, h = 0, events = 0;
  const pivot = {pivot}, salt = {salt};"
                )
                .unwrap();
                ("  ", "    ")
            }
        };
        for (family, _) in self.phases() {
            indent(out, local, family.source(lang).0);
        }
        match (lang, self.form) {
            (Py, Form::While) => writeln!(out, "    i = 0\n    while i < {count}:"),
            (Ts, Form::While) => writeln!(out, "  let i = 0;\n  while (i < {count}) {{"),
            (Py, Form::Iterator) => writeln!(
                out,
                "    def ticks():
        for t in range(pivot): yield t
        yield from range(pivot, {count})
    for i in ticks():"
            ),
            (Ts, Form::Iterator) => writeln!(
                out,
                "  function* ticks() {{
    for (let t = 0; t < pivot; t++) yield t;
    for (let t = pivot; t < {count}; t++) yield t;
  }}
  for (const i of ticks()) {{"
            ),
            (Py, _) => writeln!(out, "    for i in range({count}):"),
            (Ts, _) => writeln!(out, "  for (let i = 0; i < {count}; i++) {{"),
        }
        .unwrap();
        if lang == Ts {
            out.push_str("    let v: number;\n");
        }
        for (family, steps) in self.phases() {
            indent(out, inner, family.source(lang).1);
            out.push_str(match lang {
                Py => "        events = (events * 131 + v) & 2147483647\n",
                Ts => "    events = (events * 131 + v) & 2147483647;\n",
            });
            for step in steps {
                step.emit(lang, out);
            }
        }
        out.push_str(match lang {
            Py => "        h = ((h * 33 + x) ^ (y * 17 + z) ^ v) & 2147483647\n",
            Ts => "    h = ((h * 33 + x) ^ (y * 17 + z) ^ v) & 2147483647;\n",
        });
        match (lang, self.form) {
            (Py, Form::Suspend) => {
                out.push_str("        if not (i & 3): y ^= (yield (h ^ events))\n");
            }
            (Ts, Form::Suspend) => out.push_str("    if (!(i & 3)) y ^= yield (h ^ events);\n"),
            (Py, Form::While) => out.push_str("        i += 1\n"),
            (Ts, Form::While) => out.push_str("    i++;\n"),
            _ => {}
        }
        match lang {
            Py => writeln!(out, "    print('{seed}', events, h, x, y, z)"),
            Ts => writeln!(out, "  }}\n  console.log('{seed} ' + events + ' ' + h + ' ' + x + ' ' + y + ' ' + z);\n}}"),
        }.unwrap();
        match lang {
            Py if self.asynchronous || self.form == Form::Suspend => {
                // Async generators have two suspension protocols: the caller answers
                // `yield` with asend(), while the outer driver services __await__.
                let callee = if self.asynchronous && self.form == Form::Suspend {
                    writeln!(
                        out,
                        "async def feed{seed}():
    g = k{seed}()
    reply = None
    try:
        while True:
            value = await g.asend(reply)
            reply = (value + {salt}) & 2147483647
    except StopAsyncIteration:
        pass"
                    )
                    .unwrap();
                    "feed"
                } else {
                    "k"
                };
                let reply = if self.asynchronous {
                    "value"
                } else {
                    "(value + salt) & 2147483647"
                };
                writeln!(
                    out,
                    "def drive{seed}(g, salt):
    reply = None
    try:
        while True:
            value = g.send(reply)
            reply = {reply}
    except StopIteration:
        pass
drive{seed}({callee}{seed}(), {salt})"
                )
            }
            Py => writeln!(out, "k{seed}()"),
            Ts if self.form == Form::Suspend => {
                let (prefix, wait) = if self.asynchronous {
                    ("async ", "await ")
                } else {
                    ("", "")
                };
                writeln!(
                    out,
                    "{prefix}function drive{seed}() {{
  const g = k{seed}();
  let step = {wait}g.next();
  while (!step.done) step = {wait}g.next((step.value + {salt}) & 2147483647);
}}
{wait}drive{seed}();"
                )
            }
            Ts if self.asynchronous => writeln!(out, "await k{seed}();"),
            Ts => writeln!(out, "k{seed}();"),
        }
        .unwrap();
    }
}

fn indent(out: &mut String, prefix: &str, source: &str) {
    for line in source.lines() {
        out.push_str(prefix);
        out.push_str(line);
        out.push('\n');
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::{Form, GROUPS, Kernel, Selection};

    #[test]
    fn exhaustive_sweep_crosses_seed_wrap_without_repeating_a_cell() {
        let start = u64::MAX - 2;
        for mut selection in [Selection::ALL, Selection::named("async").unwrap()] {
            let count = selection.exhaust(start);
            let mut seen = BTreeSet::new();
            for index in 0..count {
                let seed = start.wrapping_add(index as u64);
                let kernel = Kernel::new(seed, selection);
                assert!(kernel.secondary.is_none());
                assert!(seen.insert((kernel.primary.name, kernel.form.name())));
            }
            assert_eq!(seen.len(), selection.len() * Form::ALL.len());
        }
    }

    #[test]
    fn ordinary_campaign_covers_both_orders_without_sharing_a_namespace() {
        let all = Selection::ALL;
        for first in 0..all.len() {
            let (group, primary) = all.primary(first as u64);
            let mut remaining: BTreeSet<_> = GROUPS
                .iter()
                .enumerate()
                .filter(|(index, _)| *index != group)
                .flat_map(|(_, (_, group))| group.iter().map(|family| family.name))
                .collect();
            for round in 0..2 * remaining.len() {
                let kernel = Kernel::new((first + round * all.len()) as u64, all);
                assert_eq!(kernel.primary.name, primary.name);
                if let Some(other) = kernel.secondary {
                    assert!(
                        remaining.remove(other.name),
                        "invalid or repeated {} + {}",
                        primary.name,
                        other.name
                    );
                }
            }
            assert!(
                remaining.is_empty(),
                "{} missed {remaining:?}",
                primary.name
            );
        }
    }
}
