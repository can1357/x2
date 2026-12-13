//! A backtracking matcher for compiled `RegExp` patterns over UTF-16 code units.
//!
//! The program follows the specification's matcher semantics: alternatives and greedy
//! or lazy quantifiers backtrack in order, every quantifier iteration first resets the
//! captures inside it and fails when an optional iteration matches the empty string,
//! lookarounds are atomic, and lookbehinds match right to left. Backtracking uses an
//! explicit stack of choice points and undo records, so deep inputs do not recurse.

use regex::charset::{CaseFold, CharSet as JitCharSet};
use regex::input::Input;
#[cfg(not(target_family = "wasm"))]
use regex::jit::JitStatus;
use regex::{CompiledRegex, MatchOptions, RegexStream};

use super::charset::{self, CharSet};
use super::syntax::{Mode, Node, Pattern};

/// A capture slot that did not participate.
pub(super) const UNSET: usize = usize::MAX;

/// How a class tests a character.
#[derive(Clone, Copy)]
enum SetMode {
    /// Plain membership.
    Exact,
    /// The members are case-folded; test the folded character (`i` with `v`).
    Folded,
}

/// A test of one character.
#[derive(Clone, Copy)]
enum Test {
    Char(u32),
    /// The canonicalized character equals this canonical form.
    CharFold(u32),
    Any { dot_all: bool },
    Set { index: usize, mode: SetMode, invert: bool },
}

enum Inst {
    One { test: Test, back: bool },
    /// A forward quantified single-character atom (no captures, never empty).
    Star { test: Test, min: u32, max: u32, greedy: bool },
    LineStart { multiline: bool },
    LineEnd { multiline: bool },
    Boundary { negated: bool, extended: bool },
    /// Continue at `pc + 1`; on failure at `second`.
    Split { second: usize },
    Jump(usize),
    GroupStart { register: usize },
    GroupEnd { group: usize, register: usize, back: bool },
    BackRef { groups: Box<[usize]>, fold: bool, back: bool },
    LoopInit { counter: usize },
    /// The body is at `pc + 1`.
    LoopHead { counter: usize, min: u32, max: u32, greedy: bool, exit: usize },
    /// The first instruction of a loop body: records the iteration start and resets
    /// the groups `first..end`.
    LoopBody { start: usize, first: usize, end: usize },
    LoopTail { counter: usize, start: usize, min: u32, head: usize },
    /// The lookaround body is at `pc + 1` and ends in `Match`; continue at `end`.
    Look { negative: bool, end: usize },
    Match,
}

pub(super) struct Program {
    engine: Engine,
    pub(super) predicate: Option<super::predicate::Predicate>,
    /// Capture groups, not counting the whole match.
    pub(super) captures: usize,
    pub(super) names: Vec<(String, Vec<usize>)>,
}

enum Engine {
    Regular(CompiledRegex),
    // For extended syntax the native JIT is optional; the original JS matcher handles
    // unsupported patterns, variable-width input and native bailouts.
    Extended {
        #[cfg(not(target_family = "wasm"))]
        native: Option<CompiledRegex>,
        fallback: Backtracking,
    },
}

struct Backtracking {
    insts: Vec<Inst>,
    sets: Vec<CharSet>,
    registers: usize,
    unicode: bool,
}

/// Compiles a parsed pattern.
pub(super) fn compile(pattern: Pattern, mode: Mode, unicode: bool, sets: bool) -> Program {
    let predicate = super::predicate::Predicate::compile(&pattern.node, mode);
    let native = super::jit::compile_js(&pattern, mode, unicode, sets);
    let engine = match native {
        Some(compiled) if compiled.analysis().is_regular => Engine::Regular(compiled),
        _ => {
            let mut compiler = Compiler { insts: Vec::new(), sets: Vec::new(), registers: 0, unicode, class_sets: sets };
            compiler.emit(&pattern.node, mode, false);
            compiler.insts.push(Inst::Match);
            Engine::Extended {
                #[cfg(not(target_family = "wasm"))]
                native,
                fallback: Backtracking {
                    insts: compiler.insts, sets: compiler.sets, registers: compiler.registers, unicode,
                },
            }
        }
    };
    Program { engine, predicate, captures: pattern.captures, names: pattern.names }
}

