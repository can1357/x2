//! Iterative backtracking bytecode interpreter with selective failure memoization.
//!
//! This module provides the reference and fallback execution engine
//! for [`Hir`] across all five [`Input`] encodings (`Latin1`, `Utf8`, `Ucs2`, `Utf16`, `Ucs4`)
//! and all three dialects (`Rust`, `Python`, `JavaScript`).
//!
//! ## Selective failure memoization
//!
//! Following Davis et al., failure is recorded only after exhausting the alternatives of a
//! join instruction. Subsequent paths, even from later unanchored search starts, skip the
//! failed configuration. The key includes any live bounded-repeat counts and zero-width
//! progress guards. Unbounded counters saturate at their minimum: `(a+)+b`, for example,
//! visits only a constant number of configurations per input position. A paged bitset
//! retains failures for the entire search. A join from which a backreference or capture
//! conditional is reachable is not memoized: its result may depend on capture contents.

use fast_hash::FastMap;

use crate::analysis::{self, Analysis};
use crate::charset::{
    CaseFold, fold_char, is_ascii_word, is_js_line_terminator, is_js_word, is_unicode_word,
};
use crate::hir::{Assertion, Atom, Dialect, Expr, Hir, UNSET};
use crate::input::Input;

/// Execution options controlling anchoring, full-match, empty-match progression, and step budget.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MatchOptions {
    /// Match only at `start` (do not advance the start position).
    pub anchored: bool,
    /// Require the match to reach `end` (Python `re.fullmatch`).
    pub fullmatch: bool,
    /// Reject an empty match right at the initial `start` (for iterator/split progression).
    pub must_advance: bool,
    /// Optional maximum VM step budget (`None` = unlimited).
    pub budget: Option<i64>,
}

/// Raw match result returned by [`Program`] and [`crate::CompiledRegex`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MatchResult {
    /// Start offset in code units (equals `captures[0]`).
    pub start: usize,
    /// Exclusive end offset in code units (equals `captures[1]`).
    pub end: usize,
    /// Flat capture registers of length `2 * (hir.captures + 1)`.
    /// Group `g` spans `captures[2 * g]..captures[2 * g + 1]`, or [`UNSET`] if non-participating.
    pub captures: Vec<usize>,
    /// Most recently closed 1-based capture group (populated when `hir.track_lastindex` is set).
    pub lastindex: Option<usize>,
}

/// Outcome of a budgeted or pollable regex execution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExecStop<E = core::convert::Infallible> {
    /// Pattern matched.
    Matched(MatchResult),
    /// Pattern definitively did not match in the searched range.
    NoMatch,
    /// Step budget expired before finishing; caller may resume from `resume_pos` or abort.
    Budget {
        /// Outer search start position where execution yielded.
        resume_pos: usize,
    },
    /// Caller's poll hook returned an error (e.g. Python `KeyboardInterrupt` or timeout).
    PollError(E),
}

/// Flat bytecode and immutable failure-memo layout shared by all executions.
#[derive(Debug)]
pub struct Program {
    code: Vec<Inst>,
    contexts: Vec<(usize, LiveLoop)>,
    entry: usize,
    groups: usize,
    registers: usize,
    dialect: Dialect,
    track_lastindex: bool,
    anchored_start: bool,
    min_len: usize,
    /// The units a match can begin with ([`Analysis::start_bytes`]): a search that may
    /// begin anywhere skips the others without entering the VM.
    first: Option<Starts>,
}

type Pc = usize;

#[derive(Debug)]
struct Inst {
    op: Op,
    next: Pc,
    // Only join points need memoization; capture reads reachable from a join disable it.
    memo: bool,
    // Loop state that can affect the continuation of this join, excluding enclosing calls.
    context: usize,
}

#[derive(Clone, Copy, Debug)]
struct LiveLoop {
    count: usize,
    normal: usize,
    empty: Option<usize>,
}

#[derive(Clone, Copy, Debug)]
enum Scope {
    Atomic,
    Look { negative: bool, back: Option<usize> },
}

#[derive(Debug)]
enum Op {
    Match,
    Fail,
    Atom(Atom, bool),
    Split(Pc),
    Assert(Assertion),
    Open(usize),
    Close(usize, bool),
    Clear(usize, usize),
    Call {
        entry: Pc,
        scope: Scope,
    },
    Ref(Box<[usize]>, CaseFold, bool),
    Exists(usize, Pc),
    Init(usize),
    Repeat {
        count: usize,
        min: u32,
        max: u32,
        exit: Pc,
        greedy: bool,
    },
    Iter {
        count: usize,
        saturation: usize,
        mark: Option<usize>,
        min: usize,
    },
    EndIter {
        mark: usize,
        exit: Pc,
    },
}

struct Compiler {
    code: Vec<Inst>,
    registers: usize,
    live: usize,
    contexts: Vec<(usize, LiveLoop)>,
    dialect: Dialect,
}

