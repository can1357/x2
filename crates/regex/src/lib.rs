//! Regular expression engine for Rust, Python `_sre`, and ECMAScript `RegExp`.
//! WebAssembly uses the portable tiers without the native JIT.
//!
//! ## Tiered Execution Architecture
//!
//! [`CompiledRegex`] selects among four execution tiers:
//!
//! 1. **SIMD / `memchr` Prefilter** ([`analysis::Prefilter`]): For 1-byte inputs (and ASCII
//!    UTF-8), accelerates unanchored searches via `memchr`, `memmem`, or a 16-byte SIMD nibble
//!    sieve (`NibbleSieve` + Shift-And Teddy). Exact prefilters return matches directly.
//! 2. **Lazy DFA with Native JIT Scan Kernels** ([`dfa::LazyDfa`]): Guarantees $O(n)$
//!    existence checks (`is_match`) and `ReDoS` rejection gating on regular 1-byte patterns,
//!    compiling hot state tables to native `AArch64` / x86-64 machine code.
//! 3. **Native Backtracking JIT** (on `AArch64` and x86-64): Compiles patterns directly to
//!    `AArch64` or x86-64 machine code specialized per code-unit width (`CharWidth::One`,
//!    `CharWidth::Two`, `CharWidth::Four`), using a thread-local backtracking stack and bounded
//!    step budget.
//! 4. **Selective-Memoization Bytecode Interpreter** ([`interp::Program`]): Full reference
//!    engine supporting every encoding (`Latin1`, `Utf8`, `Ucs2`, `Utf16`, `Ucs4`), every
//!    dialect (`Rust`, `Python`, `JavaScript`), variable-width RTL lookbehind, Unicode
//!    case-folded backreferences, and periodic poll hooks. Selective failure memoization
//!    avoids exponential re-exploration on regular patterns such as `(a+)+b`. Searches
//!    depending on captured text can instead be bounded or interrupted by the caller.
//!
//! The lazy DFA and the native JIT are prepared only once the pattern has done enough work
//! in the interpreter to pay for them ([`tier`]); until then the prefilter and the
//! interpreter answer.

pub mod analysis;
pub mod charset;
mod classes;
pub mod dfa;
pub mod hir;
pub mod input;
pub mod interp;
#[cfg(not(target_family = "wasm"))]
pub mod jit;
#[cfg(not(target_family = "wasm"))]
pub mod mcode;
pub mod parser;
mod spin;
mod stream;
pub mod tier;
pub use stream::RegexStream;

use std::borrow::Cow;
use std::cell::Cell;
#[cfg(not(target_family = "wasm"))]
use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Range;
use std::sync::{Arc, OnceLock};

use crate::analysis::Analysis;
use crate::dfa::LazyDfa;
use crate::hir::{Hir, UNSET};
use crate::input::Input;
use crate::interp::Program;
#[cfg(not(target_family = "wasm"))]
use crate::jit::{
    CharWidth, JitCompileError, JitContext, JitMatcher, JitStatus, TargetArch, compile_dfa_kernel,
    compile_matcher, disassemble,
};
pub use crate::parser::ParseError;
use crate::parser::{ParseFlags, parse};

pub use crate::interp::{ExecStop, MatchOptions, MatchResult};

/// Default thread-local backtracking stack capacity (in `u64` words = 32 KiB).
#[cfg(not(target_family = "wasm"))]
const JIT_BT_STACK_WORDS: usize = 4096;
/// Default bounded step budget per JIT invocation before falling back to the memoized engine.
#[cfg(not(target_family = "wasm"))]
const JIT_DEFAULT_BUDGET: i64 = 16_384;

#[cfg(not(target_family = "wasm"))]
thread_local! {
    /// Const-initialized (no lazy-init test on each access) and sized on first use.
    static JIT_BT_STACK: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
}

/// Largest register file [`CompiledRegex::jit_test`] keeps on the stack (in slots).
#[cfg(not(target_family = "wasm"))]
const STACK_CAPTURES: usize = 16;

/// Largest capture register file kept for reuse (in slots).
const SPARE_CAPTURES_MAX: usize = 256;

/// The most units below 256 a match may begin with for which a wide search runs the native
/// matcher anchored at each candidate start: past this, candidates in text are frequent
/// enough that each entry costs more than the matcher's own loop over the starts.
#[cfg(not(target_family = "wasm"))]
const SPARSE_STARTS: u32 = 12;

/// Bound the speculation: even a small first-unit set can be dense in this input.
#[cfg(not(target_family = "wasm"))]
const SPARSE_ATTEMPTS: usize = 8;

thread_local! {
    /// One capture register file a finished search handed back: the next search on this
    /// thread takes it instead of allocating (a failed search hands its own back).
    static SPARE_CAPTURES: Cell<Vec<usize>> = const { Cell::new(Vec::new()) };
}

/// A capture register file to fill: the thread's spare one, else an empty new one.
fn spare_captures() -> Vec<usize> {
    SPARE_CAPTURES.take()
}

/// Drops `captures`, without the out-of-line deallocation call when it owns no memory (the
/// usual spare slot a search just took): a few nanoseconds of every short search.
#[inline]
fn forget_unallocated(captures: Vec<usize>) {
    if captures.capacity() == 0 {
        core::mem::forget(captures);
    } else {
        drop(captures);
    }
}

/// Hands the capture registers of a match the caller is done with back for reuse by the
/// next search on this thread, so a stream of short searches allocates no register files.
pub fn recycle_captures(captures: Vec<usize>) {
    if captures.capacity() != 0 && captures.capacity() <= SPARE_CAPTURES_MAX {
        forget_unallocated(SPARE_CAPTURES.replace(captures));
    }
}

/// Outcome of [`CompiledRegex::exec_with_poll_in`], whose caller holds the capture registers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotStop<E = core::convert::Infallible> {
    /// Pattern matched, and the caller's registers hold its capture offsets.
    Matched {
        /// Most recently closed 1-based capture group (when `hir.track_lastindex` is set).
        lastindex: Option<usize>,
    },
    /// Pattern definitively did not match in the searched range.
    NoMatch,
    /// The interpreter's step budget expired before it finished.
    Budget,
    /// Caller's poll hook returned an error.
    PollError(E),
}

/// What a polled search learned before running an engine ([`CompiledRegex::polled_lead`]).
enum Lead<E> {
    /// The engine verifies from this start.
    From(usize),
    /// The prefilter proved a whole capture-free match of `width` units at `at`.
    Exact { at: usize, width: usize },
    /// No match exists in the searched range.
    NoMatch,
    /// Caller's poll hook returned an error.
    PollError(E),
}

/// Shared tiered regex execution engine backing Rust [`Regex`], [`BytesRegex`], Python `_sre`,
/// and JavaScript `RegExp`.
///
/// `CompiledRegex` is immutable after construction (internal caches use [`OnceLock`] and
/// a spin lock around each lazy DFA's tables) and implements `Send + Sync`.
#[derive(Debug)]
pub struct CompiledRegex {
    hir: Hir,
    analysis: Analysis,
    program: Program,
    utf8_prefix: Option<Box<[u8]>>,
    utf8_exact: bool,
    /// The only byte every match starts with, when `analysis.start_bytes` holds just one.
    start_byte: Option<u8>,
    /// The units a match can begin with, for a search of a wide subject.
    #[cfg(not(target_family = "wasm"))]
    starts: Option<interp::Starts>,
    /// `analysis.required_literal` of two or more bytes, for wide subjects: built by the
    /// first search of one, so patterns only ever run over bytes never pay for it.
    wide_literal: OnceLock<Option<analysis::WideLiteral>>,
    /// The pattern as one code unit between one-unit lookarounds, if it is one.
    unit_looks: Option<UnitLooks>,
    dfa_unanchored: OnceLock<Option<LazyDfa>>,
    dfa_anchored: OnceLock<Option<LazyDfa>>,
    #[cfg(not(target_family = "wasm"))]
    jit_1: OnceLock<Option<JitMatcher>>,
    #[cfg(not(target_family = "wasm"))]
    jit_2: OnceLock<Option<JitMatcher>>,
    #[cfg(not(target_family = "wasm"))]
    jit_4: OnceLock<Option<JitMatcher>>,
    /// Name -> list of 1-based capture indices (shared with [`Captures`] / [`BytesCaptures`]).
    name_map: Arc<HashMap<String, Vec<usize>>>,
    /// Whether the lazy DFA and the JIT may be prepared yet.
    warmup: tier::Warmup,
}

/// A pattern of one code unit between optional one-unit lookarounds (`(?<=\d)\.(?=\d)`), as
/// masks over the units `0..=255`: its matches in Latin-1 bytes are the units in `unit` whose
/// neighbours pass the looks, found without running a matcher ([`unit_looks`]).
#[derive(Clone, Copy, Debug)]
struct UnitLooks {
    unit: [u64; 4],
    /// The unit before a match is (or, when negative, is not) in the mask; at the start
    /// there is none, which fails a positive look.
    behind: Option<([u64; 4], bool)>,
    /// The unit after a match, as `behind`; at the end there is none.
    ahead: Option<([u64; 4], bool)>,
}

impl UnitLooks {
    /// Whether the unit at `at` of `bytes` is a match.
    fn matches(&self, bytes: &[u8], at: usize) -> bool {
        let member = |mask: &[u64; 4], b: u8| mask[usize::from(b >> 6)] >> (b & 63) & 1 != 0;
        let passes = |look: Option<([u64; 4], bool)>, unit: Option<&u8>| {
            look.is_none_or(|(mask, negative)| unit.is_some_and(|&b| member(&mask, b)) != negative)
        };
        bytes.get(at).is_some_and(|&b| member(&self.unit, b))
            && passes(self.behind, at.checked_sub(1).and_then(|before| bytes.get(before)))
            && passes(self.ahead, bytes.get(at + 1))
    }
}

/// [`UnitLooks`] of a capture-free `hir` that is one unit (an atom or a one-unit literal)
/// after a one-unit lookbehind, before a one-unit lookahead, or both.
fn unit_looks(hir: &Hir) -> Option<UnitLooks> {
    if hir.captures != 0 {
        return None;
    }
    let hir::Expr::Concat(parts) = &hir.root else { return None };
    let unit = |expr: &hir::Expr| match expr {
        hir::Expr::Atom(atom) => Some(atom.byte_mask()),
        hir::Expr::Literal(units) => match units.as_slice() {
            &[unit] => Some(hir::Atom::Char(unit).byte_mask()),
            _ => None,
        },
        _ => None,
    };
    let look = |expr: &hir::Expr, back: bool| match expr {
        hir::Expr::Look { body, behind, negative, .. } if *behind == back => Some((unit(body)?, *negative)),
        _ => None,
    };
    let (behind, middle, ahead) = match parts.as_slice() {
        [before, middle, after] => (Some(look(before, true)?), middle, Some(look(after, false)?)),
        [before, middle] if matches!(before, hir::Expr::Look { .. }) => (Some(look(before, true)?), middle, None),
        [middle, after] => (None, middle, Some(look(after, false)?)),
        _ => return None,
    };
    Some(UnitLooks { unit: unit(middle)?, behind, ahead })
}

