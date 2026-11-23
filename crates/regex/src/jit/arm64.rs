//! `AArch64` lowering for the backtracking matcher and the byte DFA.
//!
//! The matcher preserves x19–x28: context, subject, current position, end, choice stack
//! cursor/base/limit, budget, capture registers, and class tables. x15 holds the current
//! search start and x14 the last group closed. A choice stores its payload size followed by
//! an aligned resume address. Odd tags instead restore capture, last-index, or frame slots.
//! DFA kernels are leaf functions using only caller-saved registers.

use isa::arm64::{
    self as enc, AddSub, Addr, BranchReg, Cond, EmitError, Gpr, IndexExt, IntMem, Logic, PairAddr,
    PairOp, Shift, Width,
};

use crate::analysis;
use crate::charset::CaseFold;
use crate::dfa::{DFA_HIT, DfaSnapshot, TRANS_DEAD, TRANS_UNCOMPUTED};
use crate::hir::{Assertion, Expr, Hir, UNSET};
use crate::jit::{
    CharWidth, CompiledAtom, CompiledMatchArtifact, JitCompileError, JitContext, JitStatus,
    latin1_unicode_word_mask, lower_atom,
};

const X0: Gpr = Gpr::x(0).unwrap();
const X1: Gpr = Gpr::x(1).unwrap();
const X2: Gpr = Gpr::x(2).unwrap();
const X3: Gpr = Gpr::x(3).unwrap();
const X4: Gpr = Gpr::x(4).unwrap();
const X5: Gpr = Gpr::x(5).unwrap();
const X6: Gpr = Gpr::x(6).unwrap();
const X7: Gpr = Gpr::x(7).unwrap();
// Scratch registers x0..x7, x14 (lastindex), x15 (start), x16/x17 (imm/addr scratch).
const X14: Gpr = Gpr::x(14).unwrap();
const X15: Gpr = Gpr::x(15).unwrap();
const X16: Gpr = Gpr::X16;
const X17: Gpr = Gpr::X17;
const X19: Gpr = Gpr::x(19).unwrap();
const X20: Gpr = Gpr::x(20).unwrap();
const X21: Gpr = Gpr::x(21).unwrap();
const X22: Gpr = Gpr::x(22).unwrap();
const X23: Gpr = Gpr::x(23).unwrap();
const X24: Gpr = Gpr::x(24).unwrap();
const X25: Gpr = Gpr::x(25).unwrap();
const X26: Gpr = Gpr::x(26).unwrap();
const X27: Gpr = Gpr::x(27).unwrap();
const X28: Gpr = Gpr::x(28).unwrap();
const FP: Gpr = Gpr::x(29).unwrap();
const LR: Gpr = Gpr::x(30).unwrap();

// Dedicated matcher registers:
const R_CTX: Gpr = X19;
const R_SUBJ: Gpr = X20;
const R_POS: Gpr = X21;
const R_END: Gpr = X22;
const R_BTSP: Gpr = X23;
const R_BTBASE: Gpr = X24;
const R_BTLIM: Gpr = X25;
const R_BUDGET: Gpr = X26;
const R_CAPS: Gpr = X27;
const R_TABLES: Gpr = X28;
const R_START: Gpr = X15;
const R_LASTIDX: Gpr = X14;

/// A forward-referenced code label inside [`A64Buf`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Label(usize);

#[derive(Clone, Copy, Debug)]
enum FixupKind {
    Branch,
    Adr(Gpr),
}

#[derive(Clone, Copy, Debug)]
struct Fixup {
    word_idx: usize,
    label: Label,
    kind: FixupKind,
}

/// Minimal forward `AArch64` assembler built directly over `isa::arm64`.
struct A64Buf {
    words: Vec<u32>,
    labels: Vec<Option<usize>>,
    fixups: Vec<Fixup>,
}

impl A64Buf {
    fn new() -> Self {
        Self {
            words: Vec::with_capacity(256),
            labels: Vec::new(),
            fixups: Vec::new(),
        }
    }

    fn label(&mut self) -> Label {
        let id = self.labels.len();
        self.labels.push(None);
        Label(id)
    }

    fn bind(&mut self, label: Label) {
        debug_assert!(self.labels[label.0].is_none(), "label bound twice");
        self.labels[label.0] = Some(self.words.len());
    }

    #[inline]
    fn put(&mut self, word: Result<u32, EmitError>) -> Result<(), JitCompileError> {
        let w = word.map_err(|e| JitCompileError::Encode(format!("arm64 encode error: {e:?}")))?;
        self.words.push(w);
        Ok(())
    }

    fn b(&mut self, label: Label) -> Result<(), JitCompileError> {
        let at = self.words.len();
        self.put(enc::b(0))?;
        self.fixups.push(Fixup {
            word_idx: at,
            label,
            kind: FixupKind::Branch,
        });
        Ok(())
    }

    fn b_cond(&mut self, cond: Cond, label: Label) -> Result<(), JitCompileError> {
        let at = self.words.len();
        self.put(enc::b_cond(cond, 0))?;
        self.fixups.push(Fixup {
            word_idx: at,
            label,
            kind: FixupKind::Branch,
        });
        Ok(())
    }

    fn cbz(
        &mut self,
        nonzero: bool,
        w: Width,
        rt: Gpr,
        label: Label,
    ) -> Result<(), JitCompileError> {
        let at = self.words.len();
        self.put(enc::cbz(nonzero, w, rt, 0))?;
        self.fixups.push(Fixup {
            word_idx: at,
            label,
            kind: FixupKind::Branch,
        });
        Ok(())
    }

    fn tbz(
        &mut self,
        nonzero: bool,
        rt: Gpr,
        bit: u32,
        label: Label,
    ) -> Result<(), JitCompileError> {
        let at = self.words.len();
        self.put(enc::tbz(nonzero, rt, bit, 0))?;
        self.fixups.push(Fixup {
            word_idx: at,
            label,
            kind: FixupKind::Branch,
        });
        Ok(())
    }

    fn adr(&mut self, rd: Gpr, label: Label) -> Result<(), JitCompileError> {
        let at = self.words.len();
        self.put(enc::adr(rd, 0))?;
        self.fixups.push(Fixup {
            word_idx: at,
            label,
            kind: FixupKind::Adr(rd),
        });
        Ok(())
    }

    fn load_imm(&mut self, rd: Gpr, value: u64) -> Result<(), JitCompileError> {
        let seq = enc::imm_sequence(rd, value)
            .map_err(|e| JitCompileError::Encode(format!("arm64 imm_sequence: {e:?}")))?;
        self.words.extend_from_slice(seq.words());
        Ok(())
    }

    fn cmp_imm_any(
        &mut self,
        w: Width,
        rn: Gpr,
        imm: u64,
        scratch: Gpr,
    ) -> Result<(), JitCompileError> {
        if imm < 4096 {
            self.put(enc::cmp_imm(w, rn, imm as u32, false))
        } else if imm < (4096 << 12) && (imm & 0xfff) == 0 {
            self.put(enc::cmp_imm(w, rn, (imm >> 12) as u32, true))
        } else {
            self.load_imm(scratch, imm)?;
            self.put(enc::cmp(w, rn, scratch, Shift::Lsl, 0))
        }
    }

    fn add_imm_any(
        &mut self,
        w: Width,
        rd: Gpr,
        rn: Gpr,
        imm: u64,
        scratch: Gpr,
    ) -> Result<(), JitCompileError> {
        if imm == 0 {
            if rd != rn {
                self.put(enc::mov(w, rd, rn))?;
            }
            return Ok(());
        }
        if imm < 4096 {
            self.put(enc::add_imm(AddSub::Add, w, rd, rn, imm as u32, false))
        } else if imm < (4096 << 12) && (imm & 0xfff) == 0 {
            self.put(enc::add_imm(
                AddSub::Add,
                w,
                rd,
                rn,
                (imm >> 12) as u32,
                true,
            ))
        } else {
            self.load_imm(scratch, imm)?;
            self.put(enc::add_shifted(
                AddSub::Add,
                w,
                rd,
                rn,
                scratch,
                Shift::Lsl,
                0,
            ))
        }
    }

    fn sub_imm_any(
        &mut self,
        w: Width,
        rd: Gpr,
        rn: Gpr,
        imm: u64,
        scratch: Gpr,
    ) -> Result<(), JitCompileError> {
        if imm == 0 {
            if rd != rn {
                self.put(enc::mov(w, rd, rn))?;
            }
            return Ok(());
        }
        if imm < 4096 {
            self.put(enc::add_imm(AddSub::Sub, w, rd, rn, imm as u32, false))
        } else if imm < (4096 << 12) && (imm & 0xfff) == 0 {
            self.put(enc::add_imm(
                AddSub::Sub,
                w,
                rd,
                rn,
                (imm >> 12) as u32,
                true,
            ))
        } else {
            self.load_imm(scratch, imm)?;
            self.put(enc::add_shifted(
                AddSub::Sub,
                w,
                rd,
                rn,
                scratch,
                Shift::Lsl,
                0,
            ))
        }
    }

    fn finish(mut self) -> Result<Vec<u8>, JitCompileError> {
        for fixup in self.fixups {
            let Some(target) = self.labels[fixup.label.0] else {
                return Err(JitCompileError::Encode("unbound arm64 label".into()));
            };
            let byte_off = (target as i64 - fixup.word_idx as i64) * 4;
            let word = match fixup.kind {
                FixupKind::Branch => enc::with_branch_offset(self.words[fixup.word_idx], byte_off)
                    .map_err(|_| JitCompileError::CodeTooLarge)?,
                FixupKind::Adr(rd) => {
                    enc::adr(rd, byte_off).map_err(|_| JitCompileError::CodeTooLarge)?
                }
            };
            self.words[fixup.word_idx] = word;
        }
        let mut bytes = Vec::with_capacity(self.words.len() * 4);
        for w in self.words {
            bytes.extend_from_slice(&w.to_le_bytes());
        }
        Ok(bytes)
    }
}

// ============================================================================
// Part 1: Backtracking Regex Matcher JIT Compiler (AArch64)
// ============================================================================

