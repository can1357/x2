//! Forward arm64 assembler over the `isa::arm64` encoders.
//!
//! The `jit` encoders are pure functions returning one instruction word, so [`Arm64Buf`]
//! only appends words and keeps the bookkeeping a forward single-pass compiler needs:
//! labels bound at word positions, fixups for every PC-relative instruction that names a label
//! (`b`, `bl`, `b.cond`, `cbz`/`cbnz`, `tbz`/`tbnz`, `adr`, literal loads), deduplicated
//! 128-bit and 64-bit literal pools and `br_table` jump tables. [`Arm64Buf::finish_function`] appends the
//! jump tables and the pool after the code, resolves every fixup and returns the function's
//! bytes plus its calls to other defined functions, which [`patch_module_calls`] resolves once
//! every function has been placed in the module's code.
//!
//! Scratch registers: `x16`/`x17` ([`SCRATCH0`], [`SCRATCH1`]) are clobbered by
//! [`Arm64Buf::emit_jump_table`] and the constant loaders; `d30`/`d31` are reserved for the
//! backend ([`FP_SCRATCH0`], [`FP_SCRATCH1`]).

use std::collections::HashMap;

use isa::arm64::{
    self as enc, AddSub, Addr, BranchReg, Cond, EmitError, Fpr, Gpr, IndexExt, IntMem, Literal,
    PatchError, Shift, Width,
};

use super::vstack::Label;
use crate::types::CompileError;

/// First scratch GPR (`x16`), never allocated.
pub const SCRATCH0: Gpr = Gpr::X16;
/// Second scratch GPR (`x17`), never allocated.
pub const SCRATCH1: Gpr = Gpr::X17;
/// First scratch FPR (`d30`), never allocated.
pub const FP_SCRATCH0: Fpr = Fpr::d(30).unwrap();
/// Second scratch FPR (`d31`), never allocated.
pub const FP_SCRATCH1: Fpr = Fpr::d(31).unwrap();

/// A call to a defined function to resolve at module link time: `(byte offset of the bl
/// instruction, defined function index)`. [`Arm64Buf::finish_function`] returns offsets relative
/// to the function start; [`patch_module_calls`] takes offsets into the whole module's code.
pub type FuncCallFixup = (usize, u32);

// The linker recognizes this opcode and rewrites only its displacement field.
const BL_PLACEHOLDER: u32 = match enc::bl(0) {
    Ok(word) => word,
    Err(_) => unreachable!(),
};

/// How a label reference is re-encoded once the label's position is known.
#[derive(Clone, Copy, Debug)]
enum FixupKind {
    /// `b`, `bl`, `b.cond`, `cbz`/`cbnz`, `tbz`/`tbnz` (patched with `with_branch_offset`).
    Branch,
    /// `adr rd, label`.
    Adr(Gpr),
    /// `ldr wt/xt` or `ldrsw xt, label`.
    Literal(Literal, Gpr),
    /// `ldr dt, label`.
    LiteralFp(Fpr),
    /// `ldr st, label`.
    LiteralFpS(Fpr),
    /// `ldr qt, label`.
    LiteralQ(Fpr),
}

/// A word that refers to a label.
#[derive(Clone, Copy, Debug)]
struct Arm64Fixup {
    /// Word index of the instruction.
    at: usize,
    label: Label,
    kind: FixupKind,
}

/// One 8-byte literal of the pool.
#[derive(Clone, Copy, Debug)]
struct PoolEntry {
    label: Label,
    bits: u64,
}

/// A `br_table` jump table: 32-bit signed byte offsets from `label` to each target.
#[derive(Clone, Debug)]
struct JumpTable {
    label: Label,
    targets: Box<[Label]>,
}

/// A forward arm64 code buffer for one function at a time.
#[derive(Clone, Debug, Default)]
pub struct Arm64Buf {
    words: Vec<u32>,
    /// Word index of each bound label.
    labels: Vec<Option<usize>>,
    fixups: Vec<Arm64Fixup>,
    pool: Vec<PoolEntry>,
    pool_index: HashMap<u64, Label>,
    /// 16-byte literals (`v128` constants), placed 16-byte aligned before `pool`.
    pool128: Vec<(Label, u128)>,
    pool128_index: HashMap<u128, Label>,
    jump_tables: Vec<JumpTable>,
    /// `(word index, defined function index)` of each `bl` to another function.
    call_fixups: Vec<(usize, u32)>,
    /// Function index reported in errors.
    func: Option<u32>,
}

