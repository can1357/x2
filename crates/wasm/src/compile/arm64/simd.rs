//! WebAssembly fixed-width SIMD lowering for the arm64 backend: every `v128` lives in a whole
//! `q` register (or a 16-byte frame slot), lane 0 in the low bytes, matching wasm's
//! little-endian lane order.

use isa::arm64::{
    self as enc, Addr, AddSub, Cond, Extend, FpMem, Fpr, Gpr, IndexExt, Logic, Shift, VecBin, VecElem,
    VecNarrow, VecShiftImm, VecUn, Width,
};

use super::{
    CResult, FP_SCRATCH0, FP_SCRATCH1, FuncCompiler, SCRATCH0, SCRATCH1, add_const, d, x,
};
use crate::compile::vstack::{StackSlot, ValLoc};
use crate::types::{MemArg, SimdOp, ValType};

/// How a memory instruction moves its bytes.
#[derive(Clone, Copy, Debug)]
enum VecLoad {
    /// `v128.load`: all 16 bytes.
    Full,
    /// `v128.loadNxM_{s,u}`: eight bytes widened lane by lane from `VecElem`.
    Extend(VecElem, bool),
    /// `v128.loadN_splat`: one element replicated to every lane.
    Splat(VecElem),
    /// `v128.loadN_zero`: one 32- or 64-bit element into lane 0, the rest zero.
    Zero(VecElem),
    /// `v128.loadN_lane`: one element into lane `u8` of the popped vector.
    Lane(VecElem, u8),
}

/// The lane size of a lane-indexed memory access of `bytes` bytes.
const fn elem_of_width(bytes: u32) -> VecElem {
    match bytes {
        1 => VecElem::B,
        2 => VecElem::H,
        4 => VecElem::S,
        _ => VecElem::D,
    }
}

/// `bits` replicated to every `bytes`-wide lane of a `v128`.
fn splat_bits(bits: u64, bytes: u32) -> u128 {
    let lane = u128::from(bits) & (u128::MAX >> (128 - 8 * bytes));
    (0..16 / bytes).fold(0, |acc, i| acc | lane << (8 * bytes * i))
}

impl FuncCompiler<'_, '_> {
    /// Lowers one SIMD instruction.
    pub(super) fn simd(&mut self, op: &SimdOp) -> CResult {
        use SimdOp as S;
        match *op {
            S::V128Const(bytes) => self.v128_const(u128::from_le_bytes(bytes)),

            S::V128Load(m) => self.v128_load(m, 16, VecLoad::Full),
            S::V128Load8x8S(m) => self.v128_load(m, 8, VecLoad::Extend(VecElem::B, true)),
            S::V128Load8x8U(m) => self.v128_load(m, 8, VecLoad::Extend(VecElem::B, false)),
            S::V128Load16x4S(m) => self.v128_load(m, 8, VecLoad::Extend(VecElem::H, true)),
            S::V128Load16x4U(m) => self.v128_load(m, 8, VecLoad::Extend(VecElem::H, false)),
            S::V128Load32x2S(m) => self.v128_load(m, 8, VecLoad::Extend(VecElem::S, true)),
            S::V128Load32x2U(m) => self.v128_load(m, 8, VecLoad::Extend(VecElem::S, false)),
            S::V128Load8Splat(m) => self.v128_load(m, 1, VecLoad::Splat(VecElem::B)),
            S::V128Load16Splat(m) => self.v128_load(m, 2, VecLoad::Splat(VecElem::H)),
            S::V128Load32Splat(m) => self.v128_load(m, 4, VecLoad::Splat(VecElem::S)),
            S::V128Load64Splat(m) => self.v128_load(m, 8, VecLoad::Splat(VecElem::D)),
            S::V128Load32Zero(m) => self.v128_load(m, 4, VecLoad::Zero(VecElem::S)),
            S::V128Load64Zero(m) => self.v128_load(m, 8, VecLoad::Zero(VecElem::D)),
            S::V128Load8Lane(m, lane) => self.v128_load(m, 1, VecLoad::Lane(VecElem::B, lane)),
            S::V128Load16Lane(m, lane) => self.v128_load(m, 2, VecLoad::Lane(VecElem::H, lane)),
            S::V128Load32Lane(m, lane) => self.v128_load(m, 4, VecLoad::Lane(VecElem::S, lane)),
            S::V128Load64Lane(m, lane) => self.v128_load(m, 8, VecLoad::Lane(VecElem::D, lane)),
            S::V128Store(m) => self.v128_store(m, 16, None),
            S::V128Store8Lane(m, lane) => self.v128_store(m, 1, Some(lane)),
            S::V128Store16Lane(m, lane) => self.v128_store(m, 2, Some(lane)),
            S::V128Store32Lane(m, lane) => self.v128_store(m, 4, Some(lane)),
            S::V128Store64Lane(m, lane) => self.v128_store(m, 8, Some(lane)),

            S::I8x16Splat => self.splat(VecElem::B, ValType::I32),
            S::I16x8Splat => self.splat(VecElem::H, ValType::I32),
            S::I32x4Splat => self.splat(VecElem::S, ValType::I32),
            S::I64x2Splat => self.splat(VecElem::D, ValType::I64),
            S::F32x4Splat => self.splat(VecElem::S, ValType::F32),
            S::F64x2Splat => self.splat(VecElem::D, ValType::F64),

            S::I8x16ExtractLaneS(lane) => self.extract_lane(VecElem::B, Some(true), lane),
            S::I8x16ExtractLaneU(lane) => self.extract_lane(VecElem::B, Some(false), lane),
            S::I16x8ExtractLaneS(lane) => self.extract_lane(VecElem::H, Some(true), lane),
            S::I16x8ExtractLaneU(lane) => self.extract_lane(VecElem::H, Some(false), lane),
            S::I32x4ExtractLane(lane) => self.extract_lane(VecElem::S, Some(false), lane),
            S::I64x2ExtractLane(lane) => self.extract_lane(VecElem::D, Some(false), lane),
            S::F32x4ExtractLane(lane) => self.extract_lane(VecElem::S, None, lane),
            S::F64x2ExtractLane(lane) => self.extract_lane(VecElem::D, None, lane),
            S::I8x16ReplaceLane(lane) => self.replace_lane(VecElem::B, lane),
            S::I16x8ReplaceLane(lane) => self.replace_lane(VecElem::H, lane),
            S::I32x4ReplaceLane(lane) | S::F32x4ReplaceLane(lane) => self.replace_lane(VecElem::S, lane),
            S::I64x2ReplaceLane(lane) | S::F64x2ReplaceLane(lane) => self.replace_lane(VecElem::D, lane),

            _ => {
                if let Some((bin, elem, q, swap)) = bin_form(op) {
                    return self.emit_bin(bin, elem, q, swap);
                }
                if matches!(op, S::I8x16Ne | S::I16x8Ne | S::I32x4Ne | S::I64x2Ne | S::F32x4Ne | S::F64x2Ne) {
                    let (elem, q) = ne_shape(op);
                    let cmp = if matches!(op, S::F32x4Ne | S::F64x2Ne) { VecBin::Fcmeq } else { VecBin::Cmeq };
                    self.emit_bin(cmp, elem, q, false)?;
                    return self.emit_un(VecUn::Not, VecElem::B, true);
                }
                if let Some((un, elem, q)) = un_form(op) {
                    return self.emit_un(un, elem, q);
                }
                self.simd_extra(op)
            }
        }
    }

