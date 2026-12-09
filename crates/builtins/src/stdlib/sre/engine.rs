//! Non-recursive interpreter for CPython 3.14 SRE code words.

use core::cell::Cell;

use objects::{Exc, PyResult, Raised};
use regex::hir::UNSET;
use vm::VmThread;

use super::{Code, PatternData, Subject};

// SAFETY: these declarations use the standard C ctype signatures. The wrappers
// below pass only unsigned-byte values, as required by that API.
unsafe extern "C" {
    #[link_name = "isalnum"]
    fn c_isalnum(value: core::ffi::c_int) -> core::ffi::c_int;
    #[link_name = "tolower"]
    fn c_tolower(value: core::ffi::c_int) -> core::ffi::c_int;
    #[link_name = "toupper"]
    fn c_toupper(value: core::ffi::c_int) -> core::ffi::c_int;
}

/// Entry operation requested by a pattern or scanner.
#[derive(Clone, Copy)]
pub(super) enum Mode {
    /// Require a match at the supplied starting position.
    Match,
    /// Additionally require the match to consume through endpos.
    FullMatch,
    /// Try successive starting positions, preserving leftmost-first ordering.
    Search,
}

/// Captures surviving the successful backtracking path.
pub(super) struct Hit {
    /// Start of group zero in subject code points or bytes.
    pub start: usize,
    /// End of group zero in subject code points or bytes.
    pub end: usize,
    /// Start/end pairs for capture groups numbered from one.
    pub marks: Marks,
    /// Most recently closed capture group, using Python's one-based numbering.
    pub lastindex: Option<usize>,
}

impl Hit {
    /// A hit for a search to fill in.
    pub const EMPTY: Self = Self {
        start: 0,
        end: 0,
        marks: Marks::NONE,
        lastindex: None,
    };
}

/// The most capture groups whose marks a [`Hit`] holds inline.
pub(super) const INLINE_GROUPS: usize = 4;

/// Start and end offsets of the capture groups numbered from one, [`UNSET`] for a group that
/// took no part in the match. Those of up to [`INLINE_GROUPS`] groups own no heap memory.
pub(super) enum Marks {
    /// The first `len` of `slots`.
    Inline {
        len: u8,
        slots: [usize; 2 * INLINE_GROUPS],
    },
    /// More marks than fit inline.
    Spilled(Box<[usize]>),
}

impl Marks {
    /// The marks of a pattern without groups.
    pub const NONE: Self = Self::Inline {
        len: 0,
        slots: [UNSET; 2 * INLINE_GROUPS],
    };

    fn collect(len: usize, mut mark: impl FnMut(usize) -> usize) -> Self {
        if len > 2 * INLINE_GROUPS {
            return Self::Spilled((0..len).map(mark).collect());
        }
        let mut slots = [UNSET; 2 * INLINE_GROUPS];
        for (index, slot) in slots[..len].iter_mut().enumerate() {
            *slot = mark(index);
        }
        Self::Inline {
            len: len as u8,
            slots,
        }
    }

    /// The marks of `groups` groups, at most [`INLINE_GROUPS`], which `slots` start with.
    pub const fn inline(groups: usize, slots: [usize; 2 * INLINE_GROUPS]) -> Self {
        assert!(groups <= INLINE_GROUPS);
        Self::Inline {
            len: (2 * groups) as u8,
            slots,
        }
    }

    /// The marks of `groups` groups from capture registers that start at group one; a
    /// register past their end leaves its mark unset.
    pub fn from_registers(registers: &[usize], groups: usize) -> Self {
        Self::collect(2 * groups, |index| {
            registers.get(index).copied().unwrap_or(UNSET)
        })
    }

    fn from_options(marks: &[Option<usize>]) -> Self {
        Self::collect(marks.len(), |index| marks[index].unwrap_or(UNSET))
    }

    /// Every mark: the start of group `g` at `2 * (g - 1)`, then its end.
    pub fn as_slice(&self) -> &[usize] {
        match self {
            Self::Inline { len, slots } => &slots[..usize::from(*len)],
            Self::Spilled(marks) => marks,
        }
    }

    /// Whether the marks own no heap memory.
    pub const fn is_inline(&self) -> bool {
        matches!(self, Self::Inline { .. })
    }

    /// Heap bytes the marks own.
    pub fn external_bytes(&self) -> usize {
        match self {
            Self::Inline { .. } => 0,
            Self::Spilled(marks) => size_of_val::<[usize]>(marks),
        }
    }
}