impl Arm64Buf {
    /// An empty buffer.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the function index reported in errors.
    pub const fn set_func(&mut self, func: Option<u32>) {
        self.func = func;
    }

    const fn emit_error(&self, error: EmitError) -> CompileError {
        match error {
            EmitError::OutOfRange => CompileError::CodeTooLarge { func: self.func },
            error => CompileError::Arm64Emit {
                func: self.func,
                error,
            },
        }
    }

    fn internal(&self, message: &str) -> CompileError {
        CompileError::Unsupported {
            func: self.func,
            message: format!("internal arm64 assembler error: {message}").into(),
        }
    }

    // ---------------------------------------------------------------------------------------
    // Labels and positions.

    /// A new unbound label.
    ///
    /// # Panics
    /// After `u32::MAX` labels.
    pub fn new_label(&mut self) -> Label {
        let label = Label(u32::try_from(self.labels.len()).expect("too many labels"));
        self.labels.push(None);
        label
    }

    /// Binds `label` to the current position.
    pub fn bind_label(&mut self, label: Label) {
        debug_assert!(self.labels[label.index()].is_none(), "label bound twice");
        self.labels[label.index()] = Some(self.words.len());
    }

    /// The word index `label` is bound to, if bound.
    pub fn label_pos_words(&self, label: Label) -> Option<usize> {
        self.labels.get(label.index()).copied().flatten()
    }

    /// The current position in words.
    pub const fn pos_words(&self) -> usize {
        self.words.len()
    }

    /// The current position in bytes from the function start.
    pub const fn pos_bytes(&self) -> usize {
        self.words.len() * 4
    }

    /// The words emitted so far.
    pub fn words(&self) -> &[u32] {
        &self.words
    }

    // ---------------------------------------------------------------------------------------
    // Plain emission.

    /// Appends one instruction word.
    pub fn emit(&mut self, word: u32) {
        self.words.push(word);
    }

    /// Appends the word an encoder produced, or reports its error.
    pub fn emit_res(&mut self, res: Result<u32, EmitError>) -> Result<(), CompileError> {
        let word = res.map_err(|error| self.emit_error(error))?;
        self.words.push(word);
        Ok(())
    }

    /// Appends several instruction words.
    pub fn emit_all(&mut self, words: &[u32]) {
        self.words.extend_from_slice(words);
    }

    /// Appends a label reference whose displacement is filled in by `finish_function`.
    fn emit_fixup(
        &mut self,
        res: Result<u32, EmitError>,
        label: Label,
        kind: FixupKind,
    ) -> Result<(), CompileError> {
        let word = res.map_err(|error| self.emit_error(error))?;
        self.fixups.push(Arm64Fixup {
            at: self.words.len(),
            label,
            kind,
        });
        self.words.push(word);
        Ok(())
    }

    // ---------------------------------------------------------------------------------------
    // Branches and PC-relative forms.

    /// `b label`.
    pub fn b(&mut self, label: Label) -> Result<(), CompileError> {
        self.emit_fixup(enc::b(0), label, FixupKind::Branch)
    }

    /// `bl label` (a local subroutine such as a shared trap stub).
    pub fn bl(&mut self, label: Label) -> Result<(), CompileError> {
        self.emit_fixup(enc::bl(0), label, FixupKind::Branch)
    }

    /// `bl` to defined function `func_idx`, resolved by [`patch_module_calls`].
    pub fn bl_func(&mut self, func_idx: u32) {
        self.call_fixups.push((self.words.len(), func_idx));
        self.words.push(BL_PLACEHOLDER);
    }

    /// `b.cond label`.
    pub fn b_cond(&mut self, cond: Cond, label: Label) -> Result<(), CompileError> {
        self.emit_fixup(enc::b_cond(cond, 0), label, FixupKind::Branch)
    }

    /// `cbz rt, label`, or `cbnz` when `nonzero`.
    pub fn cbz(
        &mut self,
        nonzero: bool,
        w: Width,
        rt: Gpr,
        label: Label,
    ) -> Result<(), CompileError> {
        self.emit_fixup(enc::cbz(nonzero, w, rt, 0), label, FixupKind::Branch)
    }

    /// `tbz rt, #bit, label`, or `tbnz` when `nonzero`.
    pub fn tbz(
        &mut self,
        nonzero: bool,
        rt: Gpr,
        bit: u32,
        label: Label,
    ) -> Result<(), CompileError> {
        self.emit_fixup(enc::tbz(nonzero, rt, bit, 0), label, FixupKind::Branch)
    }

