//! Byte-level Thompson NFA and Lazy DFA with JIT-compiled native scan kernels
//! (inspired by `/work/pi/packages/utils/src/regex/dfa.ts` + `jit.ts` and V8 Irregexp).
//!
//! For regular 1-byte patterns, the Lazy DFA guarantees $O(n)$ worst-case existence /
//! match-end detection regardless of catastrophic backtracking structure (e.g., `(a+)+b`).
//! On `AArch64` or x86-64, hot transition rows can be compiled into native machine code
//! with tight per-state dispatch loops and inline self-loop skipping. Uncached transitions
//! yield back to the table builder, and the kernel can be recompiled on demand.
//!
//! The DFA supports both:
//! - Forward `first_match_end(bytes, from, end)` — finds the earliest position where a match
//!   can end (for `is_match` and ReDoS-safe existence gating before capture extraction).
//! - Reverse `mark_starts` / `find_start` — for unanchored searches with captures, locates
//!   exact candidate start positions in linear time before running the capture engine.

use std::collections::HashMap;
use std::sync::Mutex;

use crate::hir::{Assertion, Atom, Expr, Hir};
#[cfg(not(target_family = "wasm"))]
use crate::jit::{TargetArch, compile_dfa_kernel};
#[cfg(not(target_family = "wasm"))]
use crate::mcode::CodeBlock;

/// Maximum NFA nodes allowed for DFA compilation.
const MAX_NFA_NODES: usize = 2048;
/// Maximum cached DFA states before cache reset.
const MAX_DFA_STATES: usize = 256;
/// Maximum states compiled into a native DFA scan kernel.
#[cfg(not(target_family = "wasm"))]
const MAX_JIT_STATES: usize = 128;

/// Position flags encoded into DFA state keys (preceding byte classification).
const POS_START: u8 = 1;
const POS_AFTER_LF: u8 = 2;
const POS_AFTER_WORD: u8 = 4;

/// Transition entry encoding:
/// - `UNCOMPUTED` (`-1`): transition not yet materialized.
/// - `DEAD` (`-2`): transition leads to empty state set (no match possible from here).
/// - Otherwise `(next_state << 1) | matched_bit`, where `matched_bit = 1` means a match
///   completes *before* consuming the current byte (i.e. at the current position).
pub const TRANS_UNCOMPUTED: i32 = -1;
/// Dead transition (empty NFA core, cannot reach MATCH).
pub const TRANS_DEAD: i32 = -2;