#[derive(Clone)]
enum Task {
    Code {
        pc: usize,
        stop: usize,
    },
    Repeat {
        body: usize,
        stop: usize,
        min: usize,
        max: usize,
        count: usize,
        previous: Option<usize>,
        greedy: bool,
        possessive: bool,
    },
    OneLess {
        after: usize,
        stop: usize,
        minimum: usize,
    },
    OneMore {
        body: usize,
        after: usize,
        stop: usize,
        limit: usize,
    },
    Commit(usize),
    Restore(usize),
    Reject(usize),
    /// Resume a BRANCH at the viable alternative whose skip word is `at`.
    Branch {
        at: usize,
        stop: usize,
    },
}

#[derive(Clone, Default)]
struct State {
    pos: usize,
    marks: Vec<Option<usize>>,
    lastindex: Option<usize>,
    tasks: Vec<Task>,
}

#[derive(Default)]
struct Scratch {
    state: State,
    alternatives: Vec<State>,
}

thread_local! {
    // No TLS borrow remains across polling; a reentrant match takes fresh storage.
    static SCRATCH: Cell<Option<Scratch>> = const { Cell::new(None) };
}

enum MatchStop {
    Raised(Raised),
    Poll,
}

impl From<Raised> for MatchStop {
    fn from(error: Raised) -> Self {
        Self::Raised(error)
    }
}

struct MatchSteps {
    count: usize,
    traced: bool,
}

impl MatchSteps {
    fn poll(&self, vm: &mut VmThread) -> Result<(), MatchStop> {
        // All match state is still private. Retry through the regular engine before
        // a poll can call Python in a trace that has not materialized its frames.
        if self.traced {
            return Err(MatchStop::Poll);
        }
        vm.service_poll().map_err(MatchStop::from)
    }
}

fn invalid_code(vm: &mut VmThread) -> MatchStop {
    vm.rt.raise(Exc::RuntimeError, "invalid SRE code").into()
}

/// CPython's BRANCH filter: the skip word of the first alternative at or after `at` whose
/// leading LITERAL or IN can accept the unit at `pos`. Only those two leading ops are
/// pruned; other alternatives, including nullable ones, keep VM ordering.
fn viable_branch(
    vm: &mut VmThread,
    code: Code<'_>,
    subject: &Subject,
    mut at: usize,
    pos: usize,
    end: usize,
    steps: &mut MatchSteps,
) -> Result<Option<usize>, MatchStop> {
    while code.0[at] != 0 {
        steps.count += 1;
        if steps.count & 4095 == 0 {
            steps.poll(vm)?;
        }
        let branch = at + 1;
        let viable = match code.0[branch] {
            16 => pos < end && subject.at(pos) == code.0[branch + 1],
            13 => {
                pos < end && {
                    let stop = branch + 1 + code.0[branch + 1] as usize;
                    // An unknown set member is left for IN itself to reject as invalid.
                    charset(code, branch + 2, stop, subject.at(pos)).unwrap_or(true)
                }
            }
            _ => true,
        };
        if viable {
            return Ok(Some(at));
        }
        at += code.0[at] as usize;
    }
    Ok(None)
}

/// Saves a state resuming at the next viable alternative after the one at skip word `at`,
/// if any, and returns `at`'s body. A BRANCH thus holds at most one backtracking state.
#[expect(
    clippy::too_many_arguments,
    reason = "SRE match state is explicit and has no heap values"
)]
fn enter_branch(
    vm: &mut VmThread,
    code: Code<'_>,
    subject: &Subject,
    state: &State,
    alternatives: &mut Vec<State>,
    at: usize,
    stop: usize,
    end: usize,
    steps: &mut MatchSteps,
) -> Result<usize, MatchStop> {
    let next = at + code.0[at] as usize;
    if let Some(rest) = viable_branch(vm, code, subject, next, state.pos, end, steps)? {
        let mut alternative = state.clone();
        alternative.tasks.push(Task::Branch { at: rest, stop });
        alternatives.push(alternative);
    }
    Ok(at + 1)
}

/// CPython's simple lowercase mapping, accepting the complete unsigned C range.
pub(super) fn lower(ch: u32) -> u32 {
    if ch > 0x10ffff {
        return ch;
    }
    // The SRE simple mapping is the first scalar of a full lowercase mapping.
    unicode::lower(ch).as_slice().first().copied().unwrap_or(ch)
}