impl Compiler {
    fn emit(&mut self, op: Op, next: Pc) -> Pc {
        let pc = self.code.len();
        self.code.push(Inst {
            op,
            next,
            memo: false,
            context: self.live,
        });
        pc
    }

    fn call(&mut self, body: &Expr, reverse: bool, scope: Scope, next: Pc) -> Pc {
        let outer = core::mem::replace(&mut self.live, UNSET);
        let done = self.emit(Op::Match, 0);
        let entry = self.expr(body, reverse, done);
        self.live = outer;
        self.emit(Op::Call { entry, scope }, next)
    }

    fn expr(&mut self, expr: &Expr, rev: bool, next: Pc) -> Pc {
        match expr {
            Expr::Empty => next,
            Expr::Fail => self.emit(Op::Fail, 0),
            Expr::Assert(a) => self.emit(Op::Assert(*a), next),
            Expr::Atom(a) => self.emit(Op::Atom(a.clone(), rev), next),
            Expr::Literal(chars) => {
                let mut tail = next;
                if rev {
                    for &c in chars {
                        tail = self.emit(Op::Atom(Atom::Char(c), true), tail);
                    }
                } else {
                    for &c in chars.iter().rev() {
                        tail = self.emit(Op::Atom(Atom::Char(c), false), tail);
                    }
                }
                tail
            }
            Expr::Concat(items) => {
                let mut tail = next;
                if rev {
                    for e in items {
                        tail = self.expr(e, true, tail);
                    }
                } else {
                    for e in items.iter().rev() {
                        tail = self.expr(e, false, tail);
                    }
                }
                tail
            }
            Expr::Alt(items) => {
                let Some((last, rest)) = items.split_last() else {
                    return self.emit(Op::Fail, 0);
                };
                let mut tail = self.expr(last, rev, next);
                for e in rest.iter().rev() {
                    let first = self.expr(e, rev, next);
                    tail = self.emit(Op::Split(tail), first);
                }
                tail
            }
            Expr::Capture { index, body } => {
                let close = self.emit(Op::Close(*index, rev), next);
                let body = self.expr(body, rev, close);
                self.emit(Op::Open(*index), body)
            }
            Expr::RepeatAtom {
                atom,
                min,
                max,
                greedy,
                possessive,
            } => self.repeat(
                &Expr::Atom(atom.clone()),
                *min,
                *max,
                *greedy,
                *possessive,
                0,
                0,
                rev,
                next,
            ),
            Expr::Repeat {
                body,
                min,
                max,
                greedy,
                possessive,
                clear_first,
                clear_end,
            } => self.repeat(
                body,
                *min,
                *max,
                *greedy,
                *possessive,
                *clear_first,
                *clear_end,
                rev,
                next,
            ),
            Expr::Atomic(body) => self.call(body, rev, Scope::Atomic, next),
            Expr::Look {
                body,
                behind,
                negative,
                fixed_back,
            } => {
                // JS always matches lookbehind right-to-left, including when its width is known.
                let rtl = *behind && (fixed_back.is_none() || self.dialect == Dialect::JavaScript);
                let back = if *behind && !rtl { *fixed_back } else { None };
                self.call(
                    body,
                    rtl,
                    Scope::Look {
                        negative: *negative,
                        back,
                    },
                    next,
                )
            }
            Expr::BackRef { groups, fold } => {
                self.emit(Op::Ref(groups.clone().into(), *fold, rev), next)
            }
            Expr::GroupExists { group, yes, no } => {
                let yes = self.expr(yes, rev, next);
                let no = self.expr(no, rev, next);
                self.emit(Op::Exists(*group, no), yes)
            }
        }
    }

    fn repeat(
        &mut self,
        body: &Expr,
        min: u32,
        max: u32,
        greedy: bool,
        possessive: bool,
        clear_first: usize,
        clear_end: usize,
        rev: bool,
        next: Pc,
    ) -> Pc {
        if max < min {
            return self.emit(Op::Fail, 0);
        }
        if max == 0 {
            return next;
        }
        let outer = possessive.then(|| core::mem::replace(&mut self.live, UNSET));
        let exit = if possessive {
            self.emit(Op::Match, 0)
        } else {
            next
        };
        let nullable = may_be_empty(body);
        let count = self.registers;
        self.registers += 1;
        let mark = (nullable && min != max).then(|| {
            let r = self.registers;
            self.registers += 1;
            r
        });
        // Beyond min, the count of an unbounded repeat cannot affect acceptance. Saturating
        // it makes each regular join a finite-state configuration independent of input length.
        let saturation = if max == u32::MAX {
            min as usize
        } else {
            max as usize
        };
        let parent = self.live;
        let loop_ctx = LiveLoop {
            count,
            normal: saturation,
            empty: None,
        };
        self.live = self.contexts.len();
        self.contexts.push((parent, loop_ctx));
        let head_ctx = self.live;
        let head = self.emit(
            Op::Repeat {
                count,
                min,
                max,
                exit,
                greedy: greedy || possessive,
            },
            0,
        );
        if mark.is_some() {
            self.live = self.contexts.len();
            self.contexts.push((
                parent,
                LiveLoop {
                    empty: mark,
                    ..loop_ctx
                },
            ));
        }
        let end = mark.map_or(head, |m| self.emit(Op::EndIter { mark: m, exit }, head));
        let body_pc = if possessive && !matches!(body, Expr::Atom(_)) {
            self.call(body, rev, Scope::Atomic, end)
        } else {
            self.expr(body, rev, end)
        };
        let clear = if clear_first < clear_end {
            self.emit(Op::Clear(clear_first, clear_end), body_pc)
        } else {
            body_pc
        };
        self.live = head_ctx;
        let iter = self.emit(
            Op::Iter {
                count,
                saturation,
                mark,
                min: min as usize,
            },
            clear,
        );
        self.code[head].next = iter;
        self.live = parent;
        let entry = self.emit(Op::Init(count), head);
        if let Some(outer) = outer {
            self.live = outer;
            self.emit(
                Op::Call {
                    entry,
                    scope: Scope::Atomic,
                },
                next,
            )
        } else {
            entry
        }
    }
}