/// Compiles `hir` into an `AArch64` native backtracking matcher for `width`.
pub fn compile_matcher(
    hir: &Hir,
    width: CharWidth,
) -> Result<CompiledMatchArtifact, JitCompileError> {
    let info = analysis::analyze(hir);
    let local_slots = super::count_frame_slots(&hir.root);
    let local_bytes = ((local_slots * 8) + 15) & !15;
    let frame_size = 96 + local_bytes;
    let mut c = MatcherCompiler {
        buf: A64Buf::new(),
        width,
        dialect: hir.dialect,
        tables: Vec::new(),
        track_lastindex: hir.track_lastindex,
        captures: hir.captures,
        frame_size,
        next_slot: 0,
        backtrack_label: Label(0),
        backtrack_loop_label: Label(0),
        skip_choice_label: Label(0),
        bail_label: Label(0),
        attempt_fail_label: Label(0),
        unicode_word_table: None,
    };
    c.backtrack_label = c.buf.label();
    c.backtrack_loop_label = c.buf.label();
    c.skip_choice_label = c.buf.label();
    c.bail_label = c.buf.label();
    c.attempt_fail_label = c.buf.label();

    c.emit_prologue()?;
    // Slot undos copy the previous word to caller-owned memory, including on first use.
    if local_slots != 0 {
        c.buf.load_imm(X1, local_slots as u64)?;
        c.buf.add_imm_any(Width::X, X2, Gpr::SP, 96, X16)?;
        let clear = c.buf.label();
        c.buf.bind(clear);
        c.buf
            .put(enc::ldst(IntMem::StrX, Gpr::ZR, Addr::Post(X2, 8)))?;
        c.buf
            .put(enc::add_imm(AddSub::Subs, Width::X, X1, X1, 1, false))?;
        c.buf.b_cond(Cond::Ne, clear)?;
    }

    let search_loop = c.buf.label();
    let match_body = c.buf.label();
    let success_check = c.buf.label();
    let matched_exit = c.buf.label();
    let nomatch_exit = c.buf.label();

    // Load initial context fields into dedicated registers.
    c.buf.put(enc::ldst(
        IntMem::LdrX,
        R_SUBJ,
        Addr::Scaled(R_CTX, i64::from(JitContext::OFF_SUBJECT)),
    ))?;
    c.buf.put(enc::ldst(
        IntMem::LdrX,
        R_START,
        Addr::Scaled(R_CTX, i64::from(JitContext::OFF_START)),
    ))?;
    c.buf.put(enc::ldst(
        IntMem::LdrX,
        R_END,
        Addr::Scaled(R_CTX, i64::from(JitContext::OFF_END)),
    ))?;
    c.buf.put(enc::ldst(
        IntMem::LdrX,
        R_CAPS,
        Addr::Scaled(R_CTX, i64::from(JitContext::OFF_CAPTURES)),
    ))?;
    c.buf.put(enc::ldst(
        IntMem::LdrX,
        R_BTBASE,
        Addr::Scaled(R_CTX, i64::from(JitContext::OFF_STACK_BASE)),
    ))?;
    c.buf.put(enc::ldst(
        IntMem::LdrX,
        R_BTLIM,
        Addr::Scaled(R_CTX, i64::from(JitContext::OFF_STACK_LIMIT)),
    ))?;
    c.buf.put(enc::ldst(
        IntMem::LdrX,
        R_BUDGET,
        Addr::Scaled(R_CTX, i64::from(JitContext::OFF_BUDGET)),
    ))?;
    c.buf.put(enc::ldst(
        IntMem::LdrX,
        R_TABLES,
        Addr::Scaled(R_CTX, i64::from(JitContext::OFF_TABLES)),
    ))?;

    // Check if pattern is start-anchored (`^` / `\A`): if `start > 0`, immediately no match.
    if info.anchored_start {
        c.buf.cbz(true, Width::X, R_START, nomatch_exit)?;
    }

    // Outer search loop: try matching starting at `R_START` (while `R_START + min_len <= R_END`).
    c.buf.bind(search_loop);
    c.buf.put(enc::add_shifted(
        AddSub::Subs,
        Width::X,
        X0,
        R_END,
        R_START,
        Shift::Lsl,
        0,
    ))?;
    c.buf.b_cond(Cond::Lo, nomatch_exit)?;
    if info.min_len != 0 {
        c.buf.cmp_imm_any(Width::X, X0, info.min_len as u64, X16)?;
        c.buf.b_cond(Cond::Lo, nomatch_exit)?;
    }

    // Fast inline skip loop when unanchored and we have a required starting byte mask (width 1)
    // or single starting literal char (any width).
    if !info.anchored_start {
        c.emit_inline_start_skip(hir, &info, nomatch_exit)?;
    }

    // Initialize attempt state: pos = attempt_start, bt_sp = bt_base, lastindex = 0.
    c.buf.bind(match_body);
    c.buf.put(enc::mov(Width::X, R_POS, R_START))?;
    c.buf.put(enc::mov(Width::X, R_BTSP, R_BTBASE))?;
    if c.track_lastindex {
        c.buf.put(enc::mov(Width::W, R_LASTIDX, Gpr::ZR))?;
    }
    // Reset captures[2..2*(captures+1)] to UNSET (only if captures > 0).
    if c.captures > 0 {
        c.emit_reset_all_captures()?;
    }

    // Emit the pattern body! On failure anywhere inside, control jumps to `backtrack_label`.
    let body_fail = c.backtrack_label;
    c.emit_expr(&hir.root, body_fail)?;

    // Pattern matched! Check `fullmatch` and `must_advance` flags.
    c.buf.bind(success_check);
    c.buf.put(enc::ldst(
        IntMem::LdrW,
        X0,
        Addr::Scaled(R_CTX, i64::from(JitContext::OFF_FLAGS)),
    ))?;
    // FullMatch (bit 1): if set and `R_POS != R_END`, backtrack.
    let after_fullmatch = c.buf.label();
    c.buf.tbz(false, X0, 1, after_fullmatch)?;
    c.buf.put(enc::cmp(Width::X, R_POS, R_END, Shift::Lsl, 0))?;
    c.buf.b_cond(Cond::Ne, c.backtrack_label)?;
    c.buf.bind(after_fullmatch);

    // MustAdvance (bit 2): if set and `R_START == ctx.start && R_POS == R_START`, backtrack.
    let after_must_adv = c.buf.label();
    c.buf.tbz(false, X0, 2, after_must_adv)?;
    c.buf
        .put(enc::cmp(Width::X, R_POS, R_START, Shift::Lsl, 0))?;
    c.buf.b_cond(Cond::Ne, after_must_adv)?;
    c.buf.put(enc::ldst(
        IntMem::LdrX,
        X1,
        Addr::Scaled(R_CTX, i64::from(JitContext::OFF_START)),
    ))?;
    c.buf.put(enc::cmp(Width::X, R_START, X1, Shift::Lsl, 0))?;
    c.buf.b_cond(Cond::Eq, c.backtrack_label)?;
    c.buf.bind(after_must_adv);

    // Store group 0 span `(R_START, R_POS)` and `lastindex`, return `JitStatus::Matched`.
    c.buf.bind(matched_exit);
    c.buf.put(enc::ldst_pair(
        PairOp::StpX,
        R_START,
        R_POS,
        PairAddr::Offset(R_CAPS, 0),
    ))?;
    if c.track_lastindex {
        c.buf.put(enc::ldst(
            IntMem::StrW,
            R_LASTIDX,
            Addr::Scaled(R_CTX, i64::from(JitContext::OFF_LASTINDEX)),
        ))?;
    }
    c.buf.put(enc::ldst(
        IntMem::StrX,
        R_BUDGET,
        Addr::Scaled(R_CTX, i64::from(JitContext::OFF_BUDGET)),
    ))?;
    c.buf.load_imm(X0, JitStatus::Matched as u64)?;
    c.emit_epilogue()?;

    // Backtrack dispatcher (shared by all choice points and capture undo records).
    c.emit_backtrack_dispatcher()?;

    // Attempt failed at `R_START`: check anchored flag, else increment `R_START` and retry.
    c.buf.bind(c.attempt_fail_label);
    if info.anchored_start {
        c.buf.b(nomatch_exit)?;
    } else {
        c.buf.put(enc::ldst(
            IntMem::LdrW,
            X0,
            Addr::Scaled(R_CTX, i64::from(JitContext::OFF_FLAGS)),
        ))?;
        c.buf.tbz(true, X0, 0, nomatch_exit)?; // FLAG_ANCHORED -> done
        c.buf.put(enc::add_imm(
            AddSub::Add,
            Width::X,
            R_START,
            R_START,
            1,
            false,
        ))?;
        // Decrement budget per failed start so long scans can yield/poll cleanly.
        c.buf.put(enc::add_imm(
            AddSub::Subs,
            Width::X,
            R_BUDGET,
            R_BUDGET,
            1,
            false,
        ))?;
        c.buf.b_cond(Cond::Le, c.bail_label)?;
        c.buf.b(search_loop)?;
    }

    // NoMatch exit.
    c.buf.bind(nomatch_exit);
    c.buf.put(enc::ldst(
        IntMem::StrX,
        R_BUDGET,
        Addr::Scaled(R_CTX, i64::from(JitContext::OFF_BUDGET)),
    ))?;
    c.buf.load_imm(X0, JitStatus::NoMatch as u64)?;
    c.emit_epilogue()?;

    // Bail exit (budget exhausted or backtrack stack full).
    c.buf.bind(c.bail_label);
    c.buf.put(enc::ldst(
        IntMem::StrX,
        R_START,
        Addr::Scaled(R_CTX, i64::from(JitContext::OFF_RESUME_POS)),
    ))?;
    c.buf.put(enc::ldst(
        IntMem::StrX,
        R_BUDGET,
        Addr::Scaled(R_CTX, i64::from(JitContext::OFF_BUDGET)),
    ))?;
    c.buf.load_imm(X0, JitStatus::Bail as u64)?;
    c.emit_epilogue()?;

    let code = c.buf.finish()?;
    Ok(CompiledMatchArtifact {
        arch: crate::jit::TargetArch::Arm64,
        width,
        code,
        tables: c.tables,
        captures: hir.captures,
        stack_bytes: c.frame_size,
    })
}

struct MatcherCompiler {
    buf: A64Buf,
    width: CharWidth,
    dialect: crate::hir::Dialect,
    tables: Vec<u64>,
    track_lastindex: bool,
    captures: usize,
    frame_size: usize,
    next_slot: usize,
    backtrack_label: Label,
    backtrack_loop_label: Label,
    skip_choice_label: Label,
    bail_label: Label,
    attempt_fail_label: Label,
    unicode_word_table: Option<usize>,
}

impl MatcherCompiler {
    const fn alloc_slot(&mut self) -> i64 {
        let off = (96 + self.next_slot * 8) as i64;
        self.next_slot += 1;
        off
    }

    fn emit_load_slot(&mut self, dst: Gpr, off: i64) -> Result<(), JitCompileError> {
        if off <= 4095 * 8 {
            self.buf
                .put(enc::ldst(IntMem::LdrX, dst, Addr::Scaled(Gpr::SP, off)))
        } else {
            self.buf
                .add_imm_any(Width::X, X16, Gpr::SP, off as u64, X17)?;
            self.buf
                .put(enc::ldst(IntMem::LdrX, dst, Addr::Scaled(X16, 0)))
        }
    }

    fn emit_store_slot(&mut self, src: Gpr, off: i64) -> Result<(), JitCompileError> {
        if off <= 4095 * 8 {
            self.buf
                .put(enc::ldst(IntMem::StrX, src, Addr::Scaled(Gpr::SP, off)))
        } else {
            self.buf
                .add_imm_any(Width::X, X16, Gpr::SP, off as u64, X17)?;
            self.buf
                .put(enc::ldst(IntMem::StrX, src, Addr::Scaled(X16, 0)))
        }
    }

    fn emit_prologue(&mut self) -> Result<(), JitCompileError> {
        // Reserve `self.frame_size` bytes on SP (16-byte aligned; saved regs at [sp..sp+96]).
        self.buf
            .sub_imm_any(Width::X, Gpr::SP, Gpr::SP, self.frame_size as u64, X16)?;
        self.buf.put(enc::ldst_pair(
            PairOp::StpX,
            FP,
            LR,
            PairAddr::Offset(Gpr::SP, 0),
        ))?;
        self.buf.put(enc::ldst_pair(
            PairOp::StpX,
            X19,
            X20,
            PairAddr::Offset(Gpr::SP, 16),
        ))?;
        self.buf.put(enc::ldst_pair(
            PairOp::StpX,
            X21,
            X22,
            PairAddr::Offset(Gpr::SP, 32),
        ))?;
        self.buf.put(enc::ldst_pair(
            PairOp::StpX,
            X23,
            X24,
            PairAddr::Offset(Gpr::SP, 48),
        ))?;
        self.buf.put(enc::ldst_pair(
            PairOp::StpX,
            X25,
            X26,
            PairAddr::Offset(Gpr::SP, 64),
        ))?;
        self.buf.put(enc::ldst_pair(
            PairOp::StpX,
            X27,
            X28,
            PairAddr::Offset(Gpr::SP, 80),
        ))?;
        self.buf.put(enc::mov(Width::X, R_CTX, X0))
    }

    fn emit_epilogue(&mut self) -> Result<(), JitCompileError> {
        self.buf.put(enc::ldst_pair(
            PairOp::LdpX,
            X27,
            X28,
            PairAddr::Offset(Gpr::SP, 80),
        ))?;
        self.buf.put(enc::ldst_pair(
            PairOp::LdpX,
            X25,
            X26,
            PairAddr::Offset(Gpr::SP, 64),
        ))?;
        self.buf.put(enc::ldst_pair(
            PairOp::LdpX,
            X23,
            X24,
            PairAddr::Offset(Gpr::SP, 48),
        ))?;
        self.buf.put(enc::ldst_pair(
            PairOp::LdpX,
            X21,
            X22,
            PairAddr::Offset(Gpr::SP, 32),
        ))?;
        self.buf.put(enc::ldst_pair(
            PairOp::LdpX,
            X19,
            X20,
            PairAddr::Offset(Gpr::SP, 16),
        ))?;
        self.buf.put(enc::ldst_pair(
            PairOp::LdpX,
            FP,
            LR,
            PairAddr::Offset(Gpr::SP, 0),
        ))?;
        self.buf
            .add_imm_any(Width::X, Gpr::SP, Gpr::SP, self.frame_size as u64, X16)?;
        self.buf.put(enc::branch_reg(BranchReg::Ret, LR))
    }

    fn emit_reset_all_captures(&mut self) -> Result<(), JitCompileError> {
        // Fill captures[2..2*(captures+1)] with UNSET (usize::MAX = -1).
        self.buf.load_imm(X0, UNSET as u64)?;
        let slots = self.captures * 2;
        if slots <= 8 {
            for i in 0..slots {
                let off = ((i + 2) * 8) as i64;
                self.buf
                    .put(enc::ldst(IntMem::StrX, X0, Addr::Scaled(R_CAPS, off)))?;
            }
        } else {
            self.buf.load_imm(X1, 2)?;
            self.buf.load_imm(X2, (slots + 2) as u64)?;
            let lp = self.buf.label();
            self.buf.bind(lp);
            self.buf.put(enc::ldst(
                IntMem::StrX,
                X0,
                Addr::Index(R_CAPS, X1, IndexExt::Lsl, true),
            ))?;
            self.buf
                .put(enc::add_imm(AddSub::Add, Width::X, X1, X1, 1, false))?;
            self.buf.put(enc::cmp(Width::X, X1, X2, Shift::Lsl, 0))?;
            self.buf.b_cond(Cond::Lo, lp)?;
        }
        Ok(())
    }