fn upper(ch: u32) -> u32 {
    if ch > 0x10ffff {
        return ch;
    }
    let mapping = unicode::upper(ch);
    mapping.as_slice().first().copied().unwrap_or(ch)
}

fn ascii_lower(ch: u32) -> u32 {
    if (65..=90).contains(&ch) { ch + 32 } else { ch }
}

fn locale_lower(ch: u32) -> u32 {
    if ch < 256 {
        // SAFETY: ch is representable as unsigned char, satisfying C's precondition.
        unsafe { c_tolower(ch as core::ffi::c_int) as u32 }
    } else {
        ch
    }
}

fn locale_upper(ch: u32) -> u32 {
    if ch < 256 {
        // SAFETY: ch is representable as unsigned char, satisfying C's precondition.
        unsafe { c_toupper(ch as core::ffi::c_int) as u32 }
    } else {
        ch
    }
}

fn locale_word(ch: u32) -> bool {
    ch == 95
        || ch < 256 && {
            // SAFETY: the guard restricts ch to the C ctype unsigned-char domain.
            unsafe { c_isalnum(ch as core::ffi::c_int) != 0 }
        }
}

const fn ascii_word(ch: u32) -> bool {
    ch == 95 || ch < 128 && (ch as u8).is_ascii_alphanumeric()
}

fn unicode_word(ch: u32) -> bool {
    ch == 95 || unicode::isalnum(ch)
}

fn category(kind: u32, ch: u32) -> bool {
    let yes = match kind & !1 {
        0 => ch < 128 && (ch as u8).is_ascii_digit(),
        2 => matches!(ch, 9..=13 | 32),
        4 => ascii_word(ch),
        8 => locale_word(ch),
        6 => ch == 10,
        10 => unicode::isdecimal(ch),
        12 => unicode::isspace(ch),
        14 => unicode_word(ch),
        16 => unicode::is_linebreak(ch),
        _ => false,
    };
    yes != (kind & 1 != 0)
}

fn at(kind: u32, subject: &Subject, pos: usize, end: usize) -> bool {
    match kind {
        0 | 2 => pos == 0,
        1 => pos == 0 || subject.at(pos - 1) == 10,
        5 => pos == end || pos + 1 == end && subject.at(pos) == 10,
        6 => pos == end || subject.at(pos) == 10,
        7 => pos == end,
        3 | 4 | 8 | 9 | 10 | 11 => {
            let predicate = match kind {
                8 | 9 => locale_word as fn(u32) -> bool,
                10 | 11 => unicode_word,
                _ => ascii_word,
            };
            let before = pos > 0 && predicate(subject.at(pos - 1));
            let after = pos < end && predicate(subject.at(pos));
            (before != after) == matches!(kind, 3 | 8 | 10)
        }
        _ => false,
    }
}

fn charset(code: Code<'_>, mut pc: usize, stop: usize, ch: u32) -> Option<bool> {
    let mut negate = false;
    let mut found = false;
    while pc < stop {
        let op = code.get(pc)?;
        pc += 1;
        match op {
            0 => return Some(found != negate),
            21 => negate = !negate,
            16 => {
                found |= ch == code.get(pc)?;
                pc += 1;
            }
            22 | 42 => {
                let lo = code.get(pc)?;
                let hi = code.get(pc + 1)?;
                found |= lo <= ch && ch <= hi || op == 42 && lo <= upper(ch) && upper(ch) <= hi;
                pc += 2;
            }
            8 => {
                found |= category(code.get(pc)?, ch);
                pc += 1;
            }
            9 => {
                if ch < 256 {
                    found |= code.get(pc + ch as usize / 32)? & (1 << (ch % 32)) != 0;
                }
                pc += 8;
            }
            10 => {
                let blocks = code.get(pc)? as usize;
                pc += 1;
                if ch < 65536 {
                    let high = ch as usize >> 8;
                    let packed = code.get(pc + high / 4)?;
                    let shift = if cfg!(target_endian = "little") {
                        high % 4
                    } else {
                        3 - high % 4
                    } * 8;
                    let block = ((packed >> shift) & 255) as usize;
                    if block >= blocks {
                        return None;
                    }
                    found |= code.get(pc + 64 + block * 8 + (ch as usize & 255) / 32)?
                        & (1 << (ch % 32))
                        != 0;
                }
                pc += 64 + blocks * 8;
            }
            _ => return None,
        }
    }
    Some(found != negate)
}