    /// The three-register operation, lane shape and operand swap of a `0xFD` instruction, when
    /// it is one of the tabulated lane-wise forms.
    fn emit_bin(&mut self, op: VecBin, elem: VecElem, q: bool, swap: bool) -> CResult {
        let b = self.pop()?;
        let a = self.pop()?;
        // Every allocation happens before the operands are read into the scratch registers,
        // which a `v128` spill would otherwise clobber.
        let dst = if let ValLoc::Fpr(r) = a.loc {
            r
        } else {
            let r = self.alloc_fpr()?;
            self.load_v128(a.loc, d(r))?;
            r
        };
        let (rb, own_b) = self.read_fpr(b, FP_SCRATCH1)?;
        let (rn, rm) = if swap { (rb, d(dst)) } else { (d(dst), rb) };
        self.buf.emit(enc::vec_bin(op, elem, q, d(dst), rn, rm));
        if let Some(r) = own_b {
            self.release_fpr(r);
        }
        self.vs.push(ValType::V128, ValLoc::Fpr(dst));
        Ok(())
    }

    /// The two-register operation of a `0xFD` instruction.
    fn emit_un(&mut self, op: VecUn, elem: VecElem, q: bool) -> CResult {
        let value = self.pop()?;
        let dst = self.into_fpr(value)?;
        self.buf.emit(enc::vec_un(op, elem, q, d(dst), d(dst)));
        self.vs.push(ValType::V128, ValLoc::Fpr(dst));
        Ok(())
    }

    /// Pushes the constant `bits` materialised in a fresh register.
    pub(super) fn v128_const(&mut self, bits: u128) -> CResult {
        let dst = self.alloc_fpr()?;
        self.buf.load_v128_const(d(dst), bits)?;
        self.vs.push(ValType::V128, ValLoc::Fpr(dst));
        Ok(())
    }

    /// `cond ? a : b` for `v128` operands (flags already set; the operands are popped).
    pub(super) fn select_v128(&mut self, cond: enc::Cond, a: StackSlot, b: StackSlot) -> CResult {
        // Only moves follow the flag-setting compare, so the branch sees the caller's flags.
        let dst = if let ValLoc::Fpr(r) = a.loc {
            r
        } else {
            let r = self.alloc_fpr()?;
            self.load_v128(a.loc, d(r))?;
            r
        };
        let (rb, own_b) = self.read_fpr(b, FP_SCRATCH0)?;
        let keep = self.buf.new_label();
        self.buf.b_cond(cond, keep)?;
        self.buf.emit(enc::mov_16b(d(dst), rb));
        self.buf.bind_label(keep);
        if let Some(r) = own_b {
            self.release_fpr(r);
        }
        self.vs.push(ValType::V128, ValLoc::Fpr(dst));
        Ok(())
    }

    /// The register form of a bounds-checked address: `x17` set to it unless it already is a
    /// bare base register.
    fn addr_reg(&mut self, addr: Addr) -> CResult<Gpr> {
        match addr {
            Addr::Index(base, idx, IndexExt::Uxtw, false) => {
                self.e(enc::add_extended(AddSub::Add, Width::X, SCRATCH1, base, idx, Extend::Uxtw, 0))?;
            }
            Addr::Index(base, idx, IndexExt::Lsl, false) => {
                self.e(enc::add_shifted(AddSub::Add, Width::X, SCRATCH1, base, idx, Shift::Lsl, 0))?;
            }
            Addr::Scaled(base, 0) | Addr::Unscaled(base, 0) => return Ok(base),
            Addr::Scaled(base, off) | Addr::Unscaled(base, off) => add_const(self.buf, SCRATCH1, base, off)?,
            _ => return Err(self.internal("unexpected memory address form")),
        }
        Ok(SCRATCH1)
    }

    fn v128_load(&mut self, memarg: MemArg, size: u32, kind: VecLoad) -> CResult {
        let vector = match kind {
            VecLoad::Lane(..) => Some(self.pop()?),
            _ => None,
        };
        let addr = self.pop()?;
        let dst = match vector {
            Some(v) => self.into_fpr(v)?,
            None => self.alloc_fpr()?,
        };
        let (address, _) = self.mem_addr(addr, memarg.offset, size)?;
        let vd = d(dst);
        match kind {
            VecLoad::Full => self.e(enc::ldst_q(FpMem::Ldr, vd, address))?,
            VecLoad::Extend(from, signed) => {
                self.e(enc::ldst_fp(FpMem::Ldr, vd, address))?;
                self.e(enc::xtl(signed, false, from, vd, vd))?;
            }
            VecLoad::Zero(VecElem::S) => self.e(enc::ldst_fp_s(FpMem::Ldr, vd, address))?,
            VecLoad::Zero(_) => self.e(enc::ldst_fp(FpMem::Ldr, vd, address))?,
            VecLoad::Splat(elem) => {
                let base = self.addr_reg(address)?;
                self.e(enc::ld1r(elem, vd, base))?;
            }
            VecLoad::Lane(elem, lane) => {
                let base = self.addr_reg(address)?;
                self.e(enc::ldst1_lane(false, elem, vd, u32::from(lane), base))?;
            }
        }
        self.vs.release_loc(addr.loc);
        self.vs.push(ValType::V128, ValLoc::Fpr(dst));
        Ok(())
    }

    fn v128_store(&mut self, memarg: MemArg, size: u32, lane: Option<u8>) -> CResult {
        let value = self.pop()?;
        let (vt, own_v) = self.read_fpr(value, FP_SCRATCH0)?;
        let addr = self.pop()?;
        let (address, _) = self.mem_addr(addr, memarg.offset, size)?;
        match lane {
            None => self.e(enc::ldst_q(FpMem::Str, vt, address))?,
            Some(lane) => {
                let base = self.addr_reg(address)?;
                self.e(enc::ldst1_lane(true, elem_of_width(size), vt, u32::from(lane), base))?;
            }
        }
        self.vs.release_loc(addr.loc);
        if let Some(r) = own_v {
            self.release_fpr(r);
        }
        Ok(())
    }