    /// Emits a tight scalar start-skip loop before trying full match at `R_START` when the
    /// search is unanchored and we know the leading byte/character set.
    fn emit_inline_start_skip(
        &mut self,
        hir: &Hir,
        info: &analysis::Analysis,
        nomatch_exit: Label,
    ) -> Result<(), JitCompileError> {
        if info.min_len == 0 {
            return Ok(());
        }
        // Extract leading literal char (any width) or 1-byte start set.
        let lead_char = super::leading_exact_char(&hir.root).filter(|&c| c <= self.width.max_val());
        let start_mask = if matches!(self.width, CharWidth::One) && lead_char.is_none() {
            info.start_bytes
        } else {
            None
        };
        if lead_char.is_none() && start_mask.is_none() {
            return Ok(());
        }
        let skip_done = self.buf.label();
        self.buf.put(enc::ldst(
            IntMem::LdrW,
            X0,
            Addr::Scaled(R_CTX, i64::from(JitContext::OFF_FLAGS)),
        ))?;
        self.buf.tbz(true, X0, 0, skip_done)?; // anchored -> skip nothing

        // Compute upper bound for start: `X3 = R_END - info.min_len`.
        self.buf
            .sub_imm_any(Width::X, X3, R_END, info.min_len as u64, X16)?;

        if let Some(ch) = lead_char {
            let lp = self.buf.label();
            self.buf.bind(lp);
            self.buf
                .put(enc::cmp(Width::X, R_START, X3, Shift::Lsl, 0))?;
            self.buf.b_cond(Cond::Hi, nomatch_exit)?;
            self.emit_load_unit(X1, R_START)?;
            self.buf.cmp_imm_any(Width::W, X1, u64::from(ch), X16)?;
            self.buf.b_cond(Cond::Eq, skip_done)?;
            self.charge(1)?;
            self.buf.put(enc::add_imm(
                AddSub::Add,
                Width::X,
                R_START,
                R_START,
                1,
                false,
            ))?;
            self.buf.b(lp)?;
        } else if let Some(mask) = start_mask {
            // 256-bit bitmap skip loop on 1-byte subjects.
            let table_idx = self.intern_mask(mask);
            self.buf
                .add_imm_any(Width::X, X4, R_TABLES, (table_idx * 32) as u64, X16)?;
            let lp = self.buf.label();
            self.buf.bind(lp);
            self.buf
                .put(enc::cmp(Width::X, R_START, X3, Shift::Lsl, 0))?;
            self.buf.b_cond(Cond::Hi, nomatch_exit)?;
            self.emit_load_unit(X1, R_START)?;
            // word = table[ch >> 6]; bit = (word >> (ch & 63)) & 1
            self.buf
                .put(enc::shift_imm(Shift::Lsr, Width::X, X2, X1, 6))?;
            self.buf.put(enc::ldst(
                IntMem::LdrX,
                X2,
                Addr::Index(X4, X2, IndexExt::Lsl, true),
            ))?;
            self.buf
                .put(enc::data_reg(enc::DataReg::Lsr, Width::X, X2, X2, X1))?;
            self.buf.tbz(true, X2, 0, skip_done)?;
            self.charge(1)?;
            self.buf.put(enc::add_imm(
                AddSub::Add,
                Width::X,
                R_START,
                R_START,
                1,
                false,
            ))?;
            self.buf.b(lp)?;
        }
        self.buf.bind(skip_done);
        Ok(())
    }

    /// Bounds native loops that would otherwise consume unbounded input between polls.
    fn charge(&mut self, units: u32) -> Result<(), JitCompileError> {
        self.buf.put(enc::add_imm(
            AddSub::Subs,
            Width::X,
            R_BUDGET,
            R_BUDGET,
            units,
            false,
        ))?;
        self.buf.b_cond(Cond::Le, self.bail_label)
    }

    fn emit_backtrack_dispatcher(&mut self) -> Result<(), JitCompileError> {
        let loop_lbl = self.backtrack_loop_label;
        let undo_tag3 = self.buf.label();
        let undo_slot = self.buf.label();
        let dispatch_choice = self.buf.label();

        self.buf.bind(self.backtrack_label);
        // Step budget check on every backtrack event.
        self.buf.put(enc::add_imm(
            AddSub::Subs,
            Width::X,
            R_BUDGET,
            R_BUDGET,
            1,
            false,
        ))?;
        self.buf.b_cond(Cond::Le, self.bail_label)?;

        self.buf.bind(loop_lbl);
        self.buf
            .put(enc::cmp(Width::X, R_BTSP, R_BTBASE, Shift::Lsl, 0))?;
        self.buf.b_cond(Cond::Ls, self.attempt_fail_label)?;
        // Pop top tag / handler word: `ldr x0, [R_BTSP, #-8]!`
        self.buf
            .put(enc::ldst(IntMem::LdrX, X0, Addr::Pre(R_BTSP, -8)))?;
        // Bit 0 == 0 => choice point `[payload..., k, code_addr]`!
        self.buf.tbz(false, X0, 0, dispatch_choice)?;
        // Bit 1 == 1 => lastindex (bit 2 == 0) or native-slot undo (bit 2 == 1).
        self.buf.tbz(true, X0, 1, undo_tag3)?;
        // Capture undo record: `slot = x0 >> 2`, pop `old_val`, store `captures[slot] = old_val`.
        self.buf
            .put(enc::shift_imm(Shift::Lsr, Width::X, X0, X0, 2))?;
        self.buf
            .put(enc::ldst(IntMem::LdrX, X1, Addr::Pre(R_BTSP, -8)))?;
        self.buf.put(enc::ldst(
            IntMem::StrX,
            X1,
            Addr::Index(R_CAPS, X0, IndexExt::Lsl, true),
        ))?;
        self.buf.b(loop_lbl)?;

        self.buf.bind(undo_tag3);
        self.buf.tbz(true, X0, 2, undo_slot)?;
        // Lastindex undo: `R_LASTIDX = x0 >> 3`.
        self.buf
            .put(enc::shift_imm(Shift::Lsr, Width::X, R_LASTIDX, X0, 3))?;
        self.buf.b(loop_lbl)?;

        // Native stack-frame slot undo: `off = x0 >> 3`, pop `old_val`, `[sp + off] = old_val`.
        self.buf.bind(undo_slot);
        self.buf
            .put(enc::shift_imm(Shift::Lsr, Width::X, X0, X0, 3))?;
        self.buf
            .put(enc::ldst(IntMem::LdrX, X1, Addr::Pre(R_BTSP, -8)))?;
        self.buf.put(enc::ldst(
            IntMem::StrX,
            X1,
            Addr::Index(Gpr::SP, X0, IndexExt::Lsl, false),
        ))?;
        self.buf.b(loop_lbl)?;

        // Choice point: pop `k` (payload word count) into `X1`, then `br X0`.
        // Note: `skip_choice_label` uses `X1` directly to drop the `k` payload words!
        self.buf.bind(dispatch_choice);
        self.buf
            .put(enc::ldst(IntMem::LdrX, X1, Addr::Pre(R_BTSP, -8)))?;
        self.buf.put(enc::branch_reg(BranchReg::Br, X0))?;

        // Committed/dead choice stub: drop `X1` payload words and continue backtracking!
        self.buf.bind(self.skip_choice_label);
        self.buf.put(enc::add_shifted(
            AddSub::Sub,
            Width::X,
            R_BTSP,
            R_BTSP,
            X1,
            Shift::Lsl,
            3,
        ))?;
        self.buf.b(loop_lbl)
    }

    /// Pushes `(payload_words, resume_label_addr)` completing a self-describing choice frame.
    /// Caller must have already checked space for `payload_words + 2` words and pushed the
    /// `payload_words` payload values.
    fn emit_bt_push_choice(
        &mut self,
        payload_words: u64,
        resume: Label,
    ) -> Result<(), JitCompileError> {
        self.buf.load_imm(X0, payload_words)?;
        self.emit_bt_push(X0)?;
        self.buf.adr(X0, resume)?;
        self.emit_bt_push(X0)
    }

    /// Stores `src` into frame slot `[sp + off]`, recording an undo entry `(off << 3) | 7`
    /// on the backtracking stack so backtracking restores the previous value.
    fn emit_store_slot_undo(&mut self, src: Gpr, off: i64) -> Result<(), JitCompileError> {
        self.emit_load_slot(X2, off)?;
        self.emit_bt_check(2)?;
        self.emit_bt_push(X2)?;
        self.buf.load_imm(X3, ((off as u64) << 3) | 7)?;
        self.emit_bt_push(X3)?;
        self.emit_store_slot(src, off)
    }

    /// Marks all choice points in `[saved_btsp_reg, R_BTSP)` as dead (`skip_choice_label`)
    /// while leaving every capture/lastindex/slot undo record intact and in order.
    /// Clobbers `X0..X3, X16`. Preserves `saved_btsp_reg` (`X7`).
    fn emit_commit_choice_points(&mut self, saved_btsp: Gpr) -> Result<(), JitCompileError> {
        let lp = self.buf.label();
        let done = self.buf.label();
        let is_undo = self.buf.label();
        let is_tag3 = self.buf.label();

        self.buf.put(enc::mov(Width::X, X0, R_BTSP))?; // cursor `p = R_BTSP`
        self.buf.adr(X3, self.skip_choice_label)?; // dead choice handler address

        self.buf.bind(lp);
        self.buf
            .put(enc::cmp(Width::X, X0, saved_btsp, Shift::Lsl, 0))?;
        self.buf.b_cond(Cond::Ls, done)?;
        // Load `w = *(p - 8)`
        self.buf
            .put(enc::ldst(IntMem::LdrX, X1, Addr::Unscaled(X0, -8)))?;
        self.buf.tbz(true, X1, 0, is_undo)?;
        // Choice point! Overwrite `*(p - 8) = skip_choice_label`, load `k = *(p - 16)`,
        // advance `p -= 16 + k * 8`.
        self.buf
            .put(enc::ldst(IntMem::StrX, X3, Addr::Unscaled(X0, -8)))?;
        self.buf
            .put(enc::ldst(IntMem::LdrX, X2, Addr::Unscaled(X0, -16)))?;
        self.buf
            .put(enc::add_imm(AddSub::Sub, Width::X, X0, X0, 16, false))?;
        self.buf.put(enc::add_shifted(
            AddSub::Sub,
            Width::X,
            X0,
            X0,
            X2,
            Shift::Lsl,
            3,
        ))?;
        self.buf.b(lp)?;

        self.buf.bind(is_undo);
        self.buf.tbz(true, X1, 1, is_tag3)?;
        // Capture undo (2 words): `p -= 16`
        self.buf
            .put(enc::add_imm(AddSub::Sub, Width::X, X0, X0, 16, false))?;
        self.buf.b(lp)?;

        self.buf.bind(is_tag3);
        let is_slot_undo = self.buf.label();
        self.buf.tbz(true, X1, 2, is_slot_undo)?;
        // Lastindex undo (1 word): `p -= 8`
        self.buf
            .put(enc::add_imm(AddSub::Sub, Width::X, X0, X0, 8, false))?;
        self.buf.b(lp)?;

        // Native slot undo (2 words): `p -= 16`
        self.buf.bind(is_slot_undo);
        self.buf
            .put(enc::add_imm(AddSub::Sub, Width::X, X0, X0, 16, false))?;
        self.buf.b(lp)?;

        self.buf.bind(done);
        Ok(())
    }

    /// Unwinds `R_BTSP` down to `saved_btsp`, applying all capture/lastindex/slot undo records
    /// and discarding all choice points in `[saved_btsp, R_BTSP)`.
    /// Clobbers `X0..X2`.
    fn emit_unwind_to(&mut self, saved_btsp: Gpr) -> Result<(), JitCompileError> {
        let lp = self.buf.label();
        let done = self.buf.label();
        let is_undo = self.buf.label();
        let is_tag3 = self.buf.label();
        let is_slot_undo = self.buf.label();

        self.buf.bind(lp);
        self.buf
            .put(enc::cmp(Width::X, R_BTSP, saved_btsp, Shift::Lsl, 0))?;
        self.buf.b_cond(Cond::Ls, done)?;
        self.emit_bt_pop(X0)?;
        self.buf.tbz(true, X0, 0, is_undo)?;
        // Choice point: pop `k` and drop `k` payload words.
        self.emit_bt_pop(X1)?;
        self.buf.put(enc::add_shifted(
            AddSub::Sub,
            Width::X,
            R_BTSP,
            R_BTSP,
            X1,
            Shift::Lsl,
            3,
        ))?;
        self.buf.b(lp)?;

        self.buf.bind(is_undo);
        self.buf.tbz(true, X0, 1, is_tag3)?;
        // Capture undo: `slot = x0 >> 2`, pop `old`, `captures[slot] = old`.
        self.buf
            .put(enc::shift_imm(Shift::Lsr, Width::X, X0, X0, 2))?;
        self.emit_bt_pop(X1)?;
        self.buf.put(enc::ldst(
            IntMem::StrX,
            X1,
            Addr::Index(R_CAPS, X0, IndexExt::Lsl, true),
        ))?;
        self.buf.b(lp)?;

        self.buf.bind(is_tag3);
        self.buf.tbz(true, X0, 2, is_slot_undo)?;
        // Lastindex undo: `R_LASTIDX = x0 >> 3`.
        self.buf
            .put(enc::shift_imm(Shift::Lsr, Width::X, R_LASTIDX, X0, 3))?;
        self.buf.b(lp)?;

        // Native slot undo: `off = x0 >> 3`, pop `old`, `[sp + off] = old`.
        self.buf.bind(is_slot_undo);
        self.buf
            .put(enc::shift_imm(Shift::Lsr, Width::X, X0, X0, 3))?;
        self.emit_bt_pop(X1)?;
        self.buf.put(enc::ldst(
            IntMem::StrX,
            X1,
            Addr::Index(Gpr::SP, X0, IndexExt::Lsl, false),
        ))?;
        self.buf.b(lp)?;

        self.buf.bind(done);
        Ok(())
    }

    /// Ensures `n_words` u64 slots are free on the backtracking stack; bails otherwise.
    fn emit_bt_check(&mut self, n_words: u64) -> Result<(), JitCompileError> {
        self.buf
            .add_imm_any(Width::X, X16, R_BTSP, n_words * 8, X17)?;
        self.buf
            .put(enc::cmp(Width::X, X16, R_BTLIM, Shift::Lsl, 0))?;
        self.buf.b_cond(Cond::Hi, self.bail_label)
    }

    /// Pushes one `u64` register onto the backtracking stack (caller must have checked space).
    fn emit_bt_push(&mut self, reg: Gpr) -> Result<(), JitCompileError> {
        self.buf
            .put(enc::ldst(IntMem::StrX, reg, Addr::Post(R_BTSP, 8)))
    }

    /// Pops one `u64` from the backtracking stack into `reg`.
    fn emit_bt_pop(&mut self, reg: Gpr) -> Result<(), JitCompileError> {
        self.buf
            .put(enc::ldst(IntMem::LdrX, reg, Addr::Pre(R_BTSP, -8)))
    }