fn may_be_empty(expr: &Expr) -> bool {
    match expr {
        Expr::Empty | Expr::Assert(_) | Expr::Look { .. } | Expr::BackRef { .. } => true,
        Expr::Fail | Expr::Atom(_) => false,
        Expr::Literal(v) => v.is_empty(),
        Expr::Alt(v) => v.iter().any(may_be_empty),
        Expr::Concat(v) => v.iter().all(may_be_empty),
        Expr::Atomic(body) | Expr::Capture { body, .. } => may_be_empty(body),
        Expr::RepeatAtom { min, .. } => *min == 0,
        Expr::Repeat { min, body, .. } => *min == 0 || may_be_empty(body),
        Expr::GroupExists { yes, no, .. } => may_be_empty(yes) || may_be_empty(no),
    }
}

impl Program {
    /// Compiles `hir` to ordered bytecode with one entry for each alternation or repeat join.
    pub fn compile(hir: &Hir) -> Self {
        Self::with_analysis(hir, &analysis::analyze(hir))
    }

    pub(crate) fn with_analysis(hir: &Hir, info: &Analysis) -> Self {
        let groups = hir.captures.checked_add(1).expect("capture group count");
        let mut c = Compiler {
            code: Vec::new(),
            registers: groups
                .checked_mul(3)
                .and_then(|n| n.checked_add(1))
                .expect("capture register count"),
            live: UNSET,
            contexts: Vec::new(),
            dialect: hir.dialect,
        };
        let done = c.emit(Op::Match, 0);
        let entry = c.expr(&hir.root, false, done);
        let mut preds = vec![Vec::new(); c.code.len()];
        let mut sensitive = vec![false; c.code.len()];
        let mut work = Vec::new();
        for (pc, inst) in c.code.iter().enumerate() {
            if matches!(inst.op, Op::Match | Op::Fail) {
                continue;
            }
            preds[inst.next].push(pc);
            match &inst.op {
                Op::Split(to)
                | Op::Repeat { exit: to, .. }
                | Op::EndIter { exit: to, .. }
                | Op::Call { entry: to, .. }
                | Op::Exists(_, to) => preds[*to].push(pc),
                _ => {}
            }
            match &inst.op {
                Op::Exists(g, _) | Op::Open(g) | Op::Close(g, _) => {
                    assert!(*g > 0 && *g < groups, "capture group out of bounds");
                }
                Op::Ref(gs, ..) => assert!(
                    gs.iter().all(|&g| g > 0 && g < groups),
                    "invalid capture reference"
                ),
                Op::Clear(lo, hi) => assert!(*lo > 0 && *hi <= groups, "invalid capture reset"),
                _ => {}
            }
            if matches!(inst.op, Op::Exists(..) | Op::Ref(..)) {
                sensitive[pc] = true;
                work.push(pc);
            }
        }
        while let Some(pc) = work.pop() {
            for &p in &preds[pc] {
                if !sensitive[p] {
                    sensitive[p] = true;
                    work.push(p);
                }
            }
        }
        for (pc, inst) in c.code.iter_mut().enumerate() {
            // The outer search adds one predecessor to `entry`. Without an internal
            // predecessor each start visits it at a new position: no memo hit is possible.
            inst.memo = !sensitive[pc] && preds[pc].len() + usize::from(pc == entry) >= 2;
        }
        Self {
            code: c.code,
            contexts: c.contexts,
            entry,
            groups,
            registers: c.registers,
            dialect: hir.dialect,
            track_lastindex: hir.track_lastindex,
            anchored_start: info.anchored_start,
            min_len: info.min_len,
            first: Starts::of(info),
        }
    }
    /// Number of capturing groups (excluding group 0).
    #[inline]
    pub const fn captures(&self) -> usize {
        self.groups - 1
    }

    /// Dialect semantics of this compiled program.
    #[inline]
    pub const fn dialect(&self) -> Dialect {
        self.dialect
    }