    fn splat(&mut self, elem: VecElem, from: ValType) -> CResult {
        let value = self.pop()?;
        if let Some(bits) = value.loc.const_bits() {
            return self.v128_const(splat_bits(bits, 1 << elem.log2()));
        }
        let dst = self.alloc_fpr()?;
        if from.is_float() {
            let (rn, own) = self.read_fpr(value, FP_SCRATCH0)?;
            self.e(enc::dup_lane(elem, d(dst), rn, 0))?;
            if let Some(r) = own {
                self.release_fpr(r);
            }
        } else {
            let (rn, own) = self.read_gpr(value, SCRATCH1)?;
            self.e(enc::dup_gpr(elem, d(dst), rn))?;
            if let Some(r) = own {
                self.release_gpr(r);
            }
        }
        self.vs.push(ValType::V128, ValLoc::Fpr(dst));
        Ok(())
    }

    /// `signed` is `None` for a float lane, else whether an 8/16-bit lane sign-extends.
    fn extract_lane(&mut self, elem: VecElem, signed: Option<bool>, lane: u8) -> CResult {
        let value = self.pop()?;
        let lane = u32::from(lane);
        match signed {
            None => {
                let single = elem == VecElem::S;
                let (vn, own) = self.read_fpr(value, FP_SCRATCH0)?;
                let (fd, out) = self.float_dest(own)?;
                self.e(enc::mov_lane_scalar(elem, fd, vn, lane))?;
                self.finish_float(single, out, own, None);
            }
            Some(signed) => {
                let ty = if elem == VecElem::D { ValType::I64 } else { ValType::I32 };
                let (vn, own) = self.read_fpr(value, FP_SCRATCH0)?;
                let (rd, out) = self.int_dest(None)?;
                if signed {
                    self.e(enc::smov(elem, Width::W, rd, vn, lane))?;
                    // The `w` form leaves the upper half clear, as an `i32` requires.
                } else {
                    self.e(enc::umov(elem, rd, vn, lane))?;
                }
                if let Some(r) = own {
                    self.release_fpr(r);
                }
                self.finish_int(ty, out, None, None);
            }
        }
        Ok(())
    }

    fn replace_lane(&mut self, elem: VecElem, lane: u8) -> CResult {
        let scalar = self.pop()?;
        let vector = self.pop()?;
        let dst = self.into_fpr(vector)?;
        let lane = u32::from(lane);
        if scalar.ty.is_float() {
            let (rn, own) = self.read_fpr(scalar, FP_SCRATCH0)?;
            self.e(enc::ins_lane(elem, d(dst), lane, rn, 0))?;
            if let Some(r) = own {
                self.release_fpr(r);
            }
        } else {
            let (rn, own) = self.read_gpr(scalar, SCRATCH1)?;
            self.e(enc::ins_gpr(elem, d(dst), lane, rn))?;
            if let Some(r) = own {
                self.release_gpr(r);
            }
        }
        self.vs.push(ValType::V128, ValLoc::Fpr(dst));
        Ok(())
    }
}

/// The lane shape a comparison's `ne` negation uses (`f32x4`/`f64x2` on `fcmeq`).
const fn ne_shape(op: &SimdOp) -> (VecElem, bool) {
    match op {
        SimdOp::F32x4Ne => (VecElem::S, true),
        SimdOp::F64x2Ne => (VecElem::D, true),
        SimdOp::I8x16Ne => (VecElem::B, true),
        SimdOp::I16x8Ne => (VecElem::H, true),
        SimdOp::I32x4Ne => (VecElem::S, true),
        _ => (VecElem::D, true),
    }
}