impl Program {
    /// The shared engine's compiled pattern, when there is one.
    pub(super) fn native(&self) -> Option<&CompiledRegex> {
        match &self.engine {
            Engine::Regular(compiled) => Some(compiled),
            #[cfg(not(target_family = "wasm"))]
            Engine::Extended { native, .. } => native.as_ref(),
            #[cfg(target_family = "wasm")]
            Engine::Extended { .. } => None,
        }
    }

    /// Whether every match starts at offset zero (a leading non-multiline `^`): a search
    /// inspects only the units such a match reads, never the whole subject.
    pub(super) fn anchored(&self) -> bool {
        match &self.engine {
            Engine::Regular(compiled) => compiled.analysis().anchored_start,
            #[cfg(not(target_family = "wasm"))]
            Engine::Extended { native: Some(native), .. } if native.analysis().anchored_start => true,
            Engine::Extended { fallback, .. } => {
                matches!(fallback.insts.first(), Some(Inst::LineStart { multiline: false }))
            }
        }
    }

    /// Whether a non-Unicode search over a [`Input::Wide`] view can switch to the native
    /// matcher over a copy when it inspects much of the subject ([`exec`]).
    pub(super) const fn reads_view(&self) -> bool {
        cfg!(not(target_family = "wasm")) && matches!(self.engine, Engine::Regular(_))
    }

    /// The compiled regular engine when the pattern has no captures and every match consumes
    /// at least one byte (so Latin-1 `split` separates directly on non-overlapping matches).
    #[inline]
    pub(super) fn regular_nonempty_latin1(&self) -> Option<&CompiledRegex> {
        let Engine::Regular(re) = &self.engine else { return None };
        (self.captures == 0 && re.analysis().min_len >= 1).then_some(re)
    }

    pub(super) fn greedy_latin1_run_mask(&self) -> Option<&[u64; 4]> {
        match &self.engine {
            Engine::Regular(re) => re.greedy_latin1_run_mask(),
            Engine::Extended { .. } => None,
        }
    }

    /// Negative proof for primitive string operations; a candidate is never
    /// itself treated as a match. Nullable patterns need the ordinary matcher.
    pub(super) fn excludes_bytes(&self, bytes: &[u8]) -> bool {
        let Engine::Regular(re) = &self.engine else { return false };
        let info = re.analysis();
        info.min_len > bytes.len() || (info.min_len != 0 && info.prefilter.as_ref()
            .is_some_and(|filter| filter.find(bytes, 0, bytes.len()).is_none()))
    }

    /// Global match/replace with a literal replacement only consumes group zero.
    pub(super) fn for_each_span(&self, input: Input<'_>, sticky: bool, mut visit: impl FnMut(usize, usize)) {
        if let Engine::Regular(compiled) = &self.engine
            && let Input::Latin1(bytes) = input
        {
            compiled.for_each_latin1_span(bytes, sticky, visit);
            return;
        }
        // One unit between one-unit lookarounds needs no matcher over Latin-1.
        #[cfg(not(target_family = "wasm"))]
        if let Engine::Extended { native: Some(native), .. } = &self.engine
            && let Input::Latin1(bytes) = input
            && !sticky
            && native.for_each_unit_span(bytes, &mut visit)
        {
            return;
        }
        let mut pos = 0;
        while pos <= input.len() {
            let Some(slots) = exec(self, input, pos, sticky) else { break };
            let (at, to) = (slots[0], slots[1]);
            regex::recycle_captures(slots);
            visit(at, to);
            pos = if at == to { input.advance_one(to, input.len()) } else { to };
        }
    }

    /// Boolean-only search over Latin-1 `bytes` from `start`, skipping `Input` enum dispatch.
    #[inline]
    pub(super) fn is_match_latin1(&self, bytes: &[u8], start: usize) -> bool {
        if let Engine::Regular(compiled) = &self.engine {
            return compiled.is_match_latin1(bytes, start, false);
        }
        exec(self, Input::Latin1(bytes), start, false).map(regex::recycle_captures).is_some()
    }

    /// Whether a match starts at or after `start`, for a boolean `test`: a regular pattern
    /// needs neither capture slots nor the leftmost match's end.
    pub(super) fn is_match(&self, input: Input<'_>, start: usize) -> bool {
        if let Engine::Regular(compiled) = &self.engine
            && !matches!(input, Input::Utf16(_) | Input::Wide(_))
        {
            return compiled.is_match_in(input, start, input.len(), MatchOptions::default());
        }
        exec(self, input, start, false).map(regex::recycle_captures).is_some()
    }