    /// `adr rd, label`.
    pub fn adr(&mut self, rd: Gpr, label: Label) -> Result<(), CompileError> {
        self.emit_fixup(enc::adr(rd, 0), label, FixupKind::Adr(rd))
    }

    /// `ldr wt/xt` or `ldrsw xt` from the literal at `label`.
    pub fn ldr_literal(
        &mut self,
        kind: Literal,
        rt: Gpr,
        label: Label,
    ) -> Result<(), CompileError> {
        self.emit_fixup(
            enc::ldr_literal(kind, rt, 0),
            label,
            FixupKind::Literal(kind, rt),
        )
    }

    /// `ldr dt` from the literal at `label`.
    pub fn ldr_literal_fp(&mut self, rt: Fpr, label: Label) -> Result<(), CompileError> {
        self.emit_fixup(enc::ldr_literal_fp(rt, 0), label, FixupKind::LiteralFp(rt))
    }

    /// `ldr st` from the literal at `label`.
    pub fn ldr_literal_fp_s(&mut self, rt: Fpr, label: Label) -> Result<(), CompileError> {
        self.emit_fixup(enc::ldr_literal_fp_s(rt, 0), label, FixupKind::LiteralFpS(rt))
    }

    /// `ldr qt` from the 16-byte literal at `label`.
    pub fn ldr_literal_q(&mut self, rt: Fpr, label: Label) -> Result<(), CompileError> {
        self.emit_fixup(enc::ldr_literal_q(rt, 0), label, FixupKind::LiteralQ(rt))
    }

    // ---------------------------------------------------------------------------------------
    // Constants.

    /// The pool label of the 8-byte literal `bits` (deduplicated; an `f32` literal sits in
    /// the low four bytes).
    pub fn pool_label(&mut self, bits: u64) -> Label {
        if let Some(&label) = self.pool_index.get(&bits) {
            return label;
        }
        let label = self.new_label();
        self.pool.push(PoolEntry { label, bits });
        self.pool_index.insert(bits, label);
        label
    }

    /// Sets `rd` to `val` with the shortest `movz`/`movn`/`movk`/`orr` sequence (at most four
    /// instructions, no pool access). A value that fits 32 bits uses the `w` form, which
    /// clears the upper half.
    pub fn load_imm64(&mut self, rd: Gpr, val: u64) -> Result<(), CompileError> {
        let seq = enc::imm_sequence(rd, val).map_err(|error| self.emit_error(error))?;
        self.words.extend_from_slice(seq.words());
        Ok(())
    }

    /// Sets the double register `rd` to the bit pattern `bits`: `movi` for byte masks
    /// (including 0), `fmov #imm` for the 8-bit immediates, `x16` + `fmov` when the integer
    /// sequence is at most two instructions, else a literal-pool load. Clobbers `x16`.
    pub fn load_f64_const(&mut self, rd: Fpr, bits: u64) -> Result<(), CompileError> {
        if let Ok(word) = enc::movi(rd, bits) {
            self.words.push(word);
            return Ok(());
        }
        if let Ok(word) = enc::fmov_imm(rd, bits) {
            self.words.push(word);
            return Ok(());
        }
        let seq = enc::imm_sequence(SCRATCH0, bits).map_err(|error| self.emit_error(error))?;
        if seq.len() <= 2 {
            self.words.extend_from_slice(seq.words());
            return self.emit_res(enc::fmov_from_gpr(rd, SCRATCH0));
        }
        let label = self.pool_label(bits);
        self.ldr_literal_fp(rd, label)
    }

    /// Sets the single register `rd` to the bit pattern `bits` (`movi` for 0, immediate
    /// `fmov` when encodable, otherwise a bit copy from `w16`). May clobber `x16`.
    pub fn load_f32_const(&mut self, rd: Fpr, bits: u32) -> Result<(), CompileError> {
        if bits == 0 {
            return self.emit_res(enc::movi(rd, 0));
        }
        // The single form shares the double form's imm8; only the `ftype` bit differs.
        if let Ok(word) = enc::fmov_imm(rd, f64::from(f32::from_bits(bits)).to_bits()) {
            self.emit(word & !(1 << 22));
            return Ok(());
        }
        self.load_imm64(SCRATCH0, u64::from(bits))?;
        self.emit_res(enc::fmov_s_from_gpr(rd, SCRATCH0))
    }