    /// Emits a 16-byte `AArch64` NEON SIMD skip loop advancing `R_POS` while all 16 bytes at
    /// `R_SUBJ + R_POS` match `atom` (up to `limit_reg`), using `LDR Q0`, `DUP V1.16B`,
    /// `CMEQ`/`CMHS`, and `UMAXV B` (zero-overhead vector fast path for `.*`, `[^>]*`, `[a-z]+`,
    /// etc., inspired by `pi`'s `jit.ts` `emitSkip`!).
    fn emit_neon_skip_1b(
        &mut self,
        atom: &CompiledAtom,
        limit_reg: Gpr,
    ) -> Result<(), JitCompileError> {
        // Supported NEON fast-skip predicates on 16 bytes at a time:
        // - `NotExact(delim)`: skip while no lane equals `delim`
        // - `Exact(c)`: skip while all lanes equal `c`
        // - Single range `[(lo, hi)]` (`negated: false`): skip while all `(byte - lo) <= (hi - lo)`
        enum NeonPred {
            NotExact(u8),
            Exact(u8),
            Range { lo: u8, span: u8 },
        }
        let pred = match atom {
            CompiledAtom::NotExact(c) if *c <= 0xFF => NeonPred::NotExact(*c as u8),
            CompiledAtom::Exact(c) if *c <= 0xFF => NeonPred::Exact(*c as u8),
            CompiledAtom::Ranges {
                ranges,
                negated: false,
            } if ranges.len() == 1 && ranges[0].1 <= 0xFF => NeonPred::Range {
                lo: ranges[0].0 as u8,
                span: (ranges[0].1 - ranges[0].0) as u8,
            },
            _ => return Ok(()),
        };

        let vec_loop = self.buf.label();
        let vec_done = self.buf.label();

        // Check if at least 16 bytes remain before setting up vector constants.
        self.buf.put(enc::add_shifted(
            AddSub::Sub,
            Width::X,
            X0,
            limit_reg,
            R_POS,
            Shift::Lsl,
            0,
        ))?;
        self.buf.cmp_imm_any(Width::X, X0, 16, X16)?;
        self.buf.b_cond(Cond::Lo, vec_done)?;

        // Prepare NEON constant vector(s) in v1 (and v2 for Range).
        // `DUP Vd.16B, Wn` -> `asimdins::DUP_asimdins_DR_r(imm5=1, Q=1, Rn, Rd)`
        match pred {
            NeonPred::NotExact(d) | NeonPred::Exact(d) => {
                self.buf.load_imm(X0, u64::from(d))?;
                self.buf.put(enc::encode!(
                    simd_dp::asimdins,
                    DUP_asimdins_DR_r(1, 1, X0.code(), 1)
                ))?;
            }
            NeonPred::Range { lo, span } => {
                self.buf.load_imm(X0, u64::from(lo))?;
                self.buf.put(enc::encode!(
                    simd_dp::asimdins,
                    DUP_asimdins_DR_r(1, 1, X0.code(), 1)
                ))?;
                self.buf.load_imm(X0, u64::from(span))?;
                self.buf.put(enc::encode!(
                    simd_dp::asimdins,
                    DUP_asimdins_DR_r(1, 1, X0.code(), 2)
                ))?;
            }
        }

        // Compute `X2 = limit_reg - 16` (safe since `limit_reg - R_POS >= 16`).
        self.buf.put(enc::add_imm(
            AddSub::Sub,
            Width::X,
            X2,
            limit_reg,
            16,
            false,
        ))?;
        // Base pointer `X1 = R_SUBJ + R_POS`.
        self.buf.put(enc::add_shifted(
            AddSub::Add,
            Width::X,
            X1,
            R_SUBJ,
            R_POS,
            Shift::Lsl,
            0,
        ))?;

        self.buf.bind(vec_loop);
        // Load 16 bytes into q0: `LDR Q0, [X1]` -> `ldst::ldst_pos::LDR_Q_ldst_pos(imm12=0, Rn=X1, Rt=0)`
        self.buf.put(enc::encode!(
            ldst::ldst_pos,
            LDR_Q_ldst_pos(0, X1.code(), 0)
        ))?;
        match pred {
            NeonPred::NotExact(_) => {
                // `CMEQ V0.16B, V0.16B, V1.16B` -> non-zero lane iff byte == delim.
                self.buf.put(enc::encode!(
                    simd_dp::asimdsame,
                    CMEQ_asimdsame_only(1, 0, 1, 0, 0)
                ))?;
                // `UMAXV B0, V0.16B` -> 0 iff no lane matched delim!
                self.buf.put(enc::encode!(
                    simd_dp::asimdall,
                    UMAXV_asimdall_only(1, 0, 0, 0)
                ))?;
                // `UMOV W0, V0.B[0]`
                self.buf
                    .put(enc::umov_b0(X0, enc::Fpr::d(0).expect("v0")))?;
                // If any byte == delim (`W0 != 0`), leave vector loop for scalar tail!
                self.buf.cbz(true, Width::W, X0, vec_done)?;
            }
            NeonPred::Exact(_) => {
                // `CMEQ V0.16B, V0.16B, V1.16B` -> 0xFF iff byte == c.
                self.buf.put(enc::encode!(
                    simd_dp::asimdsame,
                    CMEQ_asimdsame_only(1, 0, 1, 0, 0)
                ))?;
                // `UMINV B0, V0.16B` -> 0xFF iff ALL lanes == c, else 0.
                self.buf.put(enc::encode!(
                    simd_dp::asimdall,
                    UMINV_asimdall_only(1, 0, 0, 0)
                ))?;
                self.buf
                    .put(enc::umov_b0(X0, enc::Fpr::d(0).expect("v0")))?;
                // If any byte != c (`W0 == 0`), leave vector loop!
                self.buf.cbz(false, Width::W, X0, vec_done)?;
            }
            NeonPred::Range { .. } => {
                // `SUB V0.16B, V0.16B, V1.16B` (wrapping byte subtraction: `byte - lo`)
                self.buf.put(enc::encode!(
                    simd_dp::asimdsame,
                    SUB_asimdsame_only(1, 0, 1, 0, 0)
                ))?;
                // `CMHI V0.16B, V0.16B, V2.16B` -> 0xFF iff `(byte - lo) > span` (leaving lane!)
                self.buf.put(enc::encode!(
                    simd_dp::asimdsame,
                    CMHI_asimdsame_only(1, 0, 2, 0, 0)
                ))?;
                // `UMAXV B0, V0.16B` -> 0 iff ALL lanes are in `[lo, lo + span]`.
                self.buf.put(enc::encode!(
                    simd_dp::asimdall,
                    UMAXV_asimdall_only(1, 0, 0, 0)
                ))?;
                self.buf
                    .put(enc::umov_b0(X0, enc::Fpr::d(0).expect("v0")))?;
                self.buf.cbz(true, Width::W, X0, vec_done)?;
            }
        }
        self.charge(16)?;
        self.buf
            .put(enc::add_imm(AddSub::Add, Width::X, R_POS, R_POS, 16, false))?;
        self.buf
            .put(enc::add_imm(AddSub::Add, Width::X, X1, X1, 16, false))?;
        self.buf.put(enc::cmp(Width::X, R_POS, X2, Shift::Lsl, 0))?;
        self.buf.b_cond(Cond::Ls, vec_loop)?;

        self.buf.bind(vec_done);
        Ok(())
    }

    /// Loads `subject[idx_reg]` zero-extended into `dst` (`Width::W`).
    fn emit_load_unit(&mut self, dst: Gpr, idx_reg: Gpr) -> Result<(), JitCompileError> {
        let (mem, shift) = match self.width {
            CharWidth::One => (IntMem::Ldrb, false),
            CharWidth::Two => (IntMem::Ldrh, true),
            CharWidth::Four => (IntMem::LdrW, true),
        };
        self.buf.put(enc::ldst(
            mem,
            dst,
            Addr::Index(R_SUBJ, idx_reg, IndexExt::Lsl, shift),
        ))
    }

    /// Emits code that checks if `ch_reg` matches `compiled_atom`, branching to `fail` if not.
    /// Clobbers `X2, X3, X16, X17`. Preserves `ch_reg` (must be `X0` or `X1`).
    fn emit_test_atom(
        &mut self,
        ch_reg: Gpr,
        atom: &CompiledAtom,
        fail: Label,
    ) -> Result<(), JitCompileError> {
        match atom {
            CompiledAtom::Any => Ok(()),
            CompiledAtom::Exact(c) => {
                self.buf.cmp_imm_any(Width::W, ch_reg, u64::from(*c), X16)?;
                self.buf.b_cond(Cond::Ne, fail)
            }
            CompiledAtom::AsciiFoldChar(lower) => {
                // `(ch | 0x20) == lower`
                self.buf
                    .put(enc::logical_imm(Logic::Orr, Width::W, X2, ch_reg, 0x20))?;
                self.buf.cmp_imm_any(Width::W, X2, u64::from(*lower), X16)?;
                self.buf.b_cond(Cond::Ne, fail)
            }
            CompiledAtom::NotExact(c) => {
                self.buf.cmp_imm_any(Width::W, ch_reg, u64::from(*c), X16)?;
                self.buf.b_cond(Cond::Eq, fail)
            }
            CompiledAtom::Ranges { ranges, negated } => {
                if ranges.is_empty() {
                    return if *negated { Ok(()) } else { self.buf.b(fail) };
                }
                if *negated {
                    for &(lo, hi) in ranges {
                        if lo == hi {
                            self.buf.cmp_imm_any(Width::W, ch_reg, u64::from(lo), X16)?;
                            self.buf.b_cond(Cond::Eq, fail)?;
                        } else if lo == 0 {
                            self.buf.cmp_imm_any(Width::W, ch_reg, u64::from(hi), X16)?;
                            self.buf.b_cond(Cond::Ls, fail)?;
                        } else {
                            self.buf
                                .sub_imm_any(Width::W, X2, ch_reg, u64::from(lo), X16)?;
                            self.buf
                                .cmp_imm_any(Width::W, X2, u64::from(hi - lo), X16)?;
                            self.buf.b_cond(Cond::Ls, fail)?;
                        }
                    }
                } else {
                    let ok = self.buf.label();
                    for &(lo, hi) in ranges {
                        if lo == hi {
                            self.buf.cmp_imm_any(Width::W, ch_reg, u64::from(lo), X16)?;
                            self.buf.b_cond(Cond::Eq, ok)?;
                        } else if lo == 0 {
                            self.buf.cmp_imm_any(Width::W, ch_reg, u64::from(hi), X16)?;
                            self.buf.b_cond(Cond::Ls, ok)?;
                        } else {
                            self.buf
                                .sub_imm_any(Width::W, X2, ch_reg, u64::from(lo), X16)?;
                            self.buf
                                .cmp_imm_any(Width::W, X2, u64::from(hi - lo), X16)?;
                            self.buf.b_cond(Cond::Ls, ok)?;
                        }
                    }
                    self.buf.b(fail)?;
                    self.buf.bind(ok);
                }
                Ok(())
            }
            CompiledAtom::Bitmap256 {
                table_index,
                above_255,
            } => {
                let done = self.buf.label();
                if !matches!(self.width, CharWidth::One) {
                    self.buf.cmp_imm_any(Width::W, ch_reg, 256, X16)?;
                    if *above_255 {
                        self.buf.b_cond(Cond::Hs, done)?;
                    } else {
                        self.buf.b_cond(Cond::Hs, fail)?;
                    }
                }
                // `X2 = tables[table_index * 4 + (ch >> 6)]`
                let byte_off = (*table_index * 32) as u64;
                self.buf
                    .add_imm_any(Width::X, X3, R_TABLES, byte_off, X16)?;
                self.buf
                    .put(enc::shift_imm(Shift::Lsr, Width::X, X2, ch_reg, 6))?;
                self.buf.put(enc::ldst(
                    IntMem::LdrX,
                    X2,
                    Addr::Index(X3, X2, IndexExt::Lsl, true),
                ))?;
                self.buf
                    .put(enc::data_reg(enc::DataReg::Lsr, Width::X, X2, X2, ch_reg))?;
                self.buf.tbz(false, X2, 0, fail)?;
                self.buf.bind(done);
                Ok(())
            }
        }
    }

    fn intern_mask(&mut self, mask: [u64; 4]) -> usize {
        super::intern_table(&mut self.tables, mask)
    }

    fn unicode_word_table_index(&mut self) -> usize {
        if let Some(idx) = self.unicode_word_table {
            return idx;
        }
        let idx = self.intern_mask(latin1_unicode_word_mask());
        self.unicode_word_table = Some(idx);
        idx
    }

    /// Emits `set_capture(slot, val_reg)` with an undo record pushed to the backtracking stack.
    fn emit_set_capture(&mut self, slot: usize, val_reg: Gpr) -> Result<(), JitCompileError> {
        let off = (slot * 8) as i64;
        // Load old value into X2.
        if off <= 4095 * 8 {
            self.buf
                .put(enc::ldst(IntMem::LdrX, X2, Addr::Scaled(R_CAPS, off)))?;
        } else {
            self.buf.load_imm(X16, off as u64)?;
            self.buf.put(enc::ldst(
                IntMem::LdrX,
                X2,
                Addr::Index(R_CAPS, X16, IndexExt::Lsl, false),
            ))?;
        }
        // Only record undo if `old != new`.
        let same = self.buf.label();
        self.buf
            .put(enc::cmp(Width::X, X2, val_reg, Shift::Lsl, 0))?;
        self.buf.b_cond(Cond::Eq, same)?;
        self.emit_bt_check(2)?;
        self.emit_bt_push(X2)?;
        self.buf.load_imm(X3, ((slot as u64) << 2) | 1)?;
        self.emit_bt_push(X3)?;
        if off <= 4095 * 8 {
            self.buf
                .put(enc::ldst(IntMem::StrX, val_reg, Addr::Scaled(R_CAPS, off)))?;
        } else {
            self.buf.load_imm(X16, off as u64)?;
            self.buf.put(enc::ldst(
                IntMem::StrX,
                val_reg,
                Addr::Index(R_CAPS, X16, IndexExt::Lsl, false),
            ))?;
        }
        self.buf.bind(same);
        Ok(())
    }