    pub(super) fn stream(&self, anchored: bool) -> Option<RegexStream> {
        match &self.engine {
            Engine::Regular(compiled) => compiled.stream(anchored),
            Engine::Extended { .. } => None,
        }
    }
}

struct Compiler {
    insts: Vec<Inst>,
    sets: Vec<CharSet>,
    registers: usize,
    unicode: bool,
    class_sets: bool,
}

impl Compiler {
    fn register(&mut self) -> usize {
        self.registers += 1;
        self.registers - 1
    }

    fn here(&self) -> usize {
        self.insts.len()
    }

    /// The test of a single-character node, if `node` is one.
    fn test(&mut self, node: &Node, mode: Mode) -> Option<Test> {
        Some(match node {
            Node::Char(c) => {
                if mode.ignore_case {
                    Test::CharFold(charset::canonicalize(*c, self.unicode))
                } else {
                    Test::Char(*c)
                }
            }
            Node::Any => Test::Any { dot_all: mode.dot_all },
            Node::Class { set, invert } => {
                let set_mode = if mode.ignore_case && self.class_sets { SetMode::Folded } else { SetMode::Exact };
                // Ignoring case outside `v`, a character is in the class when some member
                // canonicalizes alike: the set closed under Canonicalize once holds exactly those.
                let set = if mode.ignore_case && !self.class_sets {
                    let fold = if self.unicode { CaseFold::JsUnicode } else { CaseFold::JsLegacy };
                    let closed = regex::charset::close_case_fold(&JitCharSet::from_sorted_ranges(set.ranges()), fold);
                    CharSet::from_ranges(closed.ranges().to_vec())
                } else {
                    set.clone()
                };
                self.sets.push(set);
                Test::Set { index: self.sets.len() - 1, mode: set_mode, invert: *invert }
            }
            _ => return None,
        })
    }

    fn emit(&mut self, node: &Node, mode: Mode, back: bool) {
        if let Some(test) = self.test(node, mode) {
            self.insts.push(Inst::One { test, back });
            return;
        }
        match node {
            Node::Empty | Node::Char(_) | Node::Any | Node::Class { .. } => {}
            Node::Seq(nodes) => {
                if back {
                    for node in nodes.iter().rev() {
                        self.emit(node, mode, back);
                    }
                } else {
                    for node in nodes {
                        self.emit(node, mode, back);
                    }
                }
            }
            Node::Alt(alternatives) => {
                let mut jumps = Vec::new();
                let (last, rest) = alternatives.split_last().expect("an alternation has alternatives");
                for alternative in rest {
                    let split = self.here();
                    self.insts.push(Inst::Split { second: 0 });
                    self.emit(alternative, mode, back);
                    jumps.push(self.here());
                    self.insts.push(Inst::Jump(0));
                    let next = self.here();
                    self.insts[split] = Inst::Split { second: next };
                }
                self.emit(last, mode, back);
                let end = self.here();
                for jump in jumps {
                    self.insts[jump] = Inst::Jump(end);
                }
            }
            Node::Capture { node, index } => {
                let register = self.register();
                self.insts.push(Inst::GroupStart { register });
                self.emit(node, mode, back);
                self.insts.push(Inst::GroupEnd { group: *index, register, back });
            }
            Node::Repeat { node, min, max, greedy, first, end } => {
                if *max == 0 {
                    return;
                }
                if !back
                    && first == end
                    && let Some(test) = self.test(node, mode)
                {
                    self.insts.push(Inst::Star { test, min: *min, max: *max, greedy: *greedy });
                    return;
                }
                let counter = self.register();
                let start = self.register();
                self.insts.push(Inst::LoopInit { counter });
                let head = self.here();
                self.insts.push(Inst::LoopHead { counter, min: *min, max: *max, greedy: *greedy, exit: 0 });
                self.insts.push(Inst::LoopBody { start, first: *first, end: *end });
                self.emit(node, mode, back);
                self.insts.push(Inst::LoopTail { counter, start, min: *min, head });
                let exit = self.here();
                self.insts[head] = Inst::LoopHead { counter, min: *min, max: *max, greedy: *greedy, exit };
            }
            Node::LineStart => self.insts.push(Inst::LineStart { multiline: mode.multiline }),
            Node::LineEnd => self.insts.push(Inst::LineEnd { multiline: mode.multiline }),
            Node::WordBoundary { negated } => self.insts.push(Inst::Boundary {
                negated: *negated,
                extended: self.unicode && mode.ignore_case,
            }),
            Node::Look { node, behind, negative } => {
                let look = self.here();
                self.insts.push(Inst::Look { negative: *negative, end: 0 });
                self.emit(node, mode, *behind);
                self.insts.push(Inst::Match);
                let end = self.here();
                self.insts[look] = Inst::Look { negative: *negative, end };
            }
            Node::BackRef(groups) => self.insts.push(Inst::BackRef {
                groups: groups.clone().into_boxed_slice(),
                fold: mode.ignore_case,
                back,
            }),
            Node::Modified { node, mode } => self.emit(node, *mode, back),
        }
    }
}

