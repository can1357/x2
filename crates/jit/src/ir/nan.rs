//! NaN payloads of `flt` values (jit-ir.md §2, "flt and NaN payloads").
//!
//! A `flt` may hold any NaN. Raw memory loads (`XLOAD flt` of raw memory, `F32UNPACK`) keep
//! the bits they read, and IEEE operations propagate an operand's NaN with its payload.
//! Everything else yields a canonical NaN: a `Value` float is canonical (V5), a helper result
//! the backend converts is canonicalized, and IEEE operations generate the default NaN. A
//! `flt` that becomes a `Value` (or binary32 bits, `F32PACK`) is canonicalized by the backend
//! unless [`Payloads`] proves it canonical, so every observable bit pattern is the one the
//! interpreter produces from a boxed float; only an `XSTORE` into raw binary64 memory keeps a
//! payload (implementation-defined in JS). [`uses`] says how each instruction treats the bits
//! of its `flt` operands.

use crate::ir::ops::{XLOAD_VALUE, conv_src};
use crate::ir::{ArgKind, CallInfo, IrBuf, IrIns, IrOp, IrRef, IrType, Operand, REF_BIAS, RetAbi};

/// How an instruction treats the bits of one of its `flt` operands.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FltUse {
    /// IEEE arithmetic, compare, conversion, selection or a loop-carried move: every NaN acts
    /// as NaN, and a `flt` result carries the payload on ([`Payloads`] follows it).
    Numeric,
    /// Becomes a `Value` (`BOX`, a store into `Value` memory, a `Val` helper argument, a
    /// dictionary or recipe value), or binary32 bits (`F32PACK`, which every tier rounds from
    /// a boxed float): the backend (or the exit that materializes a sunk recipe) canonicalizes
    /// a NaN that may hold a payload.
    Canonical,
    /// Leaves as raw IEEE bits by contract: an `XSTORE` (binary64 memory such as a
    /// `Float64Array` element), an `F64`/`F32` helper argument.
    Raw,
}

/// The `flt` and `f32` refs of a trace that may hold a NaN other than the canonical one.
pub struct Payloads {
    /// One bit per instruction ref above [`REF_BIAS`]; constants are canonical.
    bits: Vec<u64>,
}

impl Payloads {
    /// Analyses `buf`; `calls` tells which helper results the backend canonicalizes (without
    /// it, a `flt` helper result carries its arguments' payloads).
    pub fn new(buf: &IrBuf, calls: Option<&[CallInfo]>) -> Self {
        let count = usize::from(buf.nins().0.saturating_sub(REF_BIAS));
        let mut payloads = Self {
            bits: vec![0; count.div_ceil(64)],
        };
        // A forward pass covers everything but a PHI's left operand, which holds the right
        // operand's value from the second iteration on. Repeat while that adds a payload.
        loop {
            let mut changed = false;
            for r in buf.inst_refs() {
                let ins = buf.ins(r);
                if ins.op() == IrOp::PHI {
                    let left = ins.ref1();
                    if !left.is_const() && payloads.may(ins.ref2()) && !payloads.may(left) {
                        payloads.set(left);
                        changed = true;
                    }
                    continue;
                }
                if ins.t.is_fp() && !payloads.may(r) && payloads.produces(buf, ins, calls) {
                    payloads.set(r);
                }
            }
            if !changed {
                return payloads;
            }
        }
    }

    /// Whether `r` may hold a NaN that is not canonical (a payload, or a signaling NaN).
    pub fn may(&self, r: IrRef) -> bool {
        let Some(index) = r.0.checked_sub(REF_BIAS).map(usize::from) else {
            return false;
        };
        self.bits.get(index / 64).is_some_and(|word| word & (1 << (index % 64)) != 0)
    }

    fn set(&mut self, r: IrRef) {
        let index = usize::from(r.0 - REF_BIAS);
        self.bits[index / 64] |= 1 << (index % 64);
    }

