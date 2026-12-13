//! AArch64 NEON lowering for [`crate::opt::vector::MapPlan`].
//!
//! Expands `advance = ADD(prev, delta)` in place at reverse assembly time: the scalar strip
//! through the last store has already run; the entry `add` computes `j = prev + delta`,
//! runtime checks guard the extra range and private backing, a bounded NEON `f64x2x2` loop
//! advances `j` by 4 per iteration while checking `TH_POLL`, and every bypass/exit lands at
//! `done` right before `advance`'s spill store (if any) and the unchanged scalar continuation.

use isa::arm64::{self as enc, AddSub, Addr, Cond, FpMem, IntMem, Shift, VecBin, VecElem, Width};
use vm::js_runtime::buffers::BackingCell;

use super::{Cx, FPRS, GPRS, TH, TH_POLL, TMP, TMP2, asm_error, fpr, gpr};
use crate::asm::{AsmError, has_reg};
use crate::ir::{Field, IrRef};
use crate::opt::vector::{Reject, Rhs, VecOp, VectorStatus};

// Verify every offset encoded as a scaled load/store fits AArch64's alignment rules.
const _: () = assert!(BackingCell::EXPORT_COUNT_OFFSET % 8 == 0);
const _: () = assert!(Field::JsTaLength.offset() % 8 == 0);
const _: () = assert!(Field::JsTaCell.offset() % 8 == 0);
const _: () = assert!(Field::JsTaByteEnd.offset() % 8 == 0);
const _: () = assert!(Field::BackingByteLen.offset() % 8 == 0);

/// Conservative free-register floor required before touching register allocation.
const MIN_FREE_GPRS: u32 = 5;
const MIN_FREE_FPRS: u32 = 4;