/// CPython's `charset_loc_ignore`: each set member is tested against both locale cases
/// (`lo` and `up`), so a negated set is complemented after closing it under case. Bytes
/// patterns never contain BIGCHARSET or `RANGE_UNI_IGNORE` here; other members fail.
fn charset_loc_ignore(
    code: Code<'_>,
    mut pc: usize,
    stop: usize,
    lo: u32,
    up: u32,
) -> Option<bool> {
    let bit = |pc: usize, ch: u32| -> Option<bool> {
        if ch >= 256 {
            return Some(false);
        }
        Some(code.get(pc + ch as usize / 32)? & (1 << (ch % 32)) != 0)
    };
    let mut ok = true;
    while pc < stop {
        let op = code.get(pc)?;
        pc += 1;
        match op {
            0 => return Some(!ok),
            21 => ok = !ok,
            16 => {
                let literal = code.get(pc)?;
                if lo == literal || up == literal {
                    return Some(ok);
                }
                pc += 1;
            }
            8 => {
                let kind = code.get(pc)?;
                if category(kind, lo) || category(kind, up) {
                    return Some(ok);
                }
                pc += 1;
            }
            9 => {
                if bit(pc, lo)? || bit(pc, up)? {
                    return Some(ok);
                }
                pc += 8;
            }
            22 => {
                let low = code.get(pc)?;
                let high = code.get(pc + 1)?;
                if (low <= lo && lo <= high) || (low <= up && up <= high) {
                    return Some(ok);
                }
                pc += 2;
            }
            _ => return Some(false),
        }
    }
    Some(!ok)
}

pub(super) fn unit(code: Code<'_>, pc: usize, ch: u32) -> Option<bool> {
    let op = code.get(pc)?;
    let arg = code.get(pc + 1).unwrap_or(0);
    Some(match op {
        2 => ch != 10,
        3 => true,
        8 => category(arg, ch),
        16 | 20 | 32 | 33 | 36 | 37 | 40 | 41 => {
            let value = match op {
                32 | 33 => ascii_lower(ch),
                40 | 41 => lower(ch),
                _ => ch,
            };
            let equal = if op == 36 || op == 37 {
                ch == arg || locale_lower(ch) == arg || locale_upper(ch) == arg
            } else {
                value == arg
            };
            equal != matches!(op, 20 | 33 | 37 | 41)
        }
        13 | 31 | 35 | 39 => {
            let stop = pc + 1 + arg as usize;
            if op == 35 {
                let lo = locale_lower(ch);
                let up = locale_upper(ch);
                if up == lo {
                    charset(code, pc + 2, stop, lo)?
                } else {
                    charset_loc_ignore(code, pc + 2, stop, lo, up)?
                }
            } else {
                let value = match op {
                    31 => ascii_lower(ch),
                    39 => lower(ch),
                    _ => ch,
                };
                charset(code, pc + 2, stop, value)?
            }
        }
        _ => return None,
    })
}

// A complemented literal (including dot's implicit newline exclusion) repeats up to
// its delimiter. Work in poll-sized chunks, just as the scalar repeat loop does.
fn until_byte(
    vm: &mut VmThread,
    subject: &Subject,
    mut pos: usize,
    end: usize,
    excluded: u32,
    steps: &mut MatchSteps,
) -> Result<usize, MatchStop> {
    let needle = u8::try_from(excluded).ok().map(|b| [b]);
    while pos < end {
        let limit = (pos + (4096 - (steps.count & 4095))).min(end);
        let found = needle.and_then(|b| {
            let bytes = subject.narrow(&vm.rt).expect("one-byte subject");
            xutf::find::<xutf::Utf8>(&bytes[pos..limit], &b)
        });
        steps.count += found.map_or(limit - pos, |offset| offset + 1);
        if steps.count & 4095 == 0 {
            steps.poll(vm)?;
        }
        if let Some(offset) = found {
            return Ok(pos + offset);
        }
        pos = limit;
    }
    Ok(pos)
}