#[derive(Clone, Debug)]
pub(crate) enum NfaNode<P, A> {
    /// Consumes one input symbol satisfying `test`.
    Consume {
        test: P,
        out: u32,
    },
    Fail,
    /// Epsilon split to `out1` and `out2`.
    Split {
        out1: u32,
        out2: u32,
    },
    /// Epsilon zero-width assertion, then `out`.
    Assert {
        kind: A,
        out: u32,
    },
    /// Accepting state.
    Match,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DfaAssert {
    StartText,
    EndText,
    StartLineLf,
    EndLineLf,
    WordBoundaryAscii,
    NotWordBoundaryAscii,
}

/// Byte equivalence-class partition (`256 -> num_classes`).
#[derive(Clone, Debug)]
pub struct ByteAlphabet {
    /// Class id for each byte `0..256`.
    pub byte_to_class: [u8; 256],
    /// Representative byte for each class id.
    pub class_repr: Vec<u8>,
    /// Number of distinct classes (`<= 256`).
    pub num_classes: usize,
    /// Inclusive byte runs `[lo, hi]` per class id.
    #[cfg(not(target_family = "wasm"))]
    pub runs: Vec<Vec<(u8, u8)>>,
}

impl ByteAlphabet {
    fn from_masks(masks: &[[u64; 4]], uses_lf: bool, uses_word: bool) -> Self {
        // Assign each byte a signature across all masks plus special boundary classes.
        // We group bytes with identical membership across all masks.
        let mut sigs: Vec<(Vec<u64>, u8)> = Vec::with_capacity(256);
        let words = masks.len().div_ceil(64) + 1;
        for b in 0u8..=255 {
            let mut sig = vec![0u64; words];
            let mut flags = 0u64;
            if uses_lf && b == b'\n' {
                flags |= 1;
            }
            if uses_word && (b == b'_' || b.is_ascii_alphanumeric()) {
                flags |= 2;
            }
            sig[0] = flags;
            for (idx, mask) in masks.iter().enumerate() {
                if (mask[(b >> 6) as usize] >> (b & 63)) & 1 != 0 {
                    sig[1 + (idx >> 6)] |= 1u64 << (idx & 63);
                }
            }
            sigs.push((sig, b));
        }
        let mut class_map: HashMap<Vec<u64>, u8> = HashMap::new();
        let mut byte_to_class = [0u8; 256];
        let mut class_repr = Vec::new();
        #[cfg(not(target_family = "wasm"))]
        let mut runs: Vec<Vec<(u8, u8)>> = Vec::new();
        for (sig, b) in sigs {
            let id = if let Some(&existing) = class_map.get(&sig) {
                existing
            } else {
                let id = class_repr.len() as u8;
                class_map.insert(sig, id);
                class_repr.push(b);
                #[cfg(not(target_family = "wasm"))]
                {
                    runs.push(Vec::new());
                }
                id
            };
            byte_to_class[usize::from(b)] = id;
            #[cfg(not(target_family = "wasm"))]
            {
                let ranges = &mut runs[usize::from(id)];
                match ranges.last_mut() {
                    Some((_, hi)) if *hi + 1 == b => *hi = b,
                    _ => ranges.push((b, b)),
                }
            }
        }
        let num_classes = class_repr.len();
        Self {
            byte_to_class,
            class_repr,
            num_classes,
            #[cfg(not(target_family = "wasm"))]
            runs,
        }
    }
}

/// Compiled byte NFA suitable for lazy subset construction.
#[derive(Clone, Debug)]
struct ByteNfa {
    nodes: Vec<NfaNode<[u64; 4], DfaAssert>>,
    start: u32,
    alphabet: ByteAlphabet,
    uses_lf: bool,
    uses_word: bool,
    /// True if the pattern can match anywhere unanchored without re-seeding start states
    /// (we prepend a `.*?` self-loop in unanchored mode).
    unanchored_start: u32,
}

impl ByteNfa {
    fn compile(hir: &Hir) -> Option<Self> {
        let mut masks = ByteMasks::default();
        let (mut nodes, start) = lower(hir, &mut masks)?;
        if nodes.len() + 2 > MAX_NFA_NODES {
            return None;
        }
        let split = nodes.len() as u32;
        nodes.push(NfaNode::Split {
            out1: start,
            out2: split + 1,
        });
        nodes.push(NfaNode::Consume {
            test: [u64::MAX; 4],
            out: split,
        });
        Some(Self {
            nodes,
            start,
            alphabet: ByteAlphabet::from_masks(&masks.tests, masks.uses_lf, masks.uses_word),
            uses_lf: masks.uses_lf,
            uses_word: masks.uses_word,
            unanchored_start: split,
        })
    }
}

pub(crate) trait NfaAlphabet {
    type Test: Copy;
    type Guard: Copy;

    fn atom(&mut self, atom: &Atom) -> Self::Test;
    fn literal(&mut self, ch: u32) -> Self::Test;
    fn assertion(&mut self, assertion: Assertion) -> Option<Self::Guard>;
}

#[derive(Default)]
struct ByteMasks {
    tests: Vec<[u64; 4]>,
    uses_lf: bool,
    uses_word: bool,
}

impl NfaAlphabet for ByteMasks {
    type Test = [u64; 4];
    type Guard = DfaAssert;