/// Attempts to emit the NEON map macro for `advance` (`r`).
///
/// Returns `Ok(true)` when emitted, `Ok(false)` when declined due to register pressure
/// (without mutating register allocation or emitting code), or `Err` on a real assembler
/// error.
pub(super) fn emit_map(cx: &mut Cx<'_, '_>, r: IrRef) -> Result<bool, AsmError> {
    let Some(plan) = cx.vector_plan else {
        return Ok(false);
    };
    if plan.advance != r {
        return Ok(false);
    }

    // Preflight register availability before any RA mutation or code emission.
    let free_gprs = GPRS.intersect(cx.free).minus(cx.excluded).minus(cx.phiset);
    let free_fprs = FPRS.intersect(cx.free).minus(cx.excluded).minus(cx.phiset);
    if free_gprs.len() < MIN_FREE_GPRS || free_fprs.len() < MIN_FREE_FPRS {
        cx.vector_status = Some(VectorStatus::Rejected(Reject::Pressure));
        return Ok(false);
    }
    // Confirm the destination and input refs have no conflicting fixed register assignments.
    if has_reg(cx.reg(r)) {
        let fixed_dst = cx.reg(r);
        for input in [plan.prev, plan.view, plan.first, plan.limit] {
            if cx.reg(input) == fixed_dst {
                cx.vector_status = Some(VectorStatus::Rejected(Reject::Pressure));
                return Ok(false);
            }
        }
    }

    // Allocate destination first (emits any spill store of `advance` right after `done`).
    let dst = cx.dest(r, GPRS)?;
    let mut allow_gpr = GPRS.without(dst).minus(cx.phiset);
    let limit_reg = cx.alloc1(plan.limit, allow_gpr)?;
    allow_gpr = allow_gpr.without(limit_reg);
    let first_reg = cx.alloc1(plan.first, allow_gpr)?;
    allow_gpr = allow_gpr.without(first_reg);
    let view_reg = cx.alloc1(plan.view, allow_gpr)?;
    allow_gpr = allow_gpr.without(view_reg);
    let prev_reg = cx.alloc1(plan.prev, allow_gpr)?;

    // Check pairwise distinctness of all allocated GPRs (alloc1 ignores allow for already
    // resident refs).
    let gprs = [dst, limit_reg, first_reg, view_reg, prev_reg];
    for i in 0..gprs.len() {
        for j in (i + 1)..gprs.len() {
            if gprs[i] == gprs[j] {
                return Err(AsmError::BadAllocation);
            }
        }
    }

    // Allocate optional uniform scalar FPR and distinct vector scratch FPRs.
    let mut allow_fpr = FPRS.minus(cx.phiset);
    let uniform_reg = match plan.uniform {
        Some(u) => {
            let reg = cx.alloc1(u, allow_fpr)?;
            allow_fpr = allow_fpr.without(reg);
            Some(reg)
        }
        None => None,
    };
    let q_a = cx.scratch(allow_fpr)?;
    allow_fpr = allow_fpr.without(q_a);
    let q_b = cx.scratch(allow_fpr)?;
    allow_fpr = allow_fpr.without(q_b);
    let q_k = if uniform_reg.is_some() {
        let reg = cx.scratch(allow_fpr)?;
        Some(reg)
    } else {
        None
    };

    // Sanity check distinctness of FPRs.
    if q_a == q_b
        || uniform_reg.is_some_and(|u| u == q_a || u == q_b)
        || q_k.is_some_and(|k| k == q_a || k == q_b || uniform_reg == Some(k))
    {
        return Err(AsmError::BadAllocation);
    }

    // Record `done` AFTER `dest` and all allocations, so every bypass runs any spill store.
    let done = cx.be.e.addr();
    let dst_g = gpr(dst);
    let prev_g = gpr(prev_reg);
    let view_g = gpr(view_reg);
    let first_g = gpr(first_reg);
    let limit_g = gpr(limit_reg);
    let qa = fpr(q_a);
    let qb = fpr(q_b);

    // ── Inner loop (emitted backwards from `b.hs again` up to `again:`) ───────────────
    cx.be.emit(enc::b_cond(Cond::Hs, 0))?;
    let back_branch_pos = cx.be.e.pos();

    cx.be.emit(enc::cmp_imm(Width::X, TMP, 4, false))?;
    cx.be.emit(enc::add_shifted(
        AddSub::Sub,
        Width::X,
        TMP,
        limit_g,
        dst_g,
        Shift::Lsl,
        0,
    ))?;
    cx.be
        .emit(enc::add_imm(AddSub::Add, Width::X, dst_g, dst_g, 4, false))?;
    cx.be
        .emit(enc::ldst_q(FpMem::Str, qb, Addr::Scaled(TMP, 16)))?;
    cx.be
        .emit(enc::ldst_q(FpMem::Str, qa, Addr::Scaled(TMP, 0)))?;

    for step in plan.ops[..usize::from(plan.op_count)].iter().rev() {
        let op = match step.op {
            VecOp::Fadd => VecBin::Fadd,
            VecOp::Fsub => VecBin::Fsub,
            VecOp::Fmul => VecBin::Fmul,
        };
        let (rn_a, rm_a, rn_b, rm_b) = match step.rhs {
            Rhs::SelfLane => (qa, qa, qb, qb),
            Rhs::Uniform => {
                let qk = fpr(q_k.ok_or(AsmError::BadAllocation)?);
                if step.swap {
                    (qk, qa, qk, qb)
                } else {
                    (qa, qk, qb, qk)
                }
            }
        };
        cx.be
            .emit(Ok(enc::vec_bin(op, VecElem::D, true, qb, rn_b, rm_b)))?;
        cx.be
            .emit(Ok(enc::vec_bin(op, VecElem::D, true, qa, rn_a, rm_a)))?;
    }

    cx.be
        .emit(enc::ldst_q(FpMem::Ldr, qb, Addr::Scaled(TMP, 16)))?;
    cx.be
        .emit(enc::ldst_q(FpMem::Ldr, qa, Addr::Scaled(TMP, 0)))?;
    cx.be.emit(enc::add_shifted(
        AddSub::Add,
        Width::X,
        TMP,
        first_g,
        dst_g,
        Shift::Lsl,
        3,
    ))?;
    cx.be.e.cbz(true, Width::W, TMP, done).map_err(asm_error)?;
    cx.be
        .emit(enc::ldst(IntMem::Ldrh, TMP, Addr::Scaled(TH, TH_POLL)))?;

    // Patch `b.hs again` now that `again:`'s buffer offset is known.
    let again_pos = cx.be.e.pos();
    let back_word = cx.be.word_at(back_branch_pos);
    let back_offset = again_pos as i64 - back_branch_pos as i64;
    let patched = enc::with_branch_offset(back_word, back_offset)
        .map_err(|_| AsmError::BranchRange)?;
    cx.be.patch(back_branch_pos, patched);

    // ── Broadcast uniform scalar (if any) ─────────────────────────────────────────────
    if let (Some(u_reg), Some(k_reg)) = (uniform_reg, q_k) {
        cx.be.emit(Ok(enc::dup_low_2d(fpr(k_reg), fpr(u_reg))))?;
    }

    // ── Runtime guard checks (emitted backwards, all bypassing to `done`) ─────────────
    // if v.JsTaByteEnd >u cell.BackingByteLen: goto done
    cx.be.e.b_cond(Cond::Hi, done).map_err(asm_error)?;
    cx.be
        .emit(enc::cmp(Width::X, TMP, TMP2, Shift::Lsl, 0))?;
    cx.be.emit(enc::ldst(
        IntMem::LdrX,
        TMP2,
        Addr::Scaled(TMP2, Field::BackingByteLen.offset() as i64),
    ))?;
    cx.be.emit(enc::ldst(
        IntMem::LdrX,
        TMP,
        Addr::Scaled(view_g, Field::JsTaByteEnd.offset() as i64),
    ))?;

    // if u64(cell.exports) != 0: goto done
    cx.be.e.cbz(true, Width::X, TMP, done).map_err(asm_error)?;
    cx.be.emit(enc::ldst(
        IntMem::LdrX,
        TMP,
        Addr::Scaled(TMP2, BackingCell::EXPORT_COUNT_OFFSET as i64),
    ))?;

    // if u8(cell.state) != PRIVATE_STATE: goto done
    cx.be.e.b_cond(Cond::Ne, done).map_err(asm_error)?;
    cx.be.emit(enc::cmp_imm(
        Width::W,
        TMP,
        u32::from(BackingCell::PRIVATE_STATE),
        false,
    ))?;
    cx.be.emit(enc::ldst(
        IntMem::Ldrb,
        TMP,
        Addr::Scaled(TMP2, BackingCell::STATE_OFFSET as i64),
    ))?;

    // cell = v.JsTaCell
    cx.be.emit(enc::ldst(
        IntMem::LdrX,
        TMP2,
        Addr::Scaled(view_g, Field::JsTaCell.offset() as i64),
    ))?;

    // if n >u v.JsTaLength: goto done
    cx.be.e.b_cond(Cond::Hi, done).map_err(asm_error)?;
    cx.be
        .emit(enc::cmp(Width::X, limit_g, TMP, Shift::Lsl, 0))?;
    cx.be.emit(enc::ldst(
        IntMem::LdrX,
        TMP,
        Addr::Scaled(view_g, Field::JsTaLength.offset() as i64),
    ))?;

    // if u8(v.JsTaFlags) != 0: goto done
    cx.be.e.cbz(true, Width::W, TMP, done).map_err(asm_error)?;
    cx.be.emit(enc::ldst(
        IntMem::Ldrb,
        TMP,
        Addr::Scaled(view_g, Field::JsTaFlags.offset() as i64),
    ))?;

    // if n - j < threshold: goto done
    cx.be.e.b_cond(Cond::Lo, done).map_err(asm_error)?;
    cx.be
        .emit(enc::cmp_imm(Width::X, TMP, plan.threshold, false))?;
    cx.be.emit(enc::add_shifted(
        AddSub::Sub,
        Width::X,
        TMP,
        limit_g,
        dst_g,
        Shift::Lsl,
        0,
    ))?;

    // if (n >>logical 31) != 0: goto done
    cx.be.e.b_cond(Cond::Ne, done).map_err(asm_error)?;
    cx.be
        .emit(enc::tst_imm(Width::X, limit_g, !0x7fff_ffff_u64))?;

    // if j >=u n: goto done
    cx.be.e.b_cond(Cond::Hs, done).map_err(asm_error)?;
    cx.be
        .emit(enc::cmp(Width::X, dst_g, limit_g, Shift::Lsl, 0))?;

    // if j == 0: goto done
    cx.be.e.cbz(false, Width::X, dst_g, done).map_err(asm_error)?;

    // ── Original exact 64-bit scalar add: j = prev + delta ────────────────────────────
    cx.be.emit(enc::add_imm(
        AddSub::Add,
        Width::X,
        dst_g,
        prev_g,
        u32::from(plan.delta),
        false,
    ))?;

    cx.vector_status = Some(VectorStatus::Emitted {
        scalar_strip: plan.scalar_strip,
        op_count: plan.op_count,
        threshold: plan.threshold,
    });
    Ok(true)
}

