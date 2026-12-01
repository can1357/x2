//! Forward x86-64 assembler over the `isa::x64` encoder.
//!
//! `isa::x64::Emitter` fills its buffer backwards, so [`X64Buf`] encodes one instruction
//! at a time into a small scratch buffer and appends the result: no instruction encoding is
//! duplicated here. On top of that it keeps what a forward single-pass compiler needs: labels
//! bound at byte offsets, `rel32` fixups for forward branches and `[rip + disp32]` operands
//! that name a label (backward branches take the short form when it reaches), a deduplicated
//! constant pool, and `br_table` jump tables. [`X64Buf::finish_function`] appends the jump
//! tables and the 16-byte aligned pool after the code and resolves every fixup;
//! [`patch_module_calls`] resolves calls between defined functions once the module's code is
//! concatenated.
//!
//! Scratch registers: `r11` ([`SCRATCH`]) and `xmm15` ([`FP_SCRATCH`]) are never allocated;
//! [`X64Buf::emit_jump_table`] clobbers `r11` and its index register.

use std::collections::HashMap;

use isa::x64::{
    Alu, Cond, EmitError, Emitter, Fixup, Gpr, Mem, PdOp, PsOp, Scale, Width, Xmm,
};

use super::vstack::Label;
use crate::types::CompileError;

/// The scratch GPR (`r11`), never allocated.
pub const SCRATCH: Gpr = Gpr::R11;
/// The scratch SSE register (`xmm15`), never allocated.
pub const FP_SCRATCH: Xmm = Xmm::XMM15;

/// Bytes of the scratch buffer one instruction is encoded into (x86 instructions are at most
/// 15 bytes).
const SCRATCH_BYTES: usize = 32;

/// Bytes of one constant-pool entry: a 16-byte aligned `xmmword`, so 128-bit operands
/// (`v128` constants, `andpd`/`xorpd` masks) can read it directly.
const POOL_ENTRY_BYTES: usize = 16;

/// A `rel32` displacement to resolve: the field's offset, the end of its instruction (what the
/// displacement is relative to) and the label it reaches.
#[derive(Clone, Copy, Debug)]
struct X64Fixup {
    field: usize,
    end: usize,
    label: Label,
}

/// A loop-header TEST/CMP immediately followed by a conditional exit.
#[derive(Clone, Copy, Debug)]
struct LoopTest {
    head: usize,
    branch: usize,
    body: usize,
    cond: Cond,
    exit: Label,
}

/// The emitted back jump at the current end of the buffer, if it has a simple header.
#[derive(Clone, Copy, Debug)]
struct LoopBackEdge {
    at: usize,
    end: usize,
    test: LoopTest,
}

/// A `br_table` jump table: 32-bit signed byte offsets from `label` to each target.
#[derive(Clone, Debug)]
struct X64JumpTable {
    label: Label,
    targets: Box<[Label]>,
}