    fn emit_expr(&mut self, expr: &Expr, fail: Label) -> Result<(), JitCompileError> {
        match expr {
            Expr::Empty => Ok(()),
            Expr::Fail => self.buf.b(fail),
            Expr::Atom(atom) => {
                let compiled = lower_atom(atom, self.width, &mut self.tables)?;
                self.buf
                    .put(enc::cmp(Width::X, R_POS, R_END, Shift::Lsl, 0))?;
                self.buf.b_cond(Cond::Hs, fail)?;
                self.emit_load_unit(X0, R_POS)?;
                self.emit_test_atom(X0, &compiled, fail)?;
                self.buf
                    .put(enc::add_imm(AddSub::Add, Width::X, R_POS, R_POS, 1, false))
            }
            Expr::Literal(chars) => self.emit_literal(chars, fail),
            Expr::Concat(items) => {
                for item in items {
                    self.emit_expr(item, fail)?;
                }
                Ok(())
            }
            Expr::Alt(branches) => self.emit_alt(branches, fail),
            Expr::Assert(assertion) => self.emit_assertion(*assertion, fail),
            Expr::Capture { index, body } => {
                let open_slot = index * 2;
                let close_slot = index * 2 + 1;
                // Record opening position on backtracking-safe capture register (or stack for JS).
                // For Python: open mark is written immediately on entry, close mark on exit.
                // For JS/Rust: writing open mark on entry is undone on backtrack anyway; note
                // that if a group re-enters recursively (inside a repeat), the undo record restores
                // the previous value on failure.
                self.emit_set_capture(open_slot, R_POS)?;
                self.emit_expr(body, fail)?;
                self.emit_set_capture(close_slot, R_POS)?;
                if self.track_lastindex {
                    // Save previous `R_LASTIDX` on backtrack stack and set new `index`.
                    let same = self.buf.label();
                    self.buf
                        .cmp_imm_any(Width::W, R_LASTIDX, *index as u64, X16)?;
                    self.buf.b_cond(Cond::Eq, same)?;
                    self.emit_bt_check(1)?;
                    self.buf
                        .put(enc::shift_imm(Shift::Lsl, Width::X, X2, R_LASTIDX, 3))?;
                    self.buf
                        .put(enc::logical_imm(Logic::Orr, Width::X, X2, X2, 3))?;
                    self.emit_bt_push(X2)?;
                    self.buf.load_imm(R_LASTIDX, *index as u64)?;
                    self.buf.bind(same);
                }
                Ok(())
            }
            Expr::RepeatAtom {
                atom,
                min,
                max,
                greedy,
                possessive,
            } => self.emit_repeat_atom(atom, *min, *max, *greedy, *possessive, fail),
            Expr::Repeat {
                body,
                min,
                max,
                greedy,
                possessive,
                clear_first,
                clear_end,
            } => self.emit_repeat(
                body,
                *min,
                *max,
                *greedy,
                *possessive,
                *clear_first,
                *clear_end,
            ),
            Expr::Atomic(body) => self.emit_atomic(body, fail),
            Expr::Look {
                body,
                behind,
                negative,
                fixed_back,
            } => self.emit_look(body, *behind, *negative, *fixed_back, fail),
            Expr::BackRef { groups, fold } => self.emit_backref(groups, *fold, fail),
            Expr::GroupExists { group, yes, no } => self.emit_group_exists(*group, yes, no, fail),
        }
    }

    /// Emits fused literal comparison: single bounds check, then 8/4/2-byte word comparisons
    /// on 1-byte inputs (YARR/Irregexp-style multi-char compare!) and scalar loads on wider inputs.
    fn emit_literal(&mut self, chars: &[u32], fail: Label) -> Result<(), JitCompileError> {
        if chars.is_empty() {
            return Ok(());
        }
        // Reject impossible code points up front.
        if chars.iter().any(|&c| c > self.width.max_val()) {
            return self.buf.b(fail);
        }
        let len = chars.len() as u64;
        // Single bounds check: `if R_END - R_POS < len { goto fail }`.
        self.buf.put(enc::add_shifted(
            AddSub::Sub,
            Width::X,
            X0,
            R_END,
            R_POS,
            Shift::Lsl,
            0,
        ))?;
        self.buf.cmp_imm_any(Width::X, X0, len, X16)?;
        self.buf.b_cond(Cond::Lo, fail)?;

        // Compute base pointer `X1 = R_SUBJ + (R_POS << shift)`.
        let shift = u32::from(self.width.shift());
        self.buf.put(enc::add_shifted(
            AddSub::Add,
            Width::X,
            X1,
            R_SUBJ,
            R_POS,
            Shift::Lsl,
            shift,
        ))?;

        match self.width {
            CharWidth::One => {
                // Multi-byte little-endian word comparisons (8, 4, 2, 1 bytes at a time)!
                let mut off = 0usize;
                let total = chars.len();
                while off < total {
                    let rem = total - off;
                    if rem >= 8 {
                        let mut val = 0u64;
                        for k in 0..8 {
                            val |= u64::from(chars[off + k] as u8) << (k * 8);
                        }
                        self.emit_load_unaligned_at(IntMem::LdrX, X2, X1, off as i64)?;
                        self.buf.load_imm(X3, val)?;
                        self.buf.put(enc::cmp(Width::X, X2, X3, Shift::Lsl, 0))?;
                        self.buf.b_cond(Cond::Ne, fail)?;
                        off += 8;
                    } else if rem >= 4 {
                        let mut val = 0u32;
                        for k in 0..4 {
                            val |= (chars[off + k] & 0xff) << (k * 8);
                        }
                        self.emit_load_unaligned_at(IntMem::LdrW, X2, X1, off as i64)?;
                        self.buf.cmp_imm_any(Width::W, X2, u64::from(val), X16)?;
                        self.buf.b_cond(Cond::Ne, fail)?;
                        off += 4;
                    } else if rem >= 2 {
                        let val = (chars[off] & 0xff) | ((chars[off + 1] & 0xff) << 8);
                        self.emit_load_unaligned_at(IntMem::Ldrh, X2, X1, off as i64)?;
                        self.buf.cmp_imm_any(Width::W, X2, u64::from(val), X16)?;
                        self.buf.b_cond(Cond::Ne, fail)?;
                        off += 2;
                    } else {
                        self.emit_load_unaligned_at(IntMem::Ldrb, X2, X1, off as i64)?;
                        self.buf
                            .cmp_imm_any(Width::W, X2, u64::from(chars[off]), X16)?;
                        self.buf.b_cond(Cond::Ne, fail)?;
                        off += 1;
                    }
                }
            }
            CharWidth::Two => {
                let mut off = 0usize;
                let total = chars.len();
                while off < total {
                    let rem = total - off;
                    if rem >= 4 {
                        let mut val = 0u64;
                        for k in 0..4 {
                            val |= u64::from(chars[off + k] as u16) << (k * 16);
                        }
                        self.emit_load_unaligned_at(IntMem::LdrX, X2, X1, (off * 2) as i64)?;
                        self.buf.load_imm(X3, val)?;
                        self.buf.put(enc::cmp(Width::X, X2, X3, Shift::Lsl, 0))?;
                        self.buf.b_cond(Cond::Ne, fail)?;
                        off += 4;
                    } else if rem >= 2 {
                        let val =
                            u64::from(chars[off] as u16) | (u64::from(chars[off + 1] as u16) << 16);
                        self.emit_load_unaligned_at(IntMem::LdrW, X2, X1, (off * 2) as i64)?;
                        self.buf.cmp_imm_any(Width::W, X2, val, X16)?;
                        self.buf.b_cond(Cond::Ne, fail)?;
                        off += 2;
                    } else {
                        self.emit_load_unaligned_at(IntMem::Ldrh, X2, X1, (off * 2) as i64)?;
                        self.buf
                            .cmp_imm_any(Width::W, X2, u64::from(chars[off]), X16)?;
                        self.buf.b_cond(Cond::Ne, fail)?;
                        off += 1;
                    }
                }
            }
            CharWidth::Four => {
                for (i, &c) in chars.iter().enumerate() {
                    self.emit_load_unaligned_at(IntMem::LdrW, X2, X1, (i * 4) as i64)?;
                    self.buf.cmp_imm_any(Width::W, X2, u64::from(c), X16)?;
                    self.buf.b_cond(Cond::Ne, fail)?;
                }
            }
        }
        self.buf.add_imm_any(Width::X, R_POS, R_POS, len, X16)
    }

    fn emit_load_unaligned_at(
        &mut self,
        op: IntMem,
        dst: Gpr,
        base: Gpr,
        byte_off: i64,
    ) -> Result<(), JitCompileError> {
        let size = i64::from(op.size());
        if byte_off >= 0 && byte_off % size == 0 && byte_off / size <= 4095 {
            self.buf
                .put(enc::ldst(op, dst, Addr::Scaled(base, byte_off)))
        } else if (-256..=255).contains(&byte_off) {
            self.buf
                .put(enc::ldst(op, dst, Addr::Unscaled(base, byte_off)))
        } else {
            self.buf.load_imm(X16, byte_off as u64)?;
            self.buf.put(enc::ldst(
                op,
                dst,
                Addr::Index(base, X16, IndexExt::Lsl, false),
            ))
        }
    }

    fn emit_alt(&mut self, branches: &[Expr], fail: Label) -> Result<(), JitCompileError> {
        if branches.is_empty() {
            return self.buf.b(fail);
        }
        if branches.len() == 1 {
            return self.emit_expr(&branches[0], fail);
        }
        let join = self.buf.label();
        let (last, rest) = branches.split_last().expect("non-empty");
        for branch in rest {
            let next_alt = self.buf.label();
            // Push `(R_POS, k=1, next_alt)` onto backtracking stack.
            self.emit_bt_check(3)?;
            self.emit_bt_push(R_POS)?;
            self.emit_bt_push_choice(1, next_alt)?;
            // Try this branch; on failure, backtrack to `self.backtrack_label` (which will
            // unwind any captures set inside this branch and then jump to `next_alt`).
            self.emit_expr(branch, self.backtrack_label)?;
            self.buf.b(join)?;
            // Resume label for the next alternative: pop saved `R_POS`.
            self.buf.bind(next_alt);
            self.emit_bt_pop(R_POS)?;
        }
        self.emit_expr(last, fail)?;
        self.buf.bind(join);
        Ok(())
    }

    fn emit_assertion(&mut self, assertion: Assertion, fail: Label) -> Result<(), JitCompileError> {
        match assertion {
            Assertion::StartText => self.buf.cbz(true, Width::X, R_POS, fail),
            Assertion::EndText => {
                self.buf
                    .put(enc::cmp(Width::X, R_POS, R_END, Shift::Lsl, 0))?;
                self.buf.b_cond(Cond::Ne, fail)
            }
            Assertion::EndTextOrBeforeFinalNewline => {
                let ok = self.buf.label();
                self.buf
                    .put(enc::cmp(Width::X, R_POS, R_END, Shift::Lsl, 0))?;
                self.buf.b_cond(Cond::Eq, ok)?;
                self.buf
                    .put(enc::add_imm(AddSub::Add, Width::X, X0, R_POS, 1, false))?;
                self.buf.put(enc::cmp(Width::X, X0, R_END, Shift::Lsl, 0))?;
                self.buf.b_cond(Cond::Ne, fail)?;
                self.emit_load_unit(X0, R_POS)?;
                self.buf.cmp_imm_any(Width::W, X0, 0x0A, X16)?;
                self.buf.b_cond(Cond::Ne, fail)?;
                self.buf.bind(ok);
                Ok(())
            }
            Assertion::StartLineLf => {
                let ok = self.buf.label();
                self.buf.cbz(false, Width::X, R_POS, ok)?;
                self.buf
                    .put(enc::add_imm(AddSub::Sub, Width::X, X1, R_POS, 1, false))?;
                self.emit_load_unit(X0, X1)?;
                self.buf.cmp_imm_any(Width::W, X0, 0x0A, X16)?;
                self.buf.b_cond(Cond::Ne, fail)?;
                self.buf.bind(ok);
                Ok(())
            }
            Assertion::EndLineLf => {
                let ok = self.buf.label();
                self.buf
                    .put(enc::cmp(Width::X, R_POS, R_END, Shift::Lsl, 0))?;
                self.buf.b_cond(Cond::Hs, ok)?;
                self.emit_load_unit(X0, R_POS)?;
                self.buf.cmp_imm_any(Width::W, X0, 0x0A, X16)?;
                self.buf.b_cond(Cond::Ne, fail)?;
                self.buf.bind(ok);
                Ok(())
            }
            Assertion::StartLineJs => {
                let ok = self.buf.label();
                self.buf.cbz(false, Width::X, R_POS, ok)?;
                self.buf
                    .put(enc::add_imm(AddSub::Sub, Width::X, X1, R_POS, 1, false))?;
                self.emit_load_unit(X0, X1)?;
                self.emit_branch_if_js_line_terminator(X0, ok)?;
                self.buf.b(fail)?;
                self.buf.bind(ok);
                Ok(())
            }
            Assertion::EndLineJs => {
                let ok = self.buf.label();
                self.buf
                    .put(enc::cmp(Width::X, R_POS, R_END, Shift::Lsl, 0))?;
                self.buf.b_cond(Cond::Hs, ok)?;
                self.emit_load_unit(X0, R_POS)?;
                self.emit_branch_if_js_line_terminator(X0, ok)?;
                self.buf.b(fail)?;
                self.buf.bind(ok);
                Ok(())
            }
            Assertion::WordBoundaryAscii
            | Assertion::NotWordBoundaryAscii
            | Assertion::WordBoundaryUnicode
            | Assertion::NotWordBoundaryUnicode
            | Assertion::WordBoundaryJsExtended
            | Assertion::NotWordBoundaryJsExtended => {
                let negated = matches!(
                    assertion,
                    Assertion::NotWordBoundaryAscii
                        | Assertion::NotWordBoundaryUnicode
                        | Assertion::NotWordBoundaryJsExtended
                );
                let unicode_latin1 = matches!(
                    assertion,
                    Assertion::WordBoundaryUnicode | Assertion::NotWordBoundaryUnicode
                );
                let js_ext = matches!(
                    assertion,
                    Assertion::WordBoundaryJsExtended | Assertion::NotWordBoundaryJsExtended
                );
                // X5 = before_is_word (0 or 1), X6 = after_is_word (0 or 1).
                let after_before = self.buf.label();
                self.buf.put(enc::mov(Width::W, X5, Gpr::ZR))?;
                self.buf.cbz(false, Width::X, R_POS, after_before)?;
                self.buf
                    .put(enc::add_imm(AddSub::Sub, Width::X, X1, R_POS, 1, false))?;
                self.emit_load_unit(X0, X1)?;
                self.emit_is_word_into(X5, X0, unicode_latin1, js_ext)?;
                self.buf.bind(after_before);

                let after_after = self.buf.label();
                self.buf.put(enc::mov(Width::W, X6, Gpr::ZR))?;
                self.buf
                    .put(enc::cmp(Width::X, R_POS, R_END, Shift::Lsl, 0))?;
                self.buf.b_cond(Cond::Hs, after_after)?;
                self.emit_load_unit(X0, R_POS)?;
                self.emit_is_word_into(X6, X0, unicode_latin1, js_ext)?;
                self.buf.bind(after_after);

                self.buf.put(enc::cmp(Width::W, X5, X6, Shift::Lsl, 0))?;
                self.buf
                    .b_cond(if negated { Cond::Ne } else { Cond::Eq }, fail)
            }
        }
    }