    /// Whether the `flt` instruction `ins` may produce a payload from what is known of its
    /// operands.
    fn produces(&self, buf: &IrBuf, ins: IrIns, calls: Option<&[CallInfo]>) -> bool {
        let leaves = |chain: IrRef| any_leaf(buf, chain, |r| self.may(r));
        match ins.op() {
            // Raw memory keeps whatever bits were written there.
            IrOp::XLOAD => ins.op2 & XLOAD_VALUE == 0,
            // A forwarded pack holds a canonical binary32 NaN.
            IrOp::F32UNPACK => {
                let bits = buf.ins(ins.ref1());
                bits.op() != IrOp::F32PACK || bits.t.is_phi()
            }
            // A `Value` float is canonical (V5).
            IrOp::SLOAD | IrOp::FLOAD | IrOp::ALOAD | IrOp::ILOAD | IrOp::UNBOX => false,
            // Integer conversions never yield NaN; `CONV flt.f32` and `CONV f32.flt` keep a
            // payload's high bits.
            IrOp::CONV => conv_src(ins.op2).base().is_fp() && self.may(ins.ref1()),
            IrOp::ADD | IrOp::SUB | IrOp::MUL | IrOp::DIV | IrOp::MIN | IrOp::MAX | IrOp::MULERR
            | IrOp::FSQRT2 => self.may(ins.ref1()) || self.may(ins.ref2()),
            IrOp::NEG | IrOp::ABS | IrOp::FPMATH | IrOp::FHI => self.may(ins.ref1()),
            IrOp::SELECT => leaves(ins.ref2()),
            IrOp::FDIV2 => leaves(ins.ref1()) || leaves(ins.ref2()),
            IrOp::CALLN | IrOp::CALLL | IrOp::CALLA | IrOp::CALLS => {
                // `c_result` canonicalizes a C `double`/`float`; an exact result is the
                // helper's own `flt`, which (libm) may pass an argument's NaN through.
                let converted = calls
                    .and_then(|calls| calls.get(usize::from(ins.op2)))
                    .is_some_and(|info| matches!(info.result, RetAbi::F64 | RetAbi::F32));
                !converted && leaves(ins.ref1())
            }
            _ => true,
        }
    }
}

/// Whether a value of the `CARG` chain `chain` (or `chain` itself when it is no `CARG`) is
/// `hit`.
fn any_leaf(buf: &IrBuf, mut chain: IrRef, hit: impl Fn(IrRef) -> bool) -> bool {
    while is_carg(buf, chain) {
        let cell = buf.ins(chain);
        if hit(cell.ref2()) {
            return true;
        }
        chain = cell.ref1();
    }
    chain.0 != 0 && hit(chain)
}

/// Reports every use the instruction at `r` makes of a `flt` value, with its kind, through
/// `use_`, and every `CARG` cell it reads a chain through, through `cell`. A `CARG` itself
/// reports nothing: its consumer does. `calls` gives helper argument kinds (without it, a
/// helper's `flt` arguments are reported [`FltUse::Raw`]).
///
/// # Errors
/// A use of a `flt` no kind covers (a new opcode taking a `flt`): what it is.
pub fn uses(
    buf: &IrBuf,
    r: IrRef,
    calls: Option<&[CallInfo]>,
    use_: &mut dyn FnMut(IrRef, FltUse),
    cell: &mut dyn FnMut(IrRef),
) -> Result<(), String> {
    let ins = buf.ins(r);
    let op = ins.op();
    let flt = |v: IrRef| v.0 != 0 && buf.ty(v).base() == IrType::FLT;
    match op {
        IrOp::CARG => {}
        IrOp::SELECT => chain(buf, ins.ref2(), FltUse::Numeric, use_, cell),
        IrOp::FDIV2 => {
            chain(buf, ins.ref1(), FltUse::Numeric, use_, cell);
            chain(buf, ins.ref2(), FltUse::Numeric, use_, cell);
        }
        IrOp::CALLN | IrOp::CALLL | IrOp::CALLA | IrOp::CALLS => {
            let Some(info) = calls.and_then(|calls| calls.get(usize::from(ins.op2))) else {
                chain(buf, ins.ref1(), FltUse::Raw, use_, cell);
                return Ok(());
            };
            // The chain runs from the last argument to the first.
            let mut at = ins.ref1();
            for kind in info.args.iter().rev().filter(|kind| **kind != ArgKind::Thread) {
                let arg = if is_carg(buf, at) {
                    cell(at);
                    let c = buf.ins(at);
                    at = c.ref1();
                    c.ref2()
                } else {
                    at
                };
                if !flt(arg) {
                    continue;
                }
                match kind {
                    ArgKind::F64 | ArgKind::F32 => use_(arg, FltUse::Raw),
                    ArgKind::Val => use_(arg, FltUse::Canonical),
                    _ => return Err(format!("{} passes a flt as {kind:?}", info.name)),
                }
            }
        }
        IrOp::NEWDICT => {
            let pairs = crate::ir::sunk::dict_fields(buf, ins).ok_or("invalid NEWDICT recipe")?;
            let mut at = ins.ref1();
            for _ in 0..ins.op2 {
                let name = buf.ins(at).ref1();
                cell(at);
                cell(name);
                at = buf.ins(name).ref1();
            }
            for (_, value) in pairs {
                if flt(value) {
                    use_(value, FltUse::Canonical);
                }
            }
        }
        // A recipe's arguments are boxed: by the constructor call's `Val` arguments, or by
        // the exit that materializes the sunk object.
        IrOp::NEWFUNC | IrOp::VSTR | IrOp::NEWMATCH => chain(buf, ins.ref1(), FltUse::Canonical, use_, cell),
        _ => {
            let info = op.info();
            let direct = [
                (info.op1 == Operand::Ref).then(|| ins.ref1()),
                (info.op2 == Operand::Ref).then(|| ins.ref2()),
            ];
            for v in direct.into_iter().flatten().filter(|&v| flt(v)) {
                let kind = match op {
                    IrOp::BOX | IrOp::FSTORE | IrOp::ASTORE | IrOp::ISTORE | IrOp::F32PACK => {
                        FltUse::Canonical
                    }
                    IrOp::XSTORE | IrOp::BSWAP => FltUse::Raw,
                    op if op.is_compare() || op.predicate().is_some() => FltUse::Numeric,
                    IrOp::ADD | IrOp::SUB | IrOp::MUL | IrOp::DIV | IrOp::NEG | IrOp::ABS
                    | IrOp::MIN | IrOp::MAX | IrOp::FPMATH | IrOp::MULERR | IrOp::FSQRT2
                    | IrOp::FHI | IrOp::CONV | IrOp::FTOI32 | IrOp::PHI | IrOp::USE | IrOp::RENAME => {
                        FltUse::Numeric
                    }
                    _ => return Err(format!("{} of a flt has no NaN payload rule", op.name())),
                };
                use_(v, kind);
            }
        }
    }
    Ok(())
}