/// The position of the first `byte` in `bytes`: eight bytes a step in a register (a byte of
/// the word equal to `byte` is a zero byte of their xor) for a short subject, whose setup
/// would dominate a vector search, and `memchr` for a long one.
fn find_byte(byte: u8, bytes: &[u8]) -> Option<usize> {
    const ONES: u64 = u64::from_ne_bytes([1; 8]);
    const HIGH: u64 = u64::from_ne_bytes([0x80; 8]);
    if bytes.len() >= 64 {
        return memchr::memchr(byte, bytes);
    }
    let pattern = ONES * u64::from(byte);
    let (words, tail) = bytes.as_chunks::<8>();
    for (index, word) in words.iter().enumerate() {
        let x = u64::from_le_bytes(*word) ^ pattern;
        // The lowest flagged byte is a zero byte; a borrow can only flag bytes above one.
        let zeros = x.wrapping_sub(ONES) & !x & HIGH;
        if zeros != 0 {
            return Some(index * 8 + zeros.trailing_zeros() as usize / 8);
        }
    }
    tail.iter().position(|&b| b == byte).map(|at| words.len() * 8 + at)
}

impl CompiledRegex {
    /// Builds a [`CompiledRegex`] from an already-parsed and optimized [`Hir`].
    pub fn from_hir(mut hir: Hir) -> Self {
        hir.optimize();
        let analysis = analysis::analyze(&hir);
        let program = Program::with_analysis(&hir, &analysis);
        let utf8_prefix = utf8_prefix(&hir.root);
        let utf8_exact = hir.captures == 0
            && matches!(
                hir.root,
                hir::Expr::Literal(_) | hir::Expr::Atom(hir::Atom::Char(_))
            )
            && match &hir.root {
                hir::Expr::Literal(v) => v.iter().all(|&c| char::from_u32(c).is_some()),
                _ => true,
            };
        let mut name_map = HashMap::with_capacity(hir.names.len());
        for (name, indices) in &hir.names {
            name_map.insert(name.clone(), indices.clone());
        }
        let unit_looks = unit_looks(&hir);
        let start_byte = analysis.start_bytes.and_then(|mask| {
            let total: u32 = mask.iter().map(|word| word.count_ones()).sum();
            let word = mask.iter().position(|&word| word != 0)?;
            (total == 1).then(|| (word * 64 + mask[word].trailing_zeros() as usize) as u8)
        });
        #[cfg(not(target_family = "wasm"))]
        let starts = interp::Starts::of(&analysis);
        Self {
            hir,
            analysis,
            program,
            utf8_prefix,
            utf8_exact,
            start_byte,
            #[cfg(not(target_family = "wasm"))]
            starts,
            wide_literal: OnceLock::new(),
            unit_looks,
            dfa_unanchored: OnceLock::new(),
            dfa_anchored: OnceLock::new(),
            #[cfg(not(target_family = "wasm"))]
            jit_1: OnceLock::new(),
            #[cfg(not(target_family = "wasm"))]
            jit_2: OnceLock::new(),
            #[cfg(not(target_family = "wasm"))]
            jit_4: OnceLock::new(),
            name_map: Arc::new(name_map),
            warmup: tier::Warmup::new(),
        }
    }

    /// The pattern's progress towards its lazy DFA and native JIT ([`tier`]). A front end
    /// whose own portable tier has already paid for them calls [`tier::Warmup::warm_up`].
    #[inline]
    pub const fn warmup(&self) -> &tier::Warmup {
        &self.warmup
    }

    /// The interpreter over `[start,end)`, charging its steps to the pattern while it is cold.
    fn exec_portable<E>(
        &self,
        input: Input<'_>,
        start: usize,
        end: usize,
        opts: MatchOptions,
        poll_interval: u32,
        poll: impl FnMut() -> Result<(), E>,
    ) -> ExecStop<E> {
        if self.warmup.is_warm() {
            return self
                .program
                .exec_with_poll(input, start, end, opts, poll_interval, poll);
        }
        let (stop, steps) = self
            .program
            .exec_counted(input, start, end, opts, poll_interval, poll);
        self.warmup.charge(steps);
        stop
    }

    /// Starts an independent exact search at offset zero. Returns `None` for patterns
    /// needing backreferences, lookarounds, or more than the streaming automaton's state budget.
    pub fn stream(&self, anchored: bool) -> Option<RegexStream> {
        RegexStream::new(&self.hir, anchored)
    }

    /// Underlying [`Hir`] representation.
    #[inline]
    pub const fn hir(&self) -> &Hir {
        &self.hir
    }

    /// Static [`Analysis`] metadata (min/fixed length, anchoring, prefilter, DFA eligibility).
    #[inline]
    pub const fn analysis(&self) -> &Analysis {
        &self.analysis
    }

    /// Compiled fallback / memoized bytecode [`Program`].
    #[inline]
    pub const fn program(&self) -> &Program {
        &self.program
    }

    /// Total number of capture slots including group 0 (`hir.captures + 1`).
    #[inline]
    pub const fn captures_len(&self) -> usize {
        self.hir.captures + 1
    }

    /// Looks up the 1-based capture group indices associated with `name`.
    #[inline]
    pub fn group_indices(&self, name: &str) -> Option<&[usize]> {
        self.name_map.get(name).map(Vec::as_slice)
    }

    /// Eagerly compiles and caches the native backtracking JIT matcher for `width`, returning
    /// `true` if JIT compilation succeeded.
    #[cfg(not(target_family = "wasm"))]
    pub fn compile_jit(&self, width: CharWidth) -> bool {
        self.jit_for_width(width).is_some()
    }

    /// Eagerly builds and JIT-compiles the Lazy-DFA scan kernel (if the pattern is DFA-eligible).
    #[cfg(not(target_family = "wasm"))]
    pub fn compile_dfa_jit(&self, anchored: bool) -> bool {
        self.dfa(anchored).is_some_and(LazyDfa::compile_jit_now)
    }

    /// Compiles and disassembles the backtracking JIT matcher for `width` and `arch`.
    #[cfg(not(target_family = "wasm"))]
    pub fn disassemble_jit(
        &self,
        width: CharWidth,
        arch: TargetArch,
    ) -> Result<String, JitCompileError> {
        let artifact = compile_matcher(&self.hir, width, arch)?;
        Ok(disassemble(&artifact.code, arch))
    }

    /// Builds a Lazy-DFA snapshot and disassembles its native scan kernel for `arch`,
    /// returning `None` if this pattern is not eligible for byte-level Lazy DFA compilation.
    #[cfg(not(target_family = "wasm"))]
    pub fn disassemble_dfa(&self, arch: TargetArch) -> Option<Result<String, JitCompileError>> {
        let dfa = self.dfa(self.analysis.anchored_start)?;
        let snapshot = dfa.build_snapshot(32);
        Some(compile_dfa_kernel(&snapshot, arch).map(|code| disassemble(&code, arch)))
    }

    #[cfg(not(target_family = "wasm"))]
    #[inline]
    fn jit_for_width(&self, width: CharWidth) -> Option<&JitMatcher> {
        let cell = match width {
            CharWidth::One => &self.jit_1,
            CharWidth::Two => &self.jit_2,
            CharWidth::Four => &self.jit_4,
        };
        cell.get_or_init(|| JitMatcher::compile_host(&self.hir, width).ok())
            .as_ref()
    }

    #[inline]
    fn dfa(&self, anchored: bool) -> Option<&LazyDfa> {
        if !self.analysis.dfa_eligible {
            return None;
        }
        let cell = if anchored {
            &self.dfa_anchored
        } else {
            &self.dfa_unanchored
        };
        cell.get_or_init(|| LazyDfa::compile(&self.hir, anchored))
            .as_ref()
    }

    /// Returns whether a match exists. For regular fixed-byte patterns that only need an
    /// existence result, the DFA stops at the first accepting end without computing captures.
    pub fn is_match_in(
        &self,
        input: Input<'_>,
        start: usize,
        end: usize,
        opts: MatchOptions,
    ) -> bool {
        let end = end.min(input.len());
        let Some(start) = interp::search_start(input, start, end, opts.anchored, self.hir.dialect)
        else {
            return false;
        };
        if opts.budget.is_some() || opts.fullmatch || opts.must_advance {
            return self.exec(input, start, end, opts).is_some();
        }
        if self.analysis.anchored_start && start != 0
            || self.analysis.min_len > end - start
            || self.rejects_start(input, start, opts.anchored)
        {
            return false;
        }
        let input = classify(input, end);
        let mut from = start;
        if let Input::Latin1(bytes) = input {
            // Skip `lacks_required` when a direct byte/literal prefilter is about to scan the
            // same slice itself; scanning twice dominates short Latin-1 searches.
            let direct_prefilter = !opts.anchored
                && matches!(
                    self.analysis.prefilter,
                    Some(
                        analysis::Prefilter::SingleByte { .. }
                            | analysis::Prefilter::Bytes23 { .. }
                            | analysis::Prefilter::Literal { .. }
                    )
                );
            if !direct_prefilter && self.lacks_required(input, start, end, opts.anchored) {
                return false;
            }
            // A search tried only at `start` costs the native matcher a few steps; the lazy
            // DFA would first lock its tables and look up its start state. A warm pattern
            // compiles its matcher here: a `test`-only pattern never reaches another path
            // that would.
            #[cfg(not(target_family = "wasm"))]
            if (opts.anchored || self.analysis.anchored_start)
                && self.warmup.is_warm()
                && let Some(jit) = self.jit_for_width(CharWidth::One)
            {
                match self.jit_test(jit, bytes.as_ptr(), start, end, opts) {
                    JitStatus::Matched => return true,
                    JitStatus::NoMatch => return false,
                    JitStatus::Bail => {}
                }
            }
            if !opts.anchored
                && let Some(pf) = &self.analysis.prefilter
            {
                let Some((candidate, exact)) = pf.find(bytes, from, end) else {
                    return false;
                };
                if exact.is_some() {
                    return true;
                }
                from = candidate;
            }
            if self.analysis.dfa_eligible
                && self.warmup.ready(!opts.anchored, end - from)
                && let Some(dfa) = self.dfa(opts.anchored || self.analysis.anchored_start)
            {
                return dfa.first_match_end(bytes, from, end).is_some();
            }
        }
        // A wider subject has no byte prefilter here: the search checks the required
        // characters and tries only the units that may start a match.
        let wide = !matches!(input, Input::Latin1(_));
        self.exec_classified(input, from, end, opts, wide, Vec::new())
            .map(|m| recycle_captures(m.captures))
            .is_some()
    }