    /// Sets the 128-bit register `rd` to `bits` (lane 0 in the low bytes): `movi` for byte
    /// masks repeated in both halves and for one repeated byte, the 64-bit loader when the
    /// high half is zero (scalar writes clear it), else a 16-byte literal-pool load. May
    /// clobber `x16`.
    pub fn load_v128_const(&mut self, rd: Fpr, bits: u128) -> Result<(), CompileError> {
        let (lo, hi) = (bits as u64, (bits >> 64) as u64);
        if lo == hi && let Ok(word) = enc::movi_2d(rd, lo) {
            self.words.push(word);
            return Ok(());
        }
        let bytes = bits.to_le_bytes();
        if bytes.iter().all(|&b| b == bytes[0]) {
            self.words.push(enc::movi_16b(rd, bytes[0]));
            return Ok(());
        }
        if hi == 0 {
            return self.load_f64_const(rd, lo);
        }
        let label = if let Some(&label) = self.pool128_index.get(&bits) {
            label
        } else {
            let label = self.new_label();
            self.pool128.push((label, bits));
            self.pool128_index.insert(bits, label);
            label
        };
        self.ldr_literal_q(rd, label)
    }

    /// Indirect jump through a table of `targets` indexed by the 32-bit value in `idx_reg`
    /// (already clamped to `targets.len() - 1` by the caller):
    ///
    /// ```text
    /// adr   x16, table
    /// ldrsw x17, [x16, w_idx, uxtw #2]
    /// add   x16, x16, x17
    /// br    x16
    /// ```
    ///
    /// The table of 32-bit byte offsets from `table` is placed after the function's code.
    /// Clobbers `x16` and `x17`.
    pub fn emit_jump_table(&mut self, idx_reg: Gpr, targets: &[Label]) -> Result<(), CompileError> {
        let label = self.new_label();
        self.adr(SCRATCH0, label)?;
        self.emit_res(enc::ldst(
            IntMem::Ldrsw,
            SCRATCH1,
            Addr::Index(SCRATCH0, idx_reg, IndexExt::Uxtw, true),
        ))?;
        self.emit_res(enc::add_shifted(
            AddSub::Add,
            Width::X,
            SCRATCH0,
            SCRATCH0,
            SCRATCH1,
            Shift::Lsl,
            0,
        ))?;
        self.emit_res(enc::branch_reg(BranchReg::Br, SCRATCH0))?;
        self.jump_tables.push(JumpTable {
            label,
            targets: targets.into(),
        });
        Ok(())
    }

    // ---------------------------------------------------------------------------------------
    // Finishing.

    /// The word of `fixup` re-encoded for a displacement of `offset` bytes.
    fn patched(&self, fixup: Arm64Fixup, offset: i64) -> Result<u32, CompileError> {
        let res = match fixup.kind {
            FixupKind::Branch => {
                let word = self.words[fixup.at];
                return enc::with_branch_offset(word, offset).map_err(|error| match error {
                    PatchError::OutOfRange => CompileError::CodeTooLarge { func: self.func },
                    PatchError::NotBranch | PatchError::OutOfBounds => {
                        self.internal("fixup does not point at a branch")
                    }
                });
            }
            FixupKind::Adr(rd) => enc::adr(rd, offset),
            FixupKind::Literal(kind, rt) => enc::ldr_literal(kind, rt, offset),
            FixupKind::LiteralFp(rt) => enc::ldr_literal_fp(rt, offset),
            FixupKind::LiteralFpS(rt) => enc::ldr_literal_fp_s(rt, offset),
            FixupKind::LiteralQ(rt) => enc::ldr_literal_q(rt, offset),
        };
        res.map_err(|error| self.emit_error(error))
    }

    fn bound(&self, label: Label) -> Result<usize, CompileError> {
        self.label_pos_words(label)
            .ok_or_else(|| self.internal(&format!("label {} used but never bound", label.0)))
    }

