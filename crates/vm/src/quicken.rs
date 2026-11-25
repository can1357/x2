//! Quickening: the specialise / miss / despecialise protocol of the inline caches
//! (docs/contracts/caches.md §4–§5).
//!
//! A site's [`SiteState`] lives in its record. The canonical form calls [`due`] on every
//! execution (one compare, and a decrement while counting down); when it answers true the
//! canonical slow path inspects the operands and either writes the guard data and calls
//! [`install`], or calls [`failed`]. A quickened form checks its guards first; on a miss it
//! calls [`miss`] and then runs the canonical body once. Only the opcode byte of the core word
//! changes, and only within the family the abi opcode table declares (`Op::canonical`).
//!
//! None of these functions allocates, raises or runs Python, so handlers call them directly
//! (not through `slow!`). They take the running thread and raw record pointers: records live
//! in their code's site arrays and are reached through `KBASE` (`code::*_site`).

pub mod plans;

use core::fmt::{NumBuffer, Write};

use abi::{Ins, JIT_OPCODES, Op, Thread};

use crate::code::SiteState;
use crate::state::{Quicken, VmThread};

/// `SiteState::counter` of a cold site: the canonical executions before its first
/// specialisation attempt, so that one-shot code never specialises.
pub const COLD: u16 = 2;
/// `SiteState::counter` while the site's byte is a quickened form.
pub const SPECIALISED: u16 = 0xFFFE;
/// `SiteState::counter` of a site that stays generic forever.
pub const DISABLED: u16 = 0xFFFF;
/// Misses after which a quickened site reverts to its canonical form (1 under
/// `--deopt-stress`).
pub const MISS_LIMIT: u8 = 8;
/// Specialisations after which a site that misses out stays generic.
pub const MAX_RESPECS: u8 = 4;
/// Failed attempts after which a site stays generic.
pub const MAX_ATTEMPTS: u8 = 6;
/// The guard value of a poisoned record (`--deopt-stress`).
///
/// No version generator (types, dicts, functions) ever issues it, and a specialised record
/// never holds 0, so a poisoned guard never matches and the hit path needs one compare.
pub const POISON: u32 = u32::MAX;

/// Executions before the first retry after a failed attempt; doubled per failure.
const BACKOFF_BASE: u16 = 16;

/// The cache site kinds, for statistics.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SiteKind {
    /// Attribute sites.
    Attr,
    /// Global sites.
    Global,
    /// Call sites.
    Call,
    /// Subscript sites.
    Item,
    /// Iterator sites.
    Iter,
    /// JavaScript binary operator sites.
    JsBinop,
}

impl SiteKind {
    /// Every kind, in report order.
    pub const ALL: [Self; 6] = [
        Self::Attr, Self::Global, Self::Call, Self::Item, Self::Iter, Self::JsBinop,
    ];

    /// The report label.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Attr => "attr",
            Self::Global => "global",
            Self::Call => "call",
            Self::Item => "item",
            Self::Iter => "iter",
            Self::JsBinop => "js-binop",
        }
    }

    /// The kind of a quickened opcode's site.
    pub const fn of(op: Op) -> Option<Self> {
        match op.canonical() {
            Op::LOAD_ATTR | Op::STORE_ATTR | Op::LOAD_METHOD
            | Op::JS_GET_PROP | Op::JS_SET_PROP | Op::JS_LOAD_METHOD => Some(Self::Attr),
            Op::LOAD_GLOBAL => Some(Self::Global),
            Op::CALL | Op::CALL_KW | Op::CALL_METHOD => Some(Self::Call),
            Op::GET_ITEM | Op::SET_ITEM | Op::JS_GET_ELEM | Op::JS_SET_ELEM => Some(Self::Item),
            Op::JS_BINOP => Some(Self::JsBinop),
            Op::ITER_NEXT => Some(Self::Iter),
            _ => None,
        }
    }
}

/// Counters of one site kind (`--cache-stats`).
#[derive(Clone, Copy, Default, Debug)]
pub struct KindStats {
    /// Successful specialisations.
    pub specialised: u64,
    /// Failed specialisation attempts.
    pub failed: u64,
    /// Guard misses in quickened forms.
    pub misses: u64,
    /// Reversions to the canonical form.
    pub despecialised: u64,
    /// Sites that became generic forever.
    pub disabled: u64,
}

/// `--cache-stats` counters: per kind, plus executions per opcode byte (counted by the
/// counting drivers only).
#[derive(Clone, Debug)]
pub struct CacheStats {
    /// By [`SiteKind`] index.
    pub kinds: [KindStats; SiteKind::ALL.len()],
    /// Executions per opcode byte.
    pub executions: [u64; 256],
}

impl Default for CacheStats {
    fn default() -> Self {
        Self {
            kinds: [KindStats::default(); SiteKind::ALL.len()],
            executions: [0; 256],
        }
    }
}