    fn atom(&mut self, atom: &Atom) -> Self::Test {
        let mask = atom.byte_mask();
        self.tests.push(mask);
        mask
    }

    fn literal(&mut self, ch: u32) -> Self::Test {
        let mut mask = [0; 4];
        if let Ok(b) = u8::try_from(ch) {
            mask[(b >> 6) as usize] = 1u64 << (b & 63);
        }
        self.tests.push(mask);
        mask
    }

    fn assertion(&mut self, assertion: Assertion) -> Option<DfaAssert> {
        Some(match assertion {
            Assertion::StartText => DfaAssert::StartText,
            Assertion::EndText => DfaAssert::EndText,
            Assertion::StartLineLf => {
                self.uses_lf = true;
                DfaAssert::StartLineLf
            }
            Assertion::EndLineLf => {
                self.uses_lf = true;
                DfaAssert::EndLineLf
            }
            Assertion::WordBoundaryAscii => {
                self.uses_word = true;
                DfaAssert::WordBoundaryAscii
            }
            Assertion::NotWordBoundaryAscii => {
                self.uses_word = true;
                DfaAssert::NotWordBoundaryAscii
            }
            _ => return None,
        })
    }
}

type Nodes<B> = Vec<NfaNode<<B as NfaAlphabet>::Test, <B as NfaAlphabet>::Guard>>;

pub(crate) fn lower<B: NfaAlphabet>(hir: &Hir, alphabet: &mut B) -> Option<(Nodes<B>, u32)> {
    let mut builder = NfaBuilder {
        alphabet,
        nodes: Vec::new(),
        work: MAX_NFA_NODES * 4,
    };
    let accept = builder.push(NfaNode::Match)?;
    let start = builder.emit(&hir.root, accept, 0)?;
    Some((builder.nodes, start))
}

struct NfaBuilder<'a, B: NfaAlphabet> {
    alphabet: &'a mut B,
    nodes: Nodes<B>,
    // Nested exact repetitions of empty expressions can expand without emitting any nodes.
    work: usize,
}

impl<B: NfaAlphabet> NfaBuilder<'_, B> {
    fn push(&mut self, node: NfaNode<B::Test, B::Guard>) -> Option<u32> {
        if self.nodes.len() == MAX_NFA_NODES {
            return None;
        }
        let id = self.nodes.len() as u32;
        self.nodes.push(node);
        Some(id)
    }

    fn emit(&mut self, expr: &Expr, next: u32, depth: usize) -> Option<u32> {
        if depth >= 256 {
            return None;
        }
        self.work = self.work.checked_sub(1)?;
        match expr {
            Expr::Empty => Some(next),
            Expr::Fail => self.push(NfaNode::Fail),
            Expr::Atom(atom) => {
                let test = self.alphabet.atom(atom);
                self.push(NfaNode::Consume { test, out: next })
            }
            Expr::Literal(chars) => {
                let mut out = next;
                for &ch in chars.iter().rev() {
                    let test = self.alphabet.literal(ch);
                    out = self.push(NfaNode::Consume { test, out })?;
                }
                Some(out)
            }
            Expr::Concat(items) => items
                .iter()
                .rev()
                .try_fold(next, |tail, item| self.emit(item, tail, depth + 1)),
            Expr::Alt(branches) => {
                let Some((last, rest)) = branches.split_last() else {
                    return self.push(NfaNode::Fail);
                };
                let last = self.emit(last, next, depth + 1)?;
                rest.iter().rev().try_fold(last, |out2, branch| {
                    let out1 = self.emit(branch, next, depth + 1)?;
                    self.push(NfaNode::Split { out1, out2 })
                })
            }
            Expr::Capture { body, .. } => self.emit(body, next, depth + 1),
            Expr::Assert(a) => {
                let kind = self.alphabet.assertion(*a)?;
                self.push(NfaNode::Assert { kind, out: next })
            }
            Expr::RepeatAtom {
                atom,
                min,
                max,
                possessive: false,
                ..
            } => {
                let test = self.alphabet.atom(atom);
                self.repeat(*min, *max, next, |b, out| {
                    b.push(NfaNode::Consume { test, out })
                })
            }
            Expr::Repeat {
                body,
                min,
                max,
                possessive: false,
                ..
            } => self.repeat(*min, *max, next, |b, tail| b.emit(body, tail, depth + 1)),
            Expr::RepeatAtom { .. }
            | Expr::Repeat { .. }
            | Expr::Atomic(_)
            | Expr::Look { .. }
            | Expr::BackRef { .. }
            | Expr::GroupExists { .. } => None,
        }
    }

    fn repeat(
        &mut self,
        min: u32,
        max: u32,
        next: u32,
        mut body: impl FnMut(&mut Self, u32) -> Option<u32>,
    ) -> Option<u32> {
        if min > max || min > 128 || (max != u32::MAX && max > 128) {
            return None;
        }
        // Branch priority and capture order do not affect existence.
        let mut tail = next;
        if max == u32::MAX {
            tail = self.push(NfaNode::Split {
                out1: next,
                out2: next,
            })?;
            let loop_body = body(self, tail)?;
            self.nodes[tail as usize] = NfaNode::Split {
                out1: loop_body,
                out2: next,
            };
        } else {
            for _ in min..max {
                let take = body(self, tail)?;
                tail = self.push(NfaNode::Split {
                    out1: take,
                    out2: next,
                })?;
            }
        }
        for _ in 0..min {
            tail = body(self, tail)?;
        }
        Some(tail)
    }
}