    /// [`Self::is_match_in`] specialized for a Latin-1 byte subject: skips `Input` enum
    /// dispatch, `search_start`, `classify`, and redundant `lacks_required` scans when a
    /// direct byte or literal prefilter is present.
    #[inline]
    pub fn is_match_latin1(&self, bytes: &[u8], start: usize, anchored: bool) -> bool {
        let end = bytes.len();
        if start > end
            || (self.analysis.anchored_start && start != 0)
            || self.analysis.min_len > end - start
        {
            return false;
        }
        if (anchored || self.analysis.anchored_start)
            && self.analysis.min_len != 0
            && let Some(mask) = &self.analysis.start_bytes
        {
            if start >= end {
                return false;
            }
            let unit = bytes[start];
            if mask[(unit >> 6) as usize] >> (unit & 63) & 1 == 0 {
                return false;
            }
        }
        #[cfg(not(target_family = "wasm"))]
        if (anchored || self.analysis.anchored_start)
            && self.warmup.is_warm()
            && let Some(jit) = self.jit_for_width(CharWidth::One)
        {
            let opts = MatchOptions { anchored, ..MatchOptions::default() };
            match self.jit_test(jit, bytes.as_ptr(), start, end, opts) {
                JitStatus::Matched => return true,
                JitStatus::NoMatch => return false,
                JitStatus::Bail => {}
            }
        }
        let mut from = start;
        if !anchored && let Some(pf) = &self.analysis.prefilter {
            if !matches!(
                pf,
                analysis::Prefilter::SingleByte { .. }
                    | analysis::Prefilter::Bytes23 { .. }
                    | analysis::Prefilter::Literal { .. }
            ) && self.lacks_required(Input::Latin1(bytes), start, end, false)
            {
                return false;
            }
            let Some((candidate, exact)) = pf.find(bytes, from, end) else {
                return false;
            };
            if exact.is_some() {
                return true;
            }
            from = candidate;
        } else if !anchored && self.lacks_required(Input::Latin1(bytes), start, end, false) {
            return false;
        }
        let opts = MatchOptions { anchored, ..MatchOptions::default() };
        if self.analysis.dfa_eligible
            && self.warmup.ready(!anchored, end - from)
            && let Some(dfa) = self.dfa(anchored || self.analysis.anchored_start)
        {
            return dfa.first_match_end(bytes, from, end).is_some();
        }
        self.exec_classified(Input::Latin1(bytes), from, end, opts, false, Vec::new())
            .map(|m| recycle_captures(m.captures))
            .is_some()
    }

    /// Runs only the portable bytecode interpreter, without a prefilter or JIT.
    pub fn exec_interp(
        &self,
        input: Input<'_>,
        start: usize,
        end: usize,
        opts: MatchOptions,
    ) -> Option<MatchResult> {
        self.program.exec(input, start, end, opts)
    }

    /// Whether no match can begin at `start` of `input` when that is the only start a
    /// search tries (`anchored`, or a start-anchored pattern): a nonempty pattern whose
    /// first consumed character ([`Analysis::start_bytes`]) cannot be the code unit there.
    /// The mask decides units below 256 (below 128 in UTF-8, where wider bytes only begin
    /// a sequence), and wider units too when it is closed ([`Analysis::start_closed`]); one
    /// table lookup, before any matcher setup; `false` whenever it cannot tell.
    #[inline]
    pub fn rejects_start(&self, input: Input<'_>, start: usize, anchored: bool) -> bool {
        if !(anchored || self.analysis.anchored_start) || self.analysis.min_len == 0 {
            return false;
        }
        let Some(mask) = &self.analysis.start_bytes else { return false };
        if start >= input.len() {
            return true;
        }
        let unit = input.raw_unit(start);
        if matches!(input, Input::Utf8(_)) {
            return unit < 0x80 && mask[(unit >> 6) as usize] >> (unit & 63) & 1 == 0;
        }
        if unit >= 0x100 {
            return self.analysis.start_closed;
        }
        mask[(unit >> 6) as usize] >> (unit & 63) & 1 == 0
    }

    /// `analysis.required_literal` of two or more bytes, for a wide subject.
    fn wide_literal(&self) -> Option<&analysis::WideLiteral> {
        self.wide_literal
            .get_or_init(|| {
                let literal = self.analysis.required_literal.as_ref().filter(|literal| literal.bytes.len() >= 2)?;
                Some(analysis::WideLiteral::new(&literal.bytes))
            })
            .as_ref()
    }

    /// Whether a search of `input[start..end]` that may begin at any start (not `anchored`,
    /// nor a start-anchored pattern) has no match because the subject holds none of the
    /// characters one of which every match consumes: one scan over the rest, before any
    /// engine, transcoding or copy. A one-byte subject is scanned for
    /// [`analysis::Analysis::required_bytes`] by `memchr`; a wider one (UTF-16 units, code
    /// points, the points under a [`input::WideUnits`] view, or the bytes of UTF-8 for ASCII
    /// characters) for [`analysis::Analysis::required_units`], whose sets hold every
    /// character their atoms match. UTF-16 units and code points are also searched for the
    /// required literal of two or more characters ([`analysis::WideLiteral`]),
    /// which a one-byte subject's prefilter finds instead. `false` whenever it cannot tell.
    #[inline]
    pub fn lacks_required(&self, input: Input<'_>, start: usize, end: usize, anchored: bool) -> bool {
        if anchored || self.analysis.anchored_start || start > end {
            return false;
        }
        if let Input::Latin1(bytes) = input {
            return self.analysis.required_bytes.is_some_and(|required| {
                bytes.get(start..end).is_some_and(|rest| required.absent(rest))
            });
        }
        let required = self.analysis.required_units;
        match input {
            Input::Utf8(text) => required.is_some_and(|required| {
                required.ascii() && text.as_bytes().get(start..end).is_some_and(|rest| required.absent(rest))
            }),
            Input::Ucs2(units) | Input::Utf16(units) => units.get(start..end).is_some_and(|rest| {
                required.is_some_and(|required| required.absent_in(rest))
                    || self.wide_literal().is_some_and(|literal| literal.find(rest).is_none())
            }),
            Input::Ucs4(points) => points.get(start..end).is_some_and(|rest| {
                required.is_some_and(|required| required.absent_in(rest))
                    || self.wide_literal().is_some_and(|literal| literal.find(rest).is_none())
            }),
            Input::Wide(view) => end <= view.len() && (required.is_some() || self.wide_literal().is_some()) && {
                let rest = view.points_in(start, end);
                required.is_some_and(|required| required.absent_in(rest))
                    || self.wide_literal().is_some_and(|literal| literal.find(rest).is_none())
            },
            Input::Latin1(_) => false,
        }
    }

    /// [`Self::exec`] of the Latin-1 `bytes` from `start` to their end, only at `start` when
    /// `anchored`: the entry of front ends that run one search per call. A search tried only
    /// at one start rejects by its first byte ([`Self::rejects_start`]) and, once warm, runs
    /// the native matcher directly, without the general path's input classification,
    /// prefilter and tier dispatch. Other searches take [`Self::exec`].
    #[inline]
    pub fn exec_latin1(&self, bytes: &[u8], start: usize, anchored: bool) -> Option<MatchResult> {
        let end = bytes.len();
        if start > end
            || (self.analysis.anchored_start && start != 0)
            || self.analysis.min_len > end - start
            || self.rejects_start(Input::Latin1(bytes), start, anchored)
        {
            return None;
        }
        let opts = MatchOptions { anchored, ..MatchOptions::default() };
        #[cfg(not(target_family = "wasm"))]
        if (anchored || self.analysis.anchored_start)
            && self.warmup.is_warm()
            && let Some(jit) = self.jit_for_width(CharWidth::One)
        {
            let (status, matched, _) =
                self.run_jit(jit, bytes.as_ptr(), start, end, opts, JIT_DEFAULT_BUDGET, Vec::new());
            if status != JitStatus::Bail {
                return matched;
            }
        }
        // A whole-match filter (one class, one literal) answers a search from any start by
        // itself, as the general path's prefilter step would.
        if !anchored
            && let Some(filter) = self.analysis.prefilter.as_ref().filter(|filter| filter.is_exact())
        {
            let (at, width) = filter.find(bytes, start, end)?;
            if let Some(width) = width {
                return Some(exact_match(at, width));
            }
        }
        self.exec(Input::Latin1(bytes), start, end, opts)
    }

    /// Searches `[start,end)` and returns the first leftmost-first match. An exhausted
    /// caller-provided budget returns `None`; use [`Self::exec_with_budget`] to distinguish it.
    pub fn exec(
        &self,
        input: Input<'_>,
        start: usize,
        end: usize,
        opts: MatchOptions,
    ) -> Option<MatchResult> {
        if opts.budget.is_some() {
            return self.exec_interp(input, start, end, opts);
        }
        let end = end.min(input.len());
        let start = interp::search_start(input, start, end, opts.anchored, self.hir.dialect)?;
        self.exec_classified(classify(input, end), start, end, opts, true, Vec::new())
    }

    /// Exact byte membership when the complete expression is one maximal run
    /// of a consuming atom. Valid for Latin-1 subjects, including folded and
    /// negated classes. Unlike a start-byte prefilter, this describes the whole
    /// match, so global deletion can compact the surviving bytes without spans.
    pub const fn greedy_latin1_run_mask(&self) -> Option<&[u64; 4]> {
        if matches!(self.hir.root, hir::Expr::RepeatAtom { min: 1, max: u32::MAX, greedy: true, .. }) {
            self.analysis.start_bytes.as_ref()
        } else { None }
    }

    /// Whether [`Self::for_each_latin1_span_while`] runs a single-pass linear byte scanner
    /// with no backtracking (greedy class runs, atom-then-run, delimited runs, or an exact
    /// prefilter).
    #[inline]
    pub fn has_linear_latin1_scan(&self) -> bool {
        self.greedy_latin1_run_mask().is_some()
            || self.analysis.atom_then_run.is_some()
            || self.analysis.delimited.is_some()
            || self.analysis.prefilter.as_ref().is_some_and(analysis::Prefilter::is_exact)
    }

    /// Visits the leftmost matches of a pattern that is one code unit between one-unit
    /// lookarounds (`(?<=\d)\.(?=\d)`) in Latin-1 `bytes`, as `(start, end)`, without running
    /// a matcher; false, visiting nothing, for any other pattern.
    pub fn for_each_unit_span(&self, bytes: &[u8], mut visit: impl FnMut(usize, usize)) -> bool {
        let Some(looks) = &self.unit_looks else { return false };
        let mut from = 0;
        while let Some(at) = self.next_start(bytes, from).filter(|&at| at < bytes.len()) {
            if looks.matches(bytes, at) {
                visit(at, at + 1);
            }
            from = at + 1;
        }
        true
    }