impl CacheStats {
    /// The counters of `kind`.
    pub const fn kind_mut(&mut self, kind: SiteKind) -> &mut KindStats {
        &mut self.kinds[kind as usize]
    }

    /// Executions of the quickened forms of `kind`.
    pub fn quickened_executions(&self, kind: SiteKind) -> u64 {
        (0..=u8::MAX)
            .filter_map(|byte| Op::from_u8(byte).map(|op| (byte, op)))
            .filter(|&(_, op)| op != op.canonical() && SiteKind::of(op) == Some(kind))
            .map(|(byte, _)| self.executions[usize::from(byte)])
            .sum()
    }

    /// The report printed at exit (the harness parses it): one line per kind,
    /// `cache-stats kind=K specialised=N failed=N hits=N misses=N despecialised=N disabled=N
    /// hit_rate=R` (`R` a percentage with one decimal, or `-` without quickened executions),
    /// then one line per executed opcode in byte order, `cache-stats op=NAME executions=N`;
    /// a debug build appends the [`plans::report`] lines.
    pub fn report(&self) -> String {
        let mut text = String::new();
        for kind in SiteKind::ALL {
            let stats = self.kinds[kind as usize];
            let hits = self.quickened_executions(kind).saturating_sub(stats.misses);
            let total = hits + stats.misses;
            let _ = write!(
                text,
                "cache-stats kind={} specialised={} failed={} hits={} misses={} despecialised={} disabled={} hit_rate=",
                kind.label(),
                stats.specialised,
                stats.failed,
                hits,
                stats.misses,
                stats.despecialised,
                stats.disabled,
            );
            let _ = if let Some(permille) = (hits * 1000).checked_div(total) {
                writeln!(text, "{}.{}", permille / 10, permille % 10)
            } else {
                writeln!(text, "-")
            };
        }
        let mut digits = NumBuffer::new();
        for (byte, &count) in (0..=u8::MAX).zip(&self.executions) {
            if let Some(op) = Op::from_u8(byte)
                && count != 0
            {
                text.push_str("cache-stats op=");
                text.push_str(op.name());
                text.push_str(" executions=");
                text.push_str(count.format_into(&mut digits));
                text.push('\n');
            }
        }
        text.push_str(&plans::report(&self.executions));
        text
    }
}

/// Whether the canonical form at this site should try to specialise now; counts down
/// otherwise. The only per-execution cost quickening adds to canonical forms.
///
/// # Safety
/// `state` points at a live site record's state.
#[inline(always)]
pub unsafe fn due(state: *mut SiteState) -> bool {
    // SAFETY: caller contract.
    let counter = unsafe { (*state).counter };
    if counter == 0 {
        return true;
    }
    if counter < SPECIALISED {
        // SAFETY: caller contract.
        unsafe { (*state).counter = counter - 1 };
    }
    false
}

/// Whether the guard data being written should be poisoned.
///
/// Under `--deopt-stress` this holds with probability ½, from the seeded generator: then the
/// slice writes [`POISON`] as its version guard (or, for type-check-only forms, installs a
/// sibling form that cannot match). Always false in the other modes.
///
/// # Safety
/// `th` is a live `VmThread`'s thread.
pub unsafe fn poisoned(th: *mut Thread) -> bool {
    // SAFETY: caller contract; only quickening fields are touched.
    let vm = unsafe { VmThread::from_thread(th) };
    vm.config().quicken == Quicken::DeoptStress && vm.deopt_coin()
}

/// The core word of the instruction starting at `at` (the word after a `WIDE` prefix).
///
/// # Safety
/// `at` is an instruction start in a code object's execution copy.
#[inline]
pub unsafe fn core_word(at: *const Ins) -> *mut Ins {
    // SAFETY: caller contract; a prefix is always followed by its core word.
    unsafe {
        if (*at).op() == Some(Op::WIDE) {
            at.add(1).cast_mut()
        } else {
            at.cast_mut()
        }
    }
}

/// The opcode the instruction at `at` runs as: its byte, or for an instruction a JIT trace
/// anchors ([`crate::jit_api`]) the saved byte the engine keeps.
///
/// # Safety
/// `th` is a live `VmThread`'s thread; `at` as for [`core_word`].
pub unsafe fn current_op(th: *mut Thread, at: *const Ins) -> Option<Op> {
    // SAFETY: caller contract.
    let byte = unsafe { (*core_word(at)).op_byte() };
    if JIT_OPCODES.contains(&byte) {
        // SAFETY: caller contract.
        let engine = unsafe { crate::jit_api::engine(th) }?;
        return engine.saved_byte(at).and_then(Op::from_u8);
    }
    Op::from_u8(byte)
}