    /// Rotate counted loops before the caller records the function's executable length.
    pub fn rotate_compare_tests(&mut self) {
        let mut rotations = Vec::new();
        for fixup in &self.fixups {
            if !matches!(fixup.kind, FixupKind::Branch) || self.words[fixup.at] >> 26 != 0b000101 {
                continue;
            }
            let Some(head) = self.label_pos_words(fixup.label) else { continue };
            if head + 1 >= fixup.at {
                continue;
            }
            let cmp = self.words[head];
            // CMP/CMN are flag-setting ADD/SUB with Rd = ZR (shifted GPR or immediate).
            if cmp & 0x3f20_001f != 0x2b00_001f && cmp & 0x3f80_001f != 0x3100_001f {
                continue;
            }
            let branch = self.words[head + 1];
            if branch & 0xff00_0010 != 0x5400_0000 || branch & 0xf >= 14 {
                continue;
            }
            let Ok(i) = self.fixups.binary_search_by_key(&(head + 1), |f| f.at) else { continue };
            let exit = self.fixups[i];
            if !matches!(exit.kind, FixupKind::Branch)
                || self.label_pos_words(exit.label) != Some(fixup.at + 1)
            {
                continue;
            }
            rotations.push((fixup.at, head, cmp, branch ^ 1));
        }
        if rotations.is_empty() {
            return;
        }

        let mut bound: Vec<_> = self.labels.iter().flatten().copied().collect();
        bound.sort_unstable();
        rotations.retain(|&(_, head, _, _)| bound.binary_search(&(head + 1)).is_err());
        if rotations.is_empty() {
            return;
        }

        let shift_word = |at| at + rotations.partition_point(|&(pos, ..)| pos <= at);
        let shift_label = |at| at + rotations.partition_point(|&(pos, ..)| pos < at);
        let new_end = self.words.len() + rotations.len();
        // Unbound references here are jump tables or literals. Include the pool's alignment
        // word in the upper bound, and skip the optimization if insertion might overflow.
        let upper = new_end + self.pool128.len() * 4 + 3 + self.pool.len() * 2 + 1
            + self.jump_tables.iter().map(|t| t.targets.len()).sum::<usize>();
        for fixup in &self.fixups {
            let at = shift_word(fixup.at);
            if let Some(target) = self.label_pos_words(fixup.label) {
                let delta = (shift_label(target) as i64 - at as i64) * 4;
                if self.patched(*fixup, delta).is_err() {
                    return;
                }
            } else if !matches!(fixup.kind, FixupKind::Branch)
                && ((upper - at) as i64) * 4 >= enc::BCOND_RANGE
            {
                return;
            }
        }
        for &(at, head, _, branch) in &rotations {
            let delta = (shift_label(head + 2) as i64 - shift_word(at) as i64) * 4;
            if enc::with_branch_offset(branch, delta).is_err() {
                return;
            }
        }

        for label in self.labels.iter_mut().flatten() {
            *label = shift_label(*label);
        }
        for (at, _) in &mut self.call_fixups {
            *at = shift_word(*at);
        }
        for fixup in &mut self.fixups {
            if let Ok(i) = rotations.binary_search_by_key(&fixup.at, |&(at, ..)| at) {
                let target = shift_label(rotations[i].1 + 2);
                fixup.label = Label(u32::try_from(self.labels.len()).expect("too many labels"));
                self.labels.push(Some(target));
            }
            fixup.at = shift_word(fixup.at);
        }
        let mut end = self.words.len();
        self.words.resize(new_end, 0);
        for (i, &(at, _, cmp, branch)) in rotations.iter().enumerate().rev() {
            self.words.copy_within(at..end, at + i + 1);
            self.words[at + i] = cmp;
            self.words[at + i + 1] = branch;
            end = at;
        }
    }

    /// Move a loop-header register test to the back edge when its exit is the back edge's
    /// fallthrough. Initial entry still runs the original test.
    fn rotate_register_tests(&mut self, fixups: &[Arm64Fixup]) -> Result<(), CompileError> {
        const UNCONDITIONAL_BRANCH: u32 = 0x1400_0000;
        const BRANCH_OPCODE_MASK: u32 = 0xfc00_0000;
        const REGISTER_TEST_MASK: u32 = 0x7e00_0000;
        const INVERT_REGISTER_TEST: u32 = 1 << 24;

        for &fixup in fixups {
            if !matches!(fixup.kind, FixupKind::Branch)
                || self.words[fixup.at] & BRANCH_OPCODE_MASK != UNCONDITIONAL_BRANCH
            {
                continue;
            }
            let head = self.bound(fixup.label)?;
            if head >= fixup.at {
                continue;
            }
            let test = self.words[head];
            // CBZ/CBNZ and TBZ/TBNZ read only the encoded register, not the flags.
            if !matches!(test & REGISTER_TEST_MASK, 0x3400_0000 | 0x3600_0000)
                || enc::branch_offset(test) != Some(((fixup.at + 1 - head) as i64) * 4)
            {
                continue;
            }
            let back = -(((fixup.at - head - 1) as i64) * 4);
            if let Ok(word) = enc::with_branch_offset(test ^ INVERT_REGISTER_TEST, back) {
                self.words[fixup.at] = word;
            }
        }
        Ok(())
    }