    fn emit_branch_if_js_line_terminator(
        &mut self,
        ch: Gpr,
        target: Label,
    ) -> Result<(), JitCompileError> {
        self.buf.cmp_imm_any(Width::W, ch, 0x0A, X16)?;
        self.buf.b_cond(Cond::Eq, target)?;
        self.buf.cmp_imm_any(Width::W, ch, 0x0D, X16)?;
        self.buf.b_cond(Cond::Eq, target)?;
        if !matches!(self.width, CharWidth::One) {
            self.buf.sub_imm_any(Width::W, X2, ch, 0x2028, X16)?;
            self.buf.cmp_imm_any(Width::W, X2, 1, X16)?;
            self.buf.b_cond(Cond::Ls, target)?;
        }
        Ok(())
    }

    /// Sets `dst = 1` if `ch` is a word char, else `0`. Clobbers `X2, X3, X16`.
    fn emit_is_word_into(
        &mut self,
        dst: Gpr,
        ch: Gpr,
        unicode_latin1: bool,
        js_ext: bool,
    ) -> Result<(), JitCompileError> {
        let is_yes = self.buf.label();
        let done = self.buf.label();
        self.buf.put(enc::mov(Width::W, dst, Gpr::ZR))?;
        if unicode_latin1 {
            let table_idx = self.unicode_word_table_index();
            self.buf
                .add_imm_any(Width::X, X3, R_TABLES, (table_idx * 32) as u64, X16)?;
            self.buf
                .put(enc::shift_imm(Shift::Lsr, Width::X, X2, ch, 6))?;
            self.buf.put(enc::ldst(
                IntMem::LdrX,
                X2,
                Addr::Index(X3, X2, IndexExt::Lsl, true),
            ))?;
            self.buf
                .put(enc::data_reg(enc::DataReg::Lsr, Width::X, X2, X2, ch))?;
            self.buf
                .put(enc::logical_imm(Logic::And, Width::W, dst, X2, 1))?;
            return Ok(());
        }
        // ASCII word: `0-9`, `A-Z`, `_`, `a-z`
        self.buf
            .sub_imm_any(Width::W, X2, ch, u64::from(b'0'), X16)?;
        self.buf.cmp_imm_any(Width::W, X2, 9, X16)?;
        self.buf.b_cond(Cond::Ls, is_yes)?;
        // `(ch | 0x20) - 'a' <= 25` covers both A-Z and a-z!
        self.buf
            .put(enc::logical_imm(Logic::Orr, Width::W, X2, ch, 0x20))?;
        self.buf
            .sub_imm_any(Width::W, X2, X2, u64::from(b'a'), X16)?;
        self.buf.cmp_imm_any(Width::W, X2, 25, X16)?;
        self.buf.b_cond(Cond::Ls, is_yes)?;
        self.buf.cmp_imm_any(Width::W, ch, u64::from(b'_'), X16)?;
        self.buf.b_cond(Cond::Eq, is_yes)?;
        if js_ext && !matches!(self.width, CharWidth::One) {
            self.buf.cmp_imm_any(Width::W, ch, 0x017F, X16)?;
            self.buf.b_cond(Cond::Eq, is_yes)?;
            self.buf.cmp_imm_any(Width::W, ch, 0x212A, X16)?;
            self.buf.b_cond(Cond::Eq, is_yes)?;
        }
        self.buf.b(done)?;
        self.buf.bind(is_yes);
        self.buf.load_imm(dst, 1)?;
        self.buf.bind(done);
        Ok(())
    }

    /// Emits a specialized tight loop for `RepeatAtom` (`a+`, `[^x]*`, `\d{2,5}`, `.*?`, etc.).
    ///
    /// - Greedy: consumes up to `limit = min(R_END, R_POS + max)` in a zero-allocation tight
    ///   loop; checks `count >= min`; if not possessive and `R_POS > floor`, pushes a single
    ///   O(1)-space backtrack frame `(floor, R_POS, resume_lbl)` instead of one frame per char!
    /// - Lazy: consumes `min` mandatory chars first, then pushes `(limit, R_POS, resume_lbl)`
    ///   which consumes one more char on each backtrack!
    fn emit_repeat_atom(
        &mut self,
        atom: &crate::hir::Atom,
        min: u32,
        max: u32,
        greedy: bool,
        possessive: bool,
        fail: Label,
    ) -> Result<(), JitCompileError> {
        let compiled = lower_atom(atom, self.width, &mut self.tables)?;
        if greedy || possessive {
            // Compute `X4 = min_end = R_POS + min`, check `min_end <= R_END`.
            if min > 0 {
                self.buf
                    .add_imm_any(Width::X, X4, R_POS, u64::from(min), X16)?;
                self.buf.put(enc::cmp(Width::X, X4, R_END, Shift::Lsl, 0))?;
                self.buf.b_cond(Cond::Hi, fail)?;
            } else {
                self.buf.put(enc::mov(Width::X, X4, R_POS))?;
            }
            // Compute `X5 = limit = min(R_END, R_POS + max)`.
            if max == u32::MAX {
                self.buf.put(enc::mov(Width::X, X5, R_END))?;
            } else {
                self.buf
                    .add_imm_any(Width::X, X5, R_POS, u64::from(max), X16)?;
                self.buf.put(enc::cmp(Width::X, X5, R_END, Shift::Lsl, 0))?;
                self.buf.put(enc::cond_select(
                    enc::CondSel::Csel,
                    Width::X,
                    X5,
                    R_END,
                    X5,
                    Cond::Hi,
                ))?;
            }
            // Fast path for `CompiledAtom::Any`: jump straight to `X5`!
            if matches!(compiled, CompiledAtom::Any) {
                self.buf.put(enc::mov(Width::X, R_POS, X5))?;
            } else {
                // On 1-byte inputs, emit a 16-byte AArch64 NEON SIMD skip loop before the scalar
                // tail for `NotExact(delim)` (e.g. `.*`, `[^>]*`, `[^|]*`) and single-range loops!
                if matches!(self.width, CharWidth::One) {
                    self.emit_neon_skip_1b(&compiled, X5)?;
                }
                let scan_loop = self.buf.label();
                let scan_done = self.buf.label();
                self.buf.bind(scan_loop);
                self.buf.put(enc::cmp(Width::X, R_POS, X5, Shift::Lsl, 0))?;
                self.buf.b_cond(Cond::Hs, scan_done)?;
                self.emit_load_unit(X0, R_POS)?;
                self.emit_test_atom(X0, &compiled, scan_done)?;
                self.charge(1)?;
                self.buf
                    .put(enc::add_imm(AddSub::Add, Width::X, R_POS, R_POS, 1, false))?;
                self.buf.b(scan_loop)?;
                self.buf.bind(scan_done);
            }
            // Require `R_POS >= X4` (min satisfied).
            if min > 0 {
                self.buf.put(enc::cmp(Width::X, R_POS, X4, Shift::Lsl, 0))?;
                self.buf.b_cond(Cond::Lo, fail)?;
            }
            // If greedy (not possessive) and `max > min` and `R_POS > X4`, push ONE compact
            // backtrack frame: `(floor = X4, cur_pos = R_POS, resume_lbl)`.
            if !possessive && max > min {
                let cont = self.buf.label();
                let resume = self.buf.label();
                self.buf.put(enc::cmp(Width::X, R_POS, X4, Shift::Lsl, 0))?;
                self.buf.b_cond(Cond::Ls, cont)?;
                self.emit_bt_check(4)?;
                self.emit_bt_push(X4)?;
                self.emit_bt_push(R_POS)?;
                self.emit_bt_push_choice(2, resume)?;
                self.buf.b(cont)?;

                self.buf.bind(resume);
                self.emit_bt_pop(R_POS)?;
                self.emit_bt_pop(X4)?;
                self.buf
                    .put(enc::add_imm(AddSub::Sub, Width::X, R_POS, R_POS, 1, false))?;
                // If `R_POS > X4`, push updated frame again.
                self.buf.put(enc::cmp(Width::X, R_POS, X4, Shift::Lsl, 0))?;
                self.buf.b_cond(Cond::Ls, cont)?;
                self.emit_bt_check(4)?;
                self.emit_bt_push(X4)?;
                self.emit_bt_push(R_POS)?;
                self.emit_bt_push_choice(2, resume)?;

                self.buf.bind(cont);
            }
        } else {
            // Lazy `RepeatAtom`: consume `min` mandatory chars first.
            if min > 0 {
                self.buf
                    .add_imm_any(Width::X, X4, R_POS, u64::from(min), X16)?;
                self.buf.put(enc::cmp(Width::X, X4, R_END, Shift::Lsl, 0))?;
                self.buf.b_cond(Cond::Hi, fail)?;
                if matches!(compiled, CompiledAtom::Any) {
                    self.buf.put(enc::mov(Width::X, R_POS, X4))?;
                } else {
                    let min_loop = self.buf.label();
                    let min_done = self.buf.label();
                    self.buf.bind(min_loop);
                    self.buf.put(enc::cmp(Width::X, R_POS, X4, Shift::Lsl, 0))?;
                    self.buf.b_cond(Cond::Hs, min_done)?;
                    self.emit_load_unit(X0, R_POS)?;
                    self.emit_test_atom(X0, &compiled, fail)?;
                    self.charge(1)?;
                    self.buf
                        .put(enc::add_imm(AddSub::Add, Width::X, R_POS, R_POS, 1, false))?;
                    self.buf.b(min_loop)?;
                    self.buf.bind(min_done);
                }
            }
            if max > min {
                // Compute `X5 = limit = min(R_END, R_POS + (max - min))`.
                if max == u32::MAX {
                    self.buf.put(enc::mov(Width::X, X5, R_END))?;
                } else {
                    self.buf
                        .add_imm_any(Width::X, X5, R_POS, u64::from(max - min), X16)?;
                    self.buf.put(enc::cmp(Width::X, X5, R_END, Shift::Lsl, 0))?;
                    self.buf.put(enc::cond_select(
                        enc::CondSel::Csel,
                        Width::X,
                        X5,
                        R_END,
                        X5,
                        Cond::Hi,
                    ))?;
                }
                let cont = self.buf.label();
                let resume = self.buf.label();
                self.buf.put(enc::cmp(Width::X, R_POS, X5, Shift::Lsl, 0))?;
                self.buf.b_cond(Cond::Hs, cont)?;
                self.emit_bt_check(4)?;
                self.emit_bt_push(X5)?;
                self.emit_bt_push(R_POS)?;
                self.emit_bt_push_choice(2, resume)?;
                self.buf.b(cont)?;

                self.buf.bind(resume);
                self.emit_bt_pop(R_POS)?;
                self.emit_bt_pop(X5)?;
                self.buf.put(enc::cmp(Width::X, R_POS, X5, Shift::Lsl, 0))?;
                self.buf.b_cond(Cond::Hs, self.backtrack_label)?;
                self.emit_load_unit(X0, R_POS)?;
                self.emit_test_atom(X0, &compiled, self.backtrack_label)?;
                self.buf
                    .put(enc::add_imm(AddSub::Add, Width::X, R_POS, R_POS, 1, false))?;
                self.buf.put(enc::cmp(Width::X, R_POS, X5, Shift::Lsl, 0))?;
                self.buf.b_cond(Cond::Hs, cont)?;
                self.emit_bt_check(4)?;
                self.emit_bt_push(X5)?;
                self.emit_bt_push(R_POS)?;
                self.emit_bt_push_choice(2, resume)?;

                self.buf.bind(cont);
            }
        }
        Ok(())
    }

