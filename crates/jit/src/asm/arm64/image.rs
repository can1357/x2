//! A fully constant, unobservable constructor prefix can initialize its object
//! directly from literal data. Nothing is shared but the bits: each invocation
//! still allocates an independent object through the ordinary cursor or helper.

use std::collections::HashMap;

use super::{Addr, Arm64, AsmError, Cx, Field, Gpr, IntMem, IrBuf, IrOp, IrRef, PairAddr,
    PairOp, STP_SLOTS, TMP, TMP2, asm_error, enc, inline_alloc_plan, inline_func_plan};
use crate::asm::InlineAlloc;
use crate::ir::{RID_SINK, RID_SUNK};

pub(super) struct Init {
    pub object: IrRef,
    pub last: IrRef,
    pub image: Image,
}

#[derive(Clone, Copy)]
pub(super) struct Image {
    address: u64,
    words: u16,
}

impl Image {

    /// A refill has already published the GC header: copy only the payload
    /// and aux word on that path. No instruction here can call or take an exit.
    pub(super) fn copy(self, be: &mut Arm64<'_>, object: Gpr, header: bool) -> Result<(), AsmError> {
        let src = Gpr::LR;
        if !header {
            let aux = abi::GcHeader::AUX_OFFSET as i64;
            be.emit(enc::ldst(IntMem::StrW, TMP, Addr::Scaled(object, aux)))?;
            be.emit(enc::ldst(IntMem::LdrW, TMP, Addr::Scaled(src, aux)))?;
        }
        for word in ((if header { 0 } else { 2 })..self.words).step_by(2) {
            let offset = 8 * i64::from(word);
            if word + 1 < self.words {
                be.emit(enc::ldst_pair(PairOp::StpX, TMP, TMP2, PairAddr::Offset(object, offset)))?;
                be.emit(enc::ldst_pair(PairOp::LdpX, TMP, TMP2, PairAddr::Offset(src, offset)))?;
            } else {
                be.emit(enc::ldst(IntMem::StrX, TMP, Addr::Scaled(object, offset)))?;
                be.emit(enc::ldst(IntMem::LdrX, TMP, Addr::Scaled(src, offset)))?;
            }
        }
        be.e.adr(src, self.address).map_err(asm_error)
    }
}

/// Literal data goes beyond the exit stubs, outside the range `patch_exit` scans.
/// Its heap references are original IR constants and have the same trace roots.
pub(super) fn prepare(cx: &mut Cx<'_, '_>) -> Result<(), AsmError> {
    if cx.input.alloc.is_none() {
        return Ok(());
    }
    let mut literals = HashMap::new();
    for r in cx.ir.inst_refs() {
        let op = cx.ir.op(r);
        if !matches!(op, IrOp::NEWOBJ | IrOp::NEWFUNC) || crate::ir::sunk::is_sunk(cx.ir, r) {
            continue;
        }
        let (words, last) = if op == IrOp::NEWFUNC {
            // The whole function as `vm::function::try_new` writes it, header included.
            let Some(plan) = inline_func_plan(cx.input.alloc, cx.ir, r) else { continue };
            (plan.function.header.into_iter().chain(plan.image).collect(), r)
        } else {
            let Some(plan) = inline_alloc_plan(cx.input.alloc, cx.ir, r) else { continue };
            let Some(init) = initializer(cx.ir, r, &plan) else { continue };
            init
        };
        let count = words.len() as u16;
        let address = *literals.entry(words).or_insert_with_key(|words| {
            cx.be.e.align(8);
            for &word in words.iter().rev() { cx.be.e.put_u64(word); }
            cx.be.e.addr()
        });
        cx.be.images.push(Init { object: r, last, image: Image { address, words: count } });
    }
    if !cx.be.images.is_empty() {
        cx.data = Some(cx.be.e.pos());
    }
    if cx.be.e.is_full() { return Err(AsmError::McodeFull); }
    Ok(())
}

fn initializer(ir: &IrBuf, object: IrRef, plan: &InlineAlloc) -> Option<(Vec<u64>, IrRef)> {
    let initial_aux = (plan.header[1] >> 32) as u32;
    let capacity = (initial_aux & 0xff) as usize;
    let count = 2 + capacity + usize::from(plan.payload[1].count);
    if count > usize::from(STP_SLOTS) || count == 2 { return None; }
    // Reject holes, without allocating temporary vectors for ordinary constructors.
    let mut words = [0; STP_SLOTS as usize];
    words[..2].copy_from_slice(&plan.header);
    let mut initialized = 3u64;
    for run in &plan.payload[..2] {
        if run.count != 0 {
            let at = run.offset as usize / 8;
            let end = at + usize::from(run.count);
            words[..count].get_mut(at..end)?.fill(run.word);
            initialized |= (u64::MAX >> (64 - run.count)) << at;
        }
    }
    let mut writes = 0;
    let mut last = object;
    for n in object.0 + 1..ir.nins().0 {
        let r = IrRef(n);
        let ins = ir.ins(r);
        if ins.t.is_guard() || ir.sink_tags && matches!(ins.r(), RID_SINK | RID_SUNK) { break; }
        match ins.op() {
            IrOp::NOP => continue,
            IrOp::FREF | IrOp::IREF if ins.ref1() == object => continue,
            IrOp::ISTORE | IrOp::FSTORE => {
                let at = ir.ins(ins.ref1());
                if at.ref1() != object || !ins.ref2().is_const() { break; }
                match (ins.op(), at.op()) {
                    (IrOp::ISTORE, IrOp::IREF) if 2 + usize::from(at.op2) < count => {
                        let word = 2 + usize::from(at.op2);
                        words[word] = ir.const_bits(ins.ref2())?;
                        initialized |= 1 << word;
                    }
                    (IrOp::FSTORE, IrOp::FREF) if at.op2 == Field::HdrAux as u16 => {
                        let aux = u32::try_from(ir.const_raw(ins.ref2())?).ok()?;
                        // Only publication of the initialized inline prefix.
                        if (aux ^ initial_aux) & !0xff00 != 0 || ((aux >> 8) & 0xff) as usize > capacity {
                            return None;
                        }
                        words[1] = (plan.header[1] & 0xffff_ffff) | u64::from(aux) << 32;
                    }
                    _ => break,
                }
                writes += 1;
                last = r;
            }
            // A guard, observation, unrelated store, call or GC point ends the prefix.
            _ => break,
        }
    }
    // Don't copy holes, or replace a shorter scalar initialization sequence.
    let scalar = writes + 1 + enc::imm_sequence(TMP, plan.header[1]).ok()?.len()
        + plan.payload.iter().map(|run| usize::from(run.count) + usize::from(run.count != 0)).sum::<usize>();
    if writes == 0 || initialized.count_ones() as usize != count || 1 + 2 * count.div_ceil(2) >= scalar {
        return None;
    }
    Some((words[..count].to_vec(), last))
}