/// Return status from a native JIT DFA scan kernel.
///
/// The kernel signature is:
/// `fn(ptr: *const u8, end: *const u8, state: i32, out_state: *mut i32) -> isize`, entered
/// with the System V ABI on x86-64 (including Windows hosts) and AAPCS64 on AArch64.
/// - Return value `>= 0`: matched at byte offset `ret` (measured from the `ptr` passed in).
/// - Return value `< 0`: did not match; `!(ret)` is the byte offset stopped at (`< len` if an
///   uncomputed transition was hit, `== len` if end-of-input was reached), and `*out_state`
///   holds the state ID at that offset (`TRANS_DEAD` if the DFA entered the dead state).
#[cfg(target_arch = "x86_64")]
pub type DfaKernelFn = unsafe extern "sysv64" fn(*const u8, *const u8, i32, *mut i32) -> isize;
/// Native DFA scan kernel entry point; see the x86-64 definition for the contract.
#[cfg(not(any(target_arch = "x86_64", target_family = "wasm")))]
pub type DfaKernelFn = unsafe extern "C" fn(*const u8, *const u8, i32, *mut i32) -> isize;

/// Compiled native DFA scan kernel for a snapshot of cached DFA states.
#[cfg(not(target_family = "wasm"))]
#[derive(Debug)]
pub struct DfaKernel {
    /// Executable machine-code block.
    pub code: CodeBlock,
    /// Number of states covered by this snapshot.
    pub num_states: usize,
}

/// One state's transition groups: `(action_code, sorted_inclusive_byte_runs)`.
#[cfg(not(target_family = "wasm"))]
pub type DfaRow = Vec<(i32, Vec<(u8, u8)>)>;

/// Snapshot of DFA transition rows exported to the native DFA JIT compiler.
#[cfg(not(target_family = "wasm"))]
#[derive(Clone, Debug)]
pub struct DfaSnapshot {
    /// Number of states in the snapshot (`0..num_states`).
    pub num_states: usize,
    /// For each state, map of `action -> sorted inclusive byte runs [(lo, hi)]`.
    /// Actions:
    /// - `TRANS_UNCOMPUTED` (-1): yield back to lazy DFA builder
    /// - `TRANS_DEAD` (-2): dead state, stop search immediately (no match possible)
    /// - `DFA_HIT` (-3): match detected at current byte (return offset)
    /// - `>= 0`: target state id `next_state`
    pub rows: Vec<DfaRow>,
}