    /// The first position at or after `from` where a match in the byte subject `bytes` can
    /// start, found by searching for the pattern's leading bytes ([`analysis::Analysis`]'s
    /// `start_bytes`, which a lookbehind does not affect: a match begins with a byte it
    /// consumes). `None` when none is left; `from` when the leading bytes are unknown, or
    /// more than three in a rest longer than 32 bytes.
    pub fn next_start(&self, bytes: &[u8], from: usize) -> Option<usize> {
        let Some(mask) = &self.analysis.start_bytes else { return Some(from) };
        let rest = bytes.get(from..)?;
        if let Some(byte) = self.start_byte {
            return find_byte(byte, rest).map(|at| from + at);
        }
        // A short rest is tested byte by byte against the mask: cheaper than collecting the
        // members and setting up a vector search, and it skips for any number of members.
        if rest.len() <= 32 {
            let member = |&b: &u8| mask[usize::from(b >> 6)] >> (b & 63) & 1 != 0;
            return rest.iter().position(member).map(|at| from + at);
        }
        let mut members = [0u8; 3];
        let mut count = 0;
        for (word, &bits) in mask.iter().enumerate() {
            let mut bits = bits;
            while bits != 0 {
                let Some(slot) = members.get_mut(count) else { return Some(from) };
                *slot = (word * 64 + bits.trailing_zeros() as usize) as u8;
                count += 1;
                bits &= bits - 1;
            }
        }
        // One member is `start_byte`, searched above.
        let at = match members[..count] {
            [a, b] => memchr::memchr2(a, b, rest),
            [a, b, c] => memchr::memchr3(a, b, c, rest),
            _ => return Some(from),
        }?;
        Some(from + at)
    }

    /// Visit non-overlapping whole matches in a byte subject, starting at zero. An empty
    /// match advances one byte; an anchored (sticky) search stops at the first miss.
    /// Capture registers remain private, so native execution can reuse them across matches.
    pub fn for_each_latin1_span(&self, bytes: &[u8], sticky: bool, mut visit: impl FnMut(usize, usize)) {
        self.for_each_latin1_span_while(bytes, sticky, |at, to| {
            visit(at, to);
            true
        });
    }

    /// Like [`Self::for_each_latin1_span`], stopping early as soon as `visit` returns `false`.
    pub fn for_each_latin1_span_while(
        &self,
        bytes: &[u8],
        sticky: bool,
        mut visit: impl FnMut(usize, usize) -> bool,
    ) {
        // A whole greedy repetition of a single consuming atom needs neither
        // capture storage nor a matcher invocation for every run. The byte
        // projection includes folding and negation; wider inputs never use it.
        if let Some(mask) = self.greedy_latin1_run_mask() {
            let member = |byte: u8| mask[(byte >> 6) as usize] & (1_u64 << (byte & 63)) != 0;
            let mut at = 0;
            while at < bytes.len() {
                if !member(bytes[at]) {
                    if sticky { break; }
                    at += 1;
                    continue;
                }
                let start = at;
                at += 1;
                while at < bytes.len() && member(bytes[at]) { at += 1; }
                if !visit(start, at) { return; }
                // `at` is the first nonmember or the end. Sticky search can't
                // cross it; an unanchored search need not test it twice.
                if sticky { break; }
                at += usize::from(at < bytes.len());
            }
            return;
        }
        if let Some(atom_run) = self.analysis.atom_then_run {
            atom_run.visit(bytes, sticky, |b, from| self.next_start(b, from), visit);
            return;
        }
        if let Some(delimited) = self.analysis.delimited {
            delimited.visit(bytes, sticky, visit);
            return;
        }
        let end = bytes.len();
        let input = Input::Latin1(bytes);
        let opts = MatchOptions { anchored: sticky, ..MatchOptions::default() };
        let filter = self.analysis.prefilter.as_ref().filter(|_| !sticky);
        if let Some(exact) = filter.filter(|pf| pf.is_exact()) {
            exact.for_each_exact(bytes, visit);
            return;
        }
        let mut captures = Vec::new();
        let mut pos = 0;
        if let Some(filter) = filter
            && let Some(dispatch) = &self.analysis.dispatch
        {
            // Settle the candidates here; only those the arms cannot decide need the matcher.
            while let Some((at, _)) = filter.find(bytes, pos, end) {
                match dispatch.resolve(bytes, at, end) {
                    analysis::Resolved::Match(width) => {
                        if !visit(at, at + width) { break; }
                        pos = at + width;
                    }
                    analysis::Resolved::Miss => pos = at + 1,
                    analysis::Resolved::Engine => {
                        let Some(m) = self.exec_classified(input, at, end, opts, false, captures) else {
                            return;
                        };
                        let keep = visit(m.start, m.end);
                        pos = m.end + usize::from(m.start == m.end);
                        captures = m.captures;
                        if !keep { break; }
                    }
                }
            }
            recycle_captures(captures);
            return;
        }
        while pos <= end {
            let Some(m) = self.exec_classified(input, pos, end, opts, true, captures) else {
                return;
            };
            let keep = visit(m.start, m.end);
            pos = m.end + usize::from(m.start == m.end);
            captures = m.captures;
            if !keep { break; }
        }
        recycle_captures(captures);
    }

    /// Performs a search with a hard interpreter instruction budget. Without a budget,
    /// this uses the same prefilter, DFA, and JIT tiers as [`Self::exec`].
    pub fn exec_with_budget(
        &self,
        input: Input<'_>,
        start: usize,
        end: usize,
        opts: MatchOptions,
    ) -> ExecStop {
        if opts.budget.is_some() {
            return self.program.exec_with_budget(input, start, end, opts);
        }
        self.exec(input, start, end, opts)
            .map_or(ExecStop::NoMatch, ExecStop::Matched)
    }

    /// Executes with periodic polls and an optional instruction budget. Where available,
    /// a bounded native attempt handles the common case with no hard budget. On bailout,
    /// it polls before transferring to the interpreter, which also polls inside
    /// backreference comparisons.
    pub fn exec_with_poll<E>(
        &self,
        input: Input<'_>,
        start: usize,
        end: usize,
        opts: MatchOptions,
        poll_interval: u32,
        mut poll: impl FnMut() -> Result<(), E>,
    ) -> ExecStop<E> {
        let end = end.min(input.len());
        let Some(start) = interp::search_start(input, start, end, opts.anchored, self.hir.dialect)
        else {
            return ExecStop::NoMatch;
        };
        if opts.budget.is_some() {
            return self
                .program
                .exec_with_poll(input, start, end, opts, poll_interval, poll);
        }
        let mut from = match self.polled_lead(input, start, end, opts, poll_interval, &mut poll) {
            Lead::From(from) => from,
            Lead::Exact { at, width } => return ExecStop::Matched(exact_match(at, width)),
            Lead::NoMatch => return ExecStop::NoMatch,
            Lead::PollError(error) => return ExecStop::PollError(error),
        };
        #[cfg(not(target_family = "wasm"))]
        let mut opts = opts;
        #[cfg(not(target_family = "wasm"))]
        let slice = MatchOptions {
            budget: (poll_interval != 0).then_some(i64::from(poll_interval)),
            ..opts
        };
        #[cfg(not(target_family = "wasm"))]
        if let Some((status, matched, resume)) = self.jit_slice(input, from, end, slice, Vec::new(), JIT_DEFAULT_BUDGET) {
            match status {
                JitStatus::Matched => return ExecStop::Matched(matched.expect("JIT capture zero")),
                JitStatus::NoMatch => return ExecStop::NoMatch,
                JitStatus::Bail => {
                    if poll_interval != 0
                        && let Err(error) = poll()
                    {
                        return ExecStop::PollError(error);
                    }
                    from = resume;
                    opts.must_advance &= from == start;
                }
            }
        }
        self.exec_portable(input, from, end, opts, poll_interval, poll)
    }

    /// [`Self::exec_with_poll`] without a hard budget, for a caller that holds the register
    /// file: on a match `registers` (which must have at least `2 * captures_len()` slots)
    /// hold the capture offsets, group `g` in slots `2 * g` and `2 * g + 1` with [`UNSET`]
    /// for a group that took no part and in every slot past the groups; after any other
    /// outcome their contents mean nothing. A search the native matcher answers allocates
    /// nothing.
    #[allow(clippy::too_many_arguments, reason = "exec_with_poll's context and the register file")]
    pub fn exec_with_poll_in<E, const N: usize>(
        &self,
        input: Input<'_>,
        start: usize,
        end: usize,
        opts: MatchOptions,
        poll_interval: u32,
        mut poll: impl FnMut() -> Result<(), E>,
        registers: &mut [usize; N],
    ) -> SlotStop<E> {
        let slots = 2 * self.captures_len();
        assert!(slots <= N, "register file too small");
        *registers = [UNSET; N];
        let opts = MatchOptions { budget: None, ..opts };
        let end = end.min(input.len());
        let Some(start) = interp::search_start(input, start, end, opts.anchored, self.hir.dialect)
        else {
            return SlotStop::NoMatch;
        };
        #[cfg_attr(target_family = "wasm", expect(unused_mut, reason = "only a native bailout moves the start"))]
        let mut from = match self.polled_lead(input, start, end, opts, poll_interval, &mut poll) {
            Lead::From(from) => from,
            Lead::Exact { at, width } => {
                registers[0] = at;
                registers[1] = at + width;
                return SlotStop::Matched { lastindex: None };
            }
            Lead::NoMatch => return SlotStop::NoMatch,
            Lead::PollError(error) => return SlotStop::PollError(error),
        };
        #[cfg_attr(target_family = "wasm", expect(unused_mut, reason = "only a native bailout relaxes them"))]
        let mut opts = opts;
        #[cfg(not(target_family = "wasm"))]
        let width = match input {
            Input::Latin1(_) => Some(CharWidth::One),
            Input::Ucs2(_) => Some(CharWidth::Two),
            Input::Ucs4(_) => Some(CharWidth::Four),
            _ => None,
        };
        #[cfg(not(target_family = "wasm"))]
        if let Some(width) = width
            && self.warmup.ready(!opts.anchored, end.saturating_sub(from))
            && let Some(jit) = self.jit_for_width(width)
        {
            let budget = if poll_interval == 0 {
                JIT_DEFAULT_BUDGET
            } else {
                i64::from(poll_interval).min(JIT_DEFAULT_BUDGET)
            };
            // SAFETY: the input's units cover `0..end` at `width`, and `registers` is at
            // least `2 * captures_len()` slots, each `UNSET`.
            let (status, resume, lastindex, _) =
                unsafe { self.execute_jit(jit, input.as_ptr(), from, end, opts, budget, registers.as_mut_ptr()) };
            match status {
                JitStatus::Matched => {
                    return SlotStop::Matched {
                        lastindex: (self.hir.track_lastindex && lastindex != 0).then_some(lastindex as usize),
                    };
                }
                JitStatus::NoMatch => return SlotStop::NoMatch,
                JitStatus::Bail => {
                    if poll_interval != 0
                        && let Err(error) = poll()
                    {
                        return SlotStop::PollError(error);
                    }
                    from = resume;
                    opts.must_advance &= from == start;
                }
            }
        }
        match self.exec_portable(input, from, end, opts, poll_interval, poll) {
            ExecStop::Matched(matched) => {
                // A native attempt that bailed out left its partial captures behind.
                *registers = [UNSET; N];
                let known = matched.captures.len().min(slots);
                registers[..known].copy_from_slice(&matched.captures[..known]);
                recycle_captures(matched.captures);
                SlotStop::Matched { lastindex: matched.lastindex }
            }
            ExecStop::NoMatch => SlotStop::NoMatch,
            ExecStop::Budget { .. } => SlotStop::Budget,
            ExecStop::PollError(error) => SlotStop::PollError(error),
        }
    }