    /// Runs the interpreter on `input` over `[start, end)` with `opts`.
    ///
    /// Returns `None` if no match exists or if `opts.budget` is exhausted before matching.
    pub fn exec(
        &self,
        input: Input<'_>,
        start: usize,
        end: usize,
        opts: MatchOptions,
    ) -> Option<MatchResult> {
        match self.exec_with_budget(input, start, end, opts) {
            ExecStop::Matched(m) => Some(m),
            ExecStop::NoMatch | ExecStop::Budget { .. } => None,
            ExecStop::PollError(never) => match never {},
        }
    }

    /// Runs the interpreter with optional step budget, distinguishing `NoMatch` from `Budget`.
    pub fn exec_with_budget(
        &self,
        input: Input<'_>,
        start: usize,
        end: usize,
        opts: MatchOptions,
    ) -> ExecStop {
        self.exec_with_poll(input, start, end, opts, 0, || Ok(()))
    }

    /// Runs the interpreter with an optional step budget and periodic poll hook.
    ///
    /// Every `poll_interval` VM steps (when `poll_interval > 0`), `poll()` is invoked; if it
    /// returns `Err(e)`, execution immediately yields [`ExecStop::PollError`].
    pub fn exec_with_poll<E, F>(
        &self,
        input: Input<'_>,
        start: usize,
        end: usize,
        opts: MatchOptions,
        poll_interval: u32,
        poll: F,
    ) -> ExecStop<E>
    where
        F: FnMut() -> Result<(), E>,
    {
        self.exec_counted(input, start, end, opts, poll_interval, poll).0
    }

    /// [`Self::exec_with_poll`], also returning the number of VM steps it took: the work the
    /// tier policy ([`crate::tier`]) charges to the pattern.
    pub(crate) fn exec_counted<E, F>(
        &self,
        input: Input<'_>,
        start: usize,
        end: usize,
        opts: MatchOptions,
        poll_interval: u32,
        mut poll: F,
    ) -> (ExecStop<E>, usize)
    where
        F: FnMut() -> Result<(), E>,
    {
        let end = end.min(input.len());
        let Some(start) = search_start(input, start, end, opts.anchored, self.dialect) else {
            return (ExecStop::NoMatch, 0);
        };
        if self.anchored_start && start != 0 {
            return (ExecStop::NoMatch, 0);
        }
        let mut timer = Timer {
            budget: opts.budget,
            period: poll_interval,
            left: poll_interval,
            poll: &mut poll,
            steps: 0,
        };
        let stop = self.run_timed(input, start, end, opts, &mut timer);
        (stop, timer.steps)
    }

    /// The search loop of [`Self::exec_counted`] over a clamped, aligned `start..end`.
    fn run_timed<E, F>(
        &self,
        input: Input<'_>,
        start: usize,
        end: usize,
        opts: MatchOptions,
        timer: &mut Timer<'_, F>,
    ) -> ExecStop<E>
    where
        F: FnMut() -> Result<(), E>,
    {
        let mut vm = Vm {
            prog: self,
            input,
            end,
            regs: vec![UNSET; self.registers],
            undo: Vec::new(),
            choices: Vec::new(),
            calls: Vec::new(),
            path: Vec::new(),
            failures: FastMap::default(),
            contexts: FastMap::default(),
            key_buf: Vec::new(),
        };
        let mut at = start;
        // Polling callers must still get a callback while examining a long rejected prefix.
        let first = self.first.as_ref().filter(|_| {
            timer.period == 0 && self.min_len != 0 && !(self.anchored_start || opts.anchored || opts.fullmatch)
        });
        while at <= end && end - at >= self.min_len {
            if let Some(mask) = first {
                at = mask.next(input, at, end);
                if end - at < self.min_len {
                    break;
                }
            }
            match vm.run(at, start, opts, timer) {
                Ok(Some(to)) => {
                    vm.regs[0] = at;
                    vm.regs[1] = to;
                    let last = vm.regs[3 * self.groups];
                    vm.regs.truncate(2 * self.groups);
                    return ExecStop::Matched(MatchResult {
                        start: at,
                        end: to,
                        captures: vm.regs,
                        lastindex: (last != UNSET).then_some(last),
                    });
                }
                Ok(None) => {}
                Err(Stopped::Budget) => return ExecStop::Budget { resume_pos: at },
                Err(Stopped::Poll(e)) => return ExecStop::PollError(e),
            }
            if at == end || self.anchored_start || opts.anchored {
                break;
            }
            at = input.advance_one(at, end);
            vm.regs.fill(UNSET);
        }
        ExecStop::NoMatch
    }
}

/// The units a match can begin with: those below 256 in `mask` ([`Analysis::start_bytes`]),
/// and every wider one unless the set is `closed` ([`Analysis::start_closed`]).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Starts {
    mask: [u64; 4],
    closed: bool,
    /// The one to three members of a closed `mask`, the first repeated into unused slots.
    members: Option<[u8; 3]>,
}