#[cfg(test)]
mod tests {
    use isa::arm64::decode;

    use crate::asm::arm64::Arm64;
    use crate::asm::{Input, VectorStatus, assemble};
    use crate::ir::parse::parse;
    use crate::ir::{IrOp, IrRef};

    #[test]
    fn done_label_sits_before_advance_spill_store_and_all_bypasses_target_it() {
        // Canonical S=1 post-test map IR; we verify that every forward bypass in `advance`'s
        // emitted machine code targets `done`, right at the end of `advance`'s region (where
        // `cx.dest` places any spill store of `advance`).
        let text = "\
trace 1 start 4
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 i64 KI64 1
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 4 top 4 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > obj SLOAD #0 #0x21
0003 > int SLOAD #1 #0x21
0004 i64 CONV 0003 int.i64
0005 > int SLOAD #2 #0x21
0006 + i64 CONV 0005 int.i64
0007 > flt SLOAD #3 #0x21
0008 ptr FLOAD 0002 jsta.cell
0009 i64 FLOAD 0002 jsta.byte_offset
0010 ptr FLOAD 0008 backing.data
0011 ptr ADD 0010 0009
snap 1 ins 0012 pc 4 top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0006 ]
0012 > nil LOOP
0013 ptr AREF 0011 0006
0014 flt XLOAD 0013 #0x3
0015 flt ADD 0014 0007
0016 nil XSTORE 0013 0015
0017 + i64 ADD 0006 K004
snap 2 ins 0018 pc 16 top 4 depth 0 flags 16 count 0 mcofs 0 [ 2:0017 ]
0018 > nil LT 0017 0004
snap 3 ins 0019 pc 4 top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0017 ]
0019 > nil POLL
0020 i64 PHI 0006 0017
";
        let mut ir = parse(text).expect("parses");
        let mut buf = vec![0_u8; 1 << 14];
        let origin = buf.as_ptr() as u64;
        let be = Arm64::new(&mut buf, origin, 1, origin, isa::arm64::CpuFeatures::BASELINE);
        let input = Input {
            calls: &[],
            code_addr: 0x1000,
            parent: None,
            link: None,
            rebase: false,
            job_end: false,
            uprec: None,
            downrec: None,
            alloc: None,
            room_check: None,
            marks: true,
            samples: 0,
            vector_header: Some(4),
        };
        let (assembled, _) = assemble(&mut ir, be, input).expect("assembles");
        let marks = assembled.marks.expect("marks");
        let (adv_ref, status) = marks.vector.expect("vector status");
        assert!(matches!(status, VectorStatus::Emitted { scalar_strip: 1, op_count: 1, .. }));
        assert_eq!(ir.op(adv_ref), IrOp::ADD);

        // Locate advance's machine code slice: from advance's mark start up to the next
        // mark's start (in backward assembly order, marks.ins has later instructions first).
        let idx = marks
            .ins
            .iter()
            .position(|&(r, _)| r == adv_ref)
            .expect("advance mark");
        let adv_start = marks.ins[idx].1;
        let adv_end = if idx == 0 { marks.tail } else { marks.ins[idx - 1].1 };
        let mut forward_targets = Vec::new();
        let mut back_branches = 0_usize;
        let mut saw_ldr_q = false;
        let mut saw_str_q = false;
        let mut saw_fadd_2d = false;

        let mut pos = adv_start;
        while pos < adv_end {
            let word = u32::from_le_bytes(buf[pos..pos + 4].try_into().unwrap());
            let decoded = decode(word, origin + pos as u64);
            assert!(
                !decoded.text.contains(".word"),
                "undecoded word at {pos}: {}",
                decoded.text
            );
            if decoded.text.starts_with("ldr q") {
                saw_ldr_q = true;
            } else if decoded.text.starts_with("str q") {
                saw_str_q = true;
            } else if decoded.text.starts_with("fadd ") && decoded.text.contains(".2d") {
                saw_fadd_2d = true;
            }
            if let Some(target_addr) = decoded.target {
                let target_pos = (target_addr - origin) as usize;
                if target_pos > pos {
                    forward_targets.push(target_pos);
                } else {
                    back_branches += 1;
                    assert!(target_pos > adv_start && target_pos < pos);
                }
            }
            pos += 4;
        }
        assert!(saw_ldr_q && saw_str_q && saw_fadd_2d);
        assert_eq!(back_branches, 1, "exactly one internal vector backedge");
        assert!(!forward_targets.is_empty());
        // Every forward bypass lands at `adv_end` (the exact start of any spill store / next ins).
        for t in forward_targets {
            assert_eq!(t, adv_end, "bypass target {t:#x} != done {adv_end:#x}");
        }
        let _ = IrRef(0);
    }
}
