//! x86-64 (`amd64`) JIT backends for both:
//! 1. Backtracking regex matcher ([`compile_matcher`]) — System V AMD64 ABI, semantic mirror of
//!    [`crate::jit::arm64::compile_matcher`]
//! 2. Lazy-DFA native scan kernel ([`compile_dfa_kernel`]) — System V AMD64 ABI, zero-spill
//!    caller-saved scan loop
//!
//! Uses `crates/isa::x64::Emitter` wrapped in a forward-emission buffer (`X64Buf`).
//!
//! ## Backtracking Matcher Register Allocation (System V AMD64)
//!
//! Callee-saved registers preserved across entry/exit:
//! `rbx`, `rbp`, `r12`, `r13`, `r14`, `r15` (all 6).
//!
//! Because the compiled matcher makes no external calls during execution, all 15 allocatable
//! GPRs are available inside the function body:
//!
//! Dedicated matcher state registers:
//! - `r12`: `ctx: *mut JitContext`
//! - `r13`: `subject: *const u8` (unit 0)
//! - `r14`: `pos: usize` (current subject index in code units)
//! - `r15`: `end: usize` (subject exclusive end index in code units)
//! - `rbx`: `bt_sp: *mut u64` (top of backtracking stack; grows upward from `ctx.stack_base`)
//! - `rbp`: `captures: *mut usize` (`ctx.captures`)
//! - `r8`:  `attempt_start: usize` (current outer search start index)
//! - `r9`:  `budget: i64` (remaining backtrack/loop steps; `<= 0` -> `Bail`)
//! - `r10`: `tables: *const u64` (`ctx.tables`)
//!
//! Scratch / temporaries:
//! - `rax`, `rcx`, `rdx`, `rsi`, `rdi`, `r11`.
//!
//! Fixed native stack frame layout (16-byte aligned after prologue):
//! - `[rsp + 0]`: `lastindex: u32` (for Python `track_lastindex`)
//! - `[rsp + 8 + slot * 8]`: compile-time frame slots for `Repeat`, `Atomic`, and `Look`
//!
//! ## Backtracking Stack Frame Protocol
//!
//! Identical self-describing tagged protocol to AArch64:
//! - Choice point: `[payload_0, ..., payload_{k-1}, k, code_addr]` where every resume label
//!   is 2-byte aligned before binding so `code_addr & 1 == 0`.
//! - Capture undo: `[old_val, (slot << 2) | 1]`.
//! - Lastindex undo: `[(old_lastindex << 3) | 3]`.
//! - Frame slot undo: `[old_val, (frame_off << 3) | 7]`.

use isa::x64::{Alu, Cond, EmitError, Emitter, Ext, Fixup, Gpr, Mem, RegMem, Scale, Shift, Width, forms};

use crate::analysis;
use crate::charset::CaseFold;
use crate::dfa::{DFA_HIT, DfaSnapshot, TRANS_DEAD, TRANS_UNCOMPUTED};
use crate::hir::{Assertion, Dialect, Expr, Hir, UNSET};
use crate::jit::{
    CharWidth, CompiledAtom, CompiledMatchArtifact, JitCompileError, JitContext, JitStatus,
    TargetArch, latin1_unicode_word_mask, lower_atom,
};

// Dedicated matcher registers:
const R_CTX: Gpr = Gpr::R12;
const R_SUBJ: Gpr = Gpr::R13;
const R_POS: Gpr = Gpr::R14;
const R_END: Gpr = Gpr::R15;
const R_BTSP: Gpr = Gpr::RBX;
const R_CAPS: Gpr = Gpr::RBP;
const R_START: Gpr = Gpr::R8;
const R_BUDGET: Gpr = Gpr::R9;
const R_TABLES: Gpr = Gpr::R10;

/// Fixed local stack slot holding `lastindex: u32`.
const SLOT_LASTIDX: i32 = 0;

/// Scratch buffer size for encoding a single x86-64 instruction (max length is 15 bytes).
const SCRATCH_BYTES: usize = 32;

/// A forward-referenced code label inside [`X64Buf`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Label(usize);

/// A `rel32` displacement to patch once all labels are bound.
#[derive(Clone, Copy, Debug)]
struct X64Fixup {
    field: usize,
    end: usize,
    label: Label,
    must_align2: bool,
}

struct Encoded {
    bytes: [u8; SCRATCH_BYTES],
    start: usize,
}

impl Encoded {
    fn code(&self) -> &[u8] {
        &self.bytes[self.start..]
    }
}