    /// The start a polled search's engine verifies from, after the tests that need no engine:
    /// the pattern's anchor, its minimum length and first-unit set, then (for an ordinary
    /// search of fixed-width bytes) its prefilter, polled every `poll_interval` units.
    #[inline(always)]
    fn polled_lead<E>(
        &self,
        input: Input<'_>,
        start: usize,
        end: usize,
        opts: MatchOptions,
        poll_interval: u32,
        poll: &mut impl FnMut() -> Result<(), E>,
    ) -> Lead<E> {
        if self.analysis.anchored_start && start != 0
            || self.analysis.min_len > end - start
            || self.rejects_start(input, start, opts.anchored)
        {
            return Lead::NoMatch;
        }
        // Use fixed-width inputs directly. Classifying a long UTF-8 or UTF-16 subject would
        // itself be an uninterruptible pass; the polling VM decodes those incrementally.
        let mut from = start;
        if !opts.anchored
            && !opts.fullmatch
            && !opts.must_advance
            && let Input::Latin1(bytes) = input
            && let Some(filter) = &self.analysis.prefilter
        {
            let stride = if poll_interval == 0 {
                usize::MAX
            } else {
                poll_interval as usize
            };
            let overlap = match filter {
                analysis::Prefilter::Literal { bytes, offset, .. } => {
                    offset.saturating_add(bytes.len()).saturating_sub(1)
                }
                analysis::Prefilter::Teddy { width, .. } => width.saturating_sub(1),
                _ => 0,
            };
            loop {
                let stop = from.saturating_add(stride).min(end);
                if let Some((at, exact)) =
                    filter.find(bytes, from, stop.saturating_add(overlap).min(end))
                {
                    if let Some(width) = exact {
                        return Lead::Exact { at, width };
                    }
                    from = at;
                    break;
                }
                if stop == end {
                    return Lead::NoMatch;
                }
                if let Err(error) = poll() {
                    return Lead::PollError(error);
                }
                from = stop;
            }
        }
        Lead::From(from)
    }

    /// Runs one bounded host JIT invocation, without fallback or polling. Returns `None` for
    /// unsupported patterns/encodings. On `Bail`, the third tuple element is the first search
    /// start not yet exhausted; it belongs to this invocation, not to a shared cache.
    #[cfg(not(target_family = "wasm"))]
    pub fn try_exec_jit_slice(
        &self,
        input: Input<'_>,
        start: usize,
        end: usize,
        opts: MatchOptions,
    ) -> Option<(JitStatus, Option<MatchResult>, usize)> {
        let end = end.min(input.len());
        let Some(start) = interp::search_start(input, start, end, opts.anchored, self.hir.dialect)
        else {
            return Some((JitStatus::NoMatch, None, start));
        };
        self.jit_slice(classify(input, end), start, end, opts, Vec::new(), JIT_DEFAULT_BUDGET)
    }

    #[cfg(not(target_family = "wasm"))]
    fn jit_slice(
        &self,
        input: Input<'_>,
        start: usize,
        end: usize,
        opts: MatchOptions,
        captures: Vec<usize>,
        budget_limit: i64,
    ) -> Option<(JitStatus, Option<MatchResult>, usize)> {
        let width = match input {
            Input::Latin1(_) => CharWidth::One,
            Input::Ucs2(_) => CharWidth::Two,
            Input::Ucs4(_) => CharWidth::Four,
            _ => return None,
        };
        // A cold pattern answers from the interpreter, which charges the work it does.
        if !self.warmup.ready(!opts.anchored, end.saturating_sub(start)) {
            return None;
        }
        let jit = self.jit_for_width(width)?;
        let budget = opts.budget.unwrap_or(budget_limit).min(budget_limit);
        if budget <= 0 {
            return Some((JitStatus::Bail, None, start));
        }
        Some(self.run_jit(jit, input.as_ptr(), start, end, opts, budget, captures))
    }

    fn exec_classified(
        &self,
        input: Input<'_>,
        start: usize,
        end: usize,
        opts: MatchOptions,
        prefilter: bool,
        captures: Vec<usize>,
    ) -> Option<MatchResult> {
        if start > end
            || (self.analysis.anchored_start && start != 0)
            || self.analysis.min_len > end - start
            || self.rejects_start(input, start, opts.anchored)
        {
            return None;
        }
        if prefilter && self.lacks_required(input, start, end, opts.anchored) {
            return None;
        }
        let mut from = start;
        if prefilter && !opts.anchored && !opts.fullmatch && !opts.must_advance {
            match input {
                Input::Latin1(bytes) => {
                    if let Some(pf) = &self.analysis.prefilter {
                        loop {
                            let (candidate, exact) = pf.find(bytes, from, end)?;
                            from = candidate;
                            if let Some(width) = exact {
                                return Some(exact_match_into(captures, from, width));
                            }
                            let Some(dispatch) = &self.analysis.dispatch else { break };
                            match dispatch.resolve(bytes, from, end) {
                                analysis::Resolved::Match(width) => {
                                    return Some(exact_match_into(captures, from, width));
                                }
                                analysis::Resolved::Miss => from += 1,
                                analysis::Resolved::Engine => break,
                            }
                        }
                    }
                }
                Input::Utf8(s) => {
                    if let Some(prefix) = &self.utf8_prefix {
                        // This is the UTF-8 encoding of actual mandatory leading literals, not
                        // the byte projection of a Unicode class or an offset measured in scalars.
                        from += memchr::memmem::find(&s.as_bytes()[from..end], prefix)?;
                        debug_assert!(s.is_char_boundary(from));
                        if self.utf8_exact {
                            return Some(exact_match(from, prefix.len()));
                        }
                    }
                }
                _ => {}
            }
        }
        #[cfg(not(target_family = "wasm"))]
        let mut sparse_budget = None;
        // A wide subject has no byte prefilter. When few units may begin a match, the warm
        // native matcher tries only those starts, each anchored, as the interpreter does.
        #[cfg(not(target_family = "wasm"))]
        if prefilter
            && !opts.anchored
            && !opts.fullmatch
            && !opts.must_advance
            && opts.budget.is_none()
            && let Some((mask, width)) = self.sparse_wide_start(input)
            && self.warmup.ready(true, end - from)
            && let Some(jit) = self.jit_for_width(width)
        {
            let anchored = MatchOptions { anchored: true, ..opts };
            // One budget for all the starts, as the unanchored run has: a pattern that
            // backtracks heavily still reaches the memoized matcher below.
            let mut budget = JIT_DEFAULT_BUDGET;
            let mut attempts = 0;
            while attempts < SPARSE_ATTEMPTS {
                from = mask.next(input, from, end);
                if end - from < self.analysis.min_len {
                    return None;
                }
                if self.misses_prefix(input, from, end) {
                    from += 1;
                    continue;
                }
                attempts += 1;
                let (status, matched, _, left) =
                    self.run_jit_counted(jit, input.as_ptr(), from, end, anchored, budget, Vec::new());
                match status {
                    JitStatus::Matched => return matched,
                    // Fixed-width units: the next start is the next unit.
                    JitStatus::NoMatch if left > 0 => {
                        budget = left;
                        from += 1;
                    }
                    JitStatus::NoMatch | JitStatus::Bail => {
                        budget = 0;
                        break;
                    }
                }
            }
            sparse_budget = Some(budget);
        }
        #[cfg(target_family = "wasm")]
        drop(captures); // The portable interpreter owns its register file.
        #[cfg(not(target_family = "wasm"))]
        let mut opts = opts;
        #[cfg(not(target_family = "wasm"))]
        let budget_limit = if let Some(budget) = sparse_budget {
            budget
        } else if !opts.fullmatch && matches!(self.hir.root,
            hir::Expr::RepeatAtom { min: 1, max: u32::MAX, greedy: true, .. })
        {
            // For a bare atom+ each missed start costs one test; the first
            // successful run consumes its members once and has no suffix to
            // backtrack into. An ordinary (non-polling) search is linear, so a
            // long subject need not switch from native code to the memoized VM.
            i64::MAX
        } else { JIT_DEFAULT_BUDGET };
        #[cfg(not(target_family = "wasm"))]
        if budget_limit > 0
            && let Some((status, matched, resume)) = self.jit_slice(input, from, end, opts, captures, budget_limit)
        {
            match status {
                JitStatus::Matched | JitStatus::NoMatch => return matched,
                JitStatus::Bail => {
                    if resume > end {
                        return None;
                    }
                    from = resume;
                    if from != start {
                        opts.must_advance = false;
                    }
                    // Absence in ordinary matching also proves absence under stricter
                    // fullmatch/must_advance constraints; presence alone does not prove either.
                    if let Input::Latin1(bytes) = input
                        && let Some(dfa) = self.dfa(opts.anchored || self.analysis.anchored_start)
                    {
                        dfa.first_match_end(bytes, from, end)?;
                    }
                }
            }
        }
        match self.exec_portable(input, from, end, opts, 0, || Ok::<(), core::convert::Infallible>(())) {
            ExecStop::Matched(m) => Some(m),
            ExecStop::NoMatch | ExecStop::Budget { .. } => None,
            ExecStop::PollError(never) => match never {},
        }
    }