/// Whether `r` is a `CARG` cell.
fn is_carg(buf: &IrBuf, r: IrRef) -> bool {
    r.0 != 0 && !r.is_const() && buf.op(r) == IrOp::CARG
}

/// Reports the `flt` values of the `CARG` chain `head` as `kind` uses, and its cells.
fn chain(
    buf: &IrBuf,
    mut at: IrRef,
    kind: FltUse,
    use_: &mut dyn FnMut(IrRef, FltUse),
    cell: &mut dyn FnMut(IrRef),
) {
    let flt = |v: IrRef| v.0 != 0 && buf.ty(v).base() == IrType::FLT;
    while is_carg(buf, at) {
        cell(at);
        let c = buf.ins(at);
        if flt(c.ref2()) {
            use_(c.ref2(), kind);
        }
        at = c.ref1();
    }
    if flt(at) {
        use_(at, kind);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ir::parse::parse;
    use crate::ir::verify::verify_flt_uses;

    fn ir(body: &str) -> IrBuf {
        let text = format!(
            "trace 1 start 0\nk K001 none KPRI\nk K002 false KPRI\nk K003 true KPRI\n\
k K004 flt KFLT 0x3ff8000000000000\n0000 ptr BASE #0 #0\n0001 ptr TH\n{body}"
        );
        parse(&text).expect("parses")
    }

    #[test]
    fn payloads_flow_through_arithmetic_and_back_edges() {
        // The pre-roll value is unboxed (canonical) but the body adds a raw element to it: from
        // the second iteration on, the PHI's left operand holds that sum, and so does a value
        // computed from it before the load.
        let buf = ir("0002 > flt SLOAD #1 #0x1\n\
0003 ptr SLOAD #2 #0\n\
0004 > nil LOOP\n\
0005 flt MUL 0002 K004\n\
0006 flt XLOAD 0003 #0x3\n\
0007 flt ADD 0002 0006\n\
0008 val XLOAD 0003 #0x13\n\
0009 flt XLOAD 0003 #0x13\n\
0010 u32 F32PACK 0007\n\
0011 flt F32UNPACK 0010\n\
0012 flt NEG 0009\n\
0013 flt PHI 0002 0007\n");
        let payloads = Payloads::new(&buf, None);
        let may = |n: u16| payloads.may(IrRef(REF_BIAS + n));
        assert!(may(2) && may(5) && may(6) && may(7), "raw load and its back edge");
        assert!(!may(9) && !may(12), "a `Value` word is a canonical float");
        assert!(!may(11), "a forwarded pack is canonical");
        assert!(!payloads.may(IrRef(REF_BIAS - 4)), "constants are canonical");
    }

    #[test]
    fn verifier_rejects_flt_uses_without_a_rule() {
        let load = "0002 ptr SLOAD #2 #0\n0003 flt XLOAD 0002 #0x3\n";
        let ok = ir(&format!("{load}0004 nil XSTORE 0002 0003\n0005 val BOX 0003\n"));
        assert_eq!(verify_flt_uses(&ok, None), Ok(()));
        let barrier = ir(&format!("{load}0004 nil OBAR 0003\n"));
        let error = verify_flt_uses(&barrier, None).expect_err("OBAR of a flt");
        assert_eq!(error.to_string(), "0004: OBAR of a flt has no NaN payload rule");
        // A flt in a chain no classified consumer reads (a probe's boxed key is a `val`).
        let probe = ir(&format!(
            "{load}0004 nil CARG 0002 0003\n0005 > i64 TPROBE 0002 0004\n"
        ));
        let error = verify_flt_uses(&probe, None).expect_err("stray CARG");
        assert_eq!(error.to_string(), "0004: CARG of a flt that no use with a NaN payload rule reads");
    }
}