/// Runs a match without using the native call stack for pattern nesting or repeats: whether
/// it matched, with the match in `hit`.
#[expect(
    clippy::too_many_arguments,
    reason = "SRE entry state is explicit and has no heap values"
)]
#[inline]
pub(super) fn run(
    vm: &mut VmThread,
    pattern: &PatternData,
    subject: &Subject,
    start: usize,
    end: usize,
    mode: Mode,
    must_advance: bool,
    hit: &mut Hit,
) -> PyResult<bool> {
    match run_match(vm, pattern, subject, start, end, mode, must_advance, false, hit) {
        Ok(found) => Ok(found),
        Err(MatchStop::Raised(error)) => Err(error),
        Err(MatchStop::Poll) => unreachable!("ordinary matching services its polls"),
    }
}

/// The effect-free part of matching, limited to one interpreter poll interval.
#[inline]
pub(super) fn trace_run(
    vm: &mut VmThread,
    pattern: &PatternData,
    subject: &Subject,
    start: usize,
    end: usize,
    mode: Mode,
    hit: &mut Hit,
) -> Option<PyResult<bool>> {
    match run_match(vm, pattern, subject, start, end, mode, false, true, hit) {
        Ok(found) => Some(Ok(found)),
        Err(MatchStop::Raised(error)) => Some(Err(error)),
        Err(MatchStop::Poll) => None,
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "SRE entry state is explicit and has no heap values"
)]
#[inline]
fn run_match(
    vm: &mut VmThread,
    pattern: &PatternData,
    subject: &Subject,
    start: usize,
    end: usize,
    mode: Mode,
    must_advance: bool,
    traced: bool,
    hit: &mut Hit,
) -> Result<bool, MatchStop> {
    if start > end {
        return Ok(false);
    }
    let groups = pattern.groups;
    // The SRE words are the portable tier: prepare `crates/regex` only once this pattern's
    // work pays for it (`regex::tier`), or before a search long enough to pay alone.
    if pattern.warmup.ready(matches!(mode, Mode::Search), end - start) {
        let compiled = pattern
            .jit
            .get_or_init(|| super::jit::compile_sre(Code(&pattern.code), groups));
        if let Some(compiled) = compiled
            && let Some(result) = super::jit::run_jit(
                vm,
                compiled,
                subject,
                start,
                end,
                groups,
                mode,
                must_advance,
                traced,
                hit,
            )
        {
            return result.map_err(MatchStop::from);
        }
    }
    let Some(found) =
        run_words(vm, pattern, subject, start, end, groups, mode, must_advance, traced)?
    else {
        return Ok(false);
    };
    *hit = found;
    Ok(true)
}