impl Starts {
    pub(crate) fn of(info: &Analysis) -> Option<Self> {
        let mask = info.start_bytes?;
        let closed = info.start_closed;
        Some(Self { mask, closed, members: if closed { few_members(&mask) } else { None } })
    }

    /// The first position in `at..end` (else `end`) whose unit may begin a match: one in the
    /// mask, or a unit it does not decide (at least 256 unless it is closed; at least 128 in
    /// UTF-8, where such bytes belong to wider characters). Every position skipped is a char
    /// boundary's unit that starts no match, so the search finds the same leftmost match.
    pub(crate) fn next(&self, input: Input<'_>, at: usize, end: usize) -> usize {
        let mask = &self.mask;
        // A closed mask decides every unit but UTF-8's wider bytes, which only begin a sequence.
        let decided = match input {
            Input::Utf8(_) => 0x80,
            _ if self.closed => u32::MAX,
            _ => 0x100,
        };
        let starts = |unit: u32| unit >= decided || unit < 0x100 && mask[(unit >> 6) as usize] >> (unit & 63) & 1 != 0;
        match input {
            Input::Latin1(bytes) => bytes[at..end].iter().position(|&b| starts(u32::from(b))).map_or(end, |k| at + k),
            Input::Ucs2(units) | Input::Utf16(units) => {
                let units = &units[at..end];
                if units.len() > 32 && let Some(members) = self.members {
                    return crate::analysis::find_units3(units, members).map_or(end, |k| at + k);
                }
                units.iter().position(|&u| starts(u32::from(u))).map_or(end, |k| at + k)
            }
            Input::Ucs4(points) => points[at..end].iter().position(|&p| starts(p)).map_or(end, |k| at + k),
            Input::Utf8(text) => {
                text.as_bytes()[at..end].iter().position(|&b| starts(u32::from(b))).map_or(end, |k| at + k)
            }
            Input::Wide(view) => view.find_unit(at, end, starts),
        }
    }
}

/// The one to three members of `mask`, the first repeated into the unused slots.
fn few_members(mask: &[u64; 4]) -> Option<[u8; 3]> {
    let mut members = [0u8; 3];
    let mut count = 0;
    for (word, &bits) in (0u8..).zip(mask) {
        let mut bits = bits;
        while bits != 0 {
            *members.get_mut(count)? = word * 64 + bits.trailing_zeros() as u8;
            count += 1;
            bits &= bits - 1;
        }
    }
    match count {
        0 => None,
        1 => Some([members[0]; 3]),
        2 => Some([members[0], members[1], members[0]]),
        _ => Some(members),
    }
}

#[inline]
pub(crate) fn search_start(
    input: Input<'_>,
    mut start: usize,
    end: usize,
    anchored: bool,
    dialect: Dialect,
) -> Option<usize> {
    if start > end {
        return None;
    }
    match input {
        Input::Utf8(s) => {
            if !s.is_char_boundary(end) || (anchored && !s.is_char_boundary(start)) {
                return None;
            }
            while !s.is_char_boundary(start) {
                start += 1;
            }
        }
        Input::Utf16(_) | Input::Wide(_)
            if input.pairs()
                && dialect == Dialect::JavaScript
                && start > 0
                && start < end
                && (0xdc00..0xe000).contains(&input.raw_unit(start))
                && (0xd800..0xdc00).contains(&input.raw_unit(start - 1)) =>
        {
            start -= 1;
        }
        _ => {}
    }
    Some(start)
}

enum Stopped<E> {
    Budget,
    Poll(E),
}

struct Timer<'a, F> {
    budget: Option<i64>,
    period: u32,
    left: u32,
    poll: &'a mut F,
    /// Steps taken so far.
    steps: usize,
}