    /// Whether the units at `at` (before `end`) of a fixed-width wide subject fall outside the
    /// sets of a match's leading characters ([`analysis::Analysis::prefix_masks`]), so no
    /// match starts there; `false` when there are none past the first, which the caller's
    /// start search already tested.
    #[cfg(not(target_family = "wasm"))]
    fn misses_prefix(&self, input: Input<'_>, at: usize, end: usize) -> bool {
        fn misses<T: Copy + Into<u32>>(units: &[T], at: usize, masks: &[[u64; 4]]) -> bool {
            masks.iter().enumerate().any(|(k, mask)| {
                units.get(at + k).is_none_or(|&unit| {
                    let unit = unit.into();
                    unit > 0xFF || mask[(unit >> 6) as usize] >> (unit & 63) & 1 == 0
                })
            })
        }
        let masks = &self.analysis.prefix_masks;
        if masks.len() < 2 {
            return false;
        }
        match input {
            Input::Ucs2(units) | Input::Utf16(units) => misses(&units[..end], at, masks),
            Input::Ucs4(points) => misses(&points[..end], at, masks),
            _ => false,
        }
    }

    /// The first-unit set of a pattern searched over fixed-width UTF-16 units or code points
    /// that few units can begin a match with (at most [`SPARSE_STARTS`] of the 256 it
    /// decides; wider units may too unless the set is closed), and the native matcher's width
    /// for that input.
    #[cfg(not(target_family = "wasm"))]
    fn sparse_wide_start(&self, input: Input<'_>) -> Option<(&interp::Starts, CharWidth)> {
        let width = match input {
            Input::Ucs2(_) => CharWidth::Two,
            Input::Ucs4(_) => CharWidth::Four,
            _ => return None,
        };
        if self.analysis.anchored_start || self.analysis.min_len == 0 {
            return None;
        }
        let mask = self.analysis.start_bytes.as_ref()?;
        let starts = self.starts.as_ref()?;
        (mask.iter().map(|word| word.count_ones()).sum::<u32>() <= SPARSE_STARTS).then_some((starts, width))
    }

    #[cfg(not(target_family = "wasm"))]
    fn run_jit(
        &self,
        jit: &JitMatcher,
        subject_ptr: *const u8,
        start: usize,
        end: usize,
        opts: MatchOptions,
        budget: i64,
        captures: Vec<usize>,
    ) -> (JitStatus, Option<MatchResult>, usize) {
        let (status, matched, resume, _) = self.run_jit_counted(jit, subject_ptr, start, end, opts, budget, captures);
        (status, matched, resume)
    }

    /// Runs `jit` once with `captures` as its register file: the status, the position to
    /// resume from, Python's `lastindex` and the budget left.
    ///
    /// # Safety
    /// `subject_ptr` covers `0..end` code units of `jit.width`, and `captures` points to
    /// `2 * (self.hir.captures + 1)` writable slots, each `UNSET`.
    #[cfg(not(target_family = "wasm"))]
    #[allow(clippy::too_many_arguments, reason = "one native matcher entry's whole context")]
    #[inline]
    unsafe fn execute_jit(
        &self,
        jit: &JitMatcher,
        subject_ptr: *const u8,
        start: usize,
        end: usize,
        opts: MatchOptions,
        budget: i64,
        captures: *mut usize,
    ) -> (JitStatus, usize, u32, i64) {
        let mut flags = 0u32;
        if opts.anchored {
            flags |= JitContext::FLAG_ANCHORED;
        }
        if opts.fullmatch {
            flags |= JitContext::FLAG_FULLMATCH;
        }
        if opts.must_advance {
            flags |= JitContext::FLAG_MUST_ADVANCE;
        }
        JIT_BT_STACK.with(|cell| {
            let mut stack = cell.borrow_mut();
            if stack.is_empty() {
                stack.resize(JIT_BT_STACK_WORDS, 0);
            }
            let base = stack.as_mut_ptr();
            // SAFETY: `stack.len()` is the exact allocation length in `u64` words.
            let limit = unsafe { base.add(stack.len()) };
            let mut ctx = JitContext {
                subject: subject_ptr,
                start,
                end,
                captures,
                stack_base: base,
                stack_limit: limit,
                budget,
                tables: core::ptr::null(),
                flags,
                lastindex: 0,
                resume_pos: start,
            };
            // SAFETY: the caller's subject and register file, and `base..limit`, our valid
            // stack buffer.
            let status = unsafe { jit.execute(&mut ctx) };
            (status, ctx.resume_pos, ctx.lastindex, ctx.budget)
        })
    }

    /// [`Self::run_jit`] for a search that needs only whether it matched: a register file of
    /// up to [`STACK_CAPTURES`] slots lives on the stack, so the thread's spare one is
    /// neither taken nor handed back.
    #[cfg(not(target_family = "wasm"))]
    fn jit_test(&self, jit: &JitMatcher, subject_ptr: *const u8, start: usize, end: usize, opts: MatchOptions) -> JitStatus {
        let slots = 2 * self.captures_len();
        if slots > STACK_CAPTURES {
            let (status, matched, _) = self.run_jit(jit, subject_ptr, start, end, opts, JIT_DEFAULT_BUDGET, Vec::new());
            if let Some(matched) = matched {
                recycle_captures(matched.captures);
            }
            return status;
        }
        let mut captures = [UNSET; STACK_CAPTURES];
        // SAFETY: the caller's subject; `captures` has at least `slots` slots, each `UNSET`.
        unsafe { self.execute_jit(jit, subject_ptr, start, end, opts, JIT_DEFAULT_BUDGET, captures.as_mut_ptr()) }.0
    }

    /// [`Self::run_jit`], also returning the budget the run left.
    #[cfg(not(target_family = "wasm"))]
    fn run_jit_counted(
        &self,
        jit: &JitMatcher,
        subject_ptr: *const u8,
        start: usize,
        end: usize,
        opts: MatchOptions,
        budget: i64,
        mut captures: Vec<usize>,
    ) -> (JitStatus, Option<MatchResult>, usize, i64) {
        if captures.capacity() == 0 {
            forget_unallocated(core::mem::replace(&mut captures, spare_captures()));
        }
        captures.clear();
        captures.resize(2 * self.captures_len(), UNSET);
        // SAFETY: `captures` has `2 * (self.hir.captures + 1)` slots.
        let (status, resume_pos, lastindex, left) =
            unsafe { self.execute_jit(jit, subject_ptr, start, end, opts, budget, captures.as_mut_ptr()) };
        if status != JitStatus::Matched {
            recycle_captures(captures);
            return (status, None, resume_pos, left);
        }
        let matched = MatchResult {
            start: captures[0],
            end: captures[1],
            captures,
            lastindex: (self.hir.track_lastindex && lastindex != 0).then_some(lastindex as usize),
        };
        (status, Some(matched), resume_pos, left)
    }
}

/// [`exact_match`] in a capture-free pattern's reusable register vector.
fn exact_match_into(mut captures: Vec<usize>, start: usize, width: usize) -> MatchResult {
    captures.clear();
    captures.push(start);
    captures.push(start + width);
    MatchResult { start, end: start + width, captures, lastindex: None }
}

fn exact_match(start: usize, width: usize) -> MatchResult {
    exact_match_into(spare_captures(), start, width)
}