/// Action code for an immediate match inside [`DfaSnapshot`].
#[cfg(not(target_family = "wasm"))]
pub const DFA_HIT: i32 = -3;

/// Thread-safe Lazy DFA with on-demand native JIT kernel compilation where supported.
#[derive(Debug)]
pub struct LazyDfa {
    nfa: ByteNfa,
    anchored: bool,
    inner: Mutex<DfaState>,
}

#[derive(Debug)]
struct DfaState {
    /// Bumped whenever the state table is cleared so callers detect stale state IDs.
    epoch: u64,
    /// `(sorted_core, pos_flags) -> state_id`.
    ids: HashMap<(Vec<u32>, u8), i32>,
    cores: Vec<Vec<u32>>,
    flags: Vec<u8>,
    /// Flattened `state * num_classes + class -> transition`.
    transitions: Vec<i32>,
    /// Whether `state` accepts at end-of-input (`-1` unknown, `0` no, `1` yes).
    at_end: Vec<i8>,
    /// Cached initial state ID per `pos_flags` (`0..8`), `-1` if not interned.
    initial: [i32; 8],
    /// Bytes interpreted since last JIT kernel compilation.
    #[cfg(not(target_family = "wasm"))]
    interpreted_bytes: usize,
    /// Threshold before next kernel compilation (doubles on recompilation).
    #[cfg(not(target_family = "wasm"))]
    jit_threshold: usize,
    /// Compiled native scan kernel, if any.
    #[cfg(not(target_family = "wasm"))]
    kernel: Option<DfaKernel>,
}

impl LazyDfa {
    /// Builds a lazy DFA for `hir`, or `None` if the pattern is not eligible for byte DFA.
    pub fn compile(hir: &Hir, anchored: bool) -> Option<Self> {
        let nfa = ByteNfa::compile(hir)?;
        Some(Self {
            nfa,
            anchored,
            inner: Mutex::new(DfaState {
                epoch: 0,
                ids: HashMap::new(),
                cores: Vec::new(),
                flags: Vec::new(),
                transitions: Vec::new(),
                at_end: Vec::new(),
                initial: [-1; 8],
                #[cfg(not(target_family = "wasm"))]
                interpreted_bytes: 0,
                #[cfg(not(target_family = "wasm"))]
                jit_threshold: 512,
                #[cfg(not(target_family = "wasm"))]
                kernel: None,
            }),
        })
    }

    /// Computes position flags immediately before `pos` inside `bytes`.
    #[inline]
    const fn pos_flags(&self, bytes: &[u8], pos: usize) -> u8 {
        if pos == 0 {
            return POS_START;
        }
        let prev = bytes[pos - 1];
        let mut flags = 0u8;
        if self.nfa.uses_lf && prev == b'\n' {
            flags |= POS_AFTER_LF;
        }
        if self.nfa.uses_word && (prev == b'_' || prev.is_ascii_alphanumeric()) {
            flags |= POS_AFTER_WORD;
        }
        flags
    }