/// A backtracking record.
enum Entry {
    /// Resume at `pc` with `pos`.
    Branch { pc: usize, pos: usize },
    /// Restore a capture slot.
    Capture { slot: usize, old: usize },
    /// Restore a register.
    Register { index: usize, old: usize },
    /// A greedy `Star` gives back one character: continue at `pc` one character before
    /// `pos`, never before `floor`.
    Greedy { pc: usize, floor: usize, pos: usize },
    /// A lazy `Star` (at `star`) takes one more character after `pos`; it has `count`.
    Lazy { star: usize, pos: usize, count: u32 },
}

struct Matcher<'a> {
    program: &'a Backtracking,
    input: Input<'a>,
    captures: Vec<usize>,
    registers: Vec<usize>,
    stack: Vec<Entry>,
}

/// Matches `program` against `input` from `start` (and, unless `sticky`, each later
/// position). Returns the capture slots: start and end of the match, then of each group.
pub(super) fn exec(program: &Program, input: Input<'_>, start: usize, sticky: bool) -> Option<Vec<usize>> {
    // One search per call over bytes: the shared engine's lean entry, or, before the
    // backtracker's setup, a first byte no match at the only start can begin with.
    if let Input::Latin1(bytes) = input
        && let Engine::Regular(compiled) = &program.engine
    {
        return compiled.exec_latin1(bytes, start, sticky).map(|m| m.captures);
    }
    if program.native().is_some_and(|native| {
        native.rejects_start(input, start, sticky) || native.lacks_required(input, start, input.len(), sticky)
    }) {
        return None;
    }
    let opts = MatchOptions { anchored: sticky, ..MatchOptions::default() };
    let captures = program.captures;
    // Without `m`, a leading `^` matches only at offset zero: never try a later start.
    let anchored = program.anchored();
    // `tier`: the shared engine whose tier policy the backtracker below reports its work to.
    let (program, start, tier) = match &program.engine {
        Engine::Regular(compiled) => {
            // A pattern that matches only BMP characters outside the surrogates, consuming at
            // least one: its matches over astral text lie between code points, so the search
            // reads the points in place (natively once warm), from a start on a point, and maps
            // its positions back to UTF-16 offsets. No copy, in either Unicode mode.
            if let Input::Wide(wide) = input
                && compiled.analysis().bmp_closed
                && compiled.analysis().min_len > 0
                && let Some(from) = wide.point_of(start)
            {
                let points = wide.points();
                let mut captures = compiled.exec(Input::Ucs4(points), from, points.len(), opts)?.captures;
                for slot in &mut captures {
                    if *slot != UNSET {
                        *slot = wide.offset_of(*slot);
                    }
                }
                return Some(captures);
            }
            #[cfg(not(target_family = "wasm"))]
            if let Input::Wide(wide) = input
                && !wide.pairs()
            {
                // The view costs only the units a match inspects, but only the portable
                // matcher reads it. A search that runs past a small budget, proportional
                // to the subject, retries natively over a one-time copy: never much
                // slower than copying up front, and as cheap as the view when it is short.
                if let Some(units) = wide.copied() {
                    return compiled.exec(Input::Ucs2(units), start, units.len(), opts).map(|m| m.captures);
                }
                let budget = i64::try_from(32 + input.len() / 16).unwrap_or(i64::MAX);
                let probe = MatchOptions { budget: Some(budget), ..opts };
                return match compiled.exec_with_budget(input, start, input.len(), probe) {
                    regex::interp::ExecStop::Matched(m) => Some(m.captures),
                    regex::interp::ExecStop::NoMatch => None,
                    regex::interp::ExecStop::Budget { .. } => {
                        let units = Input::Ucs2(wide.utf16());
                        compiled.exec(units, start, units.len(), opts).map(|m| m.captures)
                    }
                    regex::interp::ExecStop::PollError(never) => match never {},
                };
            }
            // UTF-16 is variable-width. Don't scan the whole subject to prove it's BMP
            // on every call: match directly over pairs and lone surrogates.
            let res = if input.pairs() {
                compiled.exec_interp(input, start, input.len(), opts)
            } else {
                compiled.exec(input, start, input.len(), opts)
            };
            return res.map(|m| m.captures);
        }
        #[cfg(target_family = "wasm")]
        Engine::Extended { fallback } => (fallback, start, None::<&CompiledRegex>),
        #[cfg(not(target_family = "wasm"))]
        Engine::Extended { native, fallback } => {
            if anchored && start != 0 {
                return None;
            }
            let mut from = start;
            // An unanchored search of bytes begins at a byte some match can start with (a
            // lookbehind consumes none): with none left there is no match to search for.
            if !sticky
                && let Input::Latin1(bytes) = input
                && let Some(native) = native
            {
                from = native.next_start(bytes, from)?;
            }
            if let Some(native) = native
                && input.encoding().is_fixed_width()
                && let Some((status, found, resume)) = native.try_exec_jit_slice(input, from, input.len(), opts)
            {
                match status {
                    JitStatus::Matched | JitStatus::NoMatch => return found.map(|m| m.captures),
                    JitStatus::Bail => from = resume,
                }
            }
            (fallback, from, native.as_ref())
        }
    };
    let mut matcher = Matcher {
        program,
        input,
        captures: vec![UNSET; 2 * (captures + 1)],
        registers: vec![0; program.registers],
        stack: Vec::new(),
    };
    let literal = match program.insts.first() {
        Some(Inst::One { test: Test::Char(c), back: false }) if *c <= 0xffff => Some(*c),
        _ => None,
    };
    let mut at = start;
    let mut found = None;
    while at <= input.len() {
        if sticky || literal.is_none_or(|c| at < input.len() && input.raw_unit(at) == c) {
            matcher.captures.fill(UNSET);
            matcher.stack.clear();
            if let Some(end) = matcher.run(0, at) {
                matcher.captures[0] = at;
                matcher.captures[1] = end;
                found = Some(end);
                break;
            }
        }
        if sticky || anchored {
            break;
        }
        at = input.advance_one(at, input.len());
    }
    // This backtracker is the pattern's portable tier: charge the units it scanned.
    if let Some(native) = tier {
        let scanned = if sticky || anchored { found.unwrap_or(start) } else { found.unwrap_or(input.len()) };
        native.warmup().charge(scanned.saturating_sub(start) + 1);
    }
    found.map(|_| matcher.captures)
}