/// The three-register form, lane shape and operand swap of a lane-wise instruction: the
/// unsigned and `le` comparisons swap their operands (`cmgt` computes `vn > vm`).
const fn bin_form(op: &SimdOp) -> Option<(VecBin, VecElem, bool, bool)> {
    use SimdOp as S;
    let (op, elem, swap) = match *op {
        S::V128And => (VecBin::And, VecElem::B, false),
        S::V128AndNot => (VecBin::Bic, VecElem::B, false),
        S::V128Or => (VecBin::Orr, VecElem::B, false),
        S::V128Xor => (VecBin::Eor, VecElem::B, false),
        S::I8x16Add => (VecBin::Add, VecElem::B, false),
        S::I8x16Sub => (VecBin::Sub, VecElem::B, false),
        S::I16x8Add => (VecBin::Add, VecElem::H, false),
        S::I16x8Sub => (VecBin::Sub, VecElem::H, false),
        S::I16x8Mul => (VecBin::Mul, VecElem::H, false),
        S::I32x4Add => (VecBin::Add, VecElem::S, false),
        S::I32x4Sub => (VecBin::Sub, VecElem::S, false),
        S::I32x4Mul => (VecBin::Mul, VecElem::S, false),
        S::I64x2Add => (VecBin::Add, VecElem::D, false),
        S::I64x2Sub => (VecBin::Sub, VecElem::D, false),
        S::I8x16AddSatS | S::I16x8AddSatS => ((VecBin::Sqadd), sat_shape(op), false),
        S::I8x16AddSatU | S::I16x8AddSatU => ((VecBin::Uqadd), sat_shape(op), false),
        S::I8x16SubSatS | S::I16x8SubSatS => ((VecBin::Sqsub), sat_shape(op), false),
        S::I8x16SubSatU | S::I16x8SubSatU => ((VecBin::Uqsub), sat_shape(op), false),
        S::I8x16MinS | S::I16x8MinS | S::I32x4MinS => (VecBin::Smin, sat_shape(op), false),
        S::I8x16MinU | S::I16x8MinU | S::I32x4MinU => (VecBin::Umin, sat_shape(op), false),
        S::I8x16MaxS | S::I16x8MaxS | S::I32x4MaxS => (VecBin::Smax, sat_shape(op), false),
        S::I8x16MaxU | S::I16x8MaxU | S::I32x4MaxU => (VecBin::Umax, sat_shape(op), false),
        S::I8x16AvgrU => (VecBin::Urhadd, VecElem::B, false),
        S::I16x8AvgrU => (VecBin::Urhadd, VecElem::H, false),
        S::I16x8Q15mulrSatS => (VecBin::Sqrdmulh, VecElem::H, false),
        S::I8x16Eq => (VecBin::Cmeq, VecElem::B, false),
        S::I8x16LtS => (VecBin::Cmgt, VecElem::B, true),
        S::I8x16GtS => (VecBin::Cmgt, VecElem::B, false),
        S::I8x16LeS => (VecBin::Cmge, VecElem::B, true),
        S::I8x16GeS => (VecBin::Cmge, VecElem::B, false),
        S::I8x16LtU => (VecBin::Cmhi, VecElem::B, true),
        S::I8x16GtU => (VecBin::Cmhi, VecElem::B, false),
        S::I8x16LeU => (VecBin::Cmhs, VecElem::B, true),
        S::I8x16GeU => (VecBin::Cmhs, VecElem::B, false),
        S::I16x8Eq => (VecBin::Cmeq, VecElem::H, false),
        S::I16x8LtS => (VecBin::Cmgt, VecElem::H, true),
        S::I16x8GtS => (VecBin::Cmgt, VecElem::H, false),
        S::I16x8LeS => (VecBin::Cmge, VecElem::H, true),
        S::I16x8GeS => (VecBin::Cmge, VecElem::H, false),
        S::I16x8LtU => (VecBin::Cmhi, VecElem::H, true),
        S::I16x8GtU => (VecBin::Cmhi, VecElem::H, false),
        S::I16x8LeU => (VecBin::Cmhs, VecElem::H, true),
        S::I16x8GeU => (VecBin::Cmhs, VecElem::H, false),
        S::I32x4Eq => (VecBin::Cmeq, VecElem::S, false),
        S::I32x4LtS => (VecBin::Cmgt, VecElem::S, true),
        S::I32x4GtS => (VecBin::Cmgt, VecElem::S, false),
        S::I32x4LeS => (VecBin::Cmge, VecElem::S, true),
        S::I32x4GeS => (VecBin::Cmge, VecElem::S, false),
        S::I32x4LtU => (VecBin::Cmhi, VecElem::S, true),
        S::I32x4GtU => (VecBin::Cmhi, VecElem::S, false),
        S::I32x4LeU => (VecBin::Cmhs, VecElem::S, true),
        S::I32x4GeU => (VecBin::Cmhs, VecElem::S, false),
        S::I64x2Eq => (VecBin::Cmeq, VecElem::D, false),
        S::I64x2LtS => (VecBin::Cmgt, VecElem::D, true),
        S::I64x2GtS => (VecBin::Cmgt, VecElem::D, false),
        S::I64x2LeS => (VecBin::Cmge, VecElem::D, true),
        S::I64x2GeS => (VecBin::Cmge, VecElem::D, false),
        S::F32x4Eq => (VecBin::Fcmeq, VecElem::S, false),
        S::F32x4Lt => (VecBin::Fcmgt, VecElem::S, true),
        S::F32x4Gt => (VecBin::Fcmgt, VecElem::S, false),
        S::F32x4Le => (VecBin::Fcmge, VecElem::S, true),
        S::F32x4Ge => (VecBin::Fcmge, VecElem::S, false),
        S::F64x2Eq => (VecBin::Fcmeq, VecElem::D, false),
        S::F64x2Lt => (VecBin::Fcmgt, VecElem::D, true),
        S::F64x2Gt => (VecBin::Fcmgt, VecElem::D, false),
        S::F64x2Le => (VecBin::Fcmge, VecElem::D, true),
        S::F64x2Ge => (VecBin::Fcmge, VecElem::D, false),
        S::F32x4Add => (VecBin::Fadd, VecElem::S, false),
        S::F32x4Sub => (VecBin::Fsub, VecElem::S, false),
        S::F32x4Mul => (VecBin::Fmul, VecElem::S, false),
        S::F32x4Div => (VecBin::Fdiv, VecElem::S, false),
        S::F32x4Min => (VecBin::Fmin, VecElem::S, false),
        S::F32x4Max => (VecBin::Fmax, VecElem::S, false),
        S::F64x2Add => (VecBin::Fadd, VecElem::D, false),
        S::F64x2Sub => (VecBin::Fsub, VecElem::D, false),
        S::F64x2Mul => (VecBin::Fmul, VecElem::D, false),
        S::F64x2Div => (VecBin::Fdiv, VecElem::D, false),
        S::F64x2Min => (VecBin::Fmin, VecElem::D, false),
        S::F64x2Max => (VecBin::Fmax, VecElem::D, false),
        _ => return None,
    };
    Some((op, elem, true, swap))
}

/// The lane shape of a saturating add/sub or min/max (`i8x16`/`i16x8`/`i32x4` by name).
const fn sat_shape(op: &SimdOp) -> VecElem {
    match op.name().as_bytes()[1] {
        b'8' => VecElem::B,
        b'1' => VecElem::H,
        _ => VecElem::S,
    }
}

/// The two-register form and lane shape of a lane-wise instruction.
const fn un_form(op: &SimdOp) -> Option<(VecUn, VecElem, bool)> {
    use SimdOp as S;
    Some(match *op {
        S::V128Not => (VecUn::Not, VecElem::B, true),
        S::I8x16Abs => (VecUn::Abs, VecElem::B, true),
        S::I16x8Abs => (VecUn::Abs, VecElem::H, true),
        S::I32x4Abs => (VecUn::Abs, VecElem::S, true),
        S::I64x2Abs => (VecUn::Abs, VecElem::D, true),
        S::I8x16Neg => (VecUn::Neg, VecElem::B, true),
        S::I16x8Neg => (VecUn::Neg, VecElem::H, true),
        S::I32x4Neg => (VecUn::Neg, VecElem::S, true),
        S::I64x2Neg => (VecUn::Neg, VecElem::D, true),
        S::I8x16Popcnt => (VecUn::Cnt, VecElem::B, true),
        S::I16x8ExtaddPairwiseI8x16S => (VecUn::Saddlp, VecElem::B, true),
        S::I16x8ExtaddPairwiseI8x16U => (VecUn::Uaddlp, VecElem::B, true),
        S::I32x4ExtaddPairwiseI16x8S => (VecUn::Saddlp, VecElem::H, true),
        S::I32x4ExtaddPairwiseI16x8U => (VecUn::Uaddlp, VecElem::H, true),
        S::F32x4Abs => (VecUn::Fabs, VecElem::S, true),
        S::F32x4Neg => (VecUn::Fneg, VecElem::S, true),
        S::F32x4Sqrt => (VecUn::Fsqrt, VecElem::S, true),
        S::F32x4Ceil => (VecUn::Frintp, VecElem::S, true),
        S::F32x4Floor => (VecUn::Frintm, VecElem::S, true),
        S::F32x4Trunc => (VecUn::Frintz, VecElem::S, true),
        S::F32x4Nearest => (VecUn::Frintn, VecElem::S, true),
        S::F64x2Abs => (VecUn::Fabs, VecElem::D, true),
        S::F64x2Neg => (VecUn::Fneg, VecElem::D, true),
        S::F64x2Sqrt => (VecUn::Fsqrt, VecElem::D, true),
        S::F64x2Ceil => (VecUn::Frintp, VecElem::D, true),
        S::F64x2Floor => (VecUn::Frintm, VecElem::D, true),
        S::F64x2Trunc => (VecUn::Frintz, VecElem::D, true),
        S::F64x2Nearest => (VecUn::Frintn, VecElem::D, true),
        S::I32x4TruncSatF32x4S => (VecUn::Fcvtzs, VecElem::S, true),
        S::I32x4TruncSatF32x4U => (VecUn::Fcvtzu, VecElem::S, true),
        S::F32x4ConvertI32x4S => (VecUn::Scvtf, VecElem::S, true),
        S::F32x4ConvertI32x4U => (VecUn::Ucvtf, VecElem::S, true),
        _ => return None,
    })
}