    /// Completes the function: appends the jump tables and the aligned literal pools,
    /// resolves every label reference, pads with `nop` to a multiple of 16 bytes, and returns
    /// the bytes plus the calls to other defined functions (byte offsets relative to the
    /// function start). The buffer is then empty and ready for the next function.
    pub fn finish_function(&mut self) -> Result<(Vec<u8>, Vec<FuncCallFixup>), CompileError> {
        // Jump tables: one word per target, filled once every label is final.
        let mut table_words = Vec::new();
        for table in core::mem::take(&mut self.jump_tables) {
            self.bind_label(table.label);
            for &target in &table.targets {
                table_words.push((self.words.len(), table.label, target));
                self.words.push(0);
            }
        }
        // 16-byte literals first, 16-byte aligned (functions start 16-byte aligned), which
        // keeps the 8-byte pool after them aligned too.
        if !self.pool128.is_empty() {
            while self.words.len() % 4 != 0 {
                self.words.push(enc::NOP);
            }
            for (label, bits) in core::mem::take(&mut self.pool128) {
                self.bind_label(label);
                self.words.extend((0..4).map(|i| (bits >> (32 * i)) as u32));
            }
        }
        // Literal pool, 8-byte aligned.
        if !self.pool.is_empty() {
            if self.words.len() % 2 != 0 {
                self.words.push(enc::NOP);
            }
            for entry in core::mem::take(&mut self.pool) {
                self.bind_label(entry.label);
                self.words.push(entry.bits as u32);
                self.words.push((entry.bits >> 32) as u32);
            }
        }
        while self.words.len() % 4 != 0 {
            self.words.push(enc::NOP);
        }

        let fixups = core::mem::take(&mut self.fixups);
        for &fixup in &fixups {
            let target = self.bound(fixup.label)?;
            let offset = (target as i64 - fixup.at as i64) * 4;
            self.words[fixup.at] = self.patched(fixup, offset)?;
        }
        self.rotate_register_tests(&fixups)?;
        for (at, table, target) in table_words {
            let base = self.bound(table)?;
            let target = self.bound(target)?;
            let offset = i32::try_from((target as i64 - base as i64) * 4)
                .map_err(|_| CompileError::CodeTooLarge { func: self.func })?;
            self.words[at] = offset as u32;
        }

        let calls = core::mem::take(&mut self.call_fixups)
            .into_iter()
            .map(|(at, func)| (at * 4, func))
            .collect();
        let bytes = self.words.iter().flat_map(|word| word.to_le_bytes()).collect();
        self.words.clear();
        self.labels.clear();
        self.pool_index.clear();
        self.pool128_index.clear();
        Ok((bytes, calls))
    }
}