/// [`run_match`] in the portable tier, the SRE words, with the thread's scratch storage.
#[expect(
    clippy::too_many_arguments,
    reason = "SRE entry state is explicit and has no heap values"
)]
#[inline(never)]
fn run_words(
    vm: &mut VmThread,
    pattern: &PatternData,
    subject: &Subject,
    start: usize,
    end: usize,
    groups: usize,
    mode: Mode,
    must_advance: bool,
    traced: bool,
) -> Result<Option<Hit>, MatchStop> {
    SCRATCH.with(|storage| {
        let mut scratch = storage.take().unwrap_or_default();
        let mut steps = MatchSteps { count: 0, traced };
        let result = run_with_scratch(
            vm, pattern, subject, start, end, groups, mode, must_advance, &mut steps, &mut scratch,
        );
        pattern.warmup.charge(steps.count);
        scratch.alternatives.clear();
        // Do not pin arbitrarily large, one-off matches to the thread's lifetime.
        if scratch.state.marks.capacity() > 256 {
            scratch.state.marks = Vec::new();
        }
        if scratch.state.tasks.capacity() > 64 {
            scratch.state.tasks = Vec::new();
        }
        if scratch.alternatives.capacity() > 64 {
            scratch.alternatives = Vec::new();
        }
        storage.set(Some(scratch));
        result
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "SRE entry state is explicit and has no heap values"
)]
fn run_with_scratch(
    vm: &mut VmThread,
    pattern: &PatternData,
    subject: &Subject,
    start: usize,
    end: usize,
    groups: usize,
    mode: Mode,
    must_advance: bool,
    steps: &mut MatchSteps,
    scratch: &mut Scratch,
) -> Result<Option<Hit>, MatchStop> {
    let code = Code(&pattern.code);
    let entry = code.entry();
    // The search prefix can service polls internally. A short traced match can
    // use the same ordered search without that optimization.
    let filter = if !steps.traced && matches!(mode, Mode::Search) {
        pattern.prefix.as_ref()
    } else {
        None
    };
    let last_start = if matches!(mode, Mode::Search) {
        end
    } else {
        start
    };
    let Scratch { state, alternatives } = scratch;
    let mut beginning = start;
    // `AT` (6) with `AT_BEGINNING` (0) or `AT_BEGINNING_STRING` (2) first.
    let anchored = matches!(mode, Mode::Search)
        && code.get(entry) == Some(6)
        && matches!(code.get(entry + 1), Some(0 | 2));
    while beginning <= last_start {
        if let Some(prefix) = filter {
            let Some((found, complete_width)) =
                prefix.find(vm, subject, beginning, end, &mut steps.count)?
            else {
                break;
            };
            beginning = found;
            if let Some(width) = complete_width {
                // Exact plans consume at least one unit and do not have captures.
                return Ok(Some(Hit {
                    start: found,
                    end: found + width,
                    marks: Marks::NONE,
                    lastindex: None,
                }));
            }
        }
        state.pos = beginning;
        state.marks.clear();
        state.marks.resize(groups * 2, None);
        state.lastindex = None;
        state.tasks.clear();
        state.tasks.push(Task::Code {
            pc: entry,
            stop: code.len(),
        });
        alternatives.clear();
        loop {
            steps.count += 1;
            if steps.count & 4095 == 0 {
                steps.poll(vm)?;
            }
            let mut failed = false;
            match state.tasks.pop() {
                None => {
                    if (!matches!(mode, Mode::FullMatch) || state.pos == end)
                        && !(must_advance && beginning == start && state.pos == start)
                    {
                        return Ok(Some(Hit {
                            start: beginning,
                            end: state.pos,
                            marks: Marks::from_options(&state.marks),
                            lastindex: state.lastindex,
                        }));
                    }
                    failed = true;
                }
                Some(Task::OneLess {
                    after,
                    stop,
                    minimum,
                }) => {
                    if state.pos > minimum {
                        let mut alternative = state.clone();
                        alternative.pos -= 1;
                        alternative.tasks.push(Task::OneLess {
                            after,
                            stop,
                            minimum,
                        });
                        alternatives.push(alternative);
                    }
                    state.tasks.push(Task::Code { pc: after, stop });
                }
                Some(Task::OneMore {
                    body,
                    after,
                    stop,
                    limit,
                }) => {
                    if state.pos >= limit
                        || !unit(code, body, subject.at(state.pos)).unwrap_or(false)
                    {
                        failed = true;
                    } else {
                        state.pos += 1;
                        let mut alternative = state.clone();
                        alternative.tasks.push(Task::OneMore {
                            body,
                            after,
                            stop,
                            limit,
                        });
                        alternatives.push(alternative);
                        state.tasks.push(Task::Code { pc: after, stop });
                    }
                }
                Some(Task::Commit(depth)) => alternatives.truncate(depth),
                Some(Task::Restore(pos)) => state.pos = pos,
                Some(Task::Reject(depth)) => {
                    alternatives.truncate(depth);
                    failed = true;
                }
                Some(Task::Branch { at, stop }) => {
                    let pc = enter_branch(
                        vm,
                        code,
                        subject,
                        state,
                        alternatives,
                        at,
                        stop,
                        end,
                        steps,
                    )?;
                    state.tasks.push(Task::Code { pc, stop });
                }
                Some(Task::Repeat {
                    body,
                    stop,
                    min,
                    max,
                    count,
                    previous,
                    greedy,
                    possessive,
                }) => {
                    let can_exit = count >= min;
                    let can_repeat = count < max && (previous != Some(state.pos) || count < min);
                    if can_repeat {
                        let repeat = Task::Repeat {
                            body,
                            stop,
                            min,
                            max,
                            count: count + 1,
                            // CPython's `last_ptr`: only optional iterations arm the
                            // zero-width guard, so the first one after `min` always runs.
                            previous: can_exit.then_some(state.pos),
                            greedy,
                            possessive,
                        };
                        let depth = alternatives.len();
                        if can_exit {
                            let mut alternative = state.clone();
                            if greedy {
                                alternatives.push(alternative);
                                state.tasks.push(repeat);
                                if possessive {
                                    state.tasks.push(Task::Commit(depth));
                                }
                                state.tasks.push(Task::Code { pc: body, stop });
                            } else {
                                alternative.tasks.push(repeat);
                                alternative.tasks.push(Task::Code { pc: body, stop });
                                alternatives.push(alternative);
                            }
                        } else {
                            state.tasks.push(repeat);
                            if possessive {
                                state.tasks.push(Task::Commit(depth));
                            }
                            state.tasks.push(Task::Code { pc: body, stop });
                        }
                    } else if !can_exit {
                        failed = true;
                    }
                }
                Some(Task::Code { pc, stop }) => {
                    if pc == stop {
                        continue;
                    }
                    let Some(op) = code.get(pc) else {
                        return Err(invalid_code(vm));
                    };
                    let arg = code.get(pc + 1).unwrap_or(0);
                    let mut next = pc + 1;
                    match op {
                        0 => failed = true,
                        1 => continue,
                        2 | 3 => {
                            if state.pos >= end || op == 2 && subject.at(state.pos) == 10 {
                                failed = true;
                            } else {
                                state.pos += 1;
                            }
                        }
                        4 | 5 => {
                            let tail = pc + 1 + arg as usize;
                            let back = code.get(pc + 2).unwrap_or(u32::MAX) as usize;
                            state.tasks.push(Task::Code { pc: tail, stop });
                            if back > state.pos {
                                if op == 4 {
                                    failed = true;
                                }
                            } else {
                                let depth = alternatives.len();
                                if op == 5 {
                                    alternatives.push(state.clone());
                                    state.tasks.push(Task::Reject(depth));
                                } else {
                                    state.tasks.push(Task::Restore(state.pos));
                                    state.tasks.push(Task::Commit(depth));
                                }
                                state.pos -= back;
                                state.tasks.push(Task::Code {
                                    pc: pc + 3,
                                    stop: tail - 1,
                                });
                            }
                            if !failed {
                                continue;
                            }
                        }
                        6 => {
                            failed = !at(arg, subject, state.pos, end);
                            next += 1;
                        }
                        7 => {
                            match viable_branch(
                                vm,
                                code,
                                subject,
                                pc + 1,
                                state.pos,
                                end,
                                steps,
                            )? {
                                Some(at) => {
                                    next = enter_branch(
                                        vm,
                                        code,
                                        subject,
                                        state,
                                        alternatives,
                                        at,
                                        stop,
                                        end,
                                        steps,
                                    )?;
                                }
                                None => failed = true,
                            }
                        }
                        8 => {
                            failed = state.pos >= end || !category(arg, subject.at(state.pos));
                            if !failed {
                                state.pos += 1;
                            }
                            next += 1;
                        }
                        11 | 30 | 34 | 38 => {
                            let group = arg as usize * 2;
                            match (
                                state.marks.get(group).copied().flatten(),
                                state.marks.get(group + 1).copied().flatten(),
                            ) {
                                (Some(a), Some(b)) if a <= b && b - a <= end - state.pos => {
                                    for offset in 0..b - a {
                                        let left = subject.at(a + offset);
                                        let right = subject.at(state.pos + offset);
                                        let same = match op {
                                            30 => ascii_lower(left) == ascii_lower(right),
                                            34 => locale_lower(left) == locale_lower(right),
                                            38 => lower(left) == lower(right),
                                            _ => left == right,
                                        };
                                        if !same {
                                            failed = true;
                                            break;
                                        }
                                    }
                                    if !failed {
                                        state.pos += b - a;
                                    }
                                }
                                _ => failed = true,
                            }
                            next += 1;
                        }
                        12 => {
                            let group = arg as usize * 2;
                            let exists = matches!((state.marks.get(group), state.marks.get(group + 1)), (Some(Some(a)), Some(Some(b))) if a <= b);
                            next = if exists {
                                pc + 3
                            } else {
                                pc + 1 + code.get(pc + 2).unwrap_or(0) as usize
                            };
                        }
                        13 | 31 | 35 | 39 => {
                            let tail = pc + 1 + arg as usize;
                            if state.pos >= end {
                                failed = true;
                            } else {
                                let ch = subject.at(state.pos);
                                let Some(contains) = unit(code, pc, ch) else {
                                    return Err(invalid_code(vm));
                                };
                                failed = !contains;
                                if !failed {
                                    state.pos += 1;
                                }
                            }
                            next = tail;
                        }
                        14 | 15 => next = pc + 1 + arg as usize,
                        16 | 20 | 32 | 33 | 36 | 37 | 40 | 41 => {
                            if state.pos >= end {
                                failed = true;
                            } else {
                                let ch = subject.at(state.pos);
                                failed = !unit(code, pc, ch).unwrap_or(false);
                                if !failed {
                                    state.pos += 1;
                                }
                            }
                            next += 1;
                        }
                        17 => {
                            let Some(mark) = state.marks.get_mut(arg as usize) else {
                                return Err(invalid_code(vm));
                            };
                            *mark = Some(state.pos);
                            if arg & 1 != 0 {
                                state.lastindex = Some(arg as usize / 2 + 1);
                            }
                            next += 1;
                        }
                        24 | 26 | 29 => {
                            let after = pc + 1 + arg as usize;
                            let min = code.get(pc + 2).unwrap_or(0) as usize;
                            let max = code.get(pc + 3).unwrap_or(0) as usize;
                            let beginning = state.pos;
                            let limit = beginning.saturating_add(max).min(end);
                            let minimum = beginning.saturating_add(min);
                            let target = if op == 26 { minimum.min(limit) } else { limit };
                            let excluded = match code.get(pc + 4) {
                                Some(2) => Some(10),
                                Some(20) => code.get(pc + 5),
                                _ => None,
                            };
                            if let Some(delimiter) = excluded
                                && subject.narrow(&vm.rt).is_some()
                            {
                                state.pos = until_byte(
                                    vm, subject, state.pos, target, delimiter, steps,
                                )?;
                            } else {
                                while state.pos < target {
                                    steps.count += 1;
                                    if steps.count & 4095 == 0 {
                                        steps.poll(vm)?;
                                    }
                                    if !unit(code, pc + 4, subject.at(state.pos)).unwrap_or(false) {
                                        break;
                                    }
                                    state.pos += 1;
                                }
                            }
                            if state.pos < minimum {
                                failed = true;
                            } else {
                                // No shorter greedy run can expose its own excluded
                                // delimiter, or improve a terminal success/fullmatch.
                                let terminal = state.tasks.is_empty() && code.get(after) == Some(1);
                                let delimiter_tail = after < stop
                                    && excluded.is_some()
                                    && code.get(after) == Some(16)
                                    && code.get(after + 1) == excluded;
                                if op == 24 && state.pos > minimum && !terminal && !delimiter_tail {
                                    let mut alternative = state.clone();
                                    alternative.pos -= 1;
                                    alternative.tasks.push(Task::OneLess {
                                        after,
                                        stop,
                                        minimum,
                                    });
                                    alternatives.push(alternative);
                                } else if op == 26 && state.pos < limit {
                                    let mut alternative = state.clone();
                                    alternative.tasks.push(Task::OneMore {
                                        body: pc + 4,
                                        after,
                                        stop,
                                        limit,
                                    });
                                    alternatives.push(alternative);
                                }
                                next = after;
                            }
                        }
                        23 | 28 => {
                            let tail = pc + 1 + arg as usize;
                            let min = code.get(pc + 2).unwrap_or(0) as usize;
                            let max = code.get(pc + 3).unwrap_or(0) as usize;
                            let greedy = op == 28 || code.get(tail) == Some(18);
                            state.tasks.push(Task::Code { pc: tail + 1, stop });
                            if op == 28 {
                                state.tasks.push(Task::Commit(alternatives.len()));
                            }
                            state.tasks.push(Task::Repeat {
                                body: pc + 4,
                                stop: tail,
                                min,
                                max,
                                count: 0,
                                previous: None,
                                greedy,
                                possessive: op == 28,
                            });
                            continue;
                        }
                        27 => {
                            let tail = pc + 1 + arg as usize;
                            state.tasks.push(Task::Code { pc: tail, stop });
                            state.tasks.push(Task::Commit(alternatives.len()));
                            state.tasks.push(Task::Code {
                                pc: pc + 2,
                                stop: tail - 1,
                            });
                            continue;
                        }
                        _ => return Err(invalid_code(vm)),
                    }
                    if !failed {
                        if next > code.len() {
                            return Err(invalid_code(vm));
                        }
                        state.tasks.push(Task::Code { pc: next, stop });
                    }
                }
            }
            if failed {
                match alternatives.pop() {
                    Some(alternative) => *state = alternative,
                    None => break,
                }
            }
        }
        // A pattern that starts with `^` (without MULTILINE) or `\A` can match only where the
        // string begins: one attempt is enough (`SRE(search)`).
        if anchored {
            break;
        }
        beginning += 1;
    }
    Ok(None)
}