    /// Returns the earliest match-end position `>= start` within `bytes[..end]`, or `None`
    /// if no match exists. Guaranteed linear in `end - start`.
    pub fn first_match_end(&self, bytes: &[u8], start: usize, end: usize) -> Option<usize> {
        if start > end || end > bytes.len() {
            return None;
        }
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let before = self.pos_flags(bytes, start);
        let mut state = self.initial_state(&mut st, before);
        let mut pos = start;

        while pos < end {
            // Try the native JIT DFA kernel when available and state is inside its snapshot.
            #[cfg(not(target_family = "wasm"))]
            if let Some(kernel) = st.kernel.as_ref()
                && state >= 0
                && (state as usize) < kernel.num_states
            {
                let mut next_state = state;
                // SAFETY: `kernel.code` holds valid machine code for `DfaKernelFn` on this host,
                // and `bytes[pos..end]` is a valid contiguous byte range.
                let ret = unsafe {
                    let f: DfaKernelFn = core::mem::transmute(kernel.code.as_ptr());
                    f(
                        bytes.as_ptr().add(pos),
                        bytes.as_ptr().add(end),
                        state,
                        &raw mut next_state,
                    )
                };
                if ret >= 0 {
                    return Some(pos + ret as usize);
                }
                let consumed = (!ret) as usize;
                pos += consumed;
                state = next_state;
                if state == TRANS_DEAD {
                    return None;
                }
                if pos >= end {
                    break;
                }
            }

            // Table interpreter step (computes missing transitions lazily).
            let width = self.nfa.alphabet.num_classes;
            let b = bytes[pos];
            let class = usize::from(self.nfa.alphabet.byte_to_class[usize::from(b)]);
            let mut trans = st.transitions[state as usize * width + class];
            if trans == TRANS_UNCOMPUTED {
                trans = self.compute_transition(&mut st, state, class);
            }
            #[cfg(not(target_family = "wasm"))]
            {
                st.interpreted_bytes += 1;
            }
            if trans == TRANS_DEAD {
                return None;
            }
            if trans & 1 != 0 {
                return Some(pos);
            }
            state = trans >> 1;
            pos += 1;

            // Trigger JIT kernel compilation once enough bytes have been interpreted.
            #[cfg(not(target_family = "wasm"))]
            if st.interpreted_bytes >= st.jit_threshold && st.cores.len() <= MAX_JIT_STATES {
                self.try_compile_kernel(&mut st);
            }
        }

        if state >= 0 && self.accepts_at_end(&mut st, state) {
            Some(end)
        } else {
            None
        }
    }

    /// Eagerly prefills small DFAs (up to 32 states) and compiles a native scan kernel,
    /// returning a snapshot suitable for cross-arch disassembly / testing.
    #[cfg(not(target_family = "wasm"))]
    pub fn build_snapshot(&self, max_states: usize) -> DfaSnapshot {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.initial_state(&mut st, POS_START);
        let max_states = max_states.min(MAX_DFA_STATES);
        // BFS prefill up to `max_states`.
        let width = self.nfa.alphabet.num_classes;
        let mut cursor = 0usize;
        while cursor < st.cores.len() && st.cores.len() < max_states {
            for class in 0..width {
                if st.transitions[cursor * width + class] == TRANS_UNCOMPUTED {
                    let _ = self.compute_transition(&mut st, cursor as i32, class);
                    if st.cores.len() >= max_states {
                        break;
                    }
                }
            }
            cursor += 1;
        }
        self.snapshot_from_state(&st)
    }

    /// Compiles and installs the native JIT DFA scan kernel for the current cached states.
    #[cfg(not(target_family = "wasm"))]
    pub fn compile_jit_now(&self) -> bool {
        let mut st = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let _ = self.initial_state(&mut st, POS_START);
        let width = self.nfa.alphabet.num_classes;
        let mut cursor = 0usize;
        while cursor < st.cores.len() && st.cores.len() < 32 {
            for class in 0..width {
                if st.transitions[cursor * width + class] == TRANS_UNCOMPUTED {
                    let _ = self.compute_transition(&mut st, cursor as i32, class);
                    if st.cores.len() >= 32 {
                        break;
                    }
                }
            }
            cursor += 1;
        }
        self.try_compile_kernel(&mut st);
        st.kernel.is_some()
    }