    /// Emits general `Repeat` with frame-allocated `(count, iter_start, saved_btsp)`,
    /// zero-width empty-iteration guard, JS capture clearing, and greedy/lazy/possessive control.
    fn emit_repeat(
        &mut self,
        body: &Expr,
        min: u32,
        max: u32,
        greedy: bool,
        possessive: bool,
        clear_first: usize,
        clear_end: usize,
    ) -> Result<(), JitCompileError> {
        let count_slot = self.alloc_slot();
        let start_slot = self.alloc_slot();
        let save_bt_slot = self.alloc_slot();

        let head = self.buf.label();
        let run_body = self.buf.label();
        let exit = self.buf.label();
        let resume_exit = self.buf.label();
        let resume_body = self.buf.label();

        // Save initial `R_BTSP` for possessive commit across whole repeat, and init `count = 0`.
        if possessive {
            self.emit_store_slot_undo(R_BTSP, save_bt_slot)?;
        }
        self.buf.put(enc::mov(Width::X, X0, Gpr::ZR))?;
        self.emit_store_slot_undo(X0, count_slot)?;

        self.buf.bind(head);
        // Step budget check on every repeat loop iteration (prevents infinite loops / enables polling).
        self.buf.put(enc::add_imm(
            AddSub::Subs,
            Width::X,
            R_BUDGET,
            R_BUDGET,
            1,
            false,
        ))?;
        self.buf.b_cond(Cond::Le, self.bail_label)?;

        self.emit_load_slot(X4, count_slot)?; // X4 = count
        // If `count < min`: mandatory body iteration.
        if min > 0 {
            let not_min = self.buf.label();
            self.buf.cmp_imm_any(Width::X, X4, u64::from(min), X16)?;
            self.buf.b_cond(Cond::Hs, not_min)?;
            if possessive {
                self.emit_store_slot_undo(R_BTSP, save_bt_slot)?;
            }
            self.buf.b(run_body)?;
            self.buf.bind(not_min);
        }
        // If `count >= max`: exit loop.
        if max != u32::MAX {
            self.buf.cmp_imm_any(Width::X, X4, u64::from(max), X16)?;
            self.buf.b_cond(Cond::Hs, exit)?;
        }
        // Optional iteration: push choice point depending on greedy/lazy/possessive.
        if possessive {
            // Save `R_BTSP` BEFORE pushing the per-iteration exit choice so that when `body`
            // succeeds, committing choice points back to `save_bt_slot` ALSO commits the exit
            // choice (making the repeat truly possessive: once an iteration succeeds it never
            // gives it back, while if `body` fails on iteration k+1 we backtrack cleanly to `exit`!).
            self.emit_store_slot_undo(R_BTSP, save_bt_slot)?;
            self.emit_bt_check(3)?;
            self.emit_bt_push(R_POS)?;
            self.emit_bt_push_choice(1, resume_exit)?;
            self.buf.b(run_body)?;
        } else if greedy {
            // Try `body` first; backtrack falls back to `exit` at current `R_POS`.
            self.emit_bt_check(3)?;
            self.emit_bt_push(R_POS)?;
            self.emit_bt_push_choice(1, resume_exit)?;
            self.buf.b(run_body)?;
        } else {
            // Lazy: try `exit` first; backtrack restores `(count, R_POS)` and runs `body`.
            self.emit_bt_check(4)?;
            self.emit_bt_push(X4)?;
            self.emit_bt_push(R_POS)?;
            self.emit_bt_push_choice(2, resume_body)?;
            self.buf.b(exit)?;
        }

        // Lazy resume target: restore `R_POS` and `count`, then run body.
        self.buf.bind(resume_body);
        self.emit_bt_pop(R_POS)?;
        self.emit_bt_pop(X4)?;
        self.emit_store_slot_undo(X4, count_slot)?;

        // Run one iteration of `body`.
        self.buf.bind(run_body);
        // Save iteration start position for zero-width repeat check (with undo for nested repeats).
        self.emit_store_slot_undo(R_POS, start_slot)?;
        // JS dialect clears enclosed captures on every iteration before executing body.
        if clear_first < clear_end {
            self.buf.load_imm(X5, UNSET as u64)?;
            for group in clear_first..clear_end {
                self.emit_set_capture(group * 2, X5)?;
                self.emit_set_capture(group * 2 + 1, X5)?;
            }
        }
        // Backtracking into an earlier iteration restores that iteration's count and start slots.
        self.emit_expr(body, self.backtrack_label)?;

        self.emit_load_slot(X4, count_slot)?;
        self.emit_load_slot(X5, start_slot)?; // X5 = iter_start
        let after_zw = self.buf.label();
        match self.dialect {
            crate::hir::Dialect::JavaScript => {
                // JS: ANY optional iteration (`count >= min`) that consumes nothing FAILS (backtracks).
                self.buf.cmp_imm_any(Width::X, X4, u64::from(min), X16)?;
                self.buf.b_cond(Cond::Lo, after_zw)?;
                self.buf.put(enc::cmp(Width::X, R_POS, X5, Shift::Lsl, 0))?;
                self.buf.b_cond(Cond::Ne, after_zw)?;
                self.buf.b(self.backtrack_label)?;
            }
            crate::hir::Dialect::Python | crate::hir::Dialect::Rust => {
                // Python/Rust: `count < min` mandatory runs freely; the FIRST optional iteration
                // (`count == min`) is allowed to match empty once (CPython `last_ptr` semantics);
                // if an optional iteration matched empty (`count >= min && R_POS == iter_start`),
                // it finishes the repeat (commits possessive if set, exits without looping again).
                self.buf.cmp_imm_any(Width::X, X4, u64::from(min), X16)?;
                self.buf.b_cond(Cond::Lo, after_zw)?;
                self.buf.put(enc::cmp(Width::X, R_POS, X5, Shift::Lsl, 0))?;
                self.buf.b_cond(Cond::Ne, after_zw)?;
                if possessive {
                    self.emit_load_slot(X7, save_bt_slot)?;
                    self.emit_commit_choice_points(X7)?;
                }
                self.buf.b(exit)?;
            }
        }
        self.buf.bind(after_zw);

        // If possessive, commit choice points pushed inside this iteration (keep undo records!).
        if possessive {
            self.emit_load_slot(X7, save_bt_slot)?;
            self.emit_commit_choice_points(X7)?;
        }

        // Increment `count_slot` (with undo) and loop back to `head`.
        self.buf
            .put(enc::add_imm(AddSub::Add, Width::X, X4, X4, 1, false))?;
        self.emit_store_slot_undo(X4, count_slot)?;
        self.buf.b(head)?;

        // Greedy / possessive resume target: restore `R_POS` and proceed to `exit`.
        self.buf.bind(resume_exit);
        self.emit_bt_pop(R_POS)?;

        self.buf.bind(exit);
        Ok(())
    }

    fn emit_atomic(&mut self, body: &Expr, fail: Label) -> Result<(), JitCompileError> {
        let save_bt_slot = self.alloc_slot();
        self.emit_store_slot_undo(R_BTSP, save_bt_slot)?;
        self.emit_expr(body, fail)?;
        self.emit_load_slot(X7, save_bt_slot)?;
        self.emit_commit_choice_points(X7)
    }

    fn emit_look(
        &mut self,
        body: &Expr,
        behind: bool,
        negative: bool,
        fixed_back: Option<usize>,
        fail: Label,
    ) -> Result<(), JitCompileError> {
        let save_pos_slot = self.alloc_slot();
        let save_bt_slot = self.alloc_slot();
        let body_failed = self.buf.label();
        let done = self.buf.label();

        // Check lookbehind bounds first (`pos >= back`).
        if behind {
            let back =
                fixed_back.ok_or(JitCompileError::Unsupported("variable-width lookbehind"))?;
            if back > 0 {
                self.buf.cmp_imm_any(Width::X, R_POS, back as u64, X16)?;
                if negative {
                    // Cannot step back -> negative lookbehind trivially succeeds!
                    self.buf.b_cond(Cond::Lo, done)?;
                } else {
                    self.buf.b_cond(Cond::Lo, fail)?;
                }
            }
        }

        // Save current `R_POS` and `R_BTSP` on the frame (with undo for nested looks) AND push a
        // catch frame on the backtrack stack so if `body` fails, control lands on `body_failed`!
        self.emit_store_slot_undo(R_POS, save_pos_slot)?;
        self.emit_store_slot_undo(R_BTSP, save_bt_slot)?;
        self.emit_bt_check(2)?;
        self.emit_bt_push_choice(0, body_failed)?;

        if behind
            && let Some(back) = fixed_back
            && back > 0
        {
            self.buf
                .sub_imm_any(Width::X, R_POS, R_POS, back as u64, X16)?;
        }

        // Execute lookaround body.
        self.emit_expr(body, self.backtrack_label)?;

        // Body SUCCEEDED!
        self.emit_load_slot(R_POS, save_pos_slot)?;
        self.emit_load_slot(X7, save_bt_slot)?;
        if negative {
            // Negative lookaround failed because body matched: unwind ALL undos/choices back to
            // `X7` (which also pops our `body_failed` catch frame) and backtrack!
            self.emit_unwind_to(X7)?;
            self.buf.b(self.backtrack_label)?;
        } else {
            // Positive lookaround succeeded: commit choice points above `X7` (including our catch
            // frame!) while keeping capture/lastindex undo records so outer backtracks undo them!
            self.emit_commit_choice_points(X7)?;
            self.buf.b(done)?;
        }

        // Body FAILED (backtracking popped our `body_failed` catch frame, so `R_BTSP == saved_btsp`,
        // and all captures inside `body` were already undone!).
        self.buf.bind(body_failed);
        self.emit_load_slot(R_POS, save_pos_slot)?;
        if !negative {
            // Positive lookaround failed -> backtrack outer matcher!
            self.buf.b(self.backtrack_label)?;
        }

        self.buf.bind(done);
        Ok(())
    }

    fn emit_backref(
        &mut self,
        groups: &[usize],
        fold: CaseFold,
        fail: Label,
    ) -> Result<(), JitCompileError> {
        // Find first participating group in `groups`: `start != UNSET && end != UNSET && start <= end`.
        let found = self.buf.label();
        let done = self.buf.label();
        for &g in groups {
            let next_g = self.buf.label();
            let off_s = (g * 2 * 8) as i64;
            let off_e = ((g * 2 + 1) * 8) as i64;
            self.buf
                .put(enc::ldst(IntMem::LdrX, X4, Addr::Scaled(R_CAPS, off_s)))?;
            self.buf
                .put(enc::ldst(IntMem::LdrX, X5, Addr::Scaled(R_CAPS, off_e)))?;
            self.buf.put(enc::cmn_imm(Width::X, X4, 1, false))?;
            self.buf.b_cond(Cond::Eq, next_g)?;
            self.buf.put(enc::cmn_imm(Width::X, X5, 1, false))?;
            self.buf.b_cond(Cond::Eq, next_g)?;
            self.buf.put(enc::cmp(Width::X, X4, X5, Shift::Lsl, 0))?;
            self.buf.b_cond(Cond::Ls, found)?;
            self.buf.bind(next_g);
        }
        // No group participated: JS matches empty string; Python/Rust fail!
        match self.dialect {
            crate::hir::Dialect::JavaScript => self.buf.b(done)?,
            crate::hir::Dialect::Python | crate::hir::Dialect::Rust => self.buf.b(fail)?,
        }

        // `X4 = cap_start`, `X5 = cap_end`. Length `X6 = X5 - X4`.
        self.buf.bind(found);
        self.buf.put(enc::add_shifted(
            AddSub::Sub,
            Width::X,
            X6,
            X5,
            X4,
            Shift::Lsl,
            0,
        ))?;
        // Check `R_END - R_POS >= X6`.
        self.buf.put(enc::add_shifted(
            AddSub::Sub,
            Width::X,
            X7,
            R_END,
            R_POS,
            Shift::Lsl,
            0,
        ))?;
        self.buf.put(enc::cmp(Width::X, X7, X6, Shift::Lsl, 0))?;
        self.buf.b_cond(Cond::Lo, fail)?;

        // Compare `X6` units starting at `X4` and `R_POS`.
        let cmp_loop = self.buf.label();
        let cmp_ok = self.buf.label();
        self.buf.put(enc::mov(Width::X, X7, R_POS))?;
        self.buf.bind(cmp_loop);
        self.buf.cbz(false, Width::X, X6, cmp_ok)?;
        self.charge(1)?;
        self.emit_load_unit(X0, X4)?;
        self.emit_load_unit(X1, X7)?;
        if matches!(fold, CaseFold::Ascii) {
            // Fold ASCII A-Z -> a-z on both X0 and X1.
            for reg in [X0, X1] {
                let no_fold = self.buf.label();
                self.buf
                    .sub_imm_any(Width::W, X2, reg, u64::from(b'A'), X16)?;
                self.buf.cmp_imm_any(Width::W, X2, 25, X16)?;
                self.buf.b_cond(Cond::Hi, no_fold)?;
                self.buf
                    .put(enc::add_imm(AddSub::Add, Width::W, reg, reg, 32, false))?;
                self.buf.bind(no_fold);
            }
        }
        self.buf.put(enc::cmp(Width::W, X0, X1, Shift::Lsl, 0))?;
        self.buf.b_cond(Cond::Ne, fail)?;
        self.buf
            .put(enc::add_imm(AddSub::Add, Width::X, X4, X4, 1, false))?;
        self.buf
            .put(enc::add_imm(AddSub::Add, Width::X, X7, X7, 1, false))?;
        self.buf
            .put(enc::add_imm(AddSub::Sub, Width::X, X6, X6, 1, false))?;
        self.buf.b(cmp_loop)?;

        self.buf.bind(cmp_ok);
        self.buf.put(enc::mov(Width::X, R_POS, X7))?;
        self.buf.bind(done);
        Ok(())
    }