impl FuncCompiler<'_, '_> {
    /// The `0xFD` instructions with dedicated lowerings: shifts, reductions, narrowing and
    /// widening, the float conversions, `bitselect`, `swizzle`/`shuffle`, and the 64-bit
    /// multiply.
    fn simd_extra(&mut self, op: &SimdOp) -> CResult {
        use SimdOp as S;
        match *op {
            S::V128Bitselect => self.bitselect(),
            S::V128AnyTrue => self.any_true(),
            S::I8x16AllTrue => self.all_true(VecElem::B),
            S::I16x8AllTrue => self.all_true(VecElem::H),
            S::I32x4AllTrue => self.all_true(VecElem::S),
            S::I64x2AllTrue => self.all_true(VecElem::D),
            S::I8x16Bitmask => self.bitmask(VecElem::B),
            S::I16x8Bitmask => self.bitmask(VecElem::H),
            S::I32x4Bitmask => self.bitmask(VecElem::S),
            S::I64x2Bitmask => self.bitmask(VecElem::D),
            S::I8x16Shl => self.shift(VecElem::B, None),
            S::I16x8Shl => self.shift(VecElem::H, None),
            S::I32x4Shl => self.shift(VecElem::S, None),
            S::I64x2Shl => self.shift(VecElem::D, None),
            S::I8x16ShrS => self.shift(VecElem::B, Some(true)),
            S::I16x8ShrS => self.shift(VecElem::H, Some(true)),
            S::I32x4ShrS => self.shift(VecElem::S, Some(true)),
            S::I64x2ShrS => self.shift(VecElem::D, Some(true)),
            S::I8x16ShrU => self.shift(VecElem::B, Some(false)),
            S::I16x8ShrU => self.shift(VecElem::H, Some(false)),
            S::I32x4ShrU => self.shift(VecElem::S, Some(false)),
            S::I64x2ShrU => self.shift(VecElem::D, Some(false)),
            S::I8x16Swizzle => self.swizzle(),
            S::I8x16Shuffle(lanes) => self.shuffle(&lanes),
            S::I32x4DotI16x8S => self.dot_i16x8_s(),
            S::I64x2Mul => self.mul_i64x2(),
            S::F32x4Pmin | S::F64x2Pmin => self.pminmax(op, true),
            S::F32x4Pmax | S::F64x2Pmax => self.pminmax(op, false),
            S::F32x4DemoteF64x2Zero => self.demote_zero(),
            S::F64x2PromoteLowF32x4 => self.promote_low(),
            S::I32x4TruncSatF64x2SZero => self.trunc_sat_f64x2_zero(true),
            S::I32x4TruncSatF64x2UZero => self.trunc_sat_f64x2_zero(false),
            S::F64x2ConvertLowI32x4S => self.convert_low(true),
            S::F64x2ConvertLowI32x4U => self.convert_low(false),
            S::I8x16NarrowI16x8S | S::I16x8NarrowI32x4S => self.narrow(op, true),
            S::I8x16NarrowI16x8U | S::I16x8NarrowI32x4U => self.narrow(op, false),
            S::I16x8ExtendLowI8x16S | S::I32x4ExtendLowI16x8S | S::I64x2ExtendLowI32x4S => {
                self.extend(op, true, false)
            }
            S::I16x8ExtendHighI8x16S | S::I32x4ExtendHighI16x8S | S::I64x2ExtendHighI32x4S => {
                self.extend(op, true, true)
            }
            S::I16x8ExtendLowI8x16U | S::I32x4ExtendLowI16x8U | S::I64x2ExtendLowI32x4U => {
                self.extend(op, false, false)
            }
            S::I16x8ExtendHighI8x16U | S::I32x4ExtendHighI16x8U | S::I64x2ExtendHighI32x4U => {
                self.extend(op, false, true)
            }
            S::I16x8ExtmulLowI8x16S | S::I32x4ExtmulLowI16x8S | S::I64x2ExtmulLowI32x4S => {
                self.extmul(op, true, false)
            }
            S::I16x8ExtmulHighI8x16S | S::I32x4ExtmulHighI16x8S | S::I64x2ExtmulHighI32x4S => {
                self.extmul(op, true, true)
            }
            S::I16x8ExtmulLowI8x16U | S::I32x4ExtmulLowI16x8U | S::I64x2ExtmulLowI32x4U => {
                self.extmul(op, false, false)
            }
            S::I16x8ExtmulHighI8x16U | S::I32x4ExtmulHighI16x8U | S::I64x2ExtmulHighI32x4U => {
                self.extmul(op, false, true)
            }
            _ => Err(self.internal(&format!("{} is not lowered on arm64", op.name()))),
        }
    }

    /// `bitselect(a, b, c) = (a & c) | (b & ~c)`: `bsl` with the mask in the destination.
    fn bitselect(&mut self) -> CResult {
        let c = self.pop()?;
        let b = self.pop()?;
        let a = self.pop()?;
        let dst = self.into_fpr(c)?;
        let (ra, own_a) = self.read_fpr(a, FP_SCRATCH0)?;
        let (rb, own_b) = self.read_fpr(b, FP_SCRATCH1)?;
        self.buf.emit(enc::vec_bin(VecBin::Bsl, VecElem::B, true, d(dst), ra, rb));
        if let Some(r) = own_a {
            self.release_fpr(r);
        }
        if let Some(r) = own_b {
            self.release_fpr(r);
        }
        self.vs.push(ValType::V128, ValLoc::Fpr(dst));
        Ok(())
    }