// Check the whole subject prefix: a lookbehind or boundary may read before `start`.
fn classify(input: Input<'_>, end: usize) -> Input<'_> {
    match input {
        Input::Utf8(s) if s.as_bytes()[..end].is_ascii() => Input::Latin1(s.as_bytes()),
        #[cfg(not(target_family = "wasm"))]
        Input::Utf16(u) if !u[..end].iter().any(|&c| (0xd800..0xe000).contains(&c)) => {
            Input::Ucs2(u)
        }
        other => other,
    }
}

fn utf8_prefix(expr: &hir::Expr) -> Option<Box<[u8]>> {
    use hir::{Atom, Expr};
    fn append(e: &Expr, out: &mut String) -> bool {
        match e {
            Expr::Empty | Expr::Assert(_) | Expr::Look { .. } => true,
            Expr::Capture { body, .. } | Expr::Atomic(body) => append(body, out),
            Expr::Concat(items) => items.iter().all(|e| append(e, out)),
            Expr::Atom(Atom::Char(c)) => char::from_u32(*c).is_some_and(|c| {
                out.push(c);
                true
            }),
            Expr::Literal(chars) => chars.iter().all(|&c| {
                char::from_u32(c).is_some_and(|c| {
                    out.push(c);
                    true
                })
            }),
            _ => false,
        }
    }
    let mut prefix = String::new();
    append(expr, &mut prefix);
    (!prefix.is_empty()).then(|| prefix.into_bytes().into_boxed_slice())
}

/// A compiled UTF-8 regular expression backed by the tiered JIT / Lazy-DFA / memoized engine.
#[derive(Debug)]
pub struct Regex {
    pattern: String,
    engine: CompiledRegex,
}

impl Regex {
    /// Compiles `pattern` with default Rust regex flags (Unicode enabled, case-sensitive).
    pub fn new(pattern: &str) -> Result<Self, ParseError> {
        RegexBuilder::new(pattern).build()
    }

    /// Returns the original pattern string.
    #[inline]
    pub fn as_str(&self) -> &str {
        &self.pattern
    }

    /// Underlying shared [`CompiledRegex`] engine.
    #[inline]
    pub const fn engine(&self) -> &CompiledRegex {
        &self.engine
    }

    /// Total number of capture groups, including group 0 (the entire match).
    #[inline]
    pub const fn captures_len(&self) -> usize {
        self.engine.captures_len()
    }

    /// Iterates over capture group names indexed by group number (`0..captures_len()`).
    pub fn capture_names(&self) -> CaptureNames<'_> {
        let mut by_index = vec![None; self.captures_len()];
        for (name, indices) in &self.engine.hir.names {
            for &idx in indices {
                if idx < by_index.len() {
                    by_index[idx] = Some(name.as_str());
                }
            }
        }
        CaptureNames {
            inner: by_index.into_iter(),
        }
    }

    /// Matches successive chunks as one string without retaining them. An end anchor can
    /// change the answer on the next push.
    ///
    /// ```
    /// let mut s = regex::Regex::new(r"error:\s+\d+$")?.stream().unwrap();
    /// s.push_str("error: ");
    /// assert!(!s.matched());
    /// s.push_str("42");
    /// assert!(s.matched());
    /// s.push_str("x");
    /// assert!(!s.matched());
    /// # Ok::<(), regex::ParseError>(())
    /// ```
    pub fn stream(&self) -> Option<RegexStream> {
        self.engine.stream(false)
    }

    /// Returns `true` if there is a match anywhere in `text`.
    #[inline]
    pub fn is_match(&self, text: &str) -> bool {
        self.engine
            .is_match_in(Input::Utf8(text), 0, text.len(), MatchOptions::default())
    }

    /// Returns the start and end byte range of the leftmost-first match in `text`.
    #[inline]
    pub fn find<'t>(&self, text: &'t str) -> Option<Match<'t>> {
        self.find_at(text, 0)
    }

    /// Searches for the first match in `text` starting at byte offset `start`.
    #[inline]
    pub fn find_at<'t>(&self, text: &'t str, start: usize) -> Option<Match<'t>> {
        let m = self.engine.exec(
            Input::Utf8(text),
            start,
            text.len(),
            MatchOptions::default(),
        )?;
        Some(Match {
            text,
            start: m.start,
            end: m.end,
        })
    }

    /// Returns an iterator over all non-overlapping matches in `text`.
    #[inline]
    pub fn find_iter<'r, 't>(&'r self, text: &'t str) -> Matches<'r, 't> {
        Matches {
            re: self,
            text,
            cursor: Scan::new(classify(Input::Utf8(text), text.len())),
        }
    }

    /// Returns the capture groups for the leftmost-first match in `text`.
    #[inline]
    pub fn captures<'t>(&self, text: &'t str) -> Option<Captures<'t>> {
        self.captures_at(text, 0)
    }

    /// Returns the capture groups for the first match in `text` starting at byte offset `start`.
    #[inline]
    pub fn captures_at<'t>(&self, text: &'t str, start: usize) -> Option<Captures<'t>> {
        let m = self.engine.exec(
            Input::Utf8(text),
            start,
            text.len(),
            MatchOptions::default(),
        )?;
        Some(Captures {
            text,
            slots: m.captures,
            name_map: Arc::clone(&self.engine.name_map),
        })
    }

    /// Returns an iterator over all non-overlapping capture matches in `text`.
    #[inline]
    pub fn captures_iter<'r, 't>(&'r self, text: &'t str) -> CaptureMatches<'r, 't> {
        CaptureMatches {
            re: self,
            text,
            cursor: Scan::new(classify(Input::Utf8(text), text.len())),
        }
    }

    /// Splits `text` by all non-overlapping matches of this regex.
    #[inline]
    pub fn split<'r, 't>(&'r self, text: &'t str) -> Split<'r, 't> {
        Split {
            matches: self.find_iter(text),
            text,
            last: 0,
            done: false,
        }
    }

    /// Replaces the first match in `text` with `replacement` (supporting `$0`, `$1`, `${name}`, `$$`).
    pub fn replace<'t>(&self, text: &'t str, replacement: &str) -> Cow<'t, str> {
        let Some(caps) = self.captures(text) else {
            return Cow::Borrowed(text);
        };
        let m = caps.get(0).expect("group 0 present");
        let mut out = String::with_capacity(text.len() + replacement.len());
        out.push_str(&text[..m.start()]);
        expand_replacement(&caps, replacement, &mut out);
        out.push_str(&text[m.end()..]);
        Cow::Owned(out)
    }

    /// Replaces every non-overlapping match in `text` with `replacement`.
    pub fn replace_all<'t>(&self, text: &'t str, replacement: &str) -> Cow<'t, str> {
        let mut it = self.captures_iter(text).peekable();
        if it.peek().is_none() {
            return Cow::Borrowed(text);
        }
        let mut out = String::with_capacity(text.len());
        let mut last = 0usize;
        for caps in it {
            let m = caps.get(0).expect("group 0 present");
            out.push_str(&text[last..m.start()]);
            expand_replacement(&caps, replacement, &mut out);
            last = m.end();
        }
        out.push_str(&text[last..]);
        Cow::Owned(out)
    }

    /// Disassembles the native backtracking JIT code for `width` and `arch`.
    #[cfg(not(target_family = "wasm"))]
    pub fn disassemble_jit(
        &self,
        width: CharWidth,
        arch: TargetArch,
    ) -> Result<String, JitCompileError> {
        self.engine.disassemble_jit(width, arch)
    }

    /// Disassembles the native Lazy-DFA scan kernel for `arch`, if DFA-eligible.
    #[cfg(not(target_family = "wasm"))]
    pub fn disassemble_dfa(&self, arch: TargetArch) -> Option<Result<String, JitCompileError>> {
        self.engine.disassemble_dfa(arch)
    }
}

/// Configurable builder for [`Regex`] and [`BytesRegex`].
#[derive(Clone, Debug)]
pub struct RegexBuilder {
    pattern: String,
    flags: ParseFlags,
    #[cfg(not(target_family = "wasm"))]
    eager_jit: bool,
}

impl RegexBuilder {
    /// Creates a new builder for `pattern` with default flags.
    pub fn new(pattern: &str) -> Self {
        Self {
            pattern: pattern.to_owned(),
            flags: ParseFlags::new(),
            #[cfg(not(target_family = "wasm"))]
            eager_jit: false,
        }
    }

    /// Enables or disables case-insensitive matching (`(?i)`).
    pub const fn case_insensitive(&mut self, yes: bool) -> &mut Self {
        self.flags.case_insensitive = yes;
        self
    }

    /// Enables or disables multi-line mode (`(?m)`).
    pub const fn multi_line(&mut self, yes: bool) -> &mut Self {
        self.flags.multi_line = yes;
        self
    }

    /// Enables or disables dot-matches-newline mode (`(?s)`).
    pub const fn dot_matches_new_line(&mut self, yes: bool) -> &mut Self {
        self.flags.dot_matches_new_line = yes;
        self
    }

    /// Enables or disables extended whitespace / `#` comments (`(?x)`).
    pub const fn ignore_whitespace(&mut self, yes: bool) -> &mut Self {
        self.flags.ignore_whitespace = yes;
        self
    }

    /// Enables or disables greediness swapping (`(?U)`).
    pub const fn swap_greed(&mut self, yes: bool) -> &mut Self {
        self.flags.swap_greed = yes;
        self
    }

    /// Enables or disables Unicode mode (`true` by default).
    pub const fn unicode(&mut self, yes: bool) -> &mut Self {
        self.flags.unicode = yes;
        self
    }

    /// If `true`, compiles the host 1-byte JIT (and DFA JIT if eligible) eagerly during [`build`](Self::build).
    #[cfg(not(target_family = "wasm"))]
    pub const fn eager_jit(&mut self, yes: bool) -> &mut Self {
        self.eager_jit = yes;
        self
    }

    /// Parses and compiles the configured [`Regex`].
    pub fn build(&self) -> Result<Regex, ParseError> {
        let hir = parse(&self.pattern, self.flags)?;
        let engine = CompiledRegex::from_hir(hir);
        #[cfg(not(target_family = "wasm"))]
        if self.eager_jit {
            let _ = engine.compile_jit(CharWidth::One);
            let _ = engine.compile_dfa_jit(engine.analysis.anchored_start);
        }
        Ok(Regex {
            pattern: self.pattern.clone(),
            engine,
        })
    }

    /// Parses and compiles a byte-oriented [`BytesRegex`].
    pub fn build_bytes(&self) -> Result<BytesRegex, ParseError> {
        let mut flags = self.flags;
        flags.unicode = false;
        let hir = parse(&self.pattern, flags)?;
        let engine = CompiledRegex::from_hir(hir);
        #[cfg(not(target_family = "wasm"))]
        if self.eager_jit {
            let _ = engine.compile_jit(CharWidth::One);
            let _ = engine.compile_dfa_jit(engine.analysis.anchored_start);
        }
        Ok(BytesRegex {
            pattern: self.pattern.clone(),
            engine,
        })
    }
}

/// A compiled byte-slice (`&[u8]`) regular expression matching directly via [`Input::Latin1`].
#[derive(Debug)]
pub struct BytesRegex {
    pattern: String,
    engine: CompiledRegex,
}

impl BytesRegex {
    /// Compiles `pattern` for byte-oriented matching (ASCII character classes/folding).
    pub fn new(pattern: &str) -> Result<Self, ParseError> {
        RegexBuilder::new(pattern).unicode(false).build_bytes()
    }

    /// Returns the original pattern string.
    #[inline]
    pub fn as_str(&self) -> &str {
        &self.pattern
    }

    /// Underlying shared [`CompiledRegex`] engine.
    #[inline]
    pub const fn engine(&self) -> &CompiledRegex {
        &self.engine
    }

    /// Starts an exact incremental search over byte chunks; see [`Regex::stream`].
    pub fn stream(&self) -> Option<RegexStream> {
        self.engine.stream(false)
    }

    /// Returns `true` if there is a match anywhere in `haystack`.
    #[inline]
    pub fn is_match(&self, haystack: &[u8]) -> bool {
        self.engine.is_match_in(
            Input::Latin1(haystack),
            0,
            haystack.len(),
            MatchOptions::default(),
        )
    }

    /// Returns the leftmost-first match in `haystack`.
    #[inline]
    pub fn find<'t>(&self, haystack: &'t [u8]) -> Option<BytesMatch<'t>> {
        let m = self.engine.exec(
            Input::Latin1(haystack),
            0,
            haystack.len(),
            MatchOptions::default(),
        )?;
        Some(BytesMatch {
            haystack,
            start: m.start,
            end: m.end,
        })
    }

    /// Returns an iterator over all non-overlapping matches in `haystack`.
    #[inline]
    pub const fn find_iter<'r, 't>(&'r self, haystack: &'t [u8]) -> BytesMatches<'r, 't> {
        BytesMatches {
            re: self,
            haystack,
            cursor: Scan::new(Input::Latin1(haystack)),
        }
    }

    /// Returns the capture groups for the leftmost-first match in `haystack`.
    #[inline]
    pub fn captures<'t>(&self, haystack: &'t [u8]) -> Option<BytesCaptures<'t>> {
        let m = self.engine.exec(
            Input::Latin1(haystack),
            0,
            haystack.len(),
            MatchOptions::default(),
        )?;
        Some(BytesCaptures {
            haystack,
            slots: m.captures,
            name_map: Arc::clone(&self.engine.name_map),
        })
    }
}

/// A single match span inside a UTF-8 `&str`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Match<'t> {
    text: &'t str,
    start: usize,
    end: usize,
}

impl<'t> Match<'t> {
    /// Inclusive start byte offset in the haystack.
    #[inline]
    pub const fn start(&self) -> usize {
        self.start
    }

    /// Exclusive end byte offset in the haystack.
    #[inline]
    pub const fn end(&self) -> usize {
        self.end
    }

    /// Byte range `self.start()..self.end()`.
    #[inline]
    pub const fn range(&self) -> Range<usize> {
        self.start..self.end
    }

    /// The matched substring.
    #[inline]
    pub fn as_str(&self) -> &'t str {
        &self.text[self.start..self.end]
    }

    /// Byte length of the matched substring.
    #[inline]
    pub const fn len(&self) -> usize {
        self.end - self.start
    }

    /// Whether the matched substring has length zero.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.start == self.end
    }
}

/// A single match span inside a `&[u8]` haystack.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BytesMatch<'t> {
    haystack: &'t [u8],
    start: usize,
    end: usize,
}