    fn emit_group_exists(
        &mut self,
        group: usize,
        yes: &Expr,
        no: &Expr,
        fail: Label,
    ) -> Result<(), JitCompileError> {
        let off_start = (group * 2 * 8) as i64;
        let off_end = ((group * 2 + 1) * 8) as i64;
        let take_no = self.buf.label();
        let done = self.buf.label();
        self.buf
            .put(enc::ldst(IntMem::LdrX, X0, Addr::Scaled(R_CAPS, off_start)))?;
        self.buf
            .put(enc::ldst(IntMem::LdrX, X1, Addr::Scaled(R_CAPS, off_end)))?;
        // Check `start != UNSET && end != UNSET && start <= end` (since UNSET == u64::MAX,
        // `cmn x0, #1; b.eq take_no; cmn x1, #1; b.eq take_no; cmp x0, x1; b.hi take_no`).
        self.buf.put(enc::cmn_imm(Width::X, X0, 1, false))?;
        self.buf.b_cond(Cond::Eq, take_no)?;
        self.buf.put(enc::cmn_imm(Width::X, X1, 1, false))?;
        self.buf.b_cond(Cond::Eq, take_no)?;
        self.buf.put(enc::cmp(Width::X, X0, X1, Shift::Lsl, 0))?;
        self.buf.b_cond(Cond::Hi, take_no)?;
        self.emit_expr(yes, fail)?;
        self.buf.b(done)?;
        self.buf.bind(take_no);
        self.emit_expr(no, fail)?;
        self.buf.bind(done);
        Ok(())
    }
}

// ============================================================================
// Part 2: Native Lazy-DFA Scan Kernel Compiler (AArch64)
// ============================================================================

/// Compiles a [`DfaSnapshot`] into a standalone `AArch64` scan function with signature
/// `extern "C" fn(ptr: *const u8, end: *const u8, state: i32, out_state: *mut i32) -> isize`.
///
/// Register assignment (all caller-saved — ZERO prologue/epilogue stack spills!):
/// - `x0`: `cur: *const u8` (current byte pointer)
/// - `x1`: `end: *const u8` (exclusive end pointer)
/// - `x2`: `state: i32` (current state ID)
/// - `x3`: `out_state: *mut i32`
/// - `x4`: `base: *const u8` (initial `ptr`, to compute returned offset `cur - base`)
/// - `x5`: loaded byte `c`
/// - `x6`, `x7`, `x9`: scratch
pub fn compile_dfa_kernel(snapshot: &DfaSnapshot) -> Result<Vec<u8>, JitCompileError> {
    if snapshot.num_states == 0 {
        return Err(JitCompileError::Unsupported("empty DFA snapshot"));
    }
    let mut buf = A64Buf::new();
    let n = snapshot.num_states;
    let mut state_labels = Vec::with_capacity(n);
    for _ in 0..n {
        state_labels.push(buf.label());
    }
    let yield_exit = buf.label();
    let dead_exit = buf.label();
    let hit_exit = buf.label();

    // Save `base = ptr` in x4.
    buf.put(enc::mov(Width::X, X4, X0))?;

    // Dispatch on initial `state` (0..n): binary/jump dispatch via `adr` + `br` or compare chain.
    // For small n (<= 128), emit a compact jump table right after the dispatch header!
    let table_lbl = buf.label();
    buf.cmp_imm_any(Width::W, X2, n as u64, X16)?;
    buf.b_cond(Cond::Hs, yield_exit)?;
    buf.adr(X6, table_lbl)?;
    // Each jump-table entry is a single 4-byte `b state_k` instruction!
    // `x6 = table_lbl + state * 4; br x6`
    buf.put(enc::add_shifted(
        AddSub::Add,
        Width::X,
        X6,
        X6,
        X2,
        Shift::Lsl,
        2,
    ))?;
    buf.put(enc::branch_reg(BranchReg::Br, X6))?;

    buf.bind(table_lbl);
    for &lbl in &state_labels {
        buf.b(lbl)?;
    }

    // Emit each state's tight loop.
    for (state_idx, groups) in snapshot.rows.iter().enumerate() {
        let my_lbl = state_labels[state_idx];
        buf.bind(my_lbl);

        // pi-style SIMD self-loop skip: if this state loops back to itself on a huge range
        // (everything except 1 byte, or a single contiguous range), skip 16 bytes/iteration
        // with AArch64 NEON before falling into the scalar loop!
        if let Some((_, stay_ranges)) = groups.iter().find(|&&(a, _)| a == state_idx as i32) {
            emit_dfa_neon_self_skip(&mut buf, stay_ranges)?;
        }

        // Find the group with the most ranges to be the implicit fallthrough default!
        let mut fallback_idx = 0usize;
        let mut max_ranges = 0usize;
        for (i, (_, ranges)) in groups.iter().enumerate() {
            if ranges.len() >= max_ranges {
                max_ranges = ranges.len();
                fallback_idx = i;
            }
        }
        let fallback_action = groups
            .get(fallback_idx)
            .map_or(TRANS_UNCOMPUTED, |&(a, _)| a);

        // Bounds check: if `cur >= end`, yield with `state = state_idx`.
        let eof_lbl = buf.label();
        buf.put(enc::cmp(Width::X, X0, X1, Shift::Lsl, 0))?;
        buf.b_cond(Cond::Hs, eof_lbl)?;

        // Load byte `w5 = *cur`.
        buf.put(enc::ldst(IntMem::Ldrb, X5, Addr::Scaled(X0, 0)))?;

        // Test all non-fallback groups; self-loop is already sorted first!
        for (i, &(action, ref ranges)) in groups.iter().enumerate() {
            if i == fallback_idx || ranges.is_empty() {
                continue;
            }
            let act_lbl = buf.label();
            let next_group = buf.label();
            for &(lo, hi) in ranges {
                if lo == hi {
                    buf.cmp_imm_any(Width::W, X5, u64::from(lo), X16)?;
                    buf.b_cond(Cond::Eq, act_lbl)?;
                } else if lo == 0 {
                    buf.cmp_imm_any(Width::W, X5, u64::from(hi), X16)?;
                    buf.b_cond(Cond::Ls, act_lbl)?;
                } else {
                    buf.sub_imm_any(Width::W, X6, X5, u64::from(lo), X16)?;
                    buf.cmp_imm_any(Width::W, X6, u64::from(hi - lo), X16)?;
                    buf.b_cond(Cond::Ls, act_lbl)?;
                }
            }
            buf.b(next_group)?;
            buf.bind(act_lbl);
            emit_dfa_action(
                &mut buf,
                state_idx as i32,
                action,
                &state_labels,
                yield_exit,
                dead_exit,
                hit_exit,
            )?;
            buf.bind(next_group);
        }

        // Fallback action.
        emit_dfa_action(
            &mut buf,
            state_idx as i32,
            fallback_action,
            &state_labels,
            yield_exit,
            dead_exit,
            hit_exit,
        )?;

        // EOF exit for this state.
        buf.bind(eof_lbl);
        buf.load_imm(X2, state_idx as u64)?;
        buf.b(yield_exit)?;
    }

    // Shared exits:
    // `hit_exit`: return `cur - base` (>= 0).
    buf.bind(hit_exit);
    buf.put(enc::add_shifted(
        AddSub::Sub,
        Width::X,
        X0,
        X0,
        X4,
        Shift::Lsl,
        0,
    ))?;
    buf.put(enc::branch_reg(BranchReg::Ret, LR))?;

    // `dead_exit`: `*out_state = TRANS_DEAD`, return `!(cur - base)`.
    buf.bind(dead_exit);
    buf.load_imm(X2, (TRANS_DEAD as i64) as u64)?;
    // fall through to `yield_exit`.

    // `yield_exit`: `*out_state = w2`, return `!(cur - base)` (< 0).
    buf.bind(yield_exit);
    buf.put(enc::ldst(IntMem::StrW, X2, Addr::Scaled(X3, 0)))?;
    buf.put(enc::add_shifted(
        AddSub::Sub,
        Width::X,
        X0,
        X0,
        X4,
        Shift::Lsl,
        0,
    ))?;
    buf.put(enc::mvn(Width::X, X0, X0, Shift::Lsl, 0))?;
    buf.put(enc::branch_reg(BranchReg::Ret, LR))?;

    buf.finish()
}

/// Emits a 16-byte NEON vector self-loop skip for a DFA state (advances `X0` towards `X1`).
/// Supports:
/// - Stay on all bytes except a single byte `d` (`[(0, d-1), (d+1, 255)]` etc.)
/// - Stay on a single byte `c` (`[(c, c)]`)
/// - Stay on a single contiguous byte range `[(lo, hi)]`
fn emit_dfa_neon_self_skip(buf: &mut A64Buf, stay: &[(u8, u8)]) -> Result<(), JitCompileError> {
    enum SkipKind {
        NotByte(u8),
        Byte(u8),
        Range { lo: u8, span: u8 },
    }
    let kind = match stay {
        [(0, 255)] => {
            // Unconditional self-loop on all bytes: jump straight to `end`!
            buf.put(enc::mov(Width::X, X0, X1))?;
            return Ok(());
        }
        [(1, 255)] => SkipKind::NotByte(0),
        [(0, 254)] => SkipKind::NotByte(255),
        [(0, a), (b, 255)] if u16::from(*a) + 2 == u16::from(*b) => SkipKind::NotByte(*a + 1),
        [(lo, hi)] if lo == hi => SkipKind::Byte(*lo),
        [(lo, hi)] => SkipKind::Range {
            lo: *lo,
            span: hi - lo,
        },
        _ => return Ok(()),
    };

    let vec_loop = buf.label();
    let vec_done = buf.label();

    // Need at least 16 bytes remaining (`X1 - X0 >= 16`).
    buf.put(enc::add_shifted(
        AddSub::Sub,
        Width::X,
        X6,
        X1,
        X0,
        Shift::Lsl,
        0,
    ))?;
    buf.cmp_imm_any(Width::X, X6, 16, X16)?;
    buf.b_cond(Cond::Lo, vec_done)?;

    // `X7 = X1 - 16`.
    buf.put(enc::add_imm(AddSub::Sub, Width::X, X7, X1, 16, false))?;
    match kind {
        SkipKind::NotByte(d) | SkipKind::Byte(d) => {
            buf.load_imm(X6, u64::from(d))?;
            buf.put(enc::encode!(
                simd_dp::asimdins,
                DUP_asimdins_DR_r(1, 1, X6.code(), 1)
            ))?;
        }
        SkipKind::Range { lo, span } => {
            buf.load_imm(X6, u64::from(lo))?;
            buf.put(enc::encode!(
                simd_dp::asimdins,
                DUP_asimdins_DR_r(1, 1, X6.code(), 1)
            ))?;
            buf.load_imm(X6, u64::from(span))?;
            buf.put(enc::encode!(
                simd_dp::asimdins,
                DUP_asimdins_DR_r(1, 1, X6.code(), 2)
            ))?;
        }
    }

    buf.bind(vec_loop);
    buf.put(enc::encode!(
        ldst::ldst_pos,
        LDR_Q_ldst_pos(0, X0.code(), 0)
    ))?;
    match kind {
        SkipKind::NotByte(_) => {
            buf.put(enc::encode!(
                simd_dp::asimdsame,
                CMEQ_asimdsame_only(1, 0, 1, 0, 0)
            ))?;
            buf.put(enc::encode!(
                simd_dp::asimdall,
                UMAXV_asimdall_only(1, 0, 0, 0)
            ))?;
            buf.put(enc::umov_b0(X6, enc::Fpr::d(0).expect("v0")))?;
            buf.cbz(true, Width::W, X6, vec_done)?;
        }
        SkipKind::Byte(_) => {
            buf.put(enc::encode!(
                simd_dp::asimdsame,
                CMEQ_asimdsame_only(1, 0, 1, 0, 0)
            ))?;
            buf.put(enc::encode!(
                simd_dp::asimdall,
                UMINV_asimdall_only(1, 0, 0, 0)
            ))?;
            buf.put(enc::umov_b0(X6, enc::Fpr::d(0).expect("v0")))?;
            buf.cbz(false, Width::W, X6, vec_done)?;
        }
        SkipKind::Range { .. } => {
            buf.put(enc::encode!(
                simd_dp::asimdsame,
                SUB_asimdsame_only(1, 0, 1, 0, 0)
            ))?;
            buf.put(enc::encode!(
                simd_dp::asimdsame,
                CMHI_asimdsame_only(1, 0, 2, 0, 0)
            ))?;
            buf.put(enc::encode!(
                simd_dp::asimdall,
                UMAXV_asimdall_only(1, 0, 0, 0)
            ))?;
            buf.put(enc::umov_b0(X6, enc::Fpr::d(0).expect("v0")))?;
            buf.cbz(true, Width::W, X6, vec_done)?;
        }
    }
    buf.put(enc::add_imm(AddSub::Add, Width::X, X0, X0, 16, false))?;
    buf.put(enc::cmp(Width::X, X0, X7, Shift::Lsl, 0))?;
    buf.b_cond(Cond::Ls, vec_loop)?;

    buf.bind(vec_done);
    Ok(())
}

fn emit_dfa_action(
    buf: &mut A64Buf,
    current_state: i32,
    action: i32,
    state_labels: &[Label],
    yield_exit: Label,
    dead_exit: Label,
    hit_exit: Label,
) -> Result<(), JitCompileError> {
    if action == DFA_HIT {
        buf.b(hit_exit)
    } else if action == TRANS_DEAD {
        buf.b(dead_exit)
    } else if action == TRANS_UNCOMPUTED {
        buf.load_imm(X2, current_state as u64)?;
        buf.b(yield_exit)
    } else {
        buf.put(enc::add_imm(AddSub::Add, Width::X, X0, X0, 1, false))?;
        buf.b(state_labels[action as usize])
    }
}