/// Runs `f` on an emitter whose next instruction ends at execution address `end`, returning
/// what `f` returned and the start of the bytes it placed in the reusable scratch buffer.
fn encode<R>(
    scratch: &mut [u8; SCRATCH_BYTES],
    end: u64,
    f: impl FnOnce(&mut Emitter<'_>) -> R,
) -> (R, usize) {
    let mut emitter = Emitter::new(scratch, end.wrapping_sub(SCRATCH_BYTES as u64));
    let value = f(&mut emitter);
    let start = emitter
        .finish()
        .expect("x64 instruction exceeds the scratch buffer");
    (value, start)
}

/// The 128-bit pattern holding `bits` in all four 32-bit lanes.
const fn splat32(bits: u32) -> u128 {
    splat64(((bits as u64) << 32) | bits as u64)
}

/// The 128-bit pattern holding `bits` in both 64-bit lanes.
pub const fn splat64(bits: u64) -> u128 {
    ((bits as u128) << 64) | bits as u128
}

/// A forward x86-64 code buffer for one function at a time.
#[derive(Clone, Debug, Default)]
pub struct X64Buf {
    bytes: Vec<u8>,
    scratch: [u8; SCRATCH_BYTES],
    /// Byte offset of each bound label.
    labels: Vec<Option<usize>>,
    fixups: Vec<X64Fixup>,
    loop_head: Option<usize>,
    /// End of a copyable TEST/CMP emitted at `loop_head`.
    loop_test_end: Option<usize>,
    loop_tests: Vec<LoopTest>,
    loop_back_edge: Option<LoopBackEdge>,
    /// Labels bound consecutively at the same tail position.
    tail_labels: Vec<Label>,
    pool: Vec<(Label, u128)>,
    pool_index: HashMap<u128, Label>,
    jump_tables: Vec<X64JumpTable>,
    /// `(byte offset of the call instruction, defined function index)`.
    call_fixups: Vec<(usize, u32)>,
    /// Function index reported in errors.
    func: Option<u32>,
}

impl X64Buf {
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
            error => CompileError::X64Emit {
                func: self.func,
                error,
            },
        }
    }

    fn internal(&self, message: &str) -> CompileError {
        CompileError::Unsupported {
            func: self.func,
            message: format!("internal x86-64 assembler error: {message}").into(),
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
        let pos = self.bytes.len();
        if self.tail_labels.first().and_then(|&l| self.label_pos(l)) != Some(pos) {
            self.tail_labels.clear();
        }
        if let Some(edge) = self.loop_back_edge
            && edge.end == pos && edge.test.exit == label
        {
            if self.rotate_loop(edge) {
                for &alias in &self.tail_labels {
                    self.labels[alias.index()] = Some(self.bytes.len());
                }
                if self.loop_head == Some(pos) {
                    self.loop_head = Some(self.bytes.len());
                }
            }
            self.loop_back_edge = None;
        }
        self.labels[label.index()] = Some(self.bytes.len());
        self.tail_labels.push(label);
    }

    /// Binds the start of a loop. If a test starts at this position, it may be rotated.
    pub fn bind_loop_header(&mut self, label: Label) {
        self.bind_label(label);
        self.loop_head = Some(self.bytes.len());
        self.loop_test_end = None;
    }

    /// Marks a TEST/CMP with non-PC-relative operands, whose bytes are safe to copy.
    pub fn mark_test(&mut self, start: usize) {
        if self.loop_head == Some(start) {
            self.loop_test_end = Some(self.bytes.len());
        }
    }

    /// Leave the entry test in place and replace the back jump with a copy of the test
    /// and an inverted branch to the body. The loop exit is the back edge's fallthrough.
    fn rotate_loop(&mut self, edge: LoopBackEdge) -> bool {
        let LoopTest { head, branch, body, cond, .. } = edge.test;
        let jcc = edge.at + (branch - head);
        let short = i8::try_from(body as i64 - (jcc as i64 + 2));
        let near = i32::try_from(body as i64 - (jcc as i64 + 6));
        if short.is_err() && near.is_err() {
            return false;
        }
        self.bytes.truncate(edge.at);
        self.bytes.extend_from_within(head..branch);
        if let Ok(rel) = short {
            self.emit(|e| e.jcc_rel8(cond.invert(), rel));
        } else {
            self.emit(|e| e.jcc_rel32(cond.invert(), near.unwrap()));
        }
        true
    }

    /// The byte offset `label` is bound to, if bound.
    pub fn label_pos(&self, label: Label) -> Option<usize> {
        self.labels.get(label.index()).copied().flatten()
    }

    /// The current position in bytes from the function start.
    pub const fn pos(&self) -> usize {
        self.bytes.len()
    }

    /// The bytes emitted so far.
    pub fn code(&self) -> &[u8] {
        &self.bytes
    }

    // ---------------------------------------------------------------------------------------
    // Plain emission.

    /// Appends the instruction `f` encodes.
    ///
    /// Emit exactly one instruction per call: the underlying emitter fills backwards, so
    /// several instructions would land in reverse order. Branch and RIP-relative forms that
    /// name labels go through the dedicated methods.
    ///
    /// # Panics
    /// When the encoded bytes exceed the 32-byte scratch buffer.
    pub fn emit(&mut self, f: impl FnOnce(&mut Emitter<'_>)) {
        let ((), start) = encode(&mut self.scratch, 0, f);
        self.bytes.extend_from_slice(&self.scratch[start..]);
    }

    /// Appends raw bytes.
    pub fn emit_bytes(&mut self, bytes: &[u8]) {
        self.bytes.extend_from_slice(bytes);
    }

    /// Appends the instruction `f` encodes, which ends at position `end` (so the emitter's
    /// absolute-target branch forms compute the right displacement).
    fn emit_ending_at(
        &mut self,
        end: usize,
        f: impl FnOnce(&mut Emitter<'_>) -> Result<(), EmitError>,
    ) -> Result<(), CompileError> {
        let (res, start) = encode(&mut self.scratch, end as u64, f);
        res.map_err(|error| self.emit_error(error))?;
        let code = &self.scratch[start..];
        debug_assert_eq!(self.bytes.len() + code.len(), end);
        self.bytes.extend_from_slice(code);
        Ok(())
    }

    /// Appends a `rel32` branch encoded by `f` and records its fixup to `label`.
    fn emit_rel32(&mut self, label: Label, f: impl FnOnce(&mut Emitter<'_>) -> Fixup) {
        let (fixup, start) = encode(&mut self.scratch, 0, f);
        let field = self.bytes.len() + (fixup.field() - start);
        self.bytes.extend_from_slice(&self.scratch[start..]);
        self.fixups.push(X64Fixup {
            field,
            end: field + 4,
            label,
        });
    }

    // ---------------------------------------------------------------------------------------
    // Branches.

    /// `jmp label`: `rel8` when the label is bound and in reach, else `rel32`.
    pub fn jmp(&mut self, label: Label) -> Result<(), CompileError> {
        let start = self.bytes.len();
        let target = self.label_pos(label);
        match target {
            Some(target) if i8::try_from(target as i64 - (start as i64 + 2)).is_ok() => {
                self.emit_ending_at(start + 2, |e| e.jmp(target as u64))?;
            }
            Some(target) => self.emit_ending_at(start + 5, |e| e.jmp32(target as u64))?,
            None => self.emit_rel32(label, |e| e.jmp32_fixup()),
        }
        if let Some(head) = target
            && let Ok(i) = self.loop_tests.binary_search_by_key(&head, |t| t.head)
            && self.loop_tests[i].body < start
        {
            self.loop_back_edge = Some(LoopBackEdge {
                at: start,
                end: self.bytes.len(),
                test: self.loop_tests[i],
            });
        }
        Ok(())
    }

    /// `jcc label`: `rel8` when the label is bound and in reach, else `rel32`.
    pub fn jcc(&mut self, cond: Cond, label: Label) -> Result<(), CompileError> {
        let start = self.bytes.len();
        match self.label_pos(label) {
            Some(target) if i8::try_from(target as i64 - (start as i64 + 2)).is_ok() => {
                self.emit_ending_at(start + 2, |e| e.jcc(cond, target as u64))
            }
            Some(target) => self.emit_ending_at(start + 6, |e| e.jcc32(cond, target as u64)),
            None => {
                self.emit_rel32(label, |e| e.jcc32_fixup(cond));
                if self.loop_test_end == Some(start)
                    && let Some(head) = self.loop_head
                {
                    self.loop_tests.push(LoopTest {
                        head,
                        branch: start,
                        body: self.bytes.len(),
                        cond,
                        exit: label,
                    });
                }
                Ok(())
            }
        }
    }

    /// `call label` (a local subroutine such as a shared trap stub).
    pub fn call_label(&mut self, label: Label) {
        self.emit_rel32(label, |e| e.call_fixup());
    }

    /// `call` to defined function `defined_func_idx` (`E8` + `rel32`), resolved by
    /// [`patch_module_calls`].
    pub fn call_func(&mut self, defined_func_idx: u32) {
        let at = self.bytes.len();
        self.emit(|e| {
            e.call_fixup();
        });
        self.call_fixups.push((at, defined_func_idx));
    }

    // ---------------------------------------------------------------------------------------
    // RIP-relative operands.

    /// Appends the instruction `f` encodes with a final `[rip + disp32]` field addressing
    /// `label`. `f` must emit exactly one instruction and no trailing immediate.
    pub fn emit_rip(&mut self, label: Label, f: impl FnOnce(&mut Emitter<'_>, Mem)) {
        self.emit_rip_tail(label, 0, f);
    }

    /// Same as `emit_rip` when a known number of immediate bytes follows the displacement.
    fn emit_rip_tail(
        &mut self,
        label: Label,
        trailing: usize,
        f: impl FnOnce(&mut Emitter<'_>, Mem),
    ) {
        let ((), start) = encode(&mut self.scratch, 0, |e| f(e, Mem::rip(0)));
        let code = &self.scratch[start..];
        let end = self.bytes.len() + code.len();
        let field = end - trailing - 4;
        debug_assert_eq!(self.scratch[SCRATCH_BYTES - trailing - 4..SCRATCH_BYTES - trailing], [0; 4]);
        self.bytes.extend_from_slice(code);
        self.fixups.push(X64Fixup { field, end, label });
    }

    /// `lea dst, [rip + label]`.
    pub fn lea_rip_label(&mut self, dst: Gpr, label: Label) {
        self.emit_rip(label, |e, mem| e.lea(Width::W64, dst, mem));
    }

    /// The label of the 16-byte pool entry holding `bits` (little-endian, deduplicated).
    pub fn pool_label(&mut self, bits: u128) -> Label {
        if let Some(&label) = self.pool_index.get(&bits) {
            return label;
        }
        let label = self.new_label();
        self.pool.push((label, bits));
        self.pool_index.insert(bits, label);
        label
    }

    /// `movsd dst, qword [rip + pool(bits)]`.
    pub fn movsd_rip_pool(&mut self, dst: Xmm, bits: u64) {
        let label = self.pool_label(splat64(bits));
        self.emit_rip(label, |e, mem| e.movsd_rm(dst, mem));
    }

    /// `movss dst, dword [rip + pool(bits)]`.
    pub fn movss_rip_pool(&mut self, dst: Xmm, bits: u32) {
        let label = self.pool_label(splat32(bits));
        self.emit_rip(label, |e, mem| e.movss_rm(dst, mem));
    }

    /// `op dst, xmmword [rip + pool]` with `bits` in both 64-bit lanes (`andpd`/`xorpd` masks).
    pub fn pd_rip_pool(&mut self, op: PdOp, dst: Xmm, bits: u64) {
        let label = self.pool_label(splat64(bits));
        self.emit_rip(label, |e, mem| e.pd_rm(op, dst, mem));
    }

    /// `op dst, xmmword [rip + pool]` with `bits` in all four 32-bit lanes (`andps`/`xorps`
    /// masks).
    pub fn ps_rip_pool(&mut self, op: PsOp, dst: Xmm, bits: u32) {
        let label = self.pool_label(splat32(bits));
        self.emit_rip(label, |e, mem| e.ps_rm(op, dst, mem));
    }

    /// Indirect jump through a table of `targets` indexed by the 32-bit value in `idx_reg`
    /// (zero-extended and already clamped to `targets.len() - 1` by the caller):
    ///
    /// ```text
    /// lea    r11, [rip + table]
    /// movsxd idx, dword [r11 + idx*4]
    /// add    r11, idx
    /// jmp    r11
    /// ```
    ///
    /// The table of 32-bit byte offsets from `table` is placed after the function's code.
    /// Clobbers `r11` and `idx_reg` (which must not be `r11` or `rsp`).
    pub fn emit_jump_table(&mut self, idx_reg: Gpr, targets: &[Label]) -> Result<(), CompileError> {
        if idx_reg == SCRATCH {
            return Err(self.internal("jump table index in r11"));
        }
        let entry = Mem::indexed(SCRATCH, idx_reg, Scale::S4, 0)
            .ok_or_else(|| self.internal("jump table index in rsp"))?;
        let label = self.new_label();
        self.lea_rip_label(SCRATCH, label);
        self.emit(|e| e.movsxd_rm(idx_reg, entry));
        self.emit(|e| e.alu_rr(Alu::Add, Width::W64, SCRATCH, idx_reg));
        self.emit(|e| e.jmp_r(SCRATCH));
        self.jump_tables.push(X64JumpTable {
            label,
            targets: targets.into(),
        });
        Ok(())
    }

    // ---------------------------------------------------------------------------------------
    // Finishing.

    fn bound(&self, label: Label) -> Result<usize, CompileError> {
        self.label_pos(label)
            .ok_or_else(|| self.internal(&format!("label {} used but never bound", label.0)))
    }

    /// Pads with `int3` to a multiple of `align` bytes.
    fn pad_to(&mut self, align: usize) {
        let len = self.bytes.len().next_multiple_of(align);
        self.bytes.resize(len, 0xcc);
    }

    /// Completes the function: appends the 4-byte aligned jump tables and the 16-byte aligned
    /// constant pool, resolves every `rel32` fixup, pads with `int3` to a multiple of 16 bytes,
    /// and returns the bytes plus the calls to other defined functions (offsets of the `call`
    /// instructions relative to the function start). The buffer is then empty and ready for
    /// the next function.
    pub fn finish_function(&mut self) -> Result<(Vec<u8>, Vec<(usize, u32)>), CompileError> {
        let mut table_entries = Vec::new();
        if !self.jump_tables.is_empty() {
            self.pad_to(4);
            for table in core::mem::take(&mut self.jump_tables) {
                self.bind_label(table.label);
                for &target in &table.targets {
                    table_entries.push((self.bytes.len(), table.label, target));
                    self.bytes.extend_from_slice(&[0; 4]);
                }
            }
        }
        if !self.pool.is_empty() {
            self.pad_to(POOL_ENTRY_BYTES);
            for (label, bits) in core::mem::take(&mut self.pool) {
                self.bind_label(label);
                self.bytes.extend_from_slice(&bits.to_le_bytes());
            }
        }
        self.pad_to(16);

        let rel32 = |from: usize, to: usize, func: Option<u32>| {
            i32::try_from(to as i64 - from as i64).map_err(|_| CompileError::CodeTooLarge { func })
        };
        for fixup in core::mem::take(&mut self.fixups) {
            let target = self.bound(fixup.label)?;
            let rel = rel32(fixup.end, target, self.func)?;
            self.bytes[fixup.field..fixup.field + 4].copy_from_slice(&rel.to_le_bytes());
        }
        for (at, table, target) in table_entries {
            let rel = rel32(self.bound(table)?, self.bound(target)?, self.func)?;
            self.bytes[at..at + 4].copy_from_slice(&rel.to_le_bytes());
        }

        let calls = core::mem::take(&mut self.call_fixups);
        let bytes = core::mem::take(&mut self.bytes);
        self.labels.clear();
        self.loop_head = None;
        self.loop_test_end = None;
        self.loop_tests.clear();
        self.loop_back_edge = None;
        self.tail_labels.clear();
        self.pool_index.clear();
        Ok((bytes, calls))
    }
}

/// Resolves the `call rel32` instructions of `fixups` (byte offsets of the `E8` opcode in
/// `code`, defined function indices) against `func_offsets` (byte offset of each defined
/// function in `code`).
pub fn patch_module_calls(
    code: &mut [u8],
    func_offsets: &[usize],
    fixups: &[(usize, u32)],
) -> Result<(), CompileError> {
    let internal = |message: String| CompileError::Unsupported {
        func: None,
        message: format!("internal x86-64 link error: {message}").into(),
    };
    for &(at, func) in fixups {
        let target = *func_offsets
            .get(func as usize)
            .ok_or_else(|| internal(format!("call to unknown function {func}")))?;
        if code.get(at) != Some(&0xe8) || at + 5 > code.len() {
            return Err(internal(format!("call fixup at {at} is not a call rel32")));
        }
        let rel = i32::try_from(target as i64 - (at as i64 + 5))
            .map_err(|_| CompileError::CodeTooLarge { func: None })?;
        code[at + 1..at + 5].copy_from_slice(&rel.to_le_bytes());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use isa::{Decoded, x64::decode};

    use super::*;

    /// Every instruction of `code[..end]` with its offset.
    fn listing(code: &[u8], end: usize) -> Vec<(usize, Decoded)> {
        let mut out = Vec::new();
        let mut at = 0;
        while at < end {
            let decoded = decode(&code[at..], at as u64);
            let len = decoded.len;
            out.push((at, decoded));
            at += len;
        }
        out
    }

    #[test]
    fn branches_resolve_and_backward_ones_are_short() {
        let mut buf = X64Buf::new();
        let top = buf.new_label();
        let end = buf.new_label();
        buf.bind_label(top);
        buf.emit(|e| e.nop(1));
        buf.jmp(end).unwrap();
        buf.jcc(Cond::Ne, top).unwrap();
        buf.jmp(top).unwrap();
        buf.call_label(end);
        buf.bind_label(end);
        buf.emit(|e| e.ret());
        let code_end = buf.pos();
        let (code, calls) = buf.finish_function().unwrap();
        assert!(calls.is_empty());
        assert_eq!(code.len(), 16);
        assert!(code[code_end..].iter().all(|&b| b == 0xcc));

        let insns = listing(&code, code_end);
        let summary: Vec<(usize, usize, Option<u64>)> = insns
            .iter()
            .map(|(at, d)| (*at, d.len, d.target))
            .collect();
        assert_eq!(
            summary,
            vec![
                (0, 1, None),
                (1, 5, Some(15)),
                (6, 2, Some(0)),
                (8, 2, Some(0)),
                (10, 5, Some(15)),
                (15, 1, None),
            ]
        );
        assert!(insns[2].1.text.starts_with("jne"), "{}", insns[2].1.text);
        assert!(insns[4].1.text.starts_with("call"), "{}", insns[4].1.text);
        assert_eq!(insns[5].1.text, "ret");
    }

    #[test]
    fn far_backward_branches_use_rel32() {
        let mut buf = X64Buf::new();
        let top = buf.new_label();
        buf.bind_label(top);
        buf.emit_bytes(&[0x90; 200]);
        buf.jcc(Cond::E, top).unwrap();
        buf.jmp(top).unwrap();
        let (code, _) = buf.finish_function().unwrap();
        let je = decode(&code[200..], 200);
        assert_eq!((je.len, je.target), (6, Some(0)));
        let jmp = decode(&code[206..], 206);
        assert_eq!((jmp.len, jmp.target), (5, Some(0)));
    }

    #[test]
    fn unbound_label_is_an_error() {
        let mut buf = X64Buf::new();
        let label = buf.new_label();
        buf.jmp(label).unwrap();
        assert!(matches!(
            buf.finish_function(),
            Err(CompileError::Unsupported { .. })
        ));
    }

    #[test]
    fn constant_pool_is_aligned_and_deduplicated() {
        let mut buf = X64Buf::new();
        buf.movsd_rip_pool(Xmm::XMM1, 1.5f64.to_bits());
        buf.movss_rip_pool(Xmm::XMM2, 2.5f32.to_bits());
        buf.pd_rip_pool(PdOp::And, Xmm::XMM3, 0x7fff_ffff_ffff_ffff);
        buf.ps_rip_pool(PsOp::Xor, Xmm::XMM4, 0x8000_0000);
        buf.movsd_rip_pool(Xmm::XMM5, 1.5f64.to_bits());
        let code_end = buf.pos();
        let (code, _) = buf.finish_function().unwrap();

        let insns = listing(&code, code_end);
        assert_eq!(insns.len(), 5);
        let texts: Vec<&str> = insns.iter().map(|(_, d)| d.text.as_str()).collect();
        assert!(texts[0].starts_with("movsd xmm1"), "{}", texts[0]);
        assert!(texts[1].starts_with("movss xmm2"), "{}", texts[1]);
        assert!(texts[2].starts_with("andpd xmm3"), "{}", texts[2]);
        assert!(texts[3].starts_with("xorps xmm4"), "{}", texts[3]);
        let target = |i: usize| insns[i].1.target.unwrap() as usize;
        assert_eq!(target(0), target(4));
        let read = |at: usize| u128::from_le_bytes(code[at..at + 16].try_into().unwrap());
        for (i, expected) in [
            (0, splat64(1.5f64.to_bits())),
            (1, splat32(2.5f32.to_bits())),
            (2, splat64(0x7fff_ffff_ffff_ffff)),
            (3, splat32(0x8000_0000)),
        ] {
            let at = target(i);
            assert_eq!(at % 16, 0, "entry {i} misaligned");
            assert_eq!(read(at), expected);
        }
        assert_eq!(code.len() % 16, 0);
    }

    #[test]
    fn rip_operand_with_trailing_immediate() {
        let mut buf = X64Buf::new();
        let data = buf.new_label();
        buf.emit_rip_tail(data, 1, |e, mem| e.alu_mi(Alu::Cmp, Width::W32, mem, 5));
        buf.lea_rip_label(Gpr::RAX, data);
        buf.emit(|e| e.ret());
        buf.bind_label(data);
        buf.emit_bytes(&[1, 2, 3, 4]);
        let data_at = buf.label_pos(data).unwrap() as u64;
        let (code, _) = buf.finish_function().unwrap();
        let cmp = decode(&code, 0);
        assert!(cmp.text.starts_with("cmp dword ptr"), "{}", cmp.text);
        assert_eq!(code[cmp.len - 1], 5);
        assert_eq!(cmp.target, Some(data_at));
        let lea = decode(&code[cmp.len..], cmp.len as u64);
        assert!(lea.text.starts_with("lea rax"), "{}", lea.text);
        assert_eq!(lea.target, Some(data_at));
    }

    #[test]
    fn jump_table_entries_are_offsets_from_the_table() {
        let mut buf = X64Buf::new();
        let t0 = buf.new_label();
        let t1 = buf.new_label();
        buf.emit_jump_table(Gpr::RCX, &[t1, t0, t1]).unwrap();
        buf.bind_label(t0);
        buf.emit(|e| e.ret());
        buf.bind_label(t1);
        buf.emit(|e| e.int3());
        let (t0_at, t1_at) = (buf.label_pos(t0).unwrap(), buf.label_pos(t1).unwrap());
        let code_end = buf.pos();
        let (code, _) = buf.finish_function().unwrap();

        let insns = listing(&code, code_end);
        let lea = &insns[0].1;
        assert!(lea.text.starts_with("lea r11"), "{}", lea.text);
        assert!(insns[1].1.text.starts_with("movsxd rcx"), "{}", insns[1].1.text);
        assert_eq!(insns[2].1.text, "add r11, rcx");
        assert_eq!(insns[3].1.text, "jmp r11");
        let table = lea.target.unwrap() as usize;
        assert_eq!(table % 4, 0);
        assert!(table >= code_end);
        let entry = |i: usize| {
            let at = table + 4 * i;
            i32::from_le_bytes(code[at..at + 4].try_into().unwrap())
        };
        assert_eq!(entry(0), t1_at as i32 - table as i32);
        assert_eq!(entry(1), t0_at as i32 - table as i32);
        assert_eq!(entry(2), t1_at as i32 - table as i32);
        assert_eq!(code.len() % 16, 0);

        assert!(buf.emit_jump_table(SCRATCH, &[]).is_err());
        assert!(buf.emit_jump_table(Gpr::RSP, &[]).is_err());
    }

    #[test]
    fn module_calls_are_patched_after_concatenation() {
        let mut buf = X64Buf::new();
        buf.emit(|e| e.nop(1));
        buf.call_func(1);
        let (first, first_calls) = buf.finish_function().unwrap();
        assert_eq!(first_calls, vec![(1, 1)]);
        assert_eq!(first.len(), 16);

        buf.call_func(0);
        buf.call_func(1);
        let (second, second_calls) = buf.finish_function().unwrap();
        assert_eq!(second_calls, vec![(0, 0), (5, 1)]);

        let mut code = first;
        let second_at = code.len();
        code.extend_from_slice(&second);
        let mut fixups = first_calls;
        fixups.extend(second_calls.iter().map(|&(at, func)| (second_at + at, func)));
        patch_module_calls(&mut code, &[0, second_at], &fixups).unwrap();

        let target = |at: usize| decode(&code[at..], at as u64).target;
        assert_eq!(target(1), Some(second_at as u64));
        assert_eq!(target(second_at), Some(0));
        assert_eq!(target(second_at + 5), Some(second_at as u64));

        assert!(patch_module_calls(&mut code, &[0], &[(1, 4)]).is_err());
        assert!(patch_module_calls(&mut code, &[0, 0], &[(0, 1)]).is_err(), "not a call");
    }
}