    #[cfg(not(target_family = "wasm"))]
    fn try_compile_kernel(&self, st: &mut DfaState) {
        st.interpreted_bytes = 0;
        st.jit_threshold = st.jit_threshold.saturating_mul(2).min(1 << 20);
        let Some(arch) = TargetArch::host() else {
            return;
        };
        if st.cores.is_empty() || st.cores.len() > MAX_JIT_STATES {
            return;
        }
        let snapshot = self.snapshot_from_state(st);
        if let Ok(bytes) = compile_dfa_kernel(&snapshot, arch)
            && let Ok(code) = CodeBlock::new(&bytes)
        {
            st.kernel = Some(DfaKernel {
                code,
                num_states: snapshot.num_states,
            });
        }
    }

    #[cfg(not(target_family = "wasm"))]
    fn snapshot_from_state(&self, st: &DfaState) -> DfaSnapshot {
        let num_states = st.cores.len().min(MAX_JIT_STATES);
        let width = self.nfa.alphabet.num_classes;
        let mut rows = Vec::with_capacity(num_states);
        for state in 0..num_states {
            let mut groups: HashMap<i32, Vec<(u8, u8)>> = HashMap::new();
            for class in 0..width {
                let raw = st.transitions[state * width + class];
                let action = if raw == TRANS_UNCOMPUTED {
                    TRANS_UNCOMPUTED
                } else if raw == TRANS_DEAD {
                    TRANS_DEAD
                } else if raw & 1 != 0 {
                    DFA_HIT
                } else {
                    let target = raw >> 1;
                    if (target as usize) < num_states {
                        target
                    } else {
                        TRANS_UNCOMPUTED
                    }
                };
                groups
                    .entry(action)
                    .or_default()
                    .extend_from_slice(&self.nfa.alphabet.runs[class]);
            }
            let mut merged: Vec<(i32, Vec<(u8, u8)>)> = Vec::with_capacity(groups.len());
            for (action, mut ranges) in groups {
                ranges.sort_unstable();
                let mut joined: Vec<(u8, u8)> = Vec::with_capacity(ranges.len());
                for (lo, hi) in ranges {
                    match joined.last_mut() {
                        Some((_, prev_hi)) if prev_hi.saturating_add(1) >= lo => {
                            *prev_hi = (*prev_hi).max(hi);
                        }
                        _ => joined.push((lo, hi)),
                    }
                }
                merged.push((action, joined));
            }
            // Sort deterministically: self-loop first, then hits, then dead, then targets.
            merged.sort_by_key(|(act, _)| {
                if *act == state as i32 {
                    (0, 0)
                } else if *act == DFA_HIT {
                    (1, 0)
                } else if *act == TRANS_DEAD {
                    (2, 0)
                } else if *act >= 0 {
                    (3, *act)
                } else {
                    (4, *act)
                }
            });
            rows.push(merged);
        }
        DfaSnapshot { num_states, rows }
    }

    fn initial_state(&self, st: &mut DfaState, before: u8) -> i32 {
        let idx = usize::from(before & 7);
        if st.initial[idx] >= 0 {
            return st.initial[idx];
        }
        let start_node = if self.anchored {
            self.nfa.start
        } else {
            self.nfa.unanchored_start
        };
        let id = self.intern_state(st, vec![start_node], before);
        st.initial[idx] = id;
        id
    }

    fn intern_state(&self, st: &mut DfaState, core: Vec<u32>, flags: u8) -> i32 {
        if let Some(&id) = st.ids.get(&(core.clone(), flags)) {
            return id;
        }
        if st.cores.len() >= MAX_DFA_STATES {
            st.epoch = st.epoch.wrapping_add(1);
            st.ids.clear();
            st.cores.clear();
            st.flags.clear();
            st.transitions.clear();
            st.at_end.clear();
            st.initial = [-1; 8];
            #[cfg(not(target_family = "wasm"))]
            {
                st.kernel = None;
            }
        }
        let id = st.cores.len() as i32;
        st.ids.insert((core.clone(), flags), id);
        st.cores.push(core);
        st.flags.push(flags);
        let width = self.nfa.alphabet.num_classes;
        st.transitions
            .resize(st.transitions.len() + width, TRANS_UNCOMPUTED);
        st.at_end.push(-1);
        id
    }