/// Rewrites the opcode byte of the instruction at `at` to `op` (same family). An instruction
/// a JIT trace anchors keeps its anchor byte: the engine's saved byte becomes `op` instead.
///
/// # Safety
/// `th` is a live `VmThread`'s thread; `at` as for [`core_word`].
unsafe fn rewrite(th: *mut Thread, at: *const Ins, op: Op) {
    // SAFETY: caller contract.
    unsafe {
        let word = core_word(at);
        if JIT_OPCODES.contains(&(*word).op_byte()) {
            if let Some(engine) = crate::jit_api::engine(th) {
                engine.set_saved_byte(at, op as u8);
            }
            return;
        }
        debug_assert_eq!(
            (*word).op().map(Op::canonical),
            Some(op.canonical()),
            "quickening stays within one family"
        );
        word.write(Ins::from_bits(
            ((*word).bits() & !0xff) | u32::from(op as u8),
        ));
    }
}

/// Switches the instruction at `at` to the quickened `form`, after the caller wrote the
/// site's guard data.
///
/// # Safety
/// `th` is a live `VmThread`'s thread; `at` is the start of the instruction whose site
/// `state` belongs to, in its code's execution copy; `form` belongs to its family.
#[cold]
#[inline(never)]
pub unsafe fn install(th: *mut Thread, at: *const Ins, form: Op, state: *mut SiteState) {
    // SAFETY: caller contract.
    unsafe {
        rewrite(th, at, form);
        (*state).counter = SPECIALISED;
        (*state).misses = 0;
        (*state).respecs = (*state).respecs.saturating_add(1);
    }
    plans::installed(form, "");
    // SAFETY: caller contract.
    unsafe { count(th, form, |stats| stats.specialised += 1) };
}

/// Records a failed specialisation attempt at a canonical site: backs off, and after
/// [`MAX_ATTEMPTS`] failures (never under `--deopt-stress`) leaves the site generic forever.
///
/// # Safety
/// `th` is a live `VmThread`'s thread; `state` is a live record's state; `canonical` is the
/// site's canonical opcode.
#[cold]
#[inline(never)]
pub unsafe fn failed(th: *mut Thread, state: *mut SiteState, canonical: Op) {
    // SAFETY: caller contract.
    let stress = unsafe { stress_mode(th) };
    // SAFETY: caller contract.
    let disabled = unsafe {
        let attempts = (*state).misses.saturating_add(1);
        (*state).misses = attempts;
        if attempts >= MAX_ATTEMPTS && !stress {
            (*state).counter = DISABLED;
            true
        } else {
            (*state).counter = BACKOFF_BASE << u32::from(attempts.min(10));
            false
        }
    };
    plans::failed(canonical, disabled);
    // SAFETY: caller contract.
    unsafe {
        count(th, canonical, |stats| {
            stats.failed += 1;
            if disabled {
                stats.disabled += 1;
            }
        });
    }
}

/// Records a guard miss in the quickened instruction at `at`.
///
/// The caller then runs the canonical body once. At the miss limit the instruction reverts to
/// its canonical form and the site re-specialises at that very execution (or stays generic
/// forever after [`MAX_RESPECS`] specialisations).
///
/// # Safety
/// As [`install`]; the instruction at `at` is currently quickened.
#[cold]
#[inline(never)]
pub unsafe fn miss(th: *mut Thread, at: *const Ins, state: *mut SiteState) {
    // SAFETY: caller contract.
    let (op, stress) = unsafe { (current_op(th, at), stress_mode(th)) };
    let Some(op) = op else {
        return;
    };
    plans::missed(op);
    let limit = if stress { 1 } else { MISS_LIMIT };
    // SAFETY: caller contract.
    let outcome = unsafe {
        let misses = (*state).misses.saturating_add(1);
        (*state).misses = misses;
        if misses < limit {
            None
        } else {
            rewrite(th, at, op.canonical());
            (*state).misses = 0;
            let disable = (*state).respecs >= MAX_RESPECS && !stress;
            (*state).counter = if disable { DISABLED } else { 0 };
            Some(disable)
        }
    };
    // SAFETY: caller contract.
    unsafe {
        count(th, op, |stats| {
            stats.misses += 1;
            if let Some(disable) = outcome {
                stats.despecialised += 1;
                if disable {
                    stats.disabled += 1;
                }
            }
        });
    }
}

/// Whether the thread runs `--deopt-stress`.
///
/// # Safety
/// `th` is a live `VmThread`'s thread.
unsafe fn stress_mode(th: *mut Thread) -> bool {
    // SAFETY: caller contract.
    unsafe { VmThread::from_thread(th) }.config().quicken == Quicken::DeoptStress
}

/// Applies `update` to the statistics of `op`'s site kind under `--cache-stats`.
///
/// # Safety
/// `th` is a live `VmThread`'s thread.
unsafe fn count(th: *mut Thread, op: Op, update: impl FnOnce(&mut KindStats)) {
    // SAFETY: caller contract.
    let vm = unsafe { VmThread::from_thread(th) };
    if let (Some(stats), Some(kind)) = (vm.cache_stats_mut(), SiteKind::of(op)) {
        update(stats.kind_mut(kind));
    }
}