impl<'t> BytesMatch<'t> {
    /// Inclusive start byte offset in the haystack.
    #[inline]
    pub const fn start(&self) -> usize {
        self.start
    }

    /// Exclusive end byte offset in the haystack.
    #[inline]
    pub const fn end(&self) -> usize {
        self.end
    }

    /// Byte range `self.start()..self.end()`.
    #[inline]
    pub const fn range(&self) -> Range<usize> {
        self.start..self.end
    }

    /// The matched byte slice.
    #[inline]
    pub fn as_bytes(&self) -> &'t [u8] {
        &self.haystack[self.start..self.end]
    }

    /// Byte length of the match.
    #[inline]
    pub const fn len(&self) -> usize {
        self.end - self.start
    }

    /// Whether the match is empty.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.start == self.end
    }
}

/// Capture groups from a single [`Regex`] match on a `&str`.
#[derive(Clone, Debug)]
pub struct Captures<'t> {
    text: &'t str,
    slots: Vec<usize>,
    name_map: Arc<HashMap<String, Vec<usize>>>,
}

impl<'t> Captures<'t> {
    /// Returns the match for capture group `i` (`0` = full match), or `None` if it did not participate.
    #[inline]
    pub fn get(&self, i: usize) -> Option<Match<'t>> {
        let slot = i.checked_mul(2)?;
        let s = *self.slots.get(slot)?;
        let e = *self.slots.get(slot + 1)?;
        if s == UNSET || e == UNSET || s > e {
            return None;
        }
        Some(Match {
            text: self.text,
            start: s,
            end: e,
        })
    }

    /// Returns the match for the named capture group `name`, or `None` if absent/unmatched.
    #[inline]
    pub fn name(&self, name: &str) -> Option<Match<'t>> {
        let indices = self.name_map.get(name)?;
        for &idx in indices {
            if let Some(m) = self.get(idx) {
                return Some(m);
            }
        }
        None
    }

    /// Total number of capture slots (including group 0).
    #[inline]
    pub const fn len(&self) -> usize {
        self.slots.len() / 2
    }

    /// Whether there are zero capture slots (always `false` for a valid match).
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// Iterates over all capture groups `0..self.len()`.
    #[inline]
    pub const fn iter(&self) -> SubCaptureMatches<'_, 't> {
        SubCaptureMatches { caps: self, idx: 0 }
    }

    /// Returns the full match and all participating groups in capture-number order.
    ///
    /// # Panics
    /// Panics when the number of participating groups, excluding group zero, is not `N`.
    pub fn extract<const N: usize>(&self) -> (&'t str, [&'t str; N]) {
        let full = self.get(0).expect("a match includes group zero").as_str();
        let mut participating = self.iter().skip(1).flatten();
        let groups = core::array::from_fn(|_| {
            participating
                .next()
                .expect("too few participating groups")
                .as_str()
        });
        assert!(
            participating.next().is_none(),
            "too many participating groups"
        );
        (full, groups)
    }
}

impl<'a, 't> IntoIterator for &'a Captures<'t> {
    type Item = Option<Match<'t>>;
    type IntoIter = SubCaptureMatches<'a, 't>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

/// Capture groups from a single [`BytesRegex`] match on a `&[u8]`.
#[derive(Clone, Debug)]
pub struct BytesCaptures<'t> {
    haystack: &'t [u8],
    slots: Vec<usize>,
    name_map: Arc<HashMap<String, Vec<usize>>>,
}

impl<'t> BytesCaptures<'t> {
    /// Returns the match for capture group `i` (`0` = full match), or `None` if it did not participate.
    #[inline]
    pub fn get(&self, i: usize) -> Option<BytesMatch<'t>> {
        let slot = i.checked_mul(2)?;
        let s = *self.slots.get(slot)?;
        let e = *self.slots.get(slot + 1)?;
        if s == UNSET || e == UNSET || s > e {
            return None;
        }
        Some(BytesMatch {
            haystack: self.haystack,
            start: s,
            end: e,
        })
    }

    /// Returns the match for the named capture group `name`, or `None` if absent/unmatched.
    #[inline]
    pub fn name(&self, name: &str) -> Option<BytesMatch<'t>> {
        let indices = self.name_map.get(name)?;
        for &idx in indices {
            if let Some(m) = self.get(idx) {
                return Some(m);
            }
        }
        None
    }

    /// Total number of capture slots (including group 0).
    #[inline]
    pub const fn len(&self) -> usize {
        self.slots.len() / 2
    }

    /// Whether there are zero capture slots.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }
}

/// Iterator over capture group names returned by [`Regex::capture_names`].
#[derive(Debug)]
pub struct CaptureNames<'r> {
    inner: std::vec::IntoIter<Option<&'r str>>,
}

impl<'r> Iterator for CaptureNames<'r> {
    type Item = Option<&'r str>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        self.inner.next()
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        self.inner.size_hint()
    }
}

impl ExactSizeIterator for CaptureNames<'_> {}

/// Iterator over individual capture groups returned by [`Captures::iter`].
#[derive(Debug)]
pub struct SubCaptureMatches<'c, 't> {
    caps: &'c Captures<'t>,
    idx: usize,
}

impl<'t> Iterator for SubCaptureMatches<'_, 't> {
    type Item = Option<Match<'t>>;

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.idx >= self.caps.len() {
            return None;
        }
        let item = self.caps.get(self.idx);
        self.idx += 1;
        Some(item)
    }

    #[inline]
    fn size_hint(&self) -> (usize, Option<usize>) {
        let rem = self.caps.len().saturating_sub(self.idx);
        (rem, Some(rem))
    }
}

impl ExactSizeIterator for SubCaptureMatches<'_, '_> {}

// The Rust iterators skip empty matches adjacent to the previous match's end. Unlike
// Python must_advance, this never retries a lower-priority arm at the same empty start.
#[derive(Debug)]
struct Scan<'t> {
    input: Input<'t>,
    at: Option<usize>,
    last_end: Option<usize>,
}

impl<'t> Scan<'t> {
    const fn new(input: Input<'t>) -> Self {
        Self {
            input,
            at: Some(0),
            last_end: None,
        }
    }

    fn next(&mut self, engine: &CompiledRegex) -> Option<MatchResult> {
        let end = self.input.len();
        loop {
            let from = self.at.take()?;
            let m = engine.exec_classified(self.input, from, end, MatchOptions::default(), true, Vec::new())?;
            if m.start == m.end {
                self.at = (m.end != end).then(|| self.input.advance_one(m.end, end));
                if self.last_end == Some(m.end) {
                    continue;
                }
            } else {
                self.at = Some(m.end);
            }
            self.last_end = Some(m.end);
            return Some(m);
        }
    }
}

/// Iterator over all non-overlapping matches of a [`Regex`] in a `&str`.
#[derive(Debug)]
pub struct Matches<'r, 't> {
    re: &'r Regex,
    text: &'t str,
    cursor: Scan<'t>,
}

impl<'t> Iterator for Matches<'_, 't> {
    type Item = Match<'t>;

    fn next(&mut self) -> Option<Self::Item> {
        let m = self.cursor.next(&self.re.engine)?;
        Some(Match {
            text: self.text,
            start: m.start,
            end: m.end,
        })
    }
}

/// Iterator over all non-overlapping capture matches of a [`Regex`] in a `&str`.
#[derive(Debug)]
pub struct CaptureMatches<'r, 't> {
    re: &'r Regex,
    text: &'t str,
    cursor: Scan<'t>,
}

impl<'t> Iterator for CaptureMatches<'_, 't> {
    type Item = Captures<'t>;

    fn next(&mut self) -> Option<Self::Item> {
        let m = self.cursor.next(&self.re.engine)?;
        Some(Captures {
            text: self.text,
            slots: m.captures,
            name_map: Arc::clone(&self.re.engine.name_map),
        })
    }
}

/// Iterator over substrings split by matches of a [`Regex`].
#[derive(Debug)]
pub struct Split<'r, 't> {
    matches: Matches<'r, 't>,
    text: &'t str,
    last: usize,
    done: bool,
}

impl<'t> Iterator for Split<'_, 't> {
    type Item = &'t str;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        if let Some(m) = self.matches.next() {
            let piece = &self.text[self.last..m.start()];
            self.last = m.end();
            Some(piece)
        } else {
            self.done = true;
            Some(&self.text[self.last..])
        }
    }
}

/// Iterator over all non-overlapping matches of a [`BytesRegex`] in a `&[u8]`.
#[derive(Debug)]
pub struct BytesMatches<'r, 't> {
    re: &'r BytesRegex,
    haystack: &'t [u8],
    cursor: Scan<'t>,
}

impl<'t> Iterator for BytesMatches<'_, 't> {
    type Item = BytesMatch<'t>;

    fn next(&mut self) -> Option<Self::Item> {
        let m = self.cursor.next(&self.re.engine)?;
        Some(BytesMatch {
            haystack: self.haystack,
            start: m.start,
            end: m.end,
        })
    }
}

/// Expands a replacement template (`$$`, `$0`, `$1`, `$name`, `${name}`, `${1}`) into `out`.
fn expand_replacement(caps: &Captures<'_>, replacement: &str, out: &mut String) {
    let bytes = replacement.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'$' {
            let next_dollar = memchr::memchr(b'$', &bytes[i..]).map_or(bytes.len(), |off| i + off);
            out.push_str(&replacement[i..next_dollar]);
            i = next_dollar;
            continue;
        }
        if i + 1 >= bytes.len() {
            out.push('$');
            break;
        }
        match bytes[i + 1] {
            b'$' => {
                out.push('$');
                i += 2;
            }
            b'{' => {
                if let Some(close_rel) = memchr::memchr(b'}', &bytes[i + 2..]) {
                    let name = &replacement[i + 2..i + 2 + close_rel];
                    if let Ok(idx) = name.parse::<usize>() {
                        if let Some(m) = caps.get(idx) {
                            out.push_str(m.as_str());
                        }
                    } else if let Some(m) = caps.name(name) {
                        out.push_str(m.as_str());
                    }
                    i = i + 2 + close_rel + 1;
                } else {
                    out.push('$');
                    i += 1;
                }
            }
            c if c.is_ascii_alphanumeric() || c == b'_' => {
                let start = i + 1;
                let mut end = start;
                while end < bytes.len()
                    && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_')
                {
                    end += 1;
                }
                let token = &replacement[start..end];
                if let Ok(idx) = token.parse::<usize>() {
                    if let Some(m) = caps.get(idx) {
                        out.push_str(m.as_str());
                    }
                } else if let Some(m) = caps.name(token) {
                    out.push_str(m.as_str());
                }
                i = end;
            }
            _ => {
                out.push('$');
                i += 1;
            }
        }
    }
}