    fn compute_transition(&self, st: &mut DfaState, state: i32, class: usize) -> i32 {
        let epoch = st.epoch;
        let repr = self.nfa.alphabet.class_repr[class];
        let before = st.flags[state as usize];
        let core = st.cores[state as usize].clone();
        let mut next_core = Vec::new();
        let matched = self.close(&core, before, Some(repr), &mut next_core);
        let trans = if matched {
            1 // matched at current position before consuming `repr`
        } else if next_core.is_empty() {
            TRANS_DEAD
        } else {
            let mut next_flags = 0u8;
            if self.nfa.uses_lf && repr == b'\n' {
                next_flags |= POS_AFTER_LF;
            }
            if self.nfa.uses_word && (repr == b'_' || repr.is_ascii_alphanumeric()) {
                next_flags |= POS_AFTER_WORD;
            }
            let target = self.intern_state(st, next_core, next_flags);
            target << 1
        };
        // Only write back into the row if the table was NOT cleared during `intern_state`!
        if st.epoch == epoch {
            let width = self.nfa.alphabet.num_classes;
            st.transitions[state as usize * width + class] = trans;
        }
        trans
    }

    fn accepts_at_end(&self, st: &mut DfaState, state: i32) -> bool {
        let cached = st.at_end[state as usize];
        if cached >= 0 {
            return cached != 0;
        }
        let before = st.flags[state as usize];
        let core = st.cores[state as usize].clone();
        let mut dummy = Vec::new();
        let matched = self.close(&core, before, None, &mut dummy);
        st.at_end[state as usize] = i8::from(matched);
        matched
    }

    /// Epsilon closure from `core` with preceding flags `before` and lookahead byte `next_byte`
    /// (`None` at end of input). Populates sorted deduplicated `successors` for `next_byte` and
    /// returns whether `NfaNode::Match` is reachable via epsilon transitions.
    fn close(
        &self,
        core: &[u32],
        before: u8,
        next_byte: Option<u8>,
        successors: &mut Vec<u32>,
    ) -> bool {
        let mut visited = vec![false; self.nfa.nodes.len()];
        let mut stack: Vec<u32> = core.to_vec();
        let mut matched = false;
        let next_is_word = next_byte.is_some_and(|b| b == b'_' || b.is_ascii_alphanumeric());
        let next_is_lf = next_byte == Some(b'\n');

        while let Some(id) = stack.pop() {
            let idx = id as usize;
            if visited[idx] {
                continue;
            }
            visited[idx] = true;
            match self.nfa.nodes[idx] {
                NfaNode::Match => {
                    matched = true;
                }
                NfaNode::Split { out1, out2 } => {
                    stack.push(out2);
                    stack.push(out1);
                }
                NfaNode::Assert { kind, out } => {
                    let ok = match kind {
                        DfaAssert::StartText => before & POS_START != 0,
                        DfaAssert::EndText => next_byte.is_none(),
                        DfaAssert::StartLineLf => before & (POS_START | POS_AFTER_LF) != 0,
                        DfaAssert::EndLineLf => next_byte.is_none() || next_is_lf,
                        DfaAssert::WordBoundaryAscii => {
                            let prev_word = before & POS_AFTER_WORD != 0;
                            prev_word != next_is_word
                        }
                        DfaAssert::NotWordBoundaryAscii => {
                            let prev_word = before & POS_AFTER_WORD != 0;
                            prev_word == next_is_word
                        }
                    };
                    if ok {
                        stack.push(out);
                    }
                }
                NfaNode::Fail => {}
                NfaNode::Consume { test: mask, out } => {
                    if let Some(b) = next_byte
                        && (mask[(b >> 6) as usize] >> (b & 63)) & 1 != 0
                    {
                        successors.push(out);
                    }
                }
            }
        }
        successors.sort_unstable();
        successors.dedup();
        matched
    }
}