impl<E, F: FnMut() -> Result<(), E>> Timer<'_, F> {
    #[inline]
    fn tick(&mut self) -> Result<(), Stopped<E>> {
        self.steps = self.steps.wrapping_add(1);
        if let Some(rem) = &mut self.budget {
            if *rem <= 0 {
                return Err(Stopped::Budget);
            }
            *rem -= 1;
        }
        if self.period != 0 {
            self.left -= 1;
            if self.left == 0 {
                self.left = self.period;
                (self.poll)().map_err(Stopped::Poll)?;
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct Choice {
    pc: Pc,
    pos: usize,
    undo: usize,
    path: usize,
}

struct Call {
    scope: Scope,
    resume: Choice,
    choices: usize,
}

#[derive(Clone, Copy)]
struct Key {
    pc: Pc,
    state: usize,
    pos: usize,
}

struct Vm<'a> {
    prog: &'a Program,
    input: Input<'a>,
    end: usize,
    // Start/end pairs, pending opens, lastindex, then repeat counters and progress marks.
    regs: Vec<usize>,
    undo: Vec<(usize, usize)>,
    choices: Vec<Choice>,
    calls: Vec<Call>,
    path: Vec<Key>,
    // Each page covers 1024 positions; only pages with proven failures are allocated. Never
    // evict a failure during an execution: doing so would void the work bound on long inputs.
    failures: FastMap<(Pc, usize, usize), Box<[u64; 16]>>,
    contexts: FastMap<Vec<usize>, usize>,
    key_buf: Vec<usize>,
}

impl Vm<'_> {
    fn set(&mut self, slot: usize, value: usize) {
        if value != self.regs[slot] {
            if !self.choices.is_empty() || !self.calls.is_empty() {
                self.undo.push((slot, self.regs[slot]));
            }
            self.regs[slot] = value;
        }
    }

    fn restore(&mut self, len: usize) {
        for (r, v) in self.undo.drain(len..).rev() {
            self.regs[r] = v;
        }
    }

    fn confirm(&mut self, len: usize) {
        for Key { pc, state, pos } in self.path.drain(len..) {
            self.failures.entry((pc, state, pos >> 10)).or_default()[(pos >> 6) & 15] |=
                1 << (pos & 63);
        }
    }

    fn visited(&mut self, pc: Pc, pos: usize) -> bool {
        let scopes = &self.prog.contexts;
        let context = self.prog.code[pc].context;
        let live = || {
            std::iter::successors((context != UNSET).then_some(context), |&id| {
                let parent = scopes[id].0;
                (parent != UNSET).then_some(parent)
            })
            .map(|id| scopes[id].1)
        };
        // The common state of an unbounded loop beyond its minimum is context zero. Its
        // counters and progress guards need neither a heap tuple nor a hash lookup.
        let normal = live()
            .all(|v| self.regs[v.count] == v.normal && v.empty.is_none_or(|i| self.regs[i] != pos));
        let state = if normal {
            0
        } else {
            self.key_buf.clear();
            for v in live() {
                self.key_buf.push(self.regs[v.count]);
                self.key_buf
                    .push(usize::from(v.empty.is_some_and(|i| self.regs[i] == pos)));
            }
            if let Some(&id) = self.contexts.get(&self.key_buf) {
                id
            } else {
                let id = self.contexts.len() + 1;
                self.contexts.insert(self.key_buf.clone(), id);
                id
            }
        };
        if self
            .failures
            .get(&(pc, state, pos >> 10))
            .is_some_and(|p| p[(pos >> 6) & 15] & (1 << (pos & 63)) != 0)
        {
            return true;
        }
        self.path.push(Key { pc, pos, state });
        false
    }

    const fn checkpoint(&self, pc: Pc, pos: usize) -> Choice {
        Choice {
            pc,
            pos,
            undo: self.undo.len(),
            path: self.path.len(),
        }
    }

    fn span(&self, group: usize) -> Option<(usize, usize)> {
        let lo = self.regs[2 * group];
        let hi = self.regs[2 * group + 1];
        (lo <= hi && hi != UNSET).then_some((lo, hi))
    }

    fn read_char(&self, pos: usize, reverse: bool) -> Option<(u32, usize)> {
        if reverse {
            self.input.decode_backward(pos, 0)
        } else {
            self.input.decode_forward(pos, self.end)
        }
    }

    fn backref<E, F: FnMut() -> Result<(), E>>(
        &self,
        groups: &[usize],
        fold: CaseFold,
        mut pos: usize,
        rev: bool,
        timer: &mut Timer<'_, F>,
    ) -> Result<Option<usize>, Stopped<E>> {
        let Some((lo, hi)) = groups.iter().find_map(|&g| self.span(g)) else {
            return Ok((self.prog.dialect == Dialect::JavaScript).then_some(pos));
        };
        let (mut from, limit) = if rev { (hi, lo) } else { (lo, hi) };
        while from != limit {
            timer.tick()?;
            let captured = if rev {
                self.input.decode_backward(from, lo)
            } else {
                self.input.decode_forward(from, hi)
            };
            let Some(((a, next_from), (b, next_pos))) = captured.zip(self.read_char(pos, rev))
            else {
                return Ok(None);
            };
            if a != b && fold_char(a, fold) != fold_char(b, fold) {
                return Ok(None);
            }
            from = next_from;
            pos = next_pos;
        }
        Ok(Some(pos))
    }

    fn step_back<E, F: FnMut() -> Result<(), E>>(
        &self,
        mut pos: usize,
        chars: usize,
        timer: &mut Timer<'_, F>,
    ) -> Result<Option<usize>, Stopped<E>> {
        if self.input.encoding().is_fixed_width() {
            return Ok(pos.checked_sub(chars));
        }
        for _ in 0..chars {
            timer.tick()?;
            let Some((_, prev)) = self.input.decode_backward(pos, 0) else {
                return Ok(None);
            };
            pos = prev;
        }
        Ok(Some(pos))
    }
    #[inline]
    fn eval_assertion(&self, kind: Assertion, pos: usize) -> bool {
        match kind {
            Assertion::StartText => pos == 0,
            Assertion::EndText => pos == self.end,
            Assertion::EndTextOrBeforeFinalNewline => {
                pos == self.end
                    || (pos < self.end
                        && self.input.decode_forward(pos, self.end) == Some((0x0A, self.end)))
            }
            Assertion::StartLineLf => {
                pos == 0
                    || self
                        .input
                        .decode_backward(pos, 0)
                        .is_some_and(|(ch, _)| ch == 0x0A)
            }
            Assertion::EndLineLf => {
                pos == self.end
                    || self
                        .input
                        .decode_forward(pos, self.end)
                        .is_some_and(|(ch, _)| ch == 0x0A)
            }
            Assertion::StartLineJs => {
                pos == 0
                    || self
                        .input
                        .decode_backward(pos, 0)
                        .is_some_and(|(ch, _)| is_js_line_terminator(ch))
            }
            Assertion::EndLineJs => {
                pos == self.end
                    || self
                        .input
                        .decode_forward(pos, self.end)
                        .is_some_and(|(ch, _)| is_js_line_terminator(ch))
            }
            Assertion::WordBoundaryAscii | Assertion::NotWordBoundaryAscii => {
                let prev = self
                    .input
                    .decode_backward(pos, 0)
                    .is_some_and(|(ch, _)| is_ascii_word(ch));
                let next = self
                    .input
                    .decode_forward(pos, self.end)
                    .is_some_and(|(ch, _)| is_ascii_word(ch));
                (prev != next) ^ matches!(kind, Assertion::NotWordBoundaryAscii)
            }
            Assertion::WordBoundaryUnicode | Assertion::NotWordBoundaryUnicode => {
                let prev = self
                    .input
                    .decode_backward(pos, 0)
                    .is_some_and(|(ch, _)| is_unicode_word(ch));
                let next = self
                    .input
                    .decode_forward(pos, self.end)
                    .is_some_and(|(ch, _)| is_unicode_word(ch));
                (prev != next) ^ matches!(kind, Assertion::NotWordBoundaryUnicode)
            }
            Assertion::WordBoundaryJsExtended | Assertion::NotWordBoundaryJsExtended => {
                let prev = self
                    .input
                    .decode_backward(pos, 0)
                    .is_some_and(|(ch, _)| is_js_word(ch, true));
                let next = self
                    .input
                    .decode_forward(pos, self.end)
                    .is_some_and(|(ch, _)| is_js_word(ch, true));
                (prev != next) ^ matches!(kind, Assertion::NotWordBoundaryJsExtended)
            }
        }
    }

    fn run<E, F: FnMut() -> Result<(), E>>(
        &mut self,
        at: usize,
        initial: usize,
        opts: MatchOptions,
        timer: &mut Timer<'_, F>,
    ) -> Result<Option<usize>, Stopped<E>> {
        let prog = self.prog;
        let mut pc = prog.entry;
        let mut pos = at;
        'dispatch: loop {
            timer.tick()?;
            let inst = &prog.code[pc];
            if !inst.memo || !self.visited(pc, pos) {
                let mut next = inst.next;
                let ok = match &inst.op {
                    Op::Match => {
                        if let Some(frame) = self.calls.pop() {
                            // First subprogram success commits its alternatives. Captures survive
                            // a positive look/atomic group, but never a negative look.
                            self.choices.truncate(frame.choices);
                            self.path.truncate(frame.resume.path);
                            next = frame.resume.pc;
                            match frame.scope {
                                Scope::Atomic => true,
                                Scope::Look { negative, .. } => {
                                    pos = frame.resume.pos;
                                    if negative {
                                        self.restore(frame.resume.undo);
                                    }
                                    !negative
                                }
                            }
                        } else if (!opts.fullmatch || pos == self.end)
                            && (!opts.must_advance || pos != initial)
                        {
                            return Ok(Some(pos));
                        } else {
                            false
                        }
                    }
                    Op::Fail => false,
                    Op::Atom(a, rev) => {
                        if let Some((_, to)) =
                            self.read_char(pos, *rev).filter(|(ch, _)| a.matches(*ch))
                        {
                            pos = to;
                            true
                        } else {
                            false
                        }
                    }
                    Op::Assert(a) => self.eval_assertion(*a, pos),
                    Op::Split(alt) => {
                        self.choices.push(self.checkpoint(*alt, pos));
                        true
                    }
                    Op::Open(g) => {
                        self.set(2 * prog.groups + g, pos);
                        if prog.dialect != Dialect::JavaScript {
                            self.set(2 * g, pos);
                        }
                        true
                    }
                    Op::Close(g, rev) => {
                        let start = self.regs[2 * prog.groups + g];
                        let (lo, hi) = if *rev { (pos, start) } else { (start, pos) };
                        self.set(2 * g, lo);
                        self.set(2 * g + 1, hi);
                        if prog.track_lastindex {
                            self.set(3 * prog.groups, *g);
                        }
                        true
                    }
                    Op::Clear(lo, hi) => {
                        for slot in 2 * lo..2 * hi {
                            self.set(slot, UNSET);
                        }
                        true
                    }
                    Op::Exists(g, no) => {
                        if self.span(*g).is_none() {
                            next = *no;
                        }
                        true
                    }
                    Op::Ref(groups, fold, rev) => {
                        if let Some(to) = self.backref(groups, *fold, pos, *rev, timer)? {
                            pos = to;
                            true
                        } else {
                            false
                        }
                    }
                    Op::Call { entry, scope } => {
                        let from = match scope {
                            Scope::Look {
                                back: Some(chars), ..
                            } => self.step_back(pos, *chars, timer)?,
                            _ => Some(pos),
                        };
                        if let Some(from) = from {
                            self.calls.push(Call {
                                scope: *scope,
                                resume: self.checkpoint(next, pos),
                                choices: self.choices.len(),
                            });
                            next = *entry;
                            pos = from;
                            true
                        } else {
                            matches!(scope, Scope::Look { negative: true, .. })
                        }
                    }
                    Op::Init(r) => {
                        self.set(*r, 0);
                        true
                    }
                    Op::Repeat {
                        count,
                        min,
                        max,
                        exit,
                        greedy,
                    } => {
                        let n = self.regs[*count];
                        if *max != u32::MAX && n >= *max as usize {
                            next = *exit;
                        } else if n >= *min as usize {
                            let (first, second) = if *greedy {
                                (next, *exit)
                            } else {
                                (*exit, next)
                            };
                            self.choices.push(self.checkpoint(second, pos));
                            next = first;
                        }
                        true
                    }
                    Op::Iter {
                        count,
                        saturation,
                        mark,
                        min,
                    } => {
                        let n = self.regs[*count];
                        if let Some(m) = mark {
                            self.set(*m, if n >= *min { pos } else { UNSET });
                        }
                        if n < *saturation {
                            self.set(*count, n + 1);
                        }
                        true
                    }
                    Op::EndIter { mark, exit } => {
                        if self.regs[*mark] == pos {
                            next = *exit;
                            prog.dialect != Dialect::JavaScript
                        } else {
                            true
                        }
                    }
                };
                if ok {
                    pc = next;
                    continue;
                }
            }
            loop {
                timer.tick()?;
                if self.choices.len() > self.calls.last().map_or(0, |f| f.choices) {
                    let choice = self.choices.pop().expect("choice in current scope");
                    self.confirm(choice.path);
                    self.restore(choice.undo);
                    pc = choice.pc;
                    pos = choice.pos;
                    continue 'dispatch;
                }
                let Some(frame) = self.calls.pop() else {
                    self.confirm(0);
                    self.undo.clear();
                    return Ok(None);
                };
                self.confirm(frame.resume.path);
                self.restore(frame.resume.undo);
                if matches!(frame.scope, Scope::Look { negative: true, .. }) {
                    pc = frame.resume.pc;
                    pos = frame.resume.pos;
                    continue 'dispatch;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::{ParseFlags, parse};

    #[test]
    fn nested_repeat_failures_are_shared_across_search_starts() {
        let h = parse("(a+)+b", ParseFlags::new()).unwrap();
        let p = Program::compile(&h);
        let text = "a".repeat(4096);
        // Deterministic work bound rather than a wall-clock threshold; run the VM directly
        // so neither a prefilter nor a one-byte DFA can hide repeated exploration.
        let opts = MatchOptions {
            budget: Some(256 * text.len() as i64),
            ..MatchOptions::default()
        };
        assert_eq!(
            p.exec_with_budget(Input::Utf8(&text), 0, text.len(), opts),
            ExecStop::NoMatch
        );
    }

    #[test]
    fn folded_backreference_consumes_actual_utf8_width() {
        let h = parse(r"(?i)(k)\1", ParseFlags::new()).unwrap();
        let text = "k\u{212a}";
        let m = Program::compile(&h)
            .exec(Input::Utf8(text), 0, text.len(), MatchOptions::default())
            .unwrap();
        assert_eq!(m.captures, [0, 4, 0, 1]);
    }

    #[test]
    fn javascript_lookbehind_captures_from_the_right_in_utf16() {
        let mut h = parse("(?<=([a😀]+)([😀c]+))$", ParseFlags::new()).unwrap();
        h.dialect = Dialect::JavaScript;
        let units: Vec<_> = "a😀c".encode_utf16().collect();
        let m = Program::compile(&h)
            .exec(
                Input::Utf16(&units),
                0,
                units.len(),
                MatchOptions::default(),
            )
            .unwrap();
        assert_eq!(m.captures, [4, 4, 0, 1, 1, 4]);
    }

    #[test]
    fn long_counted_repeat_can_be_interrupted_without_finishing() {
        let h = parse("(a?){4000000000}", ParseFlags::new()).unwrap();
        let p = Program::compile(&h);
        let result = p.exec_with_poll(
            Input::Latin1(b""),
            0,
            0,
            MatchOptions::default(),
            100,
            || Err("signal"),
        );
        assert_eq!(result, ExecStop::PollError("signal"));
    }
}