    /// `v128.any_true`: 1 when any bit of the operand is set.
    fn any_true(&mut self) -> CResult {
        self.reduce(|fc, rg, [t], rt| {
            fc.buf.emit(enc::vec_un(VecUn::Umaxv, VecElem::B, true, t, rt));
            fc.e(enc::umov(VecElem::B, rg, t, 0))?;
            fc.e(enc::cmp_imm(Width::W, rg, 0, false))?;
            fc.e(enc::cset(Width::W, rg, Cond::Ne))
        })
    }

    /// Lowers a `v128 -> i32` reduction: `emit(fc, result, temps, operand)` runs with `N`
    /// FP/SIMD temporaries, taken before the operand is read (a `v128` reload may use the FP
    /// scratch registers) and released afterwards.
    fn reduce<const N: usize>(&mut self, emit: impl FnOnce(&mut Self, Gpr, [Fpr; N], Fpr) -> CResult) -> CResult {
        let value = self.pop()?;
        let (rg, out) = self.int_dest(None)?;
        let mut temps = [0; N];
        for t in &mut temps {
            *t = self.alloc_fpr()?;
        }
        let (rt, own) = self.read_fpr(value, FP_SCRATCH0)?;
        emit(self, rg, temps.map(d), rt)?;
        for t in temps {
            self.release_fpr(t);
        }
        if let Some(r) = own {
            self.release_fpr(r);
        }
        self.finish_int(ValType::I32, out, None, None);
        Ok(())
    }

    /// `all_true`: 1 when every lane is non-zero.
    fn all_true(&mut self, elem: VecElem) -> CResult {
        self.reduce(|fc, rg, [t], rt| {
            if elem == VecElem::D {
                // No 64-bit lane reduction: the `== 0` masks of the two lanes are OR-ed.
                fc.buf.emit(enc::vec_un(VecUn::CmeqZero, elem, true, t, rt));
                fc.e(enc::umov(elem, rg, t, 0))?;
                fc.e(enc::umov(elem, SCRATCH1, t, 1))?;
                fc.e(enc::logical_reg(Logic::Orr, Width::X, rg, rg, SCRATCH1, Shift::Lsl, 0))?;
                fc.e(enc::cmp_imm(Width::X, rg, 0, false))?;
                fc.e(enc::cset(Width::W, rg, Cond::Eq))
            } else {
                fc.buf.emit(enc::vec_un(VecUn::Uminv, elem, true, t, rt));
                fc.e(enc::umov(elem, rg, t, 0))?;
                fc.e(enc::cmp_imm(Width::W, rg, 0, false))?;
                fc.e(enc::cset(Width::W, rg, Cond::Ne))
            }
        })
    }

    /// `bitmask`: the sign bit of every lane, gathered into an `i32` (bit `i` = lane `i`).
    fn bitmask(&mut self, elem: VecElem) -> CResult {
        if elem == VecElem::D {
            return self.reduce(|fc, rg, [t], rt| {
                fc.e(enc::vec_shift_imm(VecShiftImm::Ushr, elem, true, t, rt, 63))?;
                fc.e(enc::umov(elem, rg, t, 0))?;
                fc.e(enc::umov(elem, SCRATCH1, t, 1))?;
                fc.e(enc::logical_reg(Logic::Orr, Width::W, rg, rg, SCRATCH1, Shift::Lsl, 1))
            });
        }
        // `ushr` isolates each lane's sign bit; the weighted multiply (by `k`) and `addv` (into
        // `h`) sum the lanes into the low lane of a register.
        self.reduce(|fc, rg, [t, k, h], rt| {
            let bits = 8 << elem.log2();
            fc.e(enc::vec_shift_imm(VecShiftImm::Ushr, elem, true, t, rt, bits - 1))?;
            if elem != VecElem::B {
                fc.buf.load_v128_const(k, lane_weights(elem))?;
                fc.buf.emit(enc::vec_bin(VecBin::Mul, elem, true, t, t, k));
                fc.buf.emit(enc::vec_un(VecUn::Addv, elem, true, h, t));
                return fc.e(enc::umov(elem, rg, h, 0));
            }
            // The 16 byte lanes are widened to two halves of 8 halfwords before weighting.
            fc.buf.load_v128_const(k, lane_weights(VecElem::H))?;
            fc.e(enc::xtl(false, false, elem, t, t))?;
            fc.buf.emit(enc::vec_bin(VecBin::Mul, VecElem::H, true, t, t, k));
            fc.buf.emit(enc::vec_un(VecUn::Addv, VecElem::H, true, h, t));
            fc.e(enc::umov(VecElem::H, rg, h, 0))?;
            fc.e(enc::vec_shift_imm(VecShiftImm::Ushr, elem, true, t, rt, 7))?;
            fc.e(enc::xtl(false, true, elem, t, t))?;
            fc.buf.emit(enc::vec_bin(VecBin::Mul, VecElem::H, true, t, t, k));
            fc.buf.emit(enc::vec_un(VecUn::Addv, VecElem::H, true, h, t));
            fc.e(enc::umov(VecElem::H, SCRATCH1, h, 0))?;
            fc.e(enc::logical_reg(Logic::Orr, Width::W, rg, rg, SCRATCH1, Shift::Lsl, 8))
        })
    }

    /// `shl`/`shr_s`/`shr_u`: the count is reduced modulo the lane width and applied as a
    /// signed per-lane shift (`sshl`/`ushl`), negated for the right shifts.
    fn shift(&mut self, elem: VecElem, right: Option<bool>) -> CResult {
        let count = self.pop()?;
        let vector = self.pop()?;
        let (rg, own) = self.read_gpr(count, SCRATCH0)?;
        let masked = self.alloc_gpr()?;
        let bits = 8 << elem.log2();
        self.e(enc::logical_imm(Logic::And, Width::W, x(masked), rg, u64::from((bits - 1) as u32)))?;
        if let Some(r) = own {
            self.release_gpr(r);
        }
        let cv = self.alloc_fpr()?;
        self.e(enc::dup_gpr(elem, d(cv), x(masked)))?;
        self.release_gpr(masked);
        let op = match right {
            None => VecBin::Ushl,
            Some(true) => VecBin::Sshl,
            Some(false) => VecBin::Ushl,
        };
        if right.is_some() {
            self.buf.emit(enc::vec_un(VecUn::Neg, elem, true, d(cv), d(cv)));
        }
        let dst = self.into_fpr(vector)?;
        self.buf.emit(enc::vec_bin(op, elem, true, d(dst), d(dst), d(cv)));
        self.release_fpr(cv);
        self.vs.push(ValType::V128, ValLoc::Fpr(dst));
        Ok(())
    }