fn encode<R>(end: u64, f: impl FnOnce(&mut Emitter<'_>) -> R) -> (R, Encoded) {
    let mut bytes = [0u8; SCRATCH_BYTES];
    let mut emitter = Emitter::new(&mut bytes, end.wrapping_sub(SCRATCH_BYTES as u64));
    let value = f(&mut emitter);
    let start = emitter
        .finish()
        .expect("x64 instruction exceeds the scratch buffer");
    (value, Encoded { bytes, start })
}

/// Minimal forward x86-64 assembler built directly over `isa::x64::Emitter`.
struct X64Buf {
    bytes: Vec<u8>,
    labels: Vec<Option<usize>>,
    fixups: Vec<X64Fixup>,
}

impl X64Buf {
    fn new() -> Self {
        Self {
            bytes: Vec::with_capacity(512),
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
        self.labels[label.0] = Some(self.bytes.len());
    }

    /// Binds `label` at an even byte offset (emitting a 1-byte `nop` if needed) so that
    /// choice-point resume addresses always have bit 0 == 0.
    fn bind_aligned2(&mut self, label: Label) {
        if (self.bytes.len() & 1) != 0 {
            self.emit(|e| e.nop(1));
        }
        self.bind(label);
    }

    fn label_pos(&self, label: Label) -> Option<usize> {
        self.labels.get(label.0).copied().flatten()
    }

    fn emit(&mut self, f: impl FnOnce(&mut Emitter<'_>)) {
        let ((), encoded) = encode(0, f);
        self.bytes.extend_from_slice(encoded.code());
    }

    fn emit_ending_at(
        &mut self,
        end: usize,
        f: impl FnOnce(&mut Emitter<'_>) -> Result<(), EmitError>,
    ) -> Result<(), JitCompileError> {
        let (res, encoded) = encode(end as u64, f);
        res.map_err(|e| match e {
            EmitError::OutOfRange => JitCompileError::CodeTooLarge,
            EmitError::Full => JitCompileError::Encode("x64 emitter buffer full".into()),
        })?;
        debug_assert_eq!(self.bytes.len() + encoded.code().len(), end);
        self.bytes.extend_from_slice(encoded.code());
        Ok(())
    }

    fn emit_rel32(&mut self, label: Label, f: impl FnOnce(&mut Emitter<'_>) -> Fixup) {
        let (fixup, encoded) = encode(0, f);
        let start = self.bytes.len();
        let field = start + (fixup.field() - encoded.start);
        self.bytes.extend_from_slice(encoded.code());
        self.fixups.push(X64Fixup {
            field,
            end: field + 4,
            label,
            must_align2: false,
        });
    }

    fn jmp(&mut self, label: Label) -> Result<(), JitCompileError> {
        let start = self.bytes.len();
        match self.label_pos(label) {
            Some(target) if i8::try_from(target as i64 - (start as i64 + 2)).is_ok() => {
                self.emit_ending_at(start + 2, |e| e.jmp(target as u64))
            }
            Some(target) => self.emit_ending_at(start + 5, |e| e.jmp32(target as u64)),
            None => {
                self.emit_rel32(label, |e| e.jmp32_fixup());
                Ok(())
            }
        }
    }

    fn jcc(&mut self, cond: Cond, label: Label) -> Result<(), JitCompileError> {
        let start = self.bytes.len();
        match self.label_pos(label) {
            Some(target) if i8::try_from(target as i64 - (start as i64 + 2)).is_ok() => {
                self.emit_ending_at(start + 2, |e| e.jcc(cond, target as u64))
            }
            Some(target) => self.emit_ending_at(start + 6, |e| e.jcc32(cond, target as u64)),
            None => {
                self.emit_rel32(label, |e| e.jcc32_fixup(cond));
                Ok(())
            }
        }
    }

    fn lea_rip_label(&mut self, dst: Gpr, label: Label, must_align2: bool) {
        self.emit(|e| e.lea(Width::W64, dst, Mem::rip(0)));
        // LEA has no trailing immediate: its disp32 is the last four bytes.
        let end = self.bytes.len();
        self.fixups.push(X64Fixup { field: end - 4, end, label, must_align2 });
    }

    fn cmp_imm_u32(&mut self, reg: Gpr, imm: u32) {
        self.emit(|e| e.alu_ri(Alu::Cmp, Width::W32, reg, imm as i32));
    }

    fn branch_in_range(
        &mut self,
        ch: Gpr,
        scratch: Gpr,
        lo: u32,
        hi: u32,
        hit: Label,
    ) -> Result<(), JitCompileError> {
        if lo == hi {
            self.cmp_imm_u32(ch, lo);
            return self.jcc(Cond::E, hit);
        }
        if lo == 0 {
            self.cmp_imm_u32(ch, hi);
        } else {
            self.emit(|e| e.lea(Width::W32, scratch, Mem::base(ch, (lo as i32).wrapping_neg())));
            self.cmp_imm_u32(scratch, hi - lo);
        }
        self.jcc(Cond::Be, hit)
    }

    fn cmp_imm_u64(&mut self, reg: Gpr, imm: u64, scratch: Gpr) {
        if let Ok(imm32) = i32::try_from(imm) {
            self.emit(|e| e.alu_ri(Alu::Cmp, Width::W64, reg, imm32));
        } else {
            self.emit(|e| e.load_imm(scratch, imm, false));
            self.emit(|e| e.alu_rr(Alu::Cmp, Width::W64, reg, scratch));
        }
    }

    fn add_imm_u64(&mut self, reg: Gpr, imm: u64, scratch: Gpr) {
        if imm == 0 {
            return;
        }
        if let Ok(imm32) = i32::try_from(imm) {
            self.emit(|e| e.alu_ri(Alu::Add, Width::W64, reg, imm32));
        } else {
            self.emit(|e| e.load_imm(scratch, imm, false));
            self.emit(|e| e.alu_rr(Alu::Add, Width::W64, reg, scratch));
        }
    }

    fn sub_imm_u64(&mut self, reg: Gpr, imm: u64, scratch: Gpr) {
        if imm == 0 {
            return;
        }
        if let Ok(imm32) = i32::try_from(imm) {
            self.emit(|e| e.alu_ri(Alu::Sub, Width::W64, reg, imm32));
        } else {
            self.emit(|e| e.load_imm(scratch, imm, false));
            self.emit(|e| e.alu_rr(Alu::Sub, Width::W64, reg, scratch));
        }
    }

    fn append_jump_table(&mut self, label: Label, targets: &[Label]) -> Result<(), JitCompileError> {
        let base = self.bytes.len().next_multiple_of(4);
        self.bytes.resize(base, 0xcc);
        self.bind(label);
        for &target in targets {
            let pos = self.label_pos(target)
                .ok_or_else(|| JitCompileError::Encode("unbound x64 jump target".into()))?;
            let rel = i32::try_from(pos as i64 - base as i64)
                .map_err(|_| JitCompileError::CodeTooLarge)?;
            self.bytes.extend_from_slice(&rel.to_le_bytes());
        }
        Ok(())
    }

    fn finish(mut self) -> Result<Vec<u8>, JitCompileError> {
        for fixup in self.fixups {
            let Some(target) = self.labels[fixup.label.0] else {
                return Err(JitCompileError::Encode("unbound x64 label".into()));
            };
            if fixup.must_align2 && (target & 1) != 0 {
                return Err(JitCompileError::Encode(
                    "choice-point resume label is not 2-byte aligned".into(),
                ));
            }
            let rel = i32::try_from(target as i64 - fixup.end as i64)
                .map_err(|_| JitCompileError::CodeTooLarge)?;
            self.bytes[fixup.field..fixup.field + 4].copy_from_slice(&rel.to_le_bytes());
        }

        Ok(self.bytes)
    }
}

// ============================================================================
// Part 1: Backtracking Regex Matcher JIT Compiler (x86-64)
// ============================================================================

/// Counts how many 8-byte local frame slots are needed for `Repeat`, `Atomic`, and `Look` nodes.
fn count_frame_slots(expr: &Expr) -> usize {
    match expr {
        Expr::Empty
        | Expr::Fail
        | Expr::Atom(_)
        | Expr::Literal(_)
        | Expr::Assert(_)
        | Expr::BackRef { .. }
        | Expr::RepeatAtom { .. } => 0,
        Expr::Concat(items) | Expr::Alt(items) => items.iter().map(count_frame_slots).sum(),
        Expr::Capture { body, .. } => count_frame_slots(body),
        Expr::Repeat { body, .. } => 3 + count_frame_slots(body),
        Expr::Atomic(body) => 1 + count_frame_slots(body),
        Expr::Look { body, .. } => 2 + count_frame_slots(body),
        Expr::GroupExists { yes, no, .. } => count_frame_slots(yes) + count_frame_slots(no),
    }
}

/// Compiles `hir` into an x86-64 native backtracking matcher for `width`.
pub fn compile_matcher(hir: &Hir, width: CharWidth) -> Result<CompiledMatchArtifact, JitCompileError> {
    let info = analysis::analyze(hir);
    let local_slots = count_frame_slots(&hir.root);
    // 8 bytes at [rsp + 0] for `lastindex`, followed by `local_slots * 8` frame slots.
    // Prologue pushes 6 callee-saved regs (48 bytes) onto an entry RSP ≡ 8 (mod 16), so
    // subtracting `frame_bytes ≡ 8 (mod 16)` aligns RSP to 16 bytes.
    let raw_bytes = 8 + local_slots * 8;
    let frame_bytes = ((raw_bytes + 7) & !15) + 8;

    let mut c = MatcherCompiler {
        buf: X64Buf::new(),
        width,
        dialect: hir.dialect,
        tables: Vec::new(),
        track_lastindex: hir.track_lastindex,
        captures: hir.captures,
        frame_bytes,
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

    c.emit_prologue();
    // The first undo for each slot is copied into caller-owned storage. Initialize the
    // slots once so that these records never expose stale words from the native stack.
    if local_slots != 0 {
        c.buf.emit(|e| e.load_imm(Gpr::RAX, local_slots as u64, false));
        let clear = c.buf.label();
        c.buf.bind(clear);
        let slot = Mem::indexed(Gpr::RSP, Gpr::RAX, Scale::S8, 0).expect("rax is a valid index");
        c.buf.emit(|e| e.mov_mi(Width::W64, slot, 0));
        c.buf.emit(|e| e.alu_ri(Alu::Sub, Width::W64, Gpr::RAX, 1));
        c.buf.jcc(Cond::Ne, clear)?;
    }

    let search_loop = c.buf.label();
    let nomatch_exit = c.buf.label();

    // Load initial context fields into dedicated registers.
    c.buf
        .emit(|e| e.mov_rm(Width::W64, R_SUBJ, Mem::base(R_CTX, JitContext::OFF_SUBJECT)));
    c.buf
        .emit(|e| e.mov_rm(Width::W64, R_START, Mem::base(R_CTX, JitContext::OFF_START)));
    c.buf
        .emit(|e| e.mov_rm(Width::W64, R_END, Mem::base(R_CTX, JitContext::OFF_END)));
    c.buf
        .emit(|e| e.mov_rm(Width::W64, R_CAPS, Mem::base(R_CTX, JitContext::OFF_CAPTURES)));
    c.buf
        .emit(|e| e.mov_rm(Width::W64, R_BUDGET, Mem::base(R_CTX, JitContext::OFF_BUDGET)));
    c.buf
        .emit(|e| e.mov_rm(Width::W64, R_TABLES, Mem::base(R_CTX, JitContext::OFF_TABLES)));

    c.buf.emit(|e| e.test_rr(Width::W64, R_BUDGET, R_BUDGET));
    c.buf.jcc(Cond::Le, c.bail_label)?;

    // Check if pattern is start-anchored (`^` / `\A`): if `start > 0`, immediately no match.
    if info.anchored_start {
        c.buf.emit(|e| e.test_rr(Width::W64, R_START, R_START));
        c.buf.jcc(Cond::Ne, nomatch_exit)?;
    }

    c.buf.bind(search_loop);
    c.buf.emit(|e| e.alu_rr(Alu::Cmp, Width::W64, R_START, R_END));
    c.buf.jcc(Cond::A, nomatch_exit)?;
    if info.min_len != 0 {
        c.buf.emit(|e| e.mov_rr(Width::W64, Gpr::RAX, R_END));
        c.buf.emit(|e| e.alu_rr(Alu::Sub, Width::W64, Gpr::RAX, R_START));
        c.buf.cmp_imm_u64(Gpr::RAX, info.min_len as u64, Gpr::R11);
        c.buf.jcc(Cond::B, nomatch_exit)?;
    }

    // Fast inline skip loop when unanchored and we have a required leading char / start byte mask.
    if !info.anchored_start {
        c.emit_inline_start_skip(hir, &info, nomatch_exit)?;
    }

    // Initialize attempt state: pos = attempt_start, bt_sp = bt_base, lastindex = 0.
    c.buf.emit(|e| e.mov_rr(Width::W64, R_POS, R_START));
    c.buf.emit(|e| {
        e.mov_rm(
            Width::W64,
            R_BTSP,
            Mem::base(R_CTX, JitContext::OFF_STACK_BASE),
        );
    });
    if c.track_lastindex {
        c.buf
            .emit(|e| e.mov_mi(Width::W32, Mem::base(Gpr::RSP, SLOT_LASTIDX), 0));
    }
    if c.captures > 0 {
        c.emit_reset_all_captures()?;
    }

    // Emit the pattern body! On failure anywhere inside, control jumps to `backtrack_label`.
    let body_fail = c.backtrack_label;
    c.emit_expr(&hir.root, body_fail)?;

    // Pattern matched! Check `fullmatch` and `must_advance` flags.
    c.buf
        .emit(|e| e.mov_rm(Width::W32, Gpr::RAX, Mem::base(R_CTX, JitContext::OFF_FLAGS)));
    // FullMatch (bit 1): if set and `R_POS != R_END`, backtrack.
    let after_fullmatch = c.buf.label();
    c.buf
        .emit(|e| e.test_ri(Width::W32, Gpr::RAX, JitContext::FLAG_FULLMATCH as i32));
    c.buf.jcc(Cond::E, after_fullmatch)?;
    c.buf.emit(|e| e.alu_rr(Alu::Cmp, Width::W64, R_POS, R_END));
    c.buf.jcc(Cond::Ne, c.backtrack_label)?;
    c.buf.bind(after_fullmatch);

    // MustAdvance (bit 2): if set and `R_START == ctx.start && R_POS == R_START`, backtrack.
    let after_must_adv = c.buf.label();
    c.buf.emit(|e| {
        e.test_ri(
            Width::W32,
            Gpr::RAX,
            JitContext::FLAG_MUST_ADVANCE as i32,
        );
    });
    c.buf.jcc(Cond::E, after_must_adv)?;
    c.buf.emit(|e| e.alu_rr(Alu::Cmp, Width::W64, R_POS, R_START));
    c.buf.jcc(Cond::Ne, after_must_adv)?;
    c.buf.emit(|e| {
        e.alu_rm(
            Alu::Cmp,
            Width::W64,
            R_START,
            Mem::base(R_CTX, JitContext::OFF_START),
        );
    });
    c.buf.jcc(Cond::E, c.backtrack_label)?;
    c.buf.bind(after_must_adv);

    // Store group 0 span `(R_START, R_POS)` and `lastindex`, return `JitStatus::Matched`.
    c.buf
        .emit(|e| e.mov_mr(Width::W64, Mem::base(R_CAPS, 0), R_START));
    c.buf
        .emit(|e| e.mov_mr(Width::W64, Mem::base(R_CAPS, 8), R_POS));
    if c.track_lastindex {
        c.buf
            .emit(|e| e.mov_rm(Width::W32, Gpr::RAX, Mem::base(Gpr::RSP, SLOT_LASTIDX)));
        c.buf.emit(|e| {
            e.mov_mr(
                Width::W32,
                Mem::base(R_CTX, JitContext::OFF_LASTINDEX),
                Gpr::RAX,
            );
        });
    }
    c.buf.emit(|e| {
        e.mov_mr(
            Width::W64,
            Mem::base(R_CTX, JitContext::OFF_BUDGET),
            R_BUDGET,
        );
    });
    c.buf
        .emit(|e| e.load_imm(Gpr::RAX, JitStatus::Matched as u64, false));
    c.emit_epilogue();

    // Backtrack dispatcher (shared by all choice points and undo records).
    c.emit_backtrack_dispatcher()?;

    // Attempt failed at `R_START`: check anchored flag, else increment `R_START` and retry.
    c.buf.bind(c.attempt_fail_label);
    if info.anchored_start {
        c.buf.jmp(nomatch_exit)?;
    } else {
        c.buf.emit(|e| {
            e.test_mi(
                Width::W32,
                Mem::base(R_CTX, JitContext::OFF_FLAGS),
                JitContext::FLAG_ANCHORED as i32,
            );
        });
        c.buf.jcc(Cond::Ne, nomatch_exit)?;
        c.buf.emit(|e| e.alu_ri(Alu::Add, Width::W64, R_START, 1));
        c.buf.emit(|e| e.alu_ri(Alu::Sub, Width::W64, R_BUDGET, 1));
        c.buf.jcc(Cond::Le, c.bail_label)?;
        c.buf.jmp(search_loop)?;
    }

    // NoMatch exit.
    c.buf.bind(nomatch_exit);
    c.buf.emit(|e| {
        e.mov_mr(
            Width::W64,
            Mem::base(R_CTX, JitContext::OFF_BUDGET),
            R_BUDGET,
        );
    });
    c.buf
        .emit(|e| e.load_imm(Gpr::RAX, JitStatus::NoMatch as u64, false));
    c.emit_epilogue();

    // Bail exit (budget exhausted or backtrack stack full).
    c.buf.bind(c.bail_label);
    c.buf.emit(|e| {
        e.mov_mr(
            Width::W64,
            Mem::base(R_CTX, JitContext::OFF_RESUME_POS),
            R_START,
        );
    });
    c.buf.emit(|e| {
        e.mov_mr(
            Width::W64,
            Mem::base(R_CTX, JitContext::OFF_BUDGET),
            R_BUDGET,
        );
    });
    c.buf
        .emit(|e| e.load_imm(Gpr::RAX, JitStatus::Bail as u64, false));
    c.emit_epilogue();

    let code = c.buf.finish()?;
    Ok(CompiledMatchArtifact {
        arch: TargetArch::X64,
        width,
        code,
        tables: c.tables,
        captures: hir.captures,
    })
}

struct MatcherCompiler {
    buf: X64Buf,
    width: CharWidth,
    dialect: Dialect,
    tables: Vec<u64>,
    track_lastindex: bool,
    captures: usize,
    frame_bytes: usize,
    next_slot: usize,
    backtrack_label: Label,
    backtrack_loop_label: Label,
    skip_choice_label: Label,
    bail_label: Label,
    attempt_fail_label: Label,
    unicode_word_table: Option<usize>,
}

impl MatcherCompiler {
    const fn alloc_slot(&mut self) -> i32 {
        let off = 8 + (self.next_slot * 8) as i32;
        self.next_slot += 1;
        off
    }

    fn emit_load_slot(&mut self, dst: Gpr, off: i32) {
        self.buf
            .emit(|e| e.mov_rm(Width::W64, dst, Mem::base(Gpr::RSP, off)));
    }

    fn emit_store_slot(&mut self, src: Gpr, off: i32) {
        self.buf
            .emit(|e| e.mov_mr(Width::W64, Mem::base(Gpr::RSP, off), src));
    }

    fn emit_prologue(&mut self) {
        self.buf.emit(|e| e.push_r(Gpr::RBX));
        self.buf.emit(|e| e.push_r(Gpr::RBP));
        self.buf.emit(|e| e.push_r(Gpr::R12));
        self.buf.emit(|e| e.push_r(Gpr::R13));
        self.buf.emit(|e| e.push_r(Gpr::R14));
        self.buf.emit(|e| e.push_r(Gpr::R15));
        self.buf
            .sub_imm_u64(Gpr::RSP, self.frame_bytes as u64, Gpr::R11);
        self.buf.emit(|e| e.mov_rr(Width::W64, R_CTX, Gpr::RDI));
    }

    fn emit_epilogue(&mut self) {
        self.buf
            .add_imm_u64(Gpr::RSP, self.frame_bytes as u64, Gpr::R11);
        self.buf.emit(|e| e.pop_r(Gpr::R15));
        self.buf.emit(|e| e.pop_r(Gpr::R14));
        self.buf.emit(|e| e.pop_r(Gpr::R13));
        self.buf.emit(|e| e.pop_r(Gpr::R12));
        self.buf.emit(|e| e.pop_r(Gpr::RBP));
        self.buf.emit(|e| e.pop_r(Gpr::RBX));
        self.buf.emit(|e| e.ret());
    }

    fn emit_reset_all_captures(&mut self) -> Result<(), JitCompileError> {
        let slots = self.captures * 2;
        self.buf.emit(|e| e.load_imm(Gpr::RAX, UNSET as u64, false));
        if slots <= 8 {
            for i in 0..slots {
                let off = ((i + 2) * 8) as i32;
                self.buf
                    .emit(|e| e.mov_mr(Width::W64, Mem::base(R_CAPS, off), Gpr::RAX));
            }
        } else {
            self.buf.emit(|e| e.load_imm(Gpr::RCX, 2, false));
            let lp = self.buf.label();
            self.buf.bind(lp);
            let mem = Mem::indexed(R_CAPS, Gpr::RCX, Scale::S8, 0)
                .expect("rcx is a valid index register");
            self.buf.emit(|e| e.mov_mr(Width::W64, mem, Gpr::RAX));
            self.buf.emit(|e| e.alu_ri(Alu::Add, Width::W64, Gpr::RCX, 1));
            self.buf
                .cmp_imm_u64(Gpr::RCX, (slots + 2) as u64, Gpr::R11);
            self.buf.jcc(Cond::B, lp)?;
        }
        Ok(())
    }

    fn emit_inline_start_skip(
        &mut self,
        hir: &Hir,
        info: &analysis::Analysis,
        nomatch_exit: Label,
    ) -> Result<(), JitCompileError> {
        if info.min_len == 0 {
            return Ok(());
        }
        let lead_char = leading_exact_char(&hir.root).filter(|&c| c <= self.width.max_val());
        let start_mask = if matches!(self.width, CharWidth::One) && lead_char.is_none() {
            info.start_bytes
        } else {
            None
        };
        if lead_char.is_none() && start_mask.is_none() {
            return Ok(());
        }
        let skip_done = self.buf.label();
        self.buf.emit(|e| {
            e.test_mi(
                Width::W32,
                Mem::base(R_CTX, JitContext::OFF_FLAGS),
                JitContext::FLAG_ANCHORED as i32,
            );
        });
        self.buf.jcc(Cond::Ne, skip_done)?;

        // Upper bound for start: `rdi = R_END - info.min_len`.
        self.buf.emit(|e| e.mov_rr(Width::W64, Gpr::RDI, R_END));
        self.buf
            .sub_imm_u64(Gpr::RDI, info.min_len as u64, Gpr::R11);

        if let Some(ch) = lead_char {
            let lp = self.buf.label();
            self.buf.bind(lp);
            self.buf.emit(|e| e.alu_rr(Alu::Cmp, Width::W64, R_START, Gpr::RDI));
            self.buf.jcc(Cond::A, nomatch_exit)?;
            self.emit_load_unit(Gpr::RAX, R_START);
            self.buf.cmp_imm_u32(Gpr::RAX, ch);
            self.buf.jcc(Cond::E, skip_done)?;
            self.buf.emit(|e| e.alu_ri(Alu::Add, Width::W64, R_START, 1));
            self.buf.jmp(lp)?;
        } else if let Some(mask) = start_mask {
            let table_idx = super::intern_table(&mut self.tables, mask);
            self.buf.emit(|e| e.mov_rr(Width::W64, Gpr::RCX, R_TABLES));
            self.buf
                .add_imm_u64(Gpr::RCX, (table_idx * 32) as u64, Gpr::R11);
            let lp = self.buf.label();
            self.buf.bind(lp);
            self.buf.emit(|e| e.alu_rr(Alu::Cmp, Width::W64, R_START, Gpr::RDI));
            self.buf.jcc(Cond::A, nomatch_exit)?;
            self.emit_load_unit(Gpr::RAX, R_START);
            self.buf.emit(|e| forms::bt_rm64_r64(e, RegMem::Mem(Mem::base(Gpr::RCX, 0)), Gpr::RAX));
            self.buf.jcc(Cond::B, skip_done)?;
            self.buf.emit(|e| e.alu_ri(Alu::Add, Width::W64, R_START, 1));
            self.buf.jmp(lp)?;
        }
        self.buf.bind(skip_done);
        Ok(())
    }

    fn emit_backtrack_dispatcher(&mut self) -> Result<(), JitCompileError> {
        let loop_lbl = self.backtrack_loop_label;
        let undo_tag3 = self.buf.label();
        let undo_slot = self.buf.label();
        let dispatch_choice = self.buf.label();

        self.buf.bind(self.backtrack_label);
        // Step budget check on every backtrack event.
        self.buf.emit(|e| e.alu_ri(Alu::Sub, Width::W64, R_BUDGET, 1));
        self.buf.jcc(Cond::Le, self.bail_label)?;

        self.buf.bind(loop_lbl);
        self.buf.emit(|e| {
            e.alu_rm(
                Alu::Cmp,
                Width::W64,
                R_BTSP,
                Mem::base(R_CTX, JitContext::OFF_STACK_BASE),
            );
        });
        self.buf.jcc(Cond::Be, self.attempt_fail_label)?;

        // Pop top tag / handler word into `rax`.
        self.emit_bt_pop(Gpr::RAX);
        // Bit 0 == 0 => choice point `[payload..., k, code_addr]`.
        self.buf.emit(|e| e.test_ri(Width::W32, Gpr::RAX, 1));
        self.buf.jcc(Cond::E, dispatch_choice)?;
        // Bit 1 == 1 => lastindex (bit 2 == 0) or frame-slot undo (bit 2 == 1).
        self.buf.emit(|e| e.test_ri(Width::W32, Gpr::RAX, 2));
        self.buf.jcc(Cond::Ne, undo_tag3)?;

        // Capture undo record: `slot = rax >> 2`, pop `old_val`, `captures[slot] = old_val`.
        self.buf
            .emit(|e| e.shift_ri(Shift::Shr, Width::W64, Gpr::RAX, 2));
        self.emit_bt_pop(Gpr::RCX);
        let cap_mem = Mem::indexed(R_CAPS, Gpr::RAX, Scale::S8, 0)
            .expect("rax is a valid index register");
        self.buf.emit(|e| e.mov_mr(Width::W64, cap_mem, Gpr::RCX));
        self.buf.jmp(loop_lbl)?;

        self.buf.bind(undo_tag3);
        self.buf.emit(|e| e.test_ri(Width::W32, Gpr::RAX, 4));
        self.buf.jcc(Cond::Ne, undo_slot)?;
        // Lastindex undo: `lastindex = rax >> 3`.
        self.buf
            .emit(|e| e.shift_ri(Shift::Shr, Width::W64, Gpr::RAX, 3));
        self.buf.emit(|e| {
            e.mov_mr(
                Width::W32,
                Mem::base(Gpr::RSP, SLOT_LASTIDX),
                Gpr::RAX,
            );
        });
        self.buf.jmp(loop_lbl)?;

        // Frame-slot undo: `off = rax >> 3`, pop `old_val`, `[rsp + off] = old_val`.
        self.buf.bind(undo_slot);
        self.buf
            .emit(|e| e.shift_ri(Shift::Shr, Width::W64, Gpr::RAX, 3));
        self.emit_bt_pop(Gpr::RCX);
        let slot_mem = Mem::indexed(Gpr::RSP, Gpr::RAX, Scale::S1, 0)
            .expect("rax is a valid index register");
        self.buf.emit(|e| e.mov_mr(Width::W64, slot_mem, Gpr::RCX));
        self.buf.jmp(loop_lbl)?;

        // Choice point: pop `k` (payload word count) into `rcx`, then `jmp rax`.
        // `skip_choice_label` uses `rcx` directly to drop the `k` payload words.
        self.buf.bind(dispatch_choice);
        self.emit_bt_pop(Gpr::RCX);
        self.buf.emit(|e| e.jmp_r(Gpr::RAX));

        // Committed/dead choice stub: drop `rcx` payload words and continue backtracking.
        self.buf.bind_aligned2(self.skip_choice_label);
        self.buf
            .emit(|e| e.shift_ri(Shift::Shl, Width::W64, Gpr::RCX, 3));
        self.buf
            .emit(|e| e.alu_rr(Alu::Sub, Width::W64, R_BTSP, Gpr::RCX));
        self.buf.jmp(loop_lbl)
    }

    /// Pushes `(payload_words, resume_label_addr)` completing a self-describing choice frame.
    /// Clobbers `rax`.
    fn emit_bt_push_choice(&mut self, payload_words: u64, resume: Label) {
        self.buf
            .emit(|e| e.load_imm(Gpr::RAX, payload_words, false));
        self.emit_bt_push(Gpr::RAX);
        self.buf.lea_rip_label(Gpr::RAX, resume, true);
        self.emit_bt_push(Gpr::RAX);
    }

    /// Stores `src` into frame slot `[rsp + off]`, recording an undo entry `(off << 3) | 7`
    /// on the backtracking stack so backtracking restores the previous value.
    /// Clobbers `rdx`, `r11`. Preserves `src` (must not be `rdx` or `r11`).
    fn emit_store_slot_undo(&mut self, src: Gpr, off: i32) -> Result<(), JitCompileError> {
        debug_assert!(src != Gpr::RDX && src != Gpr::R11);
        self.emit_load_slot(Gpr::RDX, off);
        self.emit_bt_check(2)?;
        self.emit_bt_push(Gpr::RDX);
        let tag = ((off as u64) << 3) | 7;
        self.buf.emit(|e| e.load_imm(Gpr::R11, tag, false));
        self.emit_bt_push(Gpr::R11);
        self.emit_store_slot(src, off);
        Ok(())
    }

    /// Marks all choice points in `[saved_btsp, R_BTSP)` as dead (`skip_choice_label`) while
    /// leaving every capture/lastindex/slot undo record intact and in order.
    /// Clobbers `rax`, `rcx`, `rdx`, `rsi`. Preserves `saved_btsp` (`rdi`).
    fn emit_commit_choice_points(&mut self, saved_btsp: Gpr) -> Result<(), JitCompileError> {
        debug_assert!(
            saved_btsp != Gpr::RAX
                && saved_btsp != Gpr::RCX
                && saved_btsp != Gpr::RDX
                && saved_btsp != Gpr::RSI
        );
        let lp = self.buf.label();
        let done = self.buf.label();
        let is_undo = self.buf.label();
        let is_tag3 = self.buf.label();
        let is_slot_undo = self.buf.label();

        self.buf.emit(|e| e.mov_rr(Width::W64, Gpr::RAX, R_BTSP));
        self.buf
            .lea_rip_label(Gpr::RSI, self.skip_choice_label, true);

        self.buf.bind(lp);
        self.buf
            .emit(|e| e.alu_rr(Alu::Cmp, Width::W64, Gpr::RAX, saved_btsp));
        self.buf.jcc(Cond::Be, done)?;
        // Load `w = *(p - 8)`
        self.buf
            .emit(|e| e.mov_rm(Width::W64, Gpr::RCX, Mem::base(Gpr::RAX, -8)));
        self.buf.emit(|e| e.test_ri(Width::W32, Gpr::RCX, 1));
        self.buf.jcc(Cond::Ne, is_undo)?;
        // Choice point! Overwrite `*(p - 8) = skip_choice_label`, load `k = *(p - 16)`,
        // advance `p -= 16 + k * 8`.
        self.buf
            .emit(|e| e.mov_mr(Width::W64, Mem::base(Gpr::RAX, -8), Gpr::RSI));
        self.buf
            .emit(|e| e.mov_rm(Width::W64, Gpr::RDX, Mem::base(Gpr::RAX, -16)));
        self.buf
            .emit(|e| e.shift_ri(Shift::Shl, Width::W64, Gpr::RDX, 3));
        self.buf
            .emit(|e| e.alu_ri(Alu::Sub, Width::W64, Gpr::RAX, 16));
        self.buf
            .emit(|e| e.alu_rr(Alu::Sub, Width::W64, Gpr::RAX, Gpr::RDX));
        self.buf.jmp(lp)?;

        self.buf.bind(is_undo);
        self.buf.emit(|e| e.test_ri(Width::W32, Gpr::RCX, 2));
        self.buf.jcc(Cond::Ne, is_tag3)?;
        // Capture undo (2 words): `p -= 16`
        self.buf
            .emit(|e| e.alu_ri(Alu::Sub, Width::W64, Gpr::RAX, 16));
        self.buf.jmp(lp)?;

        self.buf.bind(is_tag3);
        self.buf.emit(|e| e.test_ri(Width::W32, Gpr::RCX, 4));
        self.buf.jcc(Cond::Ne, is_slot_undo)?;
        // Lastindex undo (1 word): `p -= 8`
        self.buf
            .emit(|e| e.alu_ri(Alu::Sub, Width::W64, Gpr::RAX, 8));
        self.buf.jmp(lp)?;

        // Native slot undo (2 words): `p -= 16`
        self.buf.bind(is_slot_undo);
        self.buf
            .emit(|e| e.alu_ri(Alu::Sub, Width::W64, Gpr::RAX, 16));
        self.buf.jmp(lp)?;

        self.buf.bind(done);
        Ok(())
    }

    /// Unwinds `R_BTSP` down to `saved_btsp`, applying all capture/lastindex/slot undo records
    /// and discarding all choice points in `[saved_btsp, R_BTSP)`.
    /// Clobbers `rax`, `rcx`. Preserves `saved_btsp` (`rdi`).
    fn emit_unwind_to(&mut self, saved_btsp: Gpr) -> Result<(), JitCompileError> {
        debug_assert!(saved_btsp != Gpr::RAX && saved_btsp != Gpr::RCX);
        let lp = self.buf.label();
        let done = self.buf.label();
        let is_undo = self.buf.label();
        let is_tag3 = self.buf.label();
        let is_slot_undo = self.buf.label();

        self.buf.bind(lp);
        self.buf
            .emit(|e| e.alu_rr(Alu::Cmp, Width::W64, R_BTSP, saved_btsp));
        self.buf.jcc(Cond::Be, done)?;
        self.emit_bt_pop(Gpr::RAX);
        self.buf.emit(|e| e.test_ri(Width::W32, Gpr::RAX, 1));
        self.buf.jcc(Cond::Ne, is_undo)?;
        // Choice point: pop `k` and drop `k` payload words.
        self.emit_bt_pop(Gpr::RCX);
        self.buf
            .emit(|e| e.shift_ri(Shift::Shl, Width::W64, Gpr::RCX, 3));
        self.buf
            .emit(|e| e.alu_rr(Alu::Sub, Width::W64, R_BTSP, Gpr::RCX));
        self.buf.jmp(lp)?;

        self.buf.bind(is_undo);
        self.buf.emit(|e| e.test_ri(Width::W32, Gpr::RAX, 2));
        self.buf.jcc(Cond::Ne, is_tag3)?;
        // Capture undo: `slot = rax >> 2`, pop `old`, `captures[slot] = old`.
        self.buf
            .emit(|e| e.shift_ri(Shift::Shr, Width::W64, Gpr::RAX, 2));
        self.emit_bt_pop(Gpr::RCX);
        let cap_mem = Mem::indexed(R_CAPS, Gpr::RAX, Scale::S8, 0)
            .expect("rax is a valid index register");
        self.buf.emit(|e| e.mov_mr(Width::W64, cap_mem, Gpr::RCX));
        self.buf.jmp(lp)?;

        self.buf.bind(is_tag3);
        self.buf.emit(|e| e.test_ri(Width::W32, Gpr::RAX, 4));
        self.buf.jcc(Cond::Ne, is_slot_undo)?;
        // Lastindex undo: `lastindex = rax >> 3`.
        self.buf
            .emit(|e| e.shift_ri(Shift::Shr, Width::W64, Gpr::RAX, 3));
        self.buf.emit(|e| {
            e.mov_mr(
                Width::W32,
                Mem::base(Gpr::RSP, SLOT_LASTIDX),
                Gpr::RAX,
            );
        });
        self.buf.jmp(lp)?;

        // Native slot undo: `off = rax >> 3`, pop `old`, `[rsp + off] = old`.
        self.buf.bind(is_slot_undo);
        self.buf
            .emit(|e| e.shift_ri(Shift::Shr, Width::W64, Gpr::RAX, 3));
        self.emit_bt_pop(Gpr::RCX);
        let slot_mem = Mem::indexed(Gpr::RSP, Gpr::RAX, Scale::S1, 0)
            .expect("rax is a valid index register");
        self.buf.emit(|e| e.mov_mr(Width::W64, slot_mem, Gpr::RCX));
        self.buf.jmp(lp)?;

        self.buf.bind(done);
        Ok(())
    }

    /// Ensures `n_words` u64 slots are free on the backtracking stack; bails otherwise.
    /// Clobbers `r11`.
    fn emit_bt_check(&mut self, n_words: u64) -> Result<(), JitCompileError> {
        let bytes = (n_words * 8) as i32;
        self.buf
            .emit(|e| e.lea(Width::W64, Gpr::R11, Mem::base(R_BTSP, bytes)));
        self.buf.emit(|e| {
            e.alu_rm(
                Alu::Cmp,
                Width::W64,
                Gpr::R11,
                Mem::base(R_CTX, JitContext::OFF_STACK_LIMIT),
            );
        });
        self.buf.jcc(Cond::A, self.bail_label)
    }

    /// Pushes one `u64` register onto the backtracking stack (caller must have checked space).
    fn emit_bt_push(&mut self, reg: Gpr) {
        self.buf
            .emit(|e| e.mov_mr(Width::W64, Mem::base(R_BTSP, 0), reg));
        self.buf.emit(|e| e.alu_ri(Alu::Add, Width::W64, R_BTSP, 8));
    }

    /// Pops one `u64` from the backtracking stack into `reg`.
    fn emit_bt_pop(&mut self, reg: Gpr) {
        self.buf.emit(|e| e.alu_ri(Alu::Sub, Width::W64, R_BTSP, 8));
        self.buf
            .emit(|e| e.mov_rm(Width::W64, reg, Mem::base(R_BTSP, 0)));
    }

    /// Loads `subject[idx_reg]` zero-extended into `dst`.
    fn emit_load_unit(&mut self, dst: Gpr, idx_reg: Gpr) {
        match self.width {
            CharWidth::One => {
                let mem = Mem::indexed(R_SUBJ, idx_reg, Scale::S1, 0)
                    .expect("unit index register must not be rsp");
                self.buf
                    .emit(|e| e.movzx_rm(Width::W32, dst, Ext::Byte, mem));
            }
            CharWidth::Two => {
                let mem = Mem::indexed(R_SUBJ, idx_reg, Scale::S2, 0)
                    .expect("unit index register must not be rsp");
                self.buf
                    .emit(|e| e.movzx_rm(Width::W32, dst, Ext::Word, mem));
            }
            CharWidth::Four => {
                let mem = Mem::indexed(R_SUBJ, idx_reg, Scale::S4, 0)
                    .expect("unit index register must not be rsp");
                self.buf.emit(|e| e.mov_rm(Width::W32, dst, mem));
            }
        }
    }

    /// Checks whether `ch_reg` matches `atom`, branching to `fail` if not.
    /// Clobbers `rdx`, `rsi`, `r11`. Preserves `ch_reg` (must be `rax`), `rcx`, `rdi`.
    fn emit_test_atom(
        &mut self,
        ch_reg: Gpr,
        atom: &CompiledAtom,
        fail: Label,
    ) -> Result<(), JitCompileError> {
        debug_assert!(ch_reg != Gpr::RDX && ch_reg != Gpr::RSI && ch_reg != Gpr::R11);
        match atom {
            CompiledAtom::Any => Ok(()),
            CompiledAtom::Exact(c) => {
                self.buf.cmp_imm_u32(ch_reg, *c);
                self.buf.jcc(Cond::Ne, fail)
            }
            CompiledAtom::AsciiFoldChar(lower) => {
                self.buf.emit(|e| e.mov_rr(Width::W32, Gpr::RDX, ch_reg));
                self.buf
                    .emit(|e| e.alu_ri(Alu::Or, Width::W32, Gpr::RDX, 0x20));
                self.buf.cmp_imm_u32(Gpr::RDX, u32::from(*lower));
                self.buf.jcc(Cond::Ne, fail)
            }
            CompiledAtom::NotExact(c) => {
                self.buf.cmp_imm_u32(ch_reg, *c);
                self.buf.jcc(Cond::E, fail)
            }
            CompiledAtom::Ranges { ranges, negated } => {
                if ranges.is_empty() {
                    return if *negated { Ok(()) } else { self.buf.jmp(fail) };
                }
                let hit = if *negated { fail } else { self.buf.label() };
                for &(lo, hi) in ranges {
                    self.buf.branch_in_range(ch_reg, Gpr::RDX, lo, hi, hit)?;
                }
                if !*negated {
                    self.buf.jmp(fail)?;
                    self.buf.bind(hit);
                }
                Ok(())
            }
            CompiledAtom::Bitmap256 {
                table_index,
                above_255,
            } => {
                let done = self.buf.label();
                if !matches!(self.width, CharWidth::One) {
                    self.buf.cmp_imm_u32(ch_reg, 256);
                    if *above_255 {
                        self.buf.jcc(Cond::Ae, done)?;
                    } else {
                        self.buf.jcc(Cond::Ae, fail)?;
                    }
                }
                self.emit_bitmap_test(*table_index, ch_reg);
                self.buf.jcc(Cond::Ae, fail)?;
                self.buf.bind(done);
                Ok(())
            }
        }
    }

    /// For a zero-extended byte, BT indexes exactly one of the table's four aligned qwords.
    fn emit_bitmap_test(&mut self, table: usize, ch: Gpr) {
        let mem = self.mem_at_base(R_TABLES, table * 32);
        self.buf.emit(|e| forms::bt_rm64_r64(e, RegMem::Mem(mem), ch));
    }

    fn unicode_word_table_index(&mut self) -> usize {
        if let Some(idx) = self.unicode_word_table {
            return idx;
        }
        let idx = super::intern_table(&mut self.tables, latin1_unicode_word_mask());
        self.unicode_word_table = Some(idx);
        idx
    }

    /// Emits `set_capture(slot, val_reg)` with an undo record pushed to the backtracking stack.
    /// Clobbers `rdx`, `r11`. Preserves `val_reg` (must not be `rdx` or `r11`).
    fn emit_set_capture(&mut self, slot: usize, val_reg: Gpr) -> Result<(), JitCompileError> {
        debug_assert!(val_reg != Gpr::RDX && val_reg != Gpr::R11);
        let byte_off = slot * 8;
        let mem = self.mem_at_base(R_CAPS, byte_off);
        self.buf.emit(|e| e.mov_rm(Width::W64, Gpr::RDX, mem));
        // Only record undo if `old != new`.
        let same = self.buf.label();
        self.buf
            .emit(|e| e.alu_rr(Alu::Cmp, Width::W64, Gpr::RDX, val_reg));
        self.buf.jcc(Cond::E, same)?;
        self.emit_bt_check(2)?;
        self.emit_bt_push(Gpr::RDX);
        let tag = ((slot as u64) << 2) | 1;
        self.buf.emit(|e| e.load_imm(Gpr::R11, tag, false));
        self.emit_bt_push(Gpr::R11);
        let mem = self.mem_at_base(R_CAPS, byte_off);
        self.buf.emit(|e| e.mov_mr(Width::W64, mem, val_reg));
        self.buf.bind(same);
        Ok(())
    }

    fn emit_expr(&mut self, expr: &Expr, fail: Label) -> Result<(), JitCompileError> {
        match expr {
            Expr::Empty => Ok(()),
            Expr::Fail => self.buf.jmp(fail),
            Expr::Atom(atom) => {
                let compiled = lower_atom(atom, self.width, &mut self.tables)?;
                self.buf.emit(|e| e.alu_rr(Alu::Cmp, Width::W64, R_POS, R_END));
                self.buf.jcc(Cond::Ae, fail)?;
                self.emit_load_unit(Gpr::RAX, R_POS);
                self.emit_test_atom(Gpr::RAX, &compiled, fail)?;
                self.buf.emit(|e| e.alu_ri(Alu::Add, Width::W64, R_POS, 1));
                Ok(())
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
                self.emit_set_capture(open_slot, R_POS)?;
                self.emit_expr(body, fail)?;
                self.emit_set_capture(close_slot, R_POS)?;
                if self.track_lastindex {
                    let same = self.buf.label();
                    self.buf.emit(|e| {
                        e.mov_rm(Width::W32, Gpr::RAX, Mem::base(Gpr::RSP, SLOT_LASTIDX));
                    });
                    self.buf.cmp_imm_u32(Gpr::RAX, *index as u32);
                    self.buf.jcc(Cond::E, same)?;
                    self.emit_bt_check(1)?;
                    self.buf
                        .emit(|e| e.shift_ri(Shift::Shl, Width::W64, Gpr::RAX, 3));
                    self.buf
                        .emit(|e| e.alu_ri(Alu::Or, Width::W64, Gpr::RAX, 3));
                    self.emit_bt_push(Gpr::RAX);
                    self.buf.emit(|e| {
                        e.mov_mi(
                            Width::W32,
                            Mem::base(Gpr::RSP, SLOT_LASTIDX),
                            *index as i32,
                        );
                    });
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
                fail,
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

    /// Compares packed, little-endian literals without ever loading beyond the checked span.
    fn emit_literal(&mut self, chars: &[u32], fail: Label) -> Result<(), JitCompileError> {
        if chars.is_empty() {
            return Ok(());
        }
        if chars.iter().any(|&ch| ch > self.width.max_val()) {
            return self.buf.jmp(fail);
        }
        let len = chars.len() as u64;
        self.buf.emit(|e| e.mov_rr(Width::W64, Gpr::RAX, R_END));
        self.buf.emit(|e| e.alu_rr(Alu::Sub, Width::W64, Gpr::RAX, R_POS));
        self.buf.cmp_imm_u64(Gpr::RAX, len, Gpr::R11);
        self.buf.jcc(Cond::B, fail)?;

        let unit = self.width as usize;
        let scale = Scale::from_factor(unit as u8).expect("valid character width");
        let base = Mem::indexed(R_SUBJ, R_POS, scale, 0).expect("R_POS is a valid index");
        self.buf.emit(|e| e.lea(Width::W64, Gpr::RDI, base));
        let mut off = 0;
        while off < chars.len() {
            let remaining = &chars[off..];
            let units = 1 << remaining.len().min(8 / unit).ilog2();
            let bits = remaining[..units].iter().rev().fold(0_u64, |bits, &ch| {
                (bits << (unit * 8)) | u64::from(ch)
            });
            let mem = self.mem_at_base(Gpr::RDI, off * unit);
            match units * unit {
                8 => {
                    self.buf.emit(|e| e.load_imm(Gpr::RAX, bits, false));
                    self.buf.emit(|e| e.alu_rm(Alu::Cmp, Width::W64, Gpr::RAX, mem));
                }
                4 => self.buf.emit(|e| e.alu_mi(Alu::Cmp, Width::W32, mem, bits as i32)),
                2 => self.buf.emit(|e| forms::cmp_rm16_imm16(e, RegMem::Mem(mem), bits as u16)),
                1 => self.buf.emit(|e| e.alu_mi8(Alu::Cmp, mem, bits as u8)),
                _ => unreachable!("packed widths are powers of two up to eight"),
            }
            self.buf.jcc(Cond::Ne, fail)?;
            off += units;
        }
        self.buf.add_imm_u64(R_POS, len, Gpr::R11);
        Ok(())
    }

    /// Returns a [`Mem`] addressing `base + byte_off`, using `r11` if `byte_off > i32::MAX`.
    fn mem_at_base(&mut self, base: Gpr, byte_off: usize) -> Mem {
        if let Ok(disp) = i32::try_from(byte_off) {
            Mem::base(base, disp)
        } else {
            self.buf
                .emit(|e| e.load_imm(Gpr::R11, byte_off as u64, false));
            Mem::indexed(base, Gpr::R11, Scale::S1, 0).expect("r11 is a valid index register")
        }
    }

    fn emit_alt(&mut self, branches: &[Expr], fail: Label) -> Result<(), JitCompileError> {
        if branches.is_empty() {
            return self.buf.jmp(fail);
        }
        if branches.len() == 1 {
            return self.emit_expr(&branches[0], fail);
        }
        let join = self.buf.label();
        let (last, rest) = branches.split_last().expect("non-empty");
        for branch in rest {
            let next_alt = self.buf.label();
            self.emit_bt_check(3)?;
            self.emit_bt_push(R_POS);
            self.emit_bt_push_choice(1, next_alt);
            self.emit_expr(branch, self.backtrack_label)?;
            self.buf.jmp(join)?;
            self.buf.bind_aligned2(next_alt);
            self.emit_bt_pop(R_POS);
        }
        self.emit_expr(last, fail)?;
        self.buf.bind(join);
        Ok(())
    }

    fn emit_assertion(&mut self, assertion: Assertion, fail: Label) -> Result<(), JitCompileError> {
        match assertion {
            Assertion::StartText => {
                self.buf.emit(|e| e.test_rr(Width::W64, R_POS, R_POS));
                self.buf.jcc(Cond::Ne, fail)
            }
            Assertion::EndText => {
                self.buf.emit(|e| e.alu_rr(Alu::Cmp, Width::W64, R_POS, R_END));
                self.buf.jcc(Cond::Ne, fail)
            }
            Assertion::EndTextOrBeforeFinalNewline => {
                let ok = self.buf.label();
                self.buf.emit(|e| e.alu_rr(Alu::Cmp, Width::W64, R_POS, R_END));
                self.buf.jcc(Cond::E, ok)?;
                self.buf
                    .emit(|e| e.lea(Width::W64, Gpr::RAX, Mem::base(R_POS, 1)));
                self.buf.emit(|e| e.alu_rr(Alu::Cmp, Width::W64, Gpr::RAX, R_END));
                self.buf.jcc(Cond::Ne, fail)?;
                self.emit_load_unit(Gpr::RAX, R_POS);
                self.buf.cmp_imm_u32(Gpr::RAX, 0x0A);
                self.buf.jcc(Cond::Ne, fail)?;
                self.buf.bind(ok);
                Ok(())
            }
            Assertion::StartLineLf => {
                let ok = self.buf.label();
                self.buf.emit(|e| e.test_rr(Width::W64, R_POS, R_POS));
                self.buf.jcc(Cond::E, ok)?;
                self.buf
                    .emit(|e| e.lea(Width::W64, Gpr::RDX, Mem::base(R_POS, -1)));
                self.emit_load_unit(Gpr::RAX, Gpr::RDX);
                self.buf.cmp_imm_u32(Gpr::RAX, 0x0A);
                self.buf.jcc(Cond::Ne, fail)?;
                self.buf.bind(ok);
                Ok(())
            }
            Assertion::EndLineLf => {
                let ok = self.buf.label();
                self.buf.emit(|e| e.alu_rr(Alu::Cmp, Width::W64, R_POS, R_END));
                self.buf.jcc(Cond::Ae, ok)?;
                self.emit_load_unit(Gpr::RAX, R_POS);
                self.buf.cmp_imm_u32(Gpr::RAX, 0x0A);
                self.buf.jcc(Cond::Ne, fail)?;
                self.buf.bind(ok);
                Ok(())
            }
            Assertion::StartLineJs => {
                let ok = self.buf.label();
                self.buf.emit(|e| e.test_rr(Width::W64, R_POS, R_POS));
                self.buf.jcc(Cond::E, ok)?;
                self.buf
                    .emit(|e| e.lea(Width::W64, Gpr::RDX, Mem::base(R_POS, -1)));
                self.emit_load_unit(Gpr::RAX, Gpr::RDX);
                self.emit_branch_if_js_line_terminator(Gpr::RAX, ok)?;
                self.buf.jmp(fail)?;
                self.buf.bind(ok);
                Ok(())
            }
            Assertion::EndLineJs => {
                let ok = self.buf.label();
                self.buf.emit(|e| e.alu_rr(Alu::Cmp, Width::W64, R_POS, R_END));
                self.buf.jcc(Cond::Ae, ok)?;
                self.emit_load_unit(Gpr::RAX, R_POS);
                self.emit_branch_if_js_line_terminator(Gpr::RAX, ok)?;
                self.buf.jmp(fail)?;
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

                if unicode_latin1 && self.width != CharWidth::One {
                    return Err(JitCompileError::Unsupported("unicode word boundary on wide input"));
                }
                // `rcx` = before_is_word (0 or 1), `rdi` = after_is_word (0 or 1).
                let after_before = self.buf.label();
                self.buf
                    .emit(|e| e.alu_rr(Alu::Xor, Width::W32, Gpr::RCX, Gpr::RCX));
                self.buf.emit(|e| e.test_rr(Width::W64, R_POS, R_POS));
                self.buf.jcc(Cond::E, after_before)?;
                self.buf
                    .emit(|e| e.lea(Width::W64, Gpr::RDX, Mem::base(R_POS, -1)));
                self.emit_load_unit(Gpr::RAX, Gpr::RDX);
                self.emit_is_word_into(Gpr::RCX, Gpr::RAX, unicode_latin1, js_ext)?;
                self.buf.bind(after_before);

                let after_after = self.buf.label();
                self.buf
                    .emit(|e| e.alu_rr(Alu::Xor, Width::W32, Gpr::RDI, Gpr::RDI));
                self.buf.emit(|e| e.alu_rr(Alu::Cmp, Width::W64, R_POS, R_END));
                self.buf.jcc(Cond::Ae, after_after)?;
                self.emit_load_unit(Gpr::RAX, R_POS);
                self.emit_is_word_into(Gpr::RDI, Gpr::RAX, unicode_latin1, js_ext)?;
                self.buf.bind(after_after);

                self.buf
                    .emit(|e| e.alu_rr(Alu::Cmp, Width::W32, Gpr::RCX, Gpr::RDI));
                self.buf
                    .jcc(if negated { Cond::Ne } else { Cond::E }, fail)
            }
        }
    }

    fn emit_branch_if_js_line_terminator(
        &mut self,
        ch: Gpr,
        target: Label,
    ) -> Result<(), JitCompileError> {
        self.buf.cmp_imm_u32(ch, 0x0A);
        self.buf.jcc(Cond::E, target)?;
        self.buf.cmp_imm_u32(ch, 0x0D);
        self.buf.jcc(Cond::E, target)?;
        if !matches!(self.width, CharWidth::One) {
            self.buf
                .emit(|e| e.lea(Width::W32, Gpr::RDX, Mem::base(ch, -0x2028)));
            self.buf.cmp_imm_u32(Gpr::RDX, 1);
            self.buf.jcc(Cond::Be, target)?;
        }
        Ok(())
    }

    /// Sets `dst = 1` if `ch` is a word char, else `0`.
    /// Clobbers `rdx`, `rsi`, `r11`. Preserves `ch` (`rax`) and any other register != `dst`.
    fn emit_is_word_into(
        &mut self,
        dst: Gpr,
        ch: Gpr,
        unicode_latin1: bool,
        js_ext: bool,
    ) -> Result<(), JitCompileError> {
        debug_assert!(
            dst != Gpr::RDX && dst != Gpr::RSI && dst != Gpr::R11 && dst != ch
        );
        self.buf.emit(|e| e.alu_rr(Alu::Xor, Width::W32, dst, dst));
        if unicode_latin1 {
            let table_idx = self.unicode_word_table_index();
            self.emit_bitmap_test(table_idx, ch);
            self.buf.emit(|e| e.setcc(Cond::B, dst));
            return Ok(());
        }

        let is_yes = self.buf.label();
        let done = self.buf.label();
        // ASCII word: `0-9`, `A-Z`, `_`, `a-z`
        self.buf
            .emit(|e| e.lea(Width::W32, Gpr::RDX, Mem::base(ch, -i32::from(b'0'))));
        self.buf.cmp_imm_u32(Gpr::RDX, 9);
        self.buf.jcc(Cond::Be, is_yes)?;
        // `(ch | 0x20) - 'a' <= 25` covers both A-Z and a-z.
        self.buf.emit(|e| e.mov_rr(Width::W32, Gpr::RDX, ch));
        self.buf
            .emit(|e| e.alu_ri(Alu::Or, Width::W32, Gpr::RDX, 0x20));
        self.buf
            .emit(|e| e.alu_ri(Alu::Sub, Width::W32, Gpr::RDX, i32::from(b'a')));
        self.buf.cmp_imm_u32(Gpr::RDX, 25);
        self.buf.jcc(Cond::Be, is_yes)?;
        self.buf.cmp_imm_u32(ch, u32::from(b'_'));
        self.buf.jcc(Cond::E, is_yes)?;
        if js_ext && !matches!(self.width, CharWidth::One) {
            self.buf.cmp_imm_u32(ch, 0x017F);
            self.buf.jcc(Cond::E, is_yes)?;
            self.buf.cmp_imm_u32(ch, 0x212A);
            self.buf.jcc(Cond::E, is_yes)?;
        }
        self.buf.jmp(done)?;
        self.buf.bind(is_yes);
        self.buf.emit(|e| e.mov_ri32(dst, 1));
        self.buf.bind(done);
        Ok(())
    }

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
            // `rdi = min_end = R_POS + min`, check `min_end <= R_END`.
            if min > 0 {
                self.buf.emit(|e| e.mov_rr(Width::W64, Gpr::RDI, R_POS));
                self.buf.add_imm_u64(Gpr::RDI, u64::from(min), Gpr::R11);
                self.buf
                    .emit(|e| e.alu_rr(Alu::Cmp, Width::W64, Gpr::RDI, R_END));
                self.buf.jcc(Cond::A, fail)?;
            } else {
                self.buf.emit(|e| e.mov_rr(Width::W64, Gpr::RDI, R_POS));
            }
            // `rcx = limit = min(R_END, R_POS + max)`.
            if max == u32::MAX {
                self.buf.emit(|e| e.mov_rr(Width::W64, Gpr::RCX, R_END));
            } else {
                self.buf.emit(|e| e.mov_rr(Width::W64, Gpr::RCX, R_POS));
                self.buf.add_imm_u64(Gpr::RCX, u64::from(max), Gpr::R11);
                self.buf
                    .emit(|e| e.alu_rr(Alu::Cmp, Width::W64, Gpr::RCX, R_END));
                self.buf
                    .emit(|e| e.cmov_rr(Cond::A, Width::W64, Gpr::RCX, R_END));
            }

            if matches!(compiled, CompiledAtom::Any) {
                self.buf.emit(|e| e.mov_rr(Width::W64, R_POS, Gpr::RCX));
            } else {
                let scan_loop = self.buf.label();
                let scan_done = self.buf.label();
                self.buf.bind(scan_loop);
                self.buf
                    .emit(|e| e.alu_rr(Alu::Cmp, Width::W64, R_POS, Gpr::RCX));
                self.buf.jcc(Cond::Ae, scan_done)?;
                self.emit_load_unit(Gpr::RAX, R_POS);
                self.emit_test_atom(Gpr::RAX, &compiled, scan_done)?;
                self.buf.emit(|e| e.alu_ri(Alu::Add, Width::W64, R_POS, 1));
                self.buf.jmp(scan_loop)?;
                self.buf.bind(scan_done);
            }

            if min > 0 {
                self.buf
                    .emit(|e| e.alu_rr(Alu::Cmp, Width::W64, R_POS, Gpr::RDI));
                self.buf.jcc(Cond::B, fail)?;
            }

            if !possessive && max > min {
                let cont = self.buf.label();
                let resume = self.buf.label();
                self.buf
                    .emit(|e| e.alu_rr(Alu::Cmp, Width::W64, R_POS, Gpr::RDI));
                self.buf.jcc(Cond::Be, cont)?;
                self.emit_bt_check(4)?;
                self.emit_bt_push(Gpr::RDI);
                self.emit_bt_push(R_POS);
                self.emit_bt_push_choice(2, resume);
                self.buf.jmp(cont)?;

                self.buf.bind_aligned2(resume);
                self.emit_bt_pop(R_POS);
                self.emit_bt_pop(Gpr::RDI);
                self.buf.emit(|e| e.alu_ri(Alu::Sub, Width::W64, R_POS, 1));
                self.buf
                    .emit(|e| e.alu_rr(Alu::Cmp, Width::W64, R_POS, Gpr::RDI));
                self.buf.jcc(Cond::Be, cont)?;
                self.emit_bt_check(4)?;
                self.emit_bt_push(Gpr::RDI);
                self.emit_bt_push(R_POS);
                self.emit_bt_push_choice(2, resume);

                self.buf.bind(cont);
            }
            Ok(())
        } else {
            // Lazy `RepeatAtom`: consume `min` mandatory chars first.
            if min > 0 {
                self.buf.emit(|e| e.mov_rr(Width::W64, Gpr::RDI, R_POS));
                self.buf.add_imm_u64(Gpr::RDI, u64::from(min), Gpr::R11);
                self.buf
                    .emit(|e| e.alu_rr(Alu::Cmp, Width::W64, Gpr::RDI, R_END));
                self.buf.jcc(Cond::A, fail)?;
                if matches!(compiled, CompiledAtom::Any) {
                    self.buf.emit(|e| e.mov_rr(Width::W64, R_POS, Gpr::RDI));
                } else {
                    let min_loop = self.buf.label();
                    let min_done = self.buf.label();
                    self.buf.bind(min_loop);
                    self.buf
                        .emit(|e| e.alu_rr(Alu::Cmp, Width::W64, R_POS, Gpr::RDI));
                    self.buf.jcc(Cond::Ae, min_done)?;
                    self.emit_load_unit(Gpr::RAX, R_POS);
                    self.emit_test_atom(Gpr::RAX, &compiled, fail)?;
                    self.buf.emit(|e| e.alu_ri(Alu::Add, Width::W64, R_POS, 1));
                    self.buf.jmp(min_loop)?;
                    self.buf.bind(min_done);
                }
            }
            if max > min {
                // `rcx = limit = min(R_END, R_POS + (max - min))`.
                if max == u32::MAX {
                    self.buf.emit(|e| e.mov_rr(Width::W64, Gpr::RCX, R_END));
                } else {
                    self.buf.emit(|e| e.mov_rr(Width::W64, Gpr::RCX, R_POS));
                    self.buf
                        .add_imm_u64(Gpr::RCX, u64::from(max - min), Gpr::R11);
                    self.buf
                        .emit(|e| e.alu_rr(Alu::Cmp, Width::W64, Gpr::RCX, R_END));
                    self.buf
                        .emit(|e| e.cmov_rr(Cond::A, Width::W64, Gpr::RCX, R_END));
                }
                let cont = self.buf.label();
                let resume = self.buf.label();
                self.buf
                    .emit(|e| e.alu_rr(Alu::Cmp, Width::W64, R_POS, Gpr::RCX));
                self.buf.jcc(Cond::Ae, cont)?;
                self.emit_bt_check(4)?;
                self.emit_bt_push(Gpr::RCX);
                self.emit_bt_push(R_POS);
                self.emit_bt_push_choice(2, resume);
                self.buf.jmp(cont)?;

                self.buf.bind_aligned2(resume);
                self.emit_bt_pop(R_POS);
                self.emit_bt_pop(Gpr::RCX);
                self.buf
                    .emit(|e| e.alu_rr(Alu::Cmp, Width::W64, R_POS, Gpr::RCX));
                self.buf.jcc(Cond::Ae, self.backtrack_label)?;
                self.emit_load_unit(Gpr::RAX, R_POS);
                self.emit_test_atom(Gpr::RAX, &compiled, self.backtrack_label)?;
                self.buf.emit(|e| e.alu_ri(Alu::Add, Width::W64, R_POS, 1));
                self.buf
                    .emit(|e| e.alu_rr(Alu::Cmp, Width::W64, R_POS, Gpr::RCX));
                self.buf.jcc(Cond::Ae, cont)?;
                self.emit_bt_check(4)?;
                self.emit_bt_push(Gpr::RCX);
                self.emit_bt_push(R_POS);
                self.emit_bt_push_choice(2, resume);

                self.buf.bind(cont);
            }
            Ok(())
        }
    }

    fn emit_repeat(
        &mut self,
        body: &Expr,
        min: u32,
        max: u32,
        greedy: bool,
        possessive: bool,
        clear_first: usize,
        clear_end: usize,
        fail: Label,
    ) -> Result<(), JitCompileError> {
        let count_slot = self.alloc_slot();
        let start_slot = self.alloc_slot();
        let save_bt_slot = self.alloc_slot();

        let head = self.buf.label();
        let run_body = self.buf.label();
        let exit = self.buf.label();
        let resume_exit = self.buf.label();
        let resume_body = self.buf.label();

        if possessive {
            self.emit_store_slot_undo(R_BTSP, save_bt_slot)?;
        }
        self.buf
            .emit(|e| e.alu_rr(Alu::Xor, Width::W32, Gpr::RAX, Gpr::RAX));
        self.emit_store_slot_undo(Gpr::RAX, count_slot)?;

        self.buf.bind(head);
        // Step budget check on every repeat loop iteration.
        self.buf.emit(|e| e.alu_ri(Alu::Sub, Width::W64, R_BUDGET, 1));
        self.buf.jcc(Cond::Le, self.bail_label)?;

        self.emit_load_slot(Gpr::RCX, count_slot);
        if min > 0 {
            let not_min = self.buf.label();
            self.buf.cmp_imm_u64(Gpr::RCX, u64::from(min), Gpr::R11);
            self.buf.jcc(Cond::Ae, not_min)?;
            if possessive {
                self.emit_store_slot_undo(R_BTSP, save_bt_slot)?;
            }
            self.buf.jmp(run_body)?;
            self.buf.bind(not_min);
        }
        if max != u32::MAX {
            self.buf.cmp_imm_u64(Gpr::RCX, u64::from(max), Gpr::R11);
            self.buf.jcc(Cond::Ae, exit)?;
        }

        if possessive {
            self.emit_store_slot_undo(R_BTSP, save_bt_slot)?;
            self.emit_bt_check(3)?;
            self.emit_bt_push(R_POS);
            self.emit_bt_push_choice(1, resume_exit);
            self.buf.jmp(run_body)?;
        } else if greedy {
            self.emit_bt_check(3)?;
            self.emit_bt_push(R_POS);
            self.emit_bt_push_choice(1, resume_exit);
            self.buf.jmp(run_body)?;
        } else {
            self.emit_bt_check(4)?;
            self.emit_bt_push(Gpr::RCX);
            self.emit_bt_push(R_POS);
            self.emit_bt_push_choice(2, resume_body);
            self.buf.jmp(exit)?;
        }

        self.buf.bind_aligned2(resume_body);
        self.emit_bt_pop(R_POS);
        self.emit_bt_pop(Gpr::RCX);
        self.emit_store_slot_undo(Gpr::RCX, count_slot)?;

        self.buf.bind(run_body);
        self.emit_store_slot_undo(R_POS, start_slot)?;
        if clear_first < clear_end {
            self.buf.emit(|e| e.load_imm(Gpr::RDI, UNSET as u64, false));
            for group in clear_first..clear_end {
                self.emit_set_capture(group * 2, Gpr::RDI)?;
                self.emit_set_capture(group * 2 + 1, Gpr::RDI)?;
            }
        }
        self.emit_expr(body, self.backtrack_label)?;

        // Zero-width empty-iteration guard.
        self.emit_load_slot(Gpr::RCX, count_slot);
        self.emit_load_slot(Gpr::RDI, start_slot);
        let after_zw = self.buf.label();
        self.buf.cmp_imm_u64(Gpr::RCX, u64::from(min), Gpr::R11);
        self.buf.jcc(Cond::B, after_zw)?;
        self.buf
            .emit(|e| e.alu_rr(Alu::Cmp, Width::W64, R_POS, Gpr::RDI));
        self.buf.jcc(Cond::Ne, after_zw)?;
        match self.dialect {
            Dialect::JavaScript => self.buf.jmp(self.backtrack_label)?,
            Dialect::Python | Dialect::Rust => self.buf.jmp(exit)?,
        }
        self.buf.bind(after_zw);

        if possessive {
            self.emit_load_slot(Gpr::RDI, save_bt_slot);
            self.emit_commit_choice_points(Gpr::RDI)?;
            // `emit_commit_choice_points` clobbers `rcx`; reload `count_slot`.
            self.emit_load_slot(Gpr::RCX, count_slot);
        }

        self.buf.emit(|e| e.alu_ri(Alu::Add, Width::W64, Gpr::RCX, 1));
        self.emit_store_slot_undo(Gpr::RCX, count_slot)?;
        self.buf.jmp(head)?;

        self.buf.bind_aligned2(resume_exit);
        self.emit_bt_pop(R_POS);

        self.buf.bind(exit);
        let _ = fail;
        Ok(())
    }

    fn emit_atomic(&mut self, body: &Expr, fail: Label) -> Result<(), JitCompileError> {
        let save_bt_slot = self.alloc_slot();
        self.emit_store_slot_undo(R_BTSP, save_bt_slot)?;
        self.emit_expr(body, fail)?;
        self.emit_load_slot(Gpr::RDI, save_bt_slot);
        self.emit_commit_choice_points(Gpr::RDI)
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

        if behind {
            let back = fixed_back
                .ok_or(JitCompileError::Unsupported("variable-width lookbehind"))?;
            if back > 0 {
                self.buf.cmp_imm_u64(R_POS, back as u64, Gpr::R11);
                if negative {
                    self.buf.jcc(Cond::B, done)?;
                } else {
                    self.buf.jcc(Cond::B, fail)?;
                }
            }
        }

        self.emit_store_slot_undo(R_POS, save_pos_slot)?;
        self.emit_store_slot_undo(R_BTSP, save_bt_slot)?;
        self.emit_bt_check(2)?;
        self.emit_bt_push_choice(0, body_failed);

        if behind
            && let Some(back) = fixed_back
            && back > 0
        {
            self.buf.sub_imm_u64(R_POS, back as u64, Gpr::R11);
        }

        self.emit_expr(body, self.backtrack_label)?;

        // Body succeeded.
        self.emit_load_slot(R_POS, save_pos_slot);
        self.emit_load_slot(Gpr::RDI, save_bt_slot);
        if negative {
            self.emit_unwind_to(Gpr::RDI)?;
            self.buf.jmp(self.backtrack_label)?;
        } else {
            self.emit_commit_choice_points(Gpr::RDI)?;
            self.buf.jmp(done)?;
        }

        // Body failed (backtracking popped our catch frame and restored inner captures).
        self.buf.bind_aligned2(body_failed);
        self.emit_load_slot(R_POS, save_pos_slot);
        if !negative {
            self.buf.jmp(self.backtrack_label)?;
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
        if !matches!(fold, CaseFold::Ascii | CaseFold::None) {
            return Err(JitCompileError::Unsupported("unicode case-folded backreference"));
        }
        let found = self.buf.label();
        let done = self.buf.label();
        for &g in groups {
            let next_g = self.buf.label();
            let off_s = g * 2 * 8;
            let off_e = (g * 2 + 1) * 8;
            let mem_s = self.mem_at_base(R_CAPS, off_s);
            self.buf.emit(|e| e.mov_rm(Width::W64, Gpr::RDI, mem_s));
            let mem_e = self.mem_at_base(R_CAPS, off_e);
            self.buf.emit(|e| e.mov_rm(Width::W64, Gpr::RSI, mem_e));
            // `UNSET == usize::MAX == -1i64 as u64`.
            self.buf
                .emit(|e| e.alu_ri(Alu::Cmp, Width::W64, Gpr::RDI, -1));
            self.buf.jcc(Cond::E, next_g)?;
            self.buf
                .emit(|e| e.alu_ri(Alu::Cmp, Width::W64, Gpr::RSI, -1));
            self.buf.jcc(Cond::E, next_g)?;
            self.buf
                .emit(|e| e.alu_rr(Alu::Cmp, Width::W64, Gpr::RDI, Gpr::RSI));
            self.buf.jcc(Cond::Be, found)?;
            self.buf.bind(next_g);
        }

        match self.dialect {
            Dialect::JavaScript => self.buf.jmp(done)?,
            Dialect::Python | Dialect::Rust => self.buf.jmp(fail)?,
        }

        // `rdi = cap_start`, `rsi = cap_end`, `rcx = len = rsi - rdi`.
        self.buf.bind(found);
        self.buf.emit(|e| e.mov_rr(Width::W64, Gpr::RCX, Gpr::RSI));
        self.buf
            .emit(|e| e.alu_rr(Alu::Sub, Width::W64, Gpr::RCX, Gpr::RDI));
        // Check `R_END - R_POS >= rcx`.
        self.buf.emit(|e| e.mov_rr(Width::W64, Gpr::RAX, R_END));
        self.buf
            .emit(|e| e.alu_rr(Alu::Sub, Width::W64, Gpr::RAX, R_POS));
        self.buf
            .emit(|e| e.alu_rr(Alu::Cmp, Width::W64, Gpr::RAX, Gpr::RCX));
        self.buf.jcc(Cond::B, fail)?;

        let cmp_loop = self.buf.label();
        let cmp_ok = self.buf.label();
        self.buf.emit(|e| e.mov_rr(Width::W64, Gpr::RSI, R_POS));
        self.buf.bind(cmp_loop);
        self.buf
            .emit(|e| e.test_rr(Width::W64, Gpr::RCX, Gpr::RCX));
        self.buf.jcc(Cond::E, cmp_ok)?;
        self.emit_load_unit(Gpr::RAX, Gpr::RDI);
        self.emit_load_unit(Gpr::RDX, Gpr::RSI);
        if matches!(fold, CaseFold::Ascii) {
            for reg in [Gpr::RAX, Gpr::RDX] {
                let no_fold = self.buf.label();
                self.buf
                    .emit(|e| e.lea(Width::W32, Gpr::R11, Mem::base(reg, -i32::from(b'A'))));
                self.buf.cmp_imm_u32(Gpr::R11, 25);
                self.buf.jcc(Cond::A, no_fold)?;
                self.buf.emit(|e| e.alu_ri(Alu::Add, Width::W32, reg, 32));
                self.buf.bind(no_fold);
            }
        }
        self.buf
            .emit(|e| e.alu_rr(Alu::Cmp, Width::W32, Gpr::RAX, Gpr::RDX));
        self.buf.jcc(Cond::Ne, fail)?;
        self.buf.emit(|e| e.alu_ri(Alu::Add, Width::W64, Gpr::RDI, 1));
        self.buf.emit(|e| e.alu_ri(Alu::Add, Width::W64, Gpr::RSI, 1));
        self.buf.emit(|e| e.alu_ri(Alu::Sub, Width::W64, Gpr::RCX, 1));
        self.buf.jmp(cmp_loop)?;

        self.buf.bind(cmp_ok);
        self.buf.emit(|e| e.mov_rr(Width::W64, R_POS, Gpr::RSI));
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
        let take_no = self.buf.label();
        let done = self.buf.label();
        let mem_s = self.mem_at_base(R_CAPS, group * 2 * 8);
        self.buf.emit(|e| e.mov_rm(Width::W64, Gpr::RAX, mem_s));
        let mem_e = self.mem_at_base(R_CAPS, (group * 2 + 1) * 8);
        self.buf.emit(|e| e.mov_rm(Width::W64, Gpr::RCX, mem_e));
        self.buf
            .emit(|e| e.alu_ri(Alu::Cmp, Width::W64, Gpr::RAX, -1));
        self.buf.jcc(Cond::E, take_no)?;
        self.buf
            .emit(|e| e.alu_ri(Alu::Cmp, Width::W64, Gpr::RCX, -1));
        self.buf.jcc(Cond::E, take_no)?;
        self.buf
            .emit(|e| e.alu_rr(Alu::Cmp, Width::W64, Gpr::RAX, Gpr::RCX));
        self.buf.jcc(Cond::A, take_no)?;
        self.emit_expr(yes, fail)?;
        self.buf.jmp(done)?;
        self.buf.bind(take_no);
        self.emit_expr(no, fail)?;
        self.buf.bind(done);
        Ok(())
    }
}

fn leading_exact_char(expr: &Expr) -> Option<u32> {
    match expr {
        Expr::Atom(crate::hir::Atom::Char(c)) => Some(*c),
        Expr::Literal(v) => v.first().copied(),
        Expr::Concat(items) => {
            for item in items {
                match item {
                    Expr::Empty => {}
                    other => return leading_exact_char(other),
                }
            }
            None
        }
        Expr::Capture { body, .. } | Expr::Atomic(body) => leading_exact_char(body),
        Expr::RepeatAtom {
            atom: crate::hir::Atom::Char(c),
            min,
            ..
        } if *min > 0 => Some(*c),
        _ => None,
    }
}

// ============================================================================
// Part 2: Native Lazy-DFA Scan Kernel Compiler (x86-64)
// ============================================================================

/// Compiles a [`DfaSnapshot`] into a standalone x86-64 scan function with System V AMD64 ABI:
/// `extern "C" fn(ptr: *const u8, end: *const u8, state: i32, out_state: *mut i32) -> isize`.
///
/// Register assignment (all caller-saved — zero prologue/epilogue stack spills):
/// - `rdi`: `cur: *const u8` (current byte pointer)
/// - `rsi`: `end: *const u8` (exclusive end pointer)
/// - `edx`: `state: i32` (current state ID)
/// - `rcx`: `out_state: *mut i32`
/// - `r8`:  `base: *const u8` (initial `ptr`, to compute returned offset `cur - base`)
/// - `eax`: loaded byte `c` (and return value in `rax` at exit)
/// - `r9`, `r10`: scratch
pub fn compile_dfa_kernel(snapshot: &DfaSnapshot) -> Result<Vec<u8>, JitCompileError> {
    if snapshot.num_states == 0 {
        return Err(JitCompileError::Unsupported("empty DFA snapshot"));
    }
    let mut buf = X64Buf::new();
    let n = snapshot.num_states;
    let mut state_labels = Vec::with_capacity(n);
    for _ in 0..n {
        state_labels.push(buf.label());
    }
    let yield_exit = buf.label();
    let dead_exit = buf.label();
    let hit_exit = buf.label();

    // Save `base = ptr` in r8.
    buf.emit(|e| e.mov_rr(Width::W64, Gpr::R8, Gpr::RDI));

    // Bounds check initial `state` (unsigned `< n` also rejects negative states).
    // Zero-extend `edx` into `rdx` before using `rdx` as a 64-bit jump-table index.
    buf.emit(|e| e.mov_rr(Width::W32, Gpr::RDX, Gpr::RDX));
    buf.cmp_imm_u32(Gpr::RDX, n as u32);
    buf.jcc(Cond::Ae, yield_exit)?;

    let table = buf.label();
    let entry = Mem::indexed(Gpr::R9, Gpr::RDX, Scale::S4, 0).expect("rdx is a valid index");
    buf.lea_rip_label(Gpr::R9, table, false);
    buf.emit(|e| e.movsxd_rm(Gpr::R10, entry));
    buf.emit(|e| e.alu_rr(Alu::Add, Width::W64, Gpr::R9, Gpr::R10));
    buf.emit(|e| e.jmp_r(Gpr::R9));

    // Emit each state's tight loop.
    for (state_idx, groups) in snapshot.rows.iter().enumerate() {
        let my_lbl = state_labels[state_idx];
        buf.bind(my_lbl);

        // Pick the group with the most ranges as the implicit fallthrough default.
        let mut fallback_idx = 0usize;
        let mut max_ranges = 0usize;
        for (i, &(_, ref ranges)) in groups.iter().enumerate() {
            if ranges.len() >= max_ranges {
                max_ranges = ranges.len();
                fallback_idx = i;
            }
        }
        let fallback_action = groups.get(fallback_idx).map_or(TRANS_UNCOMPUTED, |&(a, _)| a);

        // Bounds check: if `cur >= end`, yield with `state = state_idx`.
        let eof_lbl = buf.label();
        buf.emit(|e| e.alu_rr(Alu::Cmp, Width::W64, Gpr::RDI, Gpr::RSI));
        buf.jcc(Cond::Ae, eof_lbl)?;

        // Load byte `eax = *cur`.
        buf.emit(|e| e.movzx_rm(Width::W32, Gpr::RAX, Ext::Byte, Mem::base(Gpr::RDI, 0)));

        // Test all non-fallback groups; self-loop is already sorted first.
        for (i, &(action, ref ranges)) in groups.iter().enumerate() {
            if i == fallback_idx || ranges.is_empty() {
                continue;
            }
            let act_lbl = buf.label();
            let next_group = buf.label();
            for &(lo, hi) in ranges {
                buf.branch_in_range(Gpr::RAX, Gpr::R10, u32::from(lo), u32::from(hi), act_lbl)?;
            }
            buf.jmp(next_group)?;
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
        buf.emit(|e| e.load_imm(Gpr::RDX, state_idx as u64, false));
        buf.jmp(yield_exit)?;
    }

    // Shared exits:
    // `hit_exit`: return `cur - base` (>= 0).
    buf.bind(hit_exit);
    buf.emit(|e| e.mov_rr(Width::W64, Gpr::RAX, Gpr::RDI));
    buf.emit(|e| e.alu_rr(Alu::Sub, Width::W64, Gpr::RAX, Gpr::R8));
    buf.emit(|e| e.ret());

    // `dead_exit`: `*out_state = TRANS_DEAD`, return `!(cur - base)`.
    buf.bind(dead_exit);
    buf.emit(|e| e.mov_ri32(Gpr::RDX, TRANS_DEAD as u32));
    // Fall through to `yield_exit`.

    // `yield_exit`: `*out_state = edx`, return `!(cur - base)` (< 0).
    buf.bind(yield_exit);
    buf.emit(|e| e.mov_mr(Width::W32, Mem::base(Gpr::RCX, 0), Gpr::RDX));
    buf.emit(|e| e.mov_rr(Width::W64, Gpr::RAX, Gpr::RDI));
    buf.emit(|e| e.alu_rr(Alu::Sub, Width::W64, Gpr::RAX, Gpr::R8));
    buf.emit(|e| e.not_r(Width::W64, Gpr::RAX));
    buf.emit(|e| e.ret());

    buf.append_jump_table(table, &state_labels)?;
    buf.finish()
}

fn emit_dfa_action(
    buf: &mut X64Buf,
    current_state: i32,
    action: i32,
    state_labels: &[Label],
    yield_exit: Label,
    dead_exit: Label,
    hit_exit: Label,
) -> Result<(), JitCompileError> {
    if action == DFA_HIT {
        buf.jmp(hit_exit)
    } else if action == TRANS_DEAD {
        buf.jmp(dead_exit)
    } else if action == TRANS_UNCOMPUTED {
        buf.emit(|e| e.load_imm(Gpr::RDX, current_state as u32 as u64, false));
        buf.jmp(yield_exit)
    } else {
        buf.emit(|e| e.alu_ri(Alu::Add, Width::W64, Gpr::RDI, 1));
        buf.jmp(state_labels[action as usize])
    }
}