const fn is_word(c: u32, extended: bool) -> bool {
    matches!(c, 0x30..=0x39 | 0x41..=0x5A | 0x5F | 0x61..=0x7A) || (extended && matches!(c, 0x17F | 0x212A))
}

impl Matcher<'_> {
    /// The character at `pos` and the position after it.
    fn forward(&self, pos: usize) -> Option<(u32, usize)> {
        self.input.decode_forward(pos, self.input.len())
    }

    /// The character before `pos` and the position before it.
    fn backward(&self, pos: usize) -> Option<(u32, usize)> {
        self.input.decode_backward(pos, 0)
    }

    fn test(&self, test: Test, c: u32) -> bool {
        match test {
            Test::Char(x) => c == x,
            Test::CharFold(x) => charset::canonicalize(c, self.program.unicode) == x,
            Test::Any { dot_all } => dot_all || !charset::is_line_terminator(c),
            Test::Set { index, mode, invert } => {
                let set = &self.program.sets[index];
                let found = match mode {
                    SetMode::Exact => set.contains(c),
                    SetMode::Folded => set.contains(charset::canonicalize(c, true)),
                };
                found != invert
            }
        }
    }

    fn step(&self, test: Test, pos: usize, back: bool) -> Option<usize> {
        let (c, next) = if back { self.backward(pos)? } else { self.forward(pos)? };
        self.test(test, c).then_some(next)
    }

    fn set_capture(&mut self, slot: usize, value: usize) {
        let old = self.captures[slot];
        if old != value {
            self.stack.push(Entry::Capture { slot, old });
            self.captures[slot] = value;
        }
    }

    fn set_register(&mut self, index: usize, value: usize) {
        let old = self.registers[index];
        self.stack.push(Entry::Register { index, old });
        self.registers[index] = value;
    }

    fn word_at(&self, pos: usize, extended: bool) -> bool {
        pos < self.input.len() && is_word(self.input.raw_unit(pos), extended)
    }

    fn line_terminator_at(&self, pos: usize) -> bool {
        pos < self.input.len() && charset::is_line_terminator(self.input.raw_unit(pos))
    }

    /// Matches a backreference at `pos`; the new position on success.
    fn back_reference(&self, groups: &[usize], fold: bool, back: bool, pos: usize) -> Option<usize> {
        let Some(&group) = groups.iter().find(|&&g| self.captures[2 * g] != UNSET) else { return Some(pos) };
        let (start, end) = (self.captures[2 * group], self.captures[2 * group + 1]);
        let length = end - start;
        let range = if back { pos.checked_sub(length)?..pos } else { pos..pos.checked_add(length).filter(|&e| e <= self.input.len())? };
        let same = if fold {
            let canonical = |c: u32| charset::canonicalize(c, self.program.unicode);
            let (mut a, mut b) = (start, range.start);
            while a < end && b < range.end {
                let (x, next_a) = self.input.decode_forward(a, end)?;
                let (y, next_b) = self.input.decode_forward(b, range.end)?;
                if canonical(x) != canonical(y) {
                    return None;
                }
                (a, b) = (next_a, next_b);
            }
            a == end && b == range.end
        } else if let Some(bytes) = self.input.as_bytes() {
            bytes[start..end] == bytes[range.clone()]
        } else if let Some(units) = self.input.as_u16() {
            units[start..end] == units[range.clone()]
        } else {
            (start..end).zip(range.clone()).all(|(a, b)| self.input.raw_unit(a) == self.input.raw_unit(b))
        };
        let to = if back { range.start } else { range.end };
        (same && !self.splits_pair(to)).then_some(to)
    }

    /// Whether `pos` falls between the two units of a surrogate pair in a `u`/`v`-mode
    /// subject, which reads the pair as one code point: no match can end there.
    fn splits_pair(&self, pos: usize) -> bool {
        self.input.pairs()
            && pos > 0
            && pos < self.input.len()
            && (0xD800..0xDC00).contains(&self.input.raw_unit(pos - 1))
            && (0xDC00..0xE000).contains(&self.input.raw_unit(pos))
    }

    /// Runs from `pc` at `pos` until a `Match` (returning the position, with the
    /// choice points above the entry depth still on the stack) or until every choice
    /// point above the entry depth failed (returning `None`, state restored).
    fn run(&mut self, mut pc: usize, mut pos: usize) -> Option<usize> {
        let base = self.stack.len();
        let program = self.program;
        loop {
            let ok = match &program.insts[pc] {
                Inst::One { test, back } => match self.step(*test, pos, *back) {
                    Some(next) => {
                        pos = next;
                        pc += 1;
                        true
                    }
                    None => false,
                },
                Inst::Star { test, min, max, greedy } => {
                    let mut count = 0;
                    let mut at = pos;
                    let target = if *greedy { *max } else { *min };
                    let mut floor = pos;
                    while count < target {
                        let Some(next) = self.step(*test, at, false) else { break };
                        at = next;
                        count += 1;
                        if count == *min {
                            floor = at;
                        }
                    }
                    if count < *min {
                        false
                    } else {
                        if *greedy {
                            if at > floor {
                                self.stack.push(Entry::Greedy { pc: pc + 1, floor, pos: at });
                            }
                        } else if count < *max {
                            self.stack.push(Entry::Lazy { star: pc, pos: at, count });
                        }
                        pos = at;
                        pc += 1;
                        true
                    }
                }
                Inst::LineStart { multiline } => {
                    let ok = pos == 0 || (*multiline && self.line_terminator_at(pos - 1));
                    pc += 1;
                    ok
                }
                Inst::LineEnd { multiline } => {
                    let ok = pos == self.input.len() || (*multiline && self.line_terminator_at(pos));
                    pc += 1;
                    ok
                }
                Inst::Boundary { negated, extended } => {
                    let before = pos > 0 && self.word_at(pos - 1, *extended);
                    let after = self.word_at(pos, *extended);
                    pc += 1;
                    (before != after) != *negated
                }
                Inst::Split { second } => {
                    self.stack.push(Entry::Branch { pc: *second, pos });
                    pc += 1;
                    true
                }
                Inst::Jump(target) => {
                    pc = *target;
                    true
                }
                Inst::GroupStart { register } => {
                    self.set_register(*register, pos);
                    pc += 1;
                    true
                }
                Inst::GroupEnd { group, register, back } => {
                    let other = self.registers[*register];
                    let (start, end) = if *back { (pos, other) } else { (other, pos) };
                    self.set_capture(2 * group, start);
                    self.set_capture(2 * group + 1, end);
                    pc += 1;
                    true
                }
                Inst::BackRef { groups, fold, back } => match self.back_reference(groups, *fold, *back, pos) {
                    Some(next) => {
                        pos = next;
                        pc += 1;
                        true
                    }
                    None => false,
                },
                Inst::LoopInit { counter } => {
                    self.set_register(*counter, 0);
                    pc += 1;
                    true
                }
                Inst::LoopHead { counter, min, max, greedy, exit } => {
                    let count = self.registers[*counter];
                    let (min, max) = (*min as usize, *max as usize);
                    if count < min {
                        pc += 1;
                    } else if count >= max {
                        pc = *exit;
                    } else if *greedy {
                        self.stack.push(Entry::Branch { pc: *exit, pos });
                        pc += 1;
                    } else {
                        self.stack.push(Entry::Branch { pc: pc + 1, pos });
                        pc = *exit;
                    }
                    true
                }
                Inst::LoopBody { start, first, end } => {
                    self.set_register(*start, pos);
                    for group in *first..*end {
                        self.set_capture(2 * group, UNSET);
                        self.set_capture(2 * group + 1, UNSET);
                    }
                    pc += 1;
                    true
                }
                Inst::LoopTail { counter, start, min, head } => {
                    let count = self.registers[*counter];
                    if count >= *min as usize && pos == self.registers[*start] {
                        false
                    } else {
                        self.set_register(*counter, count + 1);
                        pc = *head;
                        true
                    }
                }
                Inst::Look { negative, end } => {
                    let depth = self.stack.len();
                    let matched = self.run(pc + 1, pos).is_some();
                    if matched {
                        // Atomic: drop the body's choice points, keep its undo records.
                        let mut kept = depth;
                        for index in depth..self.stack.len() {
                            if matches!(self.stack[index], Entry::Capture { .. } | Entry::Register { .. }) {
                                self.stack.swap(kept, index);
                                kept += 1;
                            }
                        }
                        self.stack.truncate(kept);
                    }
                    if matched == *negative {
                        if matched {
                            self.unwind(depth);
                        }
                        false
                    } else {
                        pc = *end;
                        true
                    }
                }
                Inst::Match => return Some(pos),
            };
            if ok {
                continue;
            }
            // Backtrack to the latest choice point above `base`, undoing state.
            loop {
                if self.stack.len() == base {
                    return None;
                }
                match self.stack.pop().expect("above the base") {
                    Entry::Capture { slot, old } => self.captures[slot] = old,
                    Entry::Register { index, old } => self.registers[index] = old,
                    Entry::Branch { pc: resume, pos: at } => {
                        pc = resume;
                        pos = at;
                        break;
                    }
                    Entry::Greedy { pc: resume, floor, pos: at } => {
                        let (_, before) = self.backward(at).expect("a consumed character");
                        if before > floor {
                            self.stack.push(Entry::Greedy { pc: resume, floor, pos: before });
                        }
                        pc = resume;
                        pos = before;
                        break;
                    }
                    Entry::Lazy { star, pos: at, count } => {
                        let Inst::Star { test, max, .. } = &program.insts[star] else { unreachable!("a lazy star") };
                        let Some(next) = self.step(*test, at, false) else { continue };
                        if count + 1 < *max {
                            self.stack.push(Entry::Lazy { star, pos: next, count: count + 1 });
                        }
                        pc = star + 1;
                        pos = next;
                        break;
                    }
                }
            }
        }
    }

    /// Pops to `depth`, applying the undo records.
    fn unwind(&mut self, depth: usize) {
        while self.stack.len() > depth {
            match self.stack.pop().expect("above the depth") {
                Entry::Capture { slot, old } => self.captures[slot] = old,
                Entry::Register { index, old } => self.registers[index] = old,
                Entry::Branch { .. } | Entry::Greedy { .. } | Entry::Lazy { .. } => {}
            }
        }
    }
}