    /// `i8x16.swizzle`: `tbl` with the source as a one-register table (out of range reads 0).
    fn swizzle(&mut self) -> CResult {
        let indices = self.pop()?;
        let table = self.pop()?;
        let dst = self.alloc_fpr()?;
        let (ri, own_i) = self.read_fpr(indices, FP_SCRATCH1)?;
        let (rt, own_t) = self.read_fpr(table, FP_SCRATCH0)?;
        self.e(enc::tbl(1, d(dst), rt, ri))?;
        if let Some(r) = own_i {
            self.release_fpr(r);
        }
        if let Some(r) = own_t {
            self.release_fpr(r);
        }
        self.vs.push(ValType::V128, ValLoc::Fpr(dst));
        Ok(())
    }

    /// `i8x16.shuffle`: `tbl` over the two operands, which `tbl` requires to be consecutive
    /// registers, so both are copied into the reserved `q30`/`q31` pair.
    fn shuffle(&mut self, lanes: &[u8; 16]) -> CResult {
        let b = self.pop()?;
        let a = self.pop()?;
        let mask = self.alloc_fpr()?;
        let dst = self.alloc_fpr()?;
        self.buf.load_v128_const(d(mask), u128::from_le_bytes(*lanes))?;
        self.load_v128(a.loc, d(30))?;
        self.load_v128(b.loc, d(31))?;
        self.e(enc::tbl(2, d(dst), d(30), d(mask)))?;
        self.release_fpr(mask);
        self.vs.release_loc(a.loc);
        self.vs.release_loc(b.loc);
        self.vs.push(ValType::V128, ValLoc::Fpr(dst));
        Ok(())
    }

    /// `i32x4.dot_i16x8_s`: two widening multiplies of the low and high halved lanes, then one
    /// pairwise add.
    fn dot_i16x8_s(&mut self) -> CResult {
        let b = self.pop()?;
        let a = self.pop()?;
        let dst = self.into_fpr(a)?;
        let high = self.alloc_fpr()?;
        let (rb, own_b) = self.read_fpr(b, FP_SCRATCH1)?;
        // The high-half product goes to a second register so that `dst` still holds `a`.
        self.e(enc::vec_wide(true, true, VecElem::H, d(high), d(dst), rb))?;
        self.e(enc::vec_wide(true, false, VecElem::H, d(dst), d(dst), rb))?;
        self.buf.emit(enc::vec_bin(VecBin::Addp, VecElem::S, true, d(dst), d(dst), d(high)));
        self.release_fpr(high);
        if let Some(r) = own_b {
            self.release_fpr(r);
        }
        self.vs.push(ValType::V128, ValLoc::Fpr(dst));
        Ok(())
    }

    /// `i64x2.mul`: the full 64-bit product, `al*bl + ((al*bh + ah*bl) << 32)`, from 32-bit
    /// halves (there is no 64-bit vector multiply).
    fn mul_i64x2(&mut self) -> CResult {
        let b = self.pop()?;
        let a = self.pop()?;
        let dst = self.into_fpr(a)?;
        let (al, bl, ah, bh) = (self.alloc_fpr()?, self.alloc_fpr()?, self.alloc_fpr()?, self.alloc_fpr()?);
        let (p00, cross) = (self.alloc_fpr()?, self.alloc_fpr()?);
        let (rb, own_b) = self.read_fpr(b, FP_SCRATCH1)?;
        self.buf.emit(enc::vec_bin(VecBin::Uzp1, VecElem::S, true, d(al), d(dst), d(dst)));
        self.buf.emit(enc::vec_bin(VecBin::Uzp1, VecElem::S, true, d(bl), rb, rb));
        self.buf.emit(enc::vec_bin(VecBin::Uzp2, VecElem::S, true, d(ah), d(dst), d(dst)));
        self.buf.emit(enc::vec_bin(VecBin::Uzp2, VecElem::S, true, d(bh), rb, rb));
        self.e(enc::vec_wide(false, false, VecElem::S, d(p00), d(al), d(bl)))?;
        self.e(enc::vec_wide(false, false, VecElem::S, d(cross), d(al), d(bh)))?;
        self.e(enc::vec_wide(false, false, VecElem::S, d(ah), d(ah), d(bl)))?;
        self.buf.emit(enc::vec_bin(VecBin::Add, VecElem::D, true, d(cross), d(cross), d(ah)));
        self.e(enc::vec_shift_imm(VecShiftImm::Shl, VecElem::D, true, d(cross), d(cross), 32))?;
        self.buf.emit(enc::vec_bin(VecBin::Add, VecElem::D, true, d(dst), d(p00), d(cross)));
        for r in [al, bl, ah, bh, p00, cross] {
            self.release_fpr(r);
        }
        if let Some(r) = own_b {
            self.release_fpr(r);
        }
        self.vs.push(ValType::V128, ValLoc::Fpr(dst));
        Ok(())
    }

    /// `pmin`/`pmax`: a bit-exact select on `b < a` / `a < b` (`bsl` on a `fcmgt` mask), which
    /// differs from `fmin`/`fmax` for `NaN` and the signed zeros.
    fn pminmax(&mut self, op: &SimdOp, min: bool) -> CResult {
        let elem = if matches!(op, SimdOp::F32x4Pmin | SimdOp::F32x4Pmax) {
            VecElem::S
        } else {
            VecElem::D
        };
        let b = self.pop()?;
        let a = self.pop()?;
        let mask = self.alloc_fpr()?;
        let (rb, own_b) = self.read_fpr(b, FP_SCRATCH1)?;
        let (ra, own_a) = self.read_fpr(a, FP_SCRATCH0)?;
        // pmin needs `b < a` (i.e. `a > b`), pmax needs `a < b` (i.e. `b > a`).
        let (rn, rm) = if min { (ra, rb) } else { (rb, ra) };
        self.buf.emit(enc::vec_bin(VecBin::Fcmgt, elem, true, d(mask), rn, rm));
        self.buf.emit(enc::vec_bin(VecBin::Bsl, VecElem::B, true, d(mask), rb, ra));
        if let Some(r) = own_a {
            self.release_fpr(r);
        }
        if let Some(r) = own_b {
            self.release_fpr(r);
        }
        self.vs.push(ValType::V128, ValLoc::Fpr(mask));
        Ok(())
    }