/// Resolves the `bl` instructions of `fixups` (byte offsets into `code`, defined function
/// indices) against `func_offsets` (byte offset of each defined function in `code`).
pub fn patch_module_calls(
    code: &mut [u8],
    func_offsets: &[usize],
    fixups: &[FuncCallFixup],
) -> Result<(), CompileError> {
    let internal = |message: String| CompileError::Unsupported {
        func: None,
        message: format!("internal arm64 link error: {message}").into(),
    };
    for &(at, func) in fixups {
        let target = *func_offsets
            .get(func as usize)
            .ok_or_else(|| internal(format!("call to unknown function {func}")))?;
        let bytes = code
            .get(at..at + 4)
            .and_then(|bytes| <[u8; 4]>::try_from(bytes).ok())
            .ok_or_else(|| internal(format!("call fixup at {at} is outside the code")))?;
        let word = u32::from_le_bytes(bytes);
        if word & 0xfc00_0000 != BL_PLACEHOLDER {
            return Err(internal(format!("call fixup at {at} is not a bl")));
        }
        let word = enc::with_branch_offset(word, target as i64 - at as i64)
            .map_err(|_| CompileError::CodeTooLarge { func: None })?;
        code[at..at + 4].copy_from_slice(&word.to_le_bytes());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use isa::arm64::decode;

    use super::*;

    fn x(n: u8) -> Gpr {
        Gpr::x(n).unwrap()
    }

    fn d(n: u8) -> Fpr {
        Fpr::d(n).unwrap()
    }

    fn word_at(code: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(code[at..at + 4].try_into().unwrap())
    }

    fn decode_at(code: &[u8], at: usize) -> isa::Decoded {
        decode(word_at(code, at), at as u64)
    }

    #[test]
    fn branches_resolve_forward_and_backward() {
        let mut buf = Arm64Buf::new();
        let top = buf.new_label();
        let end = buf.new_label();
        buf.bind_label(top);
        buf.emit(enc::NOP);
        buf.b(end).unwrap();
        buf.b_cond(Cond::Ne, top).unwrap();
        buf.cbz(true, Width::W, x(3), end).unwrap();
        buf.tbz(false, x(5), 33, top).unwrap();
        buf.bl(end).unwrap();
        buf.bind_label(end);
        buf.emit_res(enc::branch_reg(BranchReg::Ret, Gpr::LR)).unwrap();
        let (code, calls) = buf.finish_function().unwrap();
        assert!(calls.is_empty());
        assert_eq!(code.len(), 32);

        let end_at = 24;
        assert_eq!(decode_at(&code, 4).target, Some(end_at));
        let bne = decode_at(&code, 8);
        assert!(bne.text.starts_with("b.ne"), "{}", bne.text);
        assert_eq!(bne.target, Some(0));
        let cbnz = decode_at(&code, 12);
        assert!(cbnz.text.starts_with("cbnz w3"), "{}", cbnz.text);
        assert_eq!(cbnz.target, Some(end_at));
        let tbz = decode_at(&code, 16);
        assert!(tbz.text.starts_with("tbz x5, #33"), "{}", tbz.text);
        assert_eq!(tbz.target, Some(0));
        assert_eq!(decode_at(&code, 20).target, Some(end_at));
        assert_eq!(decode_at(&code, 24).text, "ret");
        assert_eq!(decode_at(&code, 28).text, "nop");
    }

    #[test]
    fn unbound_label_is_an_error() {
        let mut buf = Arm64Buf::new();
        let label = buf.new_label();
        buf.b(label).unwrap();
        assert!(matches!(
            buf.finish_function(),
            Err(CompileError::Unsupported { .. })
        ));
    }

    #[test]
    fn jump_table_entries_are_offsets_from_the_table() {
        let mut buf = Arm64Buf::new();
        let targets: Vec<Label> = (0..3).map(|_| buf.new_label()).collect();
        buf.emit_jump_table(x(2), &[targets[2], targets[0], targets[1], targets[2]])
            .unwrap();
        for &target in &targets {
            buf.bind_label(target);
            buf.emit(enc::NOP);
        }
        let (code, _) = buf.finish_function().unwrap();
        // 4 dispatch words + 3 target nops, then the 4-entry table at word 7.
        let table = 28;
        let adr = decode_at(&code, 0);
        assert!(adr.text.starts_with("adr x16"), "{}", adr.text);
        assert_eq!(adr.target, Some(table));
        assert_eq!(decode_at(&code, 12).text, "br x16");
        let entry = |i: usize| word_at(&code, table as usize + 4 * i) as i32;
        assert_eq!(entry(0), 24 - 28);
        assert_eq!(entry(1), 16 - 28);
        assert_eq!(entry(2), 20 - 28);
        assert_eq!(entry(3), 24 - 28);
        assert_eq!(code.len(), 48);
        assert_eq!(code.len() % 16, 0);
    }

    #[test]
    fn f64_constants_pick_the_cheapest_form() {
        let mut buf = Arm64Buf::new();
        buf.load_f64_const(d(0), 0).unwrap();
        buf.load_f64_const(d(1), 1.0f64.to_bits()).unwrap();
        buf.load_f64_const(d(2), 1.1f64.to_bits()).unwrap();
        buf.load_f64_const(d(3), 1.1f64.to_bits()).unwrap();
        buf.load_f64_const(d(4), 0x4010_0000_0000_0001).unwrap();
        let (code, _) = buf.finish_function().unwrap();

        assert!(decode_at(&code, 0).text.starts_with("movi d0"), "{}", decode_at(&code, 0).text);
        assert!(decode_at(&code, 4).text.starts_with("fmov d1, #1.0"));
        let first = decode_at(&code, 8);
        let second = decode_at(&code, 12);
        assert!(first.text.starts_with("ldr d2"), "{}", first.text);
        assert!(second.text.starts_with("ldr d3"), "{}", second.text);
        // Both loads share one deduplicated, 8-byte aligned literal.
        let literal = first.target.unwrap() as usize;
        assert_eq!(second.target, Some(literal as u64));
        assert_eq!(literal % 8, 0);
        let bits = u64::from_le_bytes(code[literal..literal + 8].try_into().unwrap());
        assert_eq!(bits, 1.1f64.to_bits());
        // Two-instruction integer pattern: movz/movk into x16, then fmov.
        let fmov = decode_at(&code, 24);
        assert_eq!(fmov.text, "fmov d4, x16");
        assert_eq!(code.len() % 16, 0);
    }

    #[test]
    fn f32_and_integer_constants() {
        let mut buf = Arm64Buf::new();
        buf.load_f32_const(d(7), 0).unwrap();
        buf.load_f32_const(d(8), 1.5f32.to_bits()).unwrap();
        buf.load_imm64(x(9), u64::MAX).unwrap();
        buf.load_imm64(x(10), 0x1234_5678_9abc_def0).unwrap();
        let words = buf.words().to_vec();
        assert_eq!(words.len(), 1 + 1 + 1 + 4);
        assert!(decode(words[0], 0).text.starts_with("movi d7"));
        assert_eq!(words[1], 0x1e2f_1008, "fmov s8, #1.5");
        assert_eq!(decode(words[1], 0).text, "fmov s8, #1.5");
        assert_eq!(decode(words[2], 0).text, "mov x9, #18446744073709551615");
        let (code, _) = buf.finish_function().unwrap();
        assert_eq!(code.len(), 32);
    }

    #[test]
    fn literal_pool_with_misaligned_code_is_padded() {
        let mut buf = Arm64Buf::new();
        let label = buf.pool_label(0xdead_beef_cafe_f00d);
        buf.ldr_literal(Literal::X, x(1), label).unwrap();
        let (code, _) = buf.finish_function().unwrap();
        let ldr = decode_at(&code, 0);
        assert!(ldr.text.starts_with("ldr x1"), "{}", ldr.text);
        assert_eq!(ldr.target, Some(8));
        assert_eq!(decode_at(&code, 4).text, "nop");
        assert_eq!(word_at(&code, 8), 0xcafe_f00d);
        assert_eq!(word_at(&code, 12), 0xdead_beef);
        assert_eq!(code.len(), 16);
    }

    #[test]
    fn module_calls_are_patched_after_concatenation() {
        let mut buf = Arm64Buf::new();
        buf.emit(enc::NOP);
        buf.bl_func(1);
        let (first, first_calls) = buf.finish_function().unwrap();
        assert_eq!(first_calls, vec![(4, 1)]);

        buf.bl_func(0);
        buf.bl_func(1);
        let (second, second_calls) = buf.finish_function().unwrap();
        assert_eq!(second_calls, vec![(0, 0), (4, 1)]);

        let mut code = first;
        let second_at = code.len();
        code.extend_from_slice(&second);
        let mut fixups = first_calls;
        fixups.extend(second_calls.iter().map(|&(at, func)| (second_at + at, func)));
        patch_module_calls(&mut code, &[0, second_at], &fixups).unwrap();

        assert_eq!(enc::branch_target(&code, 0, 4), Ok(second_at as u64));
        assert_eq!(enc::branch_target(&code, 0, second_at), Ok(0));
        assert_eq!(enc::branch_target(&code, 0, second_at + 4), Ok(second_at as u64));
        assert!(decode_at(&code, second_at).text.starts_with("bl"));

        assert!(patch_module_calls(&mut code, &[0], &[(4, 3)]).is_err());
        assert!(patch_module_calls(&mut code, &[0, 0], &[(0, 1)]).is_err(), "not a bl");
    }

    #[test]
    fn buffer_is_reusable_after_finish() {
        let mut buf = Arm64Buf::new();
        let label = buf.new_label();
        buf.bind_label(label);
        buf.b(label).unwrap();
        buf.finish_function().unwrap();
        assert_eq!(buf.pos_words(), 0);
        let label = buf.new_label();
        assert_eq!(label, Label(0));
        buf.emit(enc::NOP);
        buf.bind_label(label);
        buf.b(label).unwrap();
        let (code, _) = buf.finish_function().unwrap();
        assert_eq!(decode_at(&code, 4).target, Some(4));
    }
}