    /// `f32x4.demote_f64x2_zero`, with the spec's canonical `NaN`: `NaN` lanes are replaced by
    /// the canonical double `NaN` before narrowing, which narrows to the canonical single `NaN`.
    fn demote_zero(&mut self) -> CResult {
        let value = self.pop()?;
        let mask = self.alloc_fpr()?;
        let canonical = self.alloc_fpr()?;
        let (ra, own) = self.read_fpr(value, FP_SCRATCH0)?;
        self.buf.emit(enc::vec_bin(VecBin::Fcmeq, VecElem::D, true, d(mask), ra, ra));
        self.buf.load_v128_const(d(canonical), 0x7ff8_0000_0000_0000_7ff8_0000_0000_0000)?;
        self.buf.emit(enc::vec_bin(VecBin::Bsl, VecElem::B, true, d(mask), ra, d(canonical)));
        self.buf.emit(enc::fcvt_half(true, d(mask), d(mask)));
        self.release_fpr(canonical);
        if let Some(r) = own {
            self.release_fpr(r);
        }
        self.vs.push(ValType::V128, ValLoc::Fpr(mask));
        Ok(())
    }

    /// `f64x2.promote_low_f32x4`.
    fn promote_low(&mut self) -> CResult {
        let value = self.pop()?;
        let dst = self.alloc_fpr()?;
        let (ra, own) = self.read_fpr(value, FP_SCRATCH0)?;
        self.buf.emit(enc::fcvt_half(false, d(dst), ra));
        if let Some(r) = own {
            self.release_fpr(r);
        }
        self.vs.push(ValType::V128, ValLoc::Fpr(dst));
        Ok(())
    }

    /// `i32x4.trunc_sat_f64x2_{s,u}_zero`: a saturating 64-bit conversion followed by a
    /// saturating narrow, which lands in the low half and zeroes the rest.
    fn trunc_sat_f64x2_zero(&mut self, signed: bool) -> CResult {
        let conv = if signed { VecUn::Fcvtzs } else { VecUn::Fcvtzu };
        let value = self.pop()?;
        let t = self.alloc_fpr()?;
        let (ra, own) = self.read_fpr(value, FP_SCRATCH0)?;
        self.buf.emit(enc::vec_un(conv, VecElem::D, true, d(t), ra));
        let kind = if signed { VecNarrow::Signed } else { VecNarrow::Unsigned };
        self.e(enc::vec_narrow(kind, false, VecElem::D, d(t), d(t)))?;
        if let Some(r) = own {
            self.release_fpr(r);
        }
        self.vs.push(ValType::V128, ValLoc::Fpr(t));
        Ok(())
    }

    /// `f64x2.convert_low_i32x4_{s,u}`: the low two lanes widened to 64 bits then converted.
    fn convert_low(&mut self, signed: bool) -> CResult {
        let value = self.pop()?;
        let t = self.alloc_fpr()?;
        let (ra, own) = self.read_fpr(value, FP_SCRATCH0)?;
        self.e(enc::xtl(signed, false, VecElem::S, d(t), ra))?;
        let op = if signed { VecUn::Scvtf } else { VecUn::Ucvtf };
        self.buf.emit(enc::vec_un(op, VecElem::D, true, d(t), d(t)));
        if let Some(r) = own {
            self.release_fpr(r);
        }
        self.vs.push(ValType::V128, ValLoc::Fpr(t));
        Ok(())
    }

    /// `narrow_i16x8_*`/`narrow_i32x4_*`: a saturating narrow of the first operand into the low
    /// half and of the second into the high half. The `_u` forms take *signed* sources, so they
    /// use `sqxtun` rather than `uqxtn`.
    fn narrow(&mut self, op: &SimdOp, signed: bool) -> CResult {
        let from = match op {
            SimdOp::I8x16NarrowI16x8S | SimdOp::I8x16NarrowI16x8U => VecElem::H,
            _ => VecElem::S,
        };
        let kind = if signed { VecNarrow::Signed } else { VecNarrow::SignedToUnsigned };
        let b = self.pop()?;
        let a = self.pop()?;
        let dst = self.into_fpr(a)?;
        let (rb, own_b) = self.read_fpr(b, FP_SCRATCH1)?;
        self.e(enc::vec_narrow(kind, false, from, d(dst), d(dst)))?;
        self.e(enc::vec_narrow(kind, true, from, d(dst), rb))?;
        if let Some(r) = own_b {
            self.release_fpr(r);
        }
        self.vs.push(ValType::V128, ValLoc::Fpr(dst));
        Ok(())
    }

    /// `extend_low_*`/`extend_high_*`: half of the lanes widened.
    fn extend(&mut self, op: &SimdOp, signed: bool, high: bool) -> CResult {
        let from = source_elem(op);
        let value = self.pop()?;
        let dst = self.alloc_fpr()?;
        let (ra, own) = self.read_fpr(value, FP_SCRATCH0)?;
        self.e(enc::xtl(signed, high, from, d(dst), ra))?;
        if let Some(r) = own {
            self.release_fpr(r);
        }
        self.vs.push(ValType::V128, ValLoc::Fpr(dst));
        Ok(())
    }

    /// `extmul_low_*`/`extmul_high_*`: half of the lanes widened and multiplied.
    fn extmul(&mut self, op: &SimdOp, signed: bool, high: bool) -> CResult {
        let from = source_elem(op);
        let b = self.pop()?;
        let a = self.pop()?;
        let (rb, own_b) = self.read_fpr(b, FP_SCRATCH1)?;
        let dst = self.into_fpr(a)?;
        self.e(enc::vec_wide(signed, high, from, d(dst), d(dst), rb))?;
        if let Some(r) = own_b {
            self.release_fpr(r);
        }
        self.vs.push(ValType::V128, ValLoc::Fpr(dst));
        Ok(())
    }
}

/// The source lane size of an `extend`/`extmul` instruction, one size below the destination
/// (`i32x4.extend_high_i16x8_s` has `i16` sources).
const fn source_elem(op: &SimdOp) -> VecElem {
    match op.name().as_bytes()[1] {
        b'1' => VecElem::B,
        b'3' => VecElem::H,
        _ => VecElem::S,
    }
}

/// The 2^n weights that pack `elem`'s lanes into the low lane when multiplied and summed.
fn lane_weights(elem: VecElem) -> u128 {
    let bits = 8 << elem.log2();
    (0..(128 / bits)).fold(0u128, |acc, i| acc | ((1u128 << i) << (bits * i)))
}

#[cfg(test)]
mod tests {
    use super::splat_bits;

    #[test]
    fn splat_bits_replicates_each_lane_width() {
        assert_eq!(splat_bits(0x1ff, 1), u128::from_le_bytes([0xff; 16]));
        assert_eq!(splat_bits(0xffff_8001, 2), 0x8001_8001_8001_8001_8001_8001_8001_8001);
        assert_eq!(splat_bits(0x1234_5678, 4), 0x1234_5678_1234_5678_1234_5678_1234_5678);
        assert_eq!(splat_bits(u64::MAX, 8), u128::MAX);
    }
}
