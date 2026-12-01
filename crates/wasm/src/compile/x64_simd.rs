//! Fixed-width SIMD lowering of the x86-64 backend on the SSE4.1 baseline (which implies SSSE3).
//!
//! `v128` operands live in whole XMM registers or in the 16-byte aligned slots of wide frames,
//! and every instruction is inline code: memory accesses go through [`FuncCompiler::mem_addr`]
//! with the instruction's access width, and no SSE access to linear memory assumes alignment.
//!
//! Sequences with no direct SSE4.1 instruction follow the widely used emulations (the same
//! shapes as V8's Liftoff x64 backend): `i64x2` comparisons subtract and check for overflow
//! instead of `pcmpgtq`, `i64x2.mul` decomposes into 32×32 products, `i8x16` shifts mask a
//! 16-bit shift per byte, `i8x16.popcnt` uses a nibble table with `pshufb`, `i8x16.swizzle`
//! biases its indices with a saturating add, `i16x8.q15mulr_sat_s` repairs the one saturating
//! input pair, and the saturating float-to-integer conversions repair the integer-indefinite
//! results of `cvttps2dq`/`cvttpd2dq`.

use isa::x64::{Emitter, Ext, Gpr, Mem, RegMem, Sse41, Width, Xmm, forms};

use super::{CResult, FuncCompiler, Rhs, SCRATCH, frame, g, internal, load_xmm, simd_isa, xr};
use crate::compile::vstack::{Label, StackSlot, ValLoc};
use crate::types::{MemArg, SimdOp, ValType};

/// A lane interpretation of a `v128`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Shape {
    I8x16,
    I16x8,
    I32x4,
    I64x2,
    F32x4,
    F64x2,
}

impl Shape {
    /// Bytes per lane.
    const fn lane_bytes(self) -> u8 {
        match self {
            Self::I8x16 => 1,
            Self::I16x8 => 2,
            Self::I32x4 | Self::F32x4 => 4,
            Self::I64x2 | Self::F64x2 => 8,
        }
    }

    /// The scalar type a lane is extracted as, replaced with, or splatted from.
    const fn scalar(self) -> ValType {
        match self {
            Self::I8x16 | Self::I16x8 | Self::I32x4 => ValType::I32,
            Self::I64x2 => ValType::I64,
            Self::F32x4 => ValType::F32,
            Self::F64x2 => ValType::F64,
        }
    }

    /// The `v128` holding the low `lane_bytes` of `bits` in every lane.
    const fn splat(self, bits: u64) -> u128 {
        let lane_bits = 8 * self.lane_bytes() as u32;
        let lane_mask = u128::MAX >> (128 - lane_bits);
        (bits as u128 & lane_mask) * (u128::MAX / lane_mask)
    }
}

/// Which wasm operand the destructive SSE destination starts as.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Dest {
    Left,
    Right,
}

/// A lane-wise comparison.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Cmp {
    Eq,
    Ne,
    Lt,
    Gt,
    Le,
    Ge,
}

/// A lane-wise shift.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Shift {
    Left,
    RightLogical,
    RightArithmetic,
}

/// `cmpps`/`cmppd` predicates: the ordered forms are false for `NaN`, as the spec requires.
mod pred {
    /// Equal, ordered, quiet.
    pub const EQ: u8 = 0;
    /// Less than, ordered.
    pub const LT: u8 = 1;
    /// Less than or equal, ordered.
    pub const LE: u8 = 2;
    /// Unordered (`NaN`).
    pub const UNORD: u8 = 3;
    /// Not equal, unordered: true when either operand is `NaN`.
    pub const NEQ: u8 = 4;
}

/// `roundps`/`roundpd` rounding modes.
mod round {
    /// Round to nearest, ties to even.
    pub const NEAREST: u8 = 0;
    /// Round toward -∞.
    pub const FLOOR: u8 = 1;
    /// Round toward +∞.
    pub const CEIL: u8 = 2;
    /// Round toward zero.
    pub const TRUNC: u8 = 3;
}

/// The per-byte masks of `i8x16.shl` (`0xFF << k`, zero from 8 on), indexed by the masked count.
const SHL8_MASKS: [u8; 16] = [0xFF, 0xFE, 0xFC, 0xF8, 0xF0, 0xE0, 0xC0, 0x80, 0, 0, 0, 0, 0, 0, 0, 0];
/// The per-byte masks of the `i8x16` shifts right (`0xFF >> k`), indexed by the masked count.
const SHR8_MASKS: [u8; 16] = [0xFF, 0x7F, 0x3F, 0x1F, 0x0F, 0x07, 0x03, 0x01, 0, 0, 0, 0, 0, 0, 0, 0];
/// The nibble popcount table of `i8x16.popcnt`.
const POPCNT8_LUT: [u8; 16] = [0, 1, 1, 2, 1, 2, 2, 3, 1, 2, 2, 3, 2, 3, 3, 4];
/// `2^31` as an `f32` lane.
const F32_2P31: u64 = 0x4F00_0000;
/// `2^32` as an `f32` lane.
const F32_2P32: u64 = 0x4F80_0000;
/// `2^31` as an `f64` lane.
const F64_2P31: u64 = 0x41E0_0000_0000_0000;
/// `2^32` as an `f64` lane.
const F64_2P32: u64 = 0x41F0_0000_0000_0000;
/// The canonical `f32` `NaN` in the two low dwords, which `f32x4.demote_f64x2_zero` stores
/// for `NaN` inputs (the upper dwords stay zero).
const CANONICAL_F32_PAIR: u128 = 0x0000_0000_0000_0000_7FC0_0000_7FC0_0000;

/// A lane-shift count: an immediate, or a temporary register holding the masked count.
#[derive(Clone, Copy)]
enum Count {
    Imm(u8),
    Reg(Xmm),
}

/// The immediate and access width of a SIMD load or store.
fn access(op: SimdOp) -> (MemArg, u32) {
    op.memarg().zip(op.access_width()).expect("SIMD memory instruction")
}

/// Byte `offset` into the `v128` frame slot `slot` (memory-resident `v128` operands are always
/// `rbp`-relative frame slots).
const fn slot_byte(slot: Mem, offset: u8) -> Mem {
    frame(slot.disp() + offset as i32)
}

impl FuncCompiler<'_> {
    /// Lowers one SIMD instruction.
    pub(super) fn simd(&mut self, op: &SimdOp) -> CResult {
        let cap = simd_isa(self.cpu)?;
        let op = *op;
        match op {
            // ── constants, memory, lanes and splats ─────────────────────────────────────
            SimdOp::V128Const(bytes) => self.v128_const(u128::from_le_bytes(bytes)),
            SimdOp::I8x16Shuffle(lanes) => self.shuffle(cap, lanes)?,
            SimdOp::V128Load(_)
            | SimdOp::V128Load8x8S(_)
            | SimdOp::V128Load8x8U(_)
            | SimdOp::V128Load16x4S(_)
            | SimdOp::V128Load16x4U(_)
            | SimdOp::V128Load32x2S(_)
            | SimdOp::V128Load32x2U(_)
            | SimdOp::V128Load8Splat(_)
            | SimdOp::V128Load16Splat(_)
            | SimdOp::V128Load32Splat(_)
            | SimdOp::V128Load64Splat(_)
            | SimdOp::V128Load32Zero(_)
            | SimdOp::V128Load64Zero(_) => self.v128_load(cap, op)?,
            SimdOp::V128Store(_) => self.v128_store(op)?,
            SimdOp::V128Load8Lane(_, lane)
            | SimdOp::V128Load16Lane(_, lane)
            | SimdOp::V128Load32Lane(_, lane)
            | SimdOp::V128Load64Lane(_, lane) => self.load_lane(cap, op, lane)?,
            SimdOp::V128Store8Lane(_, lane)
            | SimdOp::V128Store16Lane(_, lane)
            | SimdOp::V128Store32Lane(_, lane)
            | SimdOp::V128Store64Lane(_, lane) => self.store_lane(cap, op, lane)?,
            SimdOp::I8x16Splat => self.splat(cap, Shape::I8x16)?,
            SimdOp::I16x8Splat => self.splat(cap, Shape::I16x8)?,
            SimdOp::I32x4Splat => self.splat(cap, Shape::I32x4)?,
            SimdOp::I64x2Splat => self.splat(cap, Shape::I64x2)?,
            SimdOp::F32x4Splat => self.splat(cap, Shape::F32x4)?,
            SimdOp::F64x2Splat => self.splat(cap, Shape::F64x2)?,
            SimdOp::I8x16ExtractLaneS(lane) => self.extract_lane(cap, Shape::I8x16, lane, true)?,
            SimdOp::I8x16ExtractLaneU(lane) => self.extract_lane(cap, Shape::I8x16, lane, false)?,
            SimdOp::I16x8ExtractLaneS(lane) => self.extract_lane(cap, Shape::I16x8, lane, true)?,
            SimdOp::I16x8ExtractLaneU(lane) => self.extract_lane(cap, Shape::I16x8, lane, false)?,
            SimdOp::I32x4ExtractLane(lane) => self.extract_lane(cap, Shape::I32x4, lane, false)?,
            SimdOp::I64x2ExtractLane(lane) => self.extract_lane(cap, Shape::I64x2, lane, false)?,
            SimdOp::F32x4ExtractLane(lane) => self.extract_lane(cap, Shape::F32x4, lane, false)?,
            SimdOp::F64x2ExtractLane(lane) => self.extract_lane(cap, Shape::F64x2, lane, false)?,
            SimdOp::I8x16ReplaceLane(lane) => self.replace_lane(cap, Shape::I8x16, lane)?,
            SimdOp::I16x8ReplaceLane(lane) => self.replace_lane(cap, Shape::I16x8, lane)?,
            SimdOp::I32x4ReplaceLane(lane) => self.replace_lane(cap, Shape::I32x4, lane)?,
            SimdOp::I64x2ReplaceLane(lane) => self.replace_lane(cap, Shape::I64x2, lane)?,
            SimdOp::F32x4ReplaceLane(lane) => self.replace_lane(cap, Shape::F32x4, lane)?,
            SimdOp::F64x2ReplaceLane(lane) => self.replace_lane(cap, Shape::F64x2, lane)?,

            // ── bitwise ─────────────────────────────────────────────────────────────────
            SimdOp::V128Not => self.unop(|c, d| {
                let ones = c.const_label(Shape::I8x16, 0xFF);
                c.buf
                    .emit_rip(ones, |e, m| forms::pandn_xmm_xmmm128(e, d, RegMem::Mem(m)));
                Ok(())
            })?,
            SimdOp::V128And => self.sse_binop(Dest::Left, forms::pand_xmm_xmmm128)?,
            // `pandn dst, src` computes `!dst & src`, so `a & !b` needs `b` as the destination.
            SimdOp::V128AndNot => self.sse_binop(Dest::Right, forms::pandn_xmm_xmmm128)?,
            SimdOp::V128Or => self.sse_binop(Dest::Left, forms::por_xmm_xmmm128)?,
            SimdOp::V128Xor => self.sse_binop(Dest::Left, forms::pxor_xmm_xmmm128)?,
            SimdOp::V128Bitselect => self.ternary(|c, a, b, m| {
                let not_m = c.copy_temp(m);
                c.buf.emit(|e| forms::pandn_xmm_xmmm128(e, not_m, b));
                let and_m = c.copy_temp(m);
                c.buf.emit(|e| forms::pand_xmm_xmmm128(e, and_m, RegMem::Reg(a)));
                c.buf.emit(|e| forms::por_xmm_xmmm128(e, and_m, RegMem::Reg(not_m)));
                c.buf.emit(|e| e.movaps_rr(a, and_m));
                c.free_temp(not_m);
                c.free_temp(and_m);
                Ok(())
            })?,
            SimdOp::V128AnyTrue => self.any_true()?,

            // ── boolean reductions ──────────────────────────────────────────────────────
            SimdOp::I8x16AllTrue => self.all_true(cap, Shape::I8x16)?,
            SimdOp::I16x8AllTrue => self.all_true(cap, Shape::I16x8)?,
            SimdOp::I32x4AllTrue => self.all_true(cap, Shape::I32x4)?,
            SimdOp::I64x2AllTrue => self.all_true(cap, Shape::I64x2)?,
            SimdOp::I8x16Bitmask => self.bitmask(Shape::I8x16)?,
            SimdOp::I16x8Bitmask => self.bitmask(Shape::I16x8)?,
            SimdOp::I32x4Bitmask => self.bitmask(Shape::I32x4)?,
            SimdOp::I64x2Bitmask => self.bitmask(Shape::I64x2)?,

            // ── i8x16 ───────────────────────────────────────────────────────────────────
            SimdOp::I8x16Swizzle => self.swizzle(cap)?,
            SimdOp::I8x16Abs => self.sse_unop(|e, d| forms::pabsb_xmm_xmmm128(e, cap, d, RegMem::Reg(d)))?,
            SimdOp::I8x16Neg => self.negate_lanes(forms::psubb_xmm_xmmm128)?,
            SimdOp::I8x16Popcnt => self.popcnt8(cap)?,
            SimdOp::I8x16NarrowI16x8S => {
                self.sse_binop(Dest::Left, forms::packsswb_xmm_xmmm128)?;
            }
            SimdOp::I8x16NarrowI16x8U => {
                self.sse_binop(Dest::Left, forms::packuswb_xmm_xmmm128)?;
            }
            SimdOp::I8x16Shl => self.shifts(cap, Shape::I8x16, Shift::Left)?,
            SimdOp::I8x16ShrS => self.shifts(cap, Shape::I8x16, Shift::RightArithmetic)?,
            SimdOp::I8x16ShrU => self.shifts(cap, Shape::I8x16, Shift::RightLogical)?,
            SimdOp::I8x16Add => self.sse_binop(Dest::Left, forms::paddb_xmm_xmmm128)?,
            SimdOp::I8x16AddSatS => self.sse_binop(Dest::Left, forms::paddsb_xmm_xmmm128)?,
            SimdOp::I8x16AddSatU => self.sse_binop(Dest::Left, forms::paddusb_xmm_xmmm128)?,
            SimdOp::I8x16Sub => self.sse_binop(Dest::Left, forms::psubb_xmm_xmmm128)?,
            SimdOp::I8x16SubSatS => self.sse_binop(Dest::Left, forms::psubsb_xmm_xmmm128)?,
            SimdOp::I8x16SubSatU => self.sse_binop(Dest::Left, forms::psubusb_xmm_xmmm128)?,
            SimdOp::I8x16MinS => self.sse_binop(Dest::Left, |e, d, b| forms::pminsb_xmm_xmmm128(e, cap, d, b))?,
            SimdOp::I8x16MinU => self.sse_binop(Dest::Left, forms::pminub_xmm_xmmm128)?,
            SimdOp::I8x16MaxS => self.sse_binop(Dest::Left, |e, d, b| forms::pmaxsb_xmm_xmmm128(e, cap, d, b))?,
            SimdOp::I8x16MaxU => self.sse_binop(Dest::Left, forms::pmaxub_xmm_xmmm128)?,
            SimdOp::I8x16AvgrU => self.sse_binop(Dest::Left, forms::pavgb_xmm_xmmm128)?,
            SimdOp::I8x16Eq => self.compare(cap, Shape::I8x16, Cmp::Eq, false)?,
            SimdOp::I8x16Ne => self.compare(cap, Shape::I8x16, Cmp::Ne, false)?,
            SimdOp::I8x16LtS => self.compare(cap, Shape::I8x16, Cmp::Lt, false)?,
            SimdOp::I8x16LtU => self.compare(cap, Shape::I8x16, Cmp::Lt, true)?,
            SimdOp::I8x16GtS => self.compare(cap, Shape::I8x16, Cmp::Gt, false)?,
            SimdOp::I8x16GtU => self.compare(cap, Shape::I8x16, Cmp::Gt, true)?,
            SimdOp::I8x16LeS => self.compare(cap, Shape::I8x16, Cmp::Le, false)?,
            SimdOp::I8x16LeU => self.compare(cap, Shape::I8x16, Cmp::Le, true)?,
            SimdOp::I8x16GeS => self.compare(cap, Shape::I8x16, Cmp::Ge, false)?,
            SimdOp::I8x16GeU => self.compare(cap, Shape::I8x16, Cmp::Ge, true)?,

            // ── i16x8 ───────────────────────────────────────────────────────────────────
            SimdOp::I16x8Abs => self.sse_unop(|e, d| forms::pabsw_xmm_xmmm128(e, cap, d, RegMem::Reg(d)))?,
            SimdOp::I16x8Neg => self.negate_lanes(forms::psubw_xmm_xmmm128)?,
            SimdOp::I16x8Q15mulrSatS => self.q15mulr(cap)?,
            SimdOp::I16x8NarrowI32x4S => {
                self.sse_binop(Dest::Left, forms::packssdw_xmm_xmmm128)?;
            }
            SimdOp::I16x8NarrowI32x4U => {
                self.sse_binop(Dest::Left, |e, d, b| forms::packusdw_xmm_xmmm128(e, cap, d, b))?;
            }
            SimdOp::I16x8ExtendLowI8x16S => self.extend(cap, Shape::I16x8, false, false)?,
            SimdOp::I16x8ExtendHighI8x16S => self.extend(cap, Shape::I16x8, true, false)?,
            SimdOp::I16x8ExtendLowI8x16U => self.extend(cap, Shape::I16x8, false, true)?,
            SimdOp::I16x8ExtendHighI8x16U => self.extend(cap, Shape::I16x8, true, true)?,
            SimdOp::I16x8Shl => self.shifts(cap, Shape::I16x8, Shift::Left)?,
            SimdOp::I16x8ShrS => self.shifts(cap, Shape::I16x8, Shift::RightArithmetic)?,
            SimdOp::I16x8ShrU => self.shifts(cap, Shape::I16x8, Shift::RightLogical)?,
            SimdOp::I16x8Add => self.sse_binop(Dest::Left, forms::paddw_xmm_xmmm128)?,
            SimdOp::I16x8AddSatS => self.sse_binop(Dest::Left, forms::paddsw_xmm_xmmm128)?,
            SimdOp::I16x8AddSatU => self.sse_binop(Dest::Left, forms::paddusw_xmm_xmmm128)?,
            SimdOp::I16x8Sub => self.sse_binop(Dest::Left, forms::psubw_xmm_xmmm128)?,
            SimdOp::I16x8SubSatS => self.sse_binop(Dest::Left, forms::psubsw_xmm_xmmm128)?,
            SimdOp::I16x8SubSatU => self.sse_binop(Dest::Left, forms::psubusw_xmm_xmmm128)?,
            SimdOp::I16x8Mul => self.sse_binop(Dest::Left, forms::pmullw_xmm_xmmm128)?,
            SimdOp::I16x8MinS => self.sse_binop(Dest::Left, forms::pminsw_xmm_xmmm128)?,
            SimdOp::I16x8MinU => self.sse_binop(Dest::Left, |e, d, b| forms::pminuw_xmm_xmmm128(e, cap, d, b))?,
            SimdOp::I16x8MaxS => self.sse_binop(Dest::Left, forms::pmaxsw_xmm_xmmm128)?,
            SimdOp::I16x8MaxU => self.sse_binop(Dest::Left, |e, d, b| forms::pmaxuw_xmm_xmmm128(e, cap, d, b))?,
            SimdOp::I16x8AvgrU => self.sse_binop(Dest::Left, forms::pavgw_xmm_xmmm128)?,
            SimdOp::I16x8ExtaddPairwiseI8x16S => self.extadd_pairwise(cap, Shape::I16x8, false)?,
            SimdOp::I16x8ExtaddPairwiseI8x16U => self.extadd_pairwise(cap, Shape::I16x8, true)?,
            SimdOp::I16x8ExtmulLowI8x16S => self.extmul(cap, Shape::I16x8, false, false)?,
            SimdOp::I16x8ExtmulHighI8x16S => self.extmul(cap, Shape::I16x8, true, false)?,
            SimdOp::I16x8ExtmulLowI8x16U => self.extmul(cap, Shape::I16x8, false, true)?,
            SimdOp::I16x8ExtmulHighI8x16U => self.extmul(cap, Shape::I16x8, true, true)?,
            SimdOp::I16x8Eq => self.compare(cap, Shape::I16x8, Cmp::Eq, false)?,
            SimdOp::I16x8Ne => self.compare(cap, Shape::I16x8, Cmp::Ne, false)?,
            SimdOp::I16x8LtS => self.compare(cap, Shape::I16x8, Cmp::Lt, false)?,
            SimdOp::I16x8LtU => self.compare(cap, Shape::I16x8, Cmp::Lt, true)?,
            SimdOp::I16x8GtS => self.compare(cap, Shape::I16x8, Cmp::Gt, false)?,
            SimdOp::I16x8GtU => self.compare(cap, Shape::I16x8, Cmp::Gt, true)?,
            SimdOp::I16x8LeS => self.compare(cap, Shape::I16x8, Cmp::Le, false)?,
            SimdOp::I16x8LeU => self.compare(cap, Shape::I16x8, Cmp::Le, true)?,
            SimdOp::I16x8GeS => self.compare(cap, Shape::I16x8, Cmp::Ge, false)?,
            SimdOp::I16x8GeU => self.compare(cap, Shape::I16x8, Cmp::Ge, true)?,

            // ── i32x4 ───────────────────────────────────────────────────────────────────
            SimdOp::I32x4Abs => self.sse_unop(|e, d| forms::pabsd_xmm_xmmm128(e, cap, d, RegMem::Reg(d)))?,
            SimdOp::I32x4Neg => self.negate_lanes(forms::psubd_xmm_xmmm128)?,
            SimdOp::I32x4ExtendLowI16x8S => self.extend(cap, Shape::I32x4, false, false)?,
            SimdOp::I32x4ExtendHighI16x8S => self.extend(cap, Shape::I32x4, true, false)?,
            SimdOp::I32x4ExtendLowI16x8U => self.extend(cap, Shape::I32x4, false, true)?,
            SimdOp::I32x4ExtendHighI16x8U => self.extend(cap, Shape::I32x4, true, true)?,
            SimdOp::I32x4Shl => self.shifts(cap, Shape::I32x4, Shift::Left)?,
            SimdOp::I32x4ShrS => self.shifts(cap, Shape::I32x4, Shift::RightArithmetic)?,
            SimdOp::I32x4ShrU => self.shifts(cap, Shape::I32x4, Shift::RightLogical)?,
            SimdOp::I32x4Add => self.sse_binop(Dest::Left, forms::paddd_xmm_xmmm128)?,
            SimdOp::I32x4Sub => self.sse_binop(Dest::Left, forms::psubd_xmm_xmmm128)?,
            SimdOp::I32x4Mul => self.sse_binop(Dest::Left, |e, d, b| forms::pmulld_xmm_xmmm128(e, cap, d, b))?,
            SimdOp::I32x4MinS => self.sse_binop(Dest::Left, |e, d, b| forms::pminsd_xmm_xmmm128(e, cap, d, b))?,
            SimdOp::I32x4MinU => self.sse_binop(Dest::Left, |e, d, b| forms::pminud_xmm_xmmm128(e, cap, d, b))?,
            SimdOp::I32x4MaxS => self.sse_binop(Dest::Left, |e, d, b| forms::pmaxsd_xmm_xmmm128(e, cap, d, b))?,
            SimdOp::I32x4MaxU => self.sse_binop(Dest::Left, |e, d, b| forms::pmaxud_xmm_xmmm128(e, cap, d, b))?,
            SimdOp::I32x4DotI16x8S => self.sse_binop(Dest::Left, forms::pmaddwd_xmm_xmmm128)?,
            SimdOp::I32x4ExtaddPairwiseI16x8S => self.extadd_pairwise(cap, Shape::I32x4, false)?,
            SimdOp::I32x4ExtaddPairwiseI16x8U => self.extadd_pairwise(cap, Shape::I32x4, true)?,
            SimdOp::I32x4ExtmulLowI16x8S => self.extmul(cap, Shape::I32x4, false, false)?,
            SimdOp::I32x4ExtmulHighI16x8S => self.extmul(cap, Shape::I32x4, true, false)?,
            SimdOp::I32x4ExtmulLowI16x8U => self.extmul(cap, Shape::I32x4, false, true)?,
            SimdOp::I32x4ExtmulHighI16x8U => self.extmul(cap, Shape::I32x4, true, true)?,
            SimdOp::I32x4Eq => self.compare(cap, Shape::I32x4, Cmp::Eq, false)?,
            SimdOp::I32x4Ne => self.compare(cap, Shape::I32x4, Cmp::Ne, false)?,
            SimdOp::I32x4LtS => self.compare(cap, Shape::I32x4, Cmp::Lt, false)?,
            SimdOp::I32x4LtU => self.compare(cap, Shape::I32x4, Cmp::Lt, true)?,
            SimdOp::I32x4GtS => self.compare(cap, Shape::I32x4, Cmp::Gt, false)?,
            SimdOp::I32x4GtU => self.compare(cap, Shape::I32x4, Cmp::Gt, true)?,
            SimdOp::I32x4LeS => self.compare(cap, Shape::I32x4, Cmp::Le, false)?,
            SimdOp::I32x4LeU => self.compare(cap, Shape::I32x4, Cmp::Le, true)?,
            SimdOp::I32x4GeS => self.compare(cap, Shape::I32x4, Cmp::Ge, false)?,
            SimdOp::I32x4GeU => self.compare(cap, Shape::I32x4, Cmp::Ge, true)?,

            // ── i64x2 ───────────────────────────────────────────────────────────────────
            SimdOp::I64x2Abs => self.abs64()?,
            SimdOp::I64x2Neg => self.negate_lanes(forms::psubq_xmm_xmmm128)?,
            SimdOp::I64x2ExtendLowI32x4S => self.extend(cap, Shape::I64x2, false, false)?,
            SimdOp::I64x2ExtendHighI32x4S => self.extend(cap, Shape::I64x2, true, false)?,
            SimdOp::I64x2ExtendLowI32x4U => self.extend(cap, Shape::I64x2, false, true)?,
            SimdOp::I64x2ExtendHighI32x4U => self.extend(cap, Shape::I64x2, true, true)?,
            SimdOp::I64x2Shl => self.shifts(cap, Shape::I64x2, Shift::Left)?,
            SimdOp::I64x2ShrS => self.shifts(cap, Shape::I64x2, Shift::RightArithmetic)?,
            SimdOp::I64x2ShrU => self.shifts(cap, Shape::I64x2, Shift::RightLogical)?,
            SimdOp::I64x2Add => self.sse_binop(Dest::Left, forms::paddq_xmm_xmmm128)?,
            SimdOp::I64x2Sub => self.sse_binop(Dest::Left, forms::psubq_xmm_xmmm128)?,
            SimdOp::I64x2Mul => self.mul64()?,
            SimdOp::I64x2ExtmulLowI32x4S => self.extmul64(cap, false, false)?,
            SimdOp::I64x2ExtmulHighI32x4S => self.extmul64(cap, true, false)?,
            SimdOp::I64x2ExtmulLowI32x4U => self.extmul64(cap, false, true)?,
            SimdOp::I64x2ExtmulHighI32x4U => self.extmul64(cap, true, true)?,
            SimdOp::I64x2Eq => self.sse_binop(Dest::Left, |e, d, b| forms::pcmpeqq_xmm_xmmm128(e, cap, d, b))?,
            SimdOp::I64x2Ne => self.binop(Dest::Left, |c, d, b| {
                c.buf.emit(|e| forms::pcmpeqq_xmm_xmmm128(e, cap, d, b));
                c.not_in_place(d);
                Ok(())
            })?,
            SimdOp::I64x2LtS => self.compare64(Cmp::Lt)?,
            SimdOp::I64x2GtS => self.compare64(Cmp::Gt)?,
            SimdOp::I64x2LeS => self.compare64(Cmp::Le)?,
            SimdOp::I64x2GeS => self.compare64(Cmp::Ge)?,

            // ── f32x4 ───────────────────────────────────────────────────────────────────
            SimdOp::F32x4Abs => self.float_sign_mask(Shape::F32x4, false)?,
            SimdOp::F32x4Neg => self.float_sign_mask(Shape::F32x4, true)?,
            SimdOp::F32x4Sqrt => self.sse_unop(|e, d| forms::sqrtps_xmm_xmmm128(e, d, RegMem::Reg(d)))?,
            SimdOp::F32x4Add => self.sse_binop(Dest::Left, forms::addps_xmm_xmmm128)?,
            SimdOp::F32x4Sub => self.sse_binop(Dest::Left, forms::subps_xmm_xmmm128)?,
            SimdOp::F32x4Mul => self.sse_binop(Dest::Left, forms::mulps_xmm_xmmm128)?,
            SimdOp::F32x4Div => self.sse_binop(Dest::Left, forms::divps_xmm_xmmm128)?,
            SimdOp::F32x4Min => self.vector_min_max(Shape::F32x4, false)?,
            SimdOp::F32x4Max => self.vector_min_max(Shape::F32x4, true)?,
            SimdOp::F32x4Pmin => self.sse_binop(Dest::Right, forms::minps_xmm_xmmm128)?,
            SimdOp::F32x4Pmax => self.sse_binop(Dest::Right, forms::maxps_xmm_xmmm128)?,
            SimdOp::F32x4Ceil => self.round(Shape::F32x4, round::CEIL)?,
            SimdOp::F32x4Floor => self.round(Shape::F32x4, round::FLOOR)?,
            SimdOp::F32x4Trunc => self.round(Shape::F32x4, round::TRUNC)?,
            SimdOp::F32x4Nearest => self.round(Shape::F32x4, round::NEAREST)?,
            SimdOp::F32x4Eq => self.compare_float(Shape::F32x4, Cmp::Eq)?,
            SimdOp::F32x4Ne => self.compare_float(Shape::F32x4, Cmp::Ne)?,
            SimdOp::F32x4Lt => self.compare_float(Shape::F32x4, Cmp::Lt)?,
            SimdOp::F32x4Gt => self.compare_float(Shape::F32x4, Cmp::Gt)?,
            SimdOp::F32x4Le => self.compare_float(Shape::F32x4, Cmp::Le)?,
            SimdOp::F32x4Ge => self.compare_float(Shape::F32x4, Cmp::Ge)?,
            SimdOp::F32x4DemoteF64x2Zero => self.demote_zero()?,

            // ── f64x2 ───────────────────────────────────────────────────────────────────
            SimdOp::F64x2Abs => self.float_sign_mask(Shape::F64x2, false)?,
            SimdOp::F64x2Neg => self.float_sign_mask(Shape::F64x2, true)?,
            SimdOp::F64x2Sqrt => self.sse_unop(|e, d| forms::sqrtpd_xmm_xmmm128(e, d, RegMem::Reg(d)))?,
            SimdOp::F64x2Add => self.sse_binop(Dest::Left, forms::addpd_xmm_xmmm128)?,
            SimdOp::F64x2Sub => self.sse_binop(Dest::Left, forms::subpd_xmm_xmmm128)?,
            SimdOp::F64x2Mul => self.sse_binop(Dest::Left, forms::mulpd_xmm_xmmm128)?,
            SimdOp::F64x2Div => self.sse_binop(Dest::Left, forms::divpd_xmm_xmmm128)?,
            SimdOp::F64x2Min => self.vector_min_max(Shape::F64x2, false)?,
            SimdOp::F64x2Max => self.vector_min_max(Shape::F64x2, true)?,
            SimdOp::F64x2Pmin => self.sse_binop(Dest::Right, forms::minpd_xmm_xmmm128)?,
            SimdOp::F64x2Pmax => self.sse_binop(Dest::Right, forms::maxpd_xmm_xmmm128)?,
            SimdOp::F64x2Ceil => self.round(Shape::F64x2, round::CEIL)?,
            SimdOp::F64x2Floor => self.round(Shape::F64x2, round::FLOOR)?,
            SimdOp::F64x2Trunc => self.round(Shape::F64x2, round::TRUNC)?,
            SimdOp::F64x2Nearest => self.round(Shape::F64x2, round::NEAREST)?,
            SimdOp::F64x2Eq => self.compare_float(Shape::F64x2, Cmp::Eq)?,
            SimdOp::F64x2Ne => self.compare_float(Shape::F64x2, Cmp::Ne)?,
            SimdOp::F64x2Lt => self.compare_float(Shape::F64x2, Cmp::Lt)?,
            SimdOp::F64x2Gt => self.compare_float(Shape::F64x2, Cmp::Gt)?,
            SimdOp::F64x2Le => self.compare_float(Shape::F64x2, Cmp::Le)?,
            SimdOp::F64x2Ge => self.compare_float(Shape::F64x2, Cmp::Ge)?,
            SimdOp::F64x2PromoteLowF32x4 => {
                self.sse_unop(|e, d| forms::cvtps2pd_xmm_xmmm64(e, d, RegMem::Reg(d)))?;
            }

            // ── conversions ─────────────────────────────────────────────────────────────
            SimdOp::I32x4TruncSatF32x4S => self.trunc_sat(Shape::F32x4, true)?,
            SimdOp::I32x4TruncSatF32x4U => self.trunc_sat(Shape::F32x4, false)?,
            SimdOp::I32x4TruncSatF64x2SZero => self.trunc_sat(Shape::F64x2, true)?,
            SimdOp::I32x4TruncSatF64x2UZero => self.trunc_sat(Shape::F64x2, false)?,
            SimdOp::F32x4ConvertI32x4S => {
                self.sse_unop(|e, d| forms::cvtdq2ps_xmm_xmmm128(e, d, RegMem::Reg(d)))?;
            }
            SimdOp::F32x4ConvertI32x4U => self.convert_unsigned(Shape::F32x4)?,
            SimdOp::F64x2ConvertLowI32x4S => {
                self.sse_unop(|e, d| forms::cvtdq2pd_xmm_xmmm64(e, d, RegMem::Reg(d)))?;
            }
            SimdOp::F64x2ConvertLowI32x4U => self.convert_unsigned(Shape::F64x2)?,
        }
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Register and constant helpers.

    /// Allocates a temporary SIMD register, released with [`Self::free_temp`].
    fn temp(&mut self) -> Xmm {
        xr(self.alloc_fpr())
    }

    /// Releases a temporary SIMD register.
    fn free_temp(&mut self, r: Xmm) {
        self.release_fpr(r.code());
    }

    /// Copies `src` into `dst` (`movaps` for registers, `movups` for frame slots).
    fn copy_into(&mut self, dst: Xmm, src: RegMem<Xmm>) {
        match src {
            RegMem::Reg(r) => self.buf.emit(|e| e.movaps_rr(dst, r)),
            RegMem::Mem(m) => self.buf.emit(|e| forms::movups_xmm_xmmm128(e, dst, RegMem::Mem(m))),
        }
    }

    /// A temporary holding `src`.
    fn copy_temp(&mut self, src: RegMem<Xmm>) -> Xmm {
        let t = self.temp();
        self.copy_into(t, src);
        t
    }

    /// Zeroes `dst`.
    fn zero(&mut self, dst: Xmm) {
        self.buf.emit(|e| e.xorps_rr(dst, dst));
    }

    /// A temporary holding zero.
    fn zero_temp(&mut self) -> Xmm {
        let t = self.temp();
        self.zero(t);
        t
    }

    /// Inverts every bit of `r`.
    fn not_in_place(&mut self, r: Xmm) {
        let ones = self.const_label(Shape::I8x16, 0xFF);
        self.buf.emit_rip(ones, |e, m| forms::pxor_xmm_xmmm128(e, r, RegMem::Mem(m)));
    }

    /// A pool label for `value` in every lane of `shape`.
    fn const_label(&mut self, shape: Shape, value: u64) -> Label {
        self.buf.pool_label(shape.splat(value))
    }

    /// A temporary loaded with `value` in every lane of `shape` (`movdqa` from the pool).
    fn const_temp(&mut self, shape: Shape, value: u64) -> Xmm {
        let label = self.const_label(shape, value);
        let t = self.temp();
        self.buf
            .emit_rip(label, |e, m| forms::movdqa_xmm_xmmm128(e, t, RegMem::Mem(m)));
        t
    }

    /// A temporary loaded with the 16 raw bytes `table`.
    fn table_temp(&mut self, table: [u8; 16]) -> Xmm {
        let label = self.buf.pool_label(u128::from_le_bytes(table));
        let t = self.temp();
        self.buf
            .emit_rip(label, |e, m| forms::movdqa_xmm_xmmm128(e, t, RegMem::Mem(m)));
        t
    }

    // -----------------------------------------------------------------------------------------
    // Operand plumbing.

    /// Lowers a unary instruction; `f` receives an owned register holding the operand, whose
    /// value is the result.
    fn unop(&mut self, f: impl FnOnce(&mut Self, Xmm) -> CResult) -> CResult {
        let op = self.pop()?;
        let dst = self.fpr_of(op);
        f(self, xr(dst))?;
        self.push_fpr(ValType::V128, dst);
        Ok(())
    }

    /// Lowers a unary instruction whose body is one SSE form.
    fn sse_unop(&mut self, op: impl FnOnce(&mut Emitter<'_>, Xmm)) -> CResult {
        self.unop(|c, d| {
            c.buf.emit(|e| op(e, d));
            Ok(())
        })
    }

    /// Lowers a unary instruction producing an `i32` (`any_true`, `all_true`, `bitmask`); `f`
    /// consumes the operand register and pushes the scalar result.
    fn unop_bool(&mut self, f: impl FnOnce(&mut Self, Xmm) -> CResult) -> CResult {
        let op = self.pop()?;
        let reg = xr(self.fpr_of(op));
        f(self, reg)?;
        self.free_temp(reg);
        Ok(())
    }

    /// Lowers a binary instruction; `f` receives the destination (which starts as the wasm
    /// operand `dest` selects) and the other operand.
    fn binop(&mut self, dest: Dest, f: impl FnOnce(&mut Self, Xmm, RegMem<Xmm>) -> CResult) -> CResult {
        let rhs = self.pop()?;
        let lhs = self.pop()?;
        let (keep, drop, other) = match dest {
            Dest::Left => (lhs, rhs, self.v128_operand(rhs.loc)),
            Dest::Right => (rhs, lhs, self.v128_operand(lhs.loc)),
        };
        let reg = self.fpr_of(keep);
        f(self, xr(reg), other)?;
        self.vs.release_loc(drop.loc);
        self.push_fpr(ValType::V128, reg);
        Ok(())
    }

    /// Lowers a binary instruction whose body is one SSE form.
    fn sse_binop(&mut self, dest: Dest, op: impl FnOnce(&mut Emitter<'_>, Xmm, RegMem<Xmm>)) -> CResult {
        self.binop(dest, |c, d, rhs| {
            c.buf.emit(|e| op(e, d, rhs));
            Ok(())
        })
    }

    /// Lowers an instruction with three `v128` operands (`v128.bitselect`); `f` writes the
    /// result into its first argument.
    fn ternary(&mut self, f: impl FnOnce(&mut Self, Xmm, RegMem<Xmm>, RegMem<Xmm>) -> CResult) -> CResult {
        let c = self.pop()?;
        let b = self.pop()?;
        let a = self.pop()?;
        let reg = self.fpr_of(a);
        let (b_op, c_op) = (self.v128_operand(b.loc), self.v128_operand(c.loc));
        f(self, xr(reg), b_op, c_op)?;
        self.vs.release_loc(b.loc);
        self.vs.release_loc(c.loc);
        self.push_fpr(ValType::V128, reg);
        Ok(())
    }

    /// Pushes the `i32` result `1`/`0` of the flags just set.
    fn push_bool(&mut self, cond: isa::x64::Cond) {
        let dst = self.alloc_gpr();
        self.set_bool(cond, dst);
        self.push_gpr(ValType::I32, dst);
    }

    /// `yes = mask ? yes : no`, consuming `mask`.
    fn blend(&mut self, yes: Xmm, mask: Xmm, no: RegMem<Xmm>) {
        let inverted = self.copy_temp(RegMem::Reg(mask));
        self.buf.emit(|e| forms::pandn_xmm_xmmm128(e, inverted, no));
        self.buf.emit(|e| forms::pand_xmm_xmmm128(e, mask, RegMem::Reg(yes)));
        self.buf.emit(|e| forms::por_xmm_xmmm128(e, mask, RegMem::Reg(inverted)));
        self.buf.emit(|e| e.movaps_rr(yes, mask));
        self.free_temp(inverted);
    }

    /// `dst = 0 - dst`, using `sub` on a zeroed temporary.
    fn negate_lanes(&mut self, sub: fn(&mut Emitter<'_>, Xmm, RegMem<Xmm>)) -> CResult {
        self.unop(move |c, d| {
            let zero = c.zero_temp();
            c.buf.emit(|e| sub(e, zero, RegMem::Reg(d)));
            c.buf.emit(|e| e.movaps_rr(d, zero));
            c.free_temp(zero);
            Ok(())
        })
    }

    // -----------------------------------------------------------------------------------------
    // Boolean reductions.

    /// `v128.any_true`.
    fn any_true(&mut self) -> CResult {
        let cap = simd_isa(self.cpu)?;
        self.unop_bool(move |c, d| {
            c.buf.emit(|e| forms::ptest_xmm_xmmm128(e, cap, d, RegMem::Reg(d)));
            c.push_bool(isa::x64::Cond::Ne);
            Ok(())
        })
    }

    /// `*.all_true`: no lane is zero.
    fn all_true(&mut self, cap: Sse41, shape: Shape) -> CResult {
        self.unop_bool(move |c, d| {
            let zero = c.zero_temp();
            let eq = |e: &mut Emitter<'_>, dst: Xmm, rhs: RegMem<Xmm>| match shape {
                Shape::I8x16 => forms::pcmpeqb_xmm_xmmm128(e, dst, rhs),
                Shape::I16x8 => forms::pcmpeqw_xmm_xmmm128(e, dst, rhs),
                Shape::I32x4 => forms::pcmpeqd_xmm_xmmm128(e, dst, rhs),
                _ => forms::pcmpeqq_xmm_xmmm128(e, cap, dst, rhs),
            };
            c.buf.emit(|e| eq(e, d, RegMem::Reg(zero)));
            c.free_temp(zero);
            c.buf.emit(|e| forms::ptest_xmm_xmmm128(e, cap, d, RegMem::Reg(d)));
            c.push_bool(isa::x64::Cond::E);
            Ok(())
        })
    }

    /// `*.bitmask`: the sign bit of every lane, in lane order.
    fn bitmask(&mut self, shape: Shape) -> CResult {
        self.unop_bool(move |c, d| {
            let dst = c.alloc_gpr();
            match shape {
                Shape::I8x16 => c.buf.emit(|e| forms::pmovmskb_r32_xmm(e, g(dst), d)),
                Shape::I16x8 => {
                    // Saturating the words to bytes keeps every sign bit; the zero second
                    // operand leaves the upper eight bytes clear.
                    let zero = c.zero_temp();
                    c.buf.emit(|e| forms::packsswb_xmm_xmmm128(e, d, RegMem::Reg(zero)));
                    c.free_temp(zero);
                    c.buf.emit(|e| forms::pmovmskb_r32_xmm(e, g(dst), d));
                }
                Shape::I32x4 => c.buf.emit(|e| forms::movmskps_r32_xmm(e, g(dst), d)),
                _ => c.buf.emit(|e| forms::movmskpd_r32_xmm(e, g(dst), d)),
            }
            c.push_gpr(ValType::I32, dst);
            Ok(())
        })
    }

    // -----------------------------------------------------------------------------------------
    // Comparisons.

    /// A lane-wise integer comparison mask.
    fn compare(&mut self, cap: Sse41, shape: Shape, cmp: Cmp, unsigned: bool) -> CResult {
        let eq = move |e: &mut Emitter<'_>, d: Xmm, b: RegMem<Xmm>| match shape {
            Shape::I8x16 => forms::pcmpeqb_xmm_xmmm128(e, d, b),
            Shape::I16x8 => forms::pcmpeqw_xmm_xmmm128(e, d, b),
            _ => forms::pcmpeqd_xmm_xmmm128(e, d, b),
        };
        let gt = move |e: &mut Emitter<'_>, d: Xmm, b: RegMem<Xmm>| match shape {
            Shape::I8x16 => forms::pcmpgtb_xmm_xmmm128(e, d, b),
            Shape::I16x8 => forms::pcmpgtw_xmm_xmmm128(e, d, b),
            _ => forms::pcmpgtd_xmm_xmmm128(e, d, b),
        };
        if unsigned {
            return match cmp {
                Cmp::Eq => self.binop(Dest::Left, move |c, d, b| {
                    c.buf.emit(|e| eq(e, d, b));
                    Ok(())
                }),
                Cmp::Ne => self.binop(Dest::Left, move |c, d, b| {
                    c.buf.emit(|e| eq(e, d, b));
                    c.not_in_place(d);
                    Ok(())
                }),
                Cmp::Lt => self.unsigned_compare(cap, shape, true, true),
                Cmp::Le => self.unsigned_compare(cap, shape, false, true),
                Cmp::Gt => self.unsigned_compare(cap, shape, true, false),
                Cmp::Ge => self.unsigned_compare(cap, shape, false, false),
            };
        }
        match cmp {
            Cmp::Eq => self.binop(Dest::Left, move |c, d, b| {
                c.buf.emit(|e| eq(e, d, b));
                Ok(())
            }),
            Cmp::Ne => self.binop(Dest::Left, move |c, d, b| {
                c.buf.emit(|e| eq(e, d, b));
                c.not_in_place(d);
                Ok(())
            }),
            // `pcmpgt*` compares its destination against its operand, so the relational cases
            // whose left operand must be the second one use the right operand as the
            // destination.
            Cmp::Lt => self.binop(Dest::Right, move |c, d, a| {
                c.buf.emit(|e| gt(e, d, a));
                Ok(())
            }),
            Cmp::Gt => self.binop(Dest::Left, move |c, d, b| {
                c.buf.emit(|e| gt(e, d, b));
                Ok(())
            }),
            Cmp::Le => self.binop(Dest::Left, move |c, d, b| {
                c.buf.emit(|e| gt(e, d, b));
                c.not_in_place(d);
                Ok(())
            }),
            Cmp::Ge => self.binop(Dest::Right, move |c, d, a| {
                c.buf.emit(|e| gt(e, d, a));
                c.not_in_place(d);
                Ok(())
            }),
        }
    }

    /// An unsigned comparison: `min(a, b)` is `a` exactly when `a <= b` and `b` exactly when
    /// `a >= b`; the strict forms drop the equal lanes.
    fn unsigned_compare(&mut self, cap: Sse41, shape: Shape, strict: bool, keep_left: bool) -> CResult {
        let eq = move |e: &mut Emitter<'_>, d: Xmm, b: RegMem<Xmm>| match shape {
            Shape::I8x16 => forms::pcmpeqb_xmm_xmmm128(e, d, b),
            Shape::I16x8 => forms::pcmpeqw_xmm_xmmm128(e, d, b),
            _ => forms::pcmpeqd_xmm_xmmm128(e, d, b),
        };
        let min = move |e: &mut Emitter<'_>, d: Xmm, b: RegMem<Xmm>| match shape {
            Shape::I8x16 => forms::pminub_xmm_xmmm128(e, d, b),
            Shape::I16x8 => forms::pminuw_xmm_xmmm128(e, cap, d, b),
            _ => forms::pminud_xmm_xmmm128(e, cap, d, b),
        };
        self.binop(Dest::Left, move |c, d, b| {
            let smallest = c.copy_temp(RegMem::Reg(d));
            c.buf.emit(|e| min(e, smallest, b));
            let equal = if strict {
                let t = c.copy_temp(RegMem::Reg(d));
                c.buf.emit(|e| eq(e, t, b));
                Some(t)
            } else {
                None
            };
            if keep_left {
                c.buf.emit(|e| eq(e, d, RegMem::Reg(smallest)));
            } else {
                c.buf.emit(|e| eq(e, smallest, b));
                c.buf.emit(|e| e.movaps_rr(d, smallest));
            }
            c.free_temp(smallest);
            if let Some(t) = equal {
                c.buf.emit(|e| forms::pandn_xmm_xmmm128(e, t, RegMem::Reg(d)));
                c.buf.emit(|e| e.movaps_rr(d, t));
                c.free_temp(t);
            }
            Ok(())
        })
    }

    /// The `i64x2` comparisons, which SSE4.1 lacks (`pcmpgtq` is SSE4.2).
    fn compare64(&mut self, cmp: Cmp) -> CResult {
        // `gt`/`le` compare the left operand against the right, `lt`/`ge` the other way round.
        let (dest, swapped, invert) = match cmp {
            Cmp::Gt => (Dest::Left, true, false),
            Cmp::Le => (Dest::Left, true, true),
            Cmp::Lt => (Dest::Right, true, false),
            _ => (Dest::Right, true, true),
        };
        self.binop(dest, move |c, d, other| {
            let mask = if swapped {
                c.cmpgtq_temp(other, RegMem::Reg(d))
            } else {
                c.cmpgtq_temp(RegMem::Reg(d), other)
            };
            c.buf.emit(|e| e.movaps_rr(d, mask));
            if invert {
                c.not_in_place(d);
            }
            c.free_temp(mask);
            Ok(())
        })
    }

    /// `a > b` signed per 64-bit lane, without SSE4.2: the sign bit of
    /// `(a - b) ^ ((a ^ b) & ((a - b) ^ a))` is set exactly when `a < b`, and `pcmpgtd`
    /// against zero spreads the sign bit of each lane's high dword over the whole lane.
    fn cmpgtq_temp(&mut self, a: RegMem<Xmm>, b: RegMem<Xmm>) -> Xmm {
        let lhs = self.copy_temp(a);
        let rhs = self.copy_temp(b);
        let diff = self.copy_temp(RegMem::Reg(lhs));
        self.buf.emit(|e| forms::psubq_xmm_xmmm128(e, diff, RegMem::Reg(rhs)));
        let xor = self.copy_temp(RegMem::Reg(lhs));
        self.buf.emit(|e| forms::pxor_xmm_xmmm128(e, xor, RegMem::Reg(rhs)));
        let diff_xor = self.copy_temp(RegMem::Reg(diff));
        self.buf.emit(|e| forms::pxor_xmm_xmmm128(e, diff_xor, RegMem::Reg(lhs)));
        self.buf.emit(|e| forms::pand_xmm_xmmm128(e, xor, RegMem::Reg(diff_xor)));
        self.free_temp(diff_xor);
        let sign = self.copy_temp(RegMem::Reg(diff));
        self.buf.emit(|e| forms::pxor_xmm_xmmm128(e, sign, RegMem::Reg(xor)));
        self.free_temp(xor);
        self.free_temp(diff);
        self.free_temp(lhs);
        self.free_temp(rhs);
        self.buf
            .emit(|e| forms::pshufd_xmm_xmmm128_imm8(e, sign, RegMem::Reg(sign), 0xF5));
        let zero = self.zero_temp();
        let mask = self.copy_temp(RegMem::Reg(zero));
        self.buf.emit(|e| forms::pcmpgtd_xmm_xmmm128(e, mask, RegMem::Reg(sign)));
        self.free_temp(zero);
        self.free_temp(sign);
        mask
    }

    // -----------------------------------------------------------------------------------------
    // Shifts.

    /// The lane-shift count of the `i32` operand on top of the stack, masked modulo the lane
    /// width.
    fn shift_count(&mut self, lane_bits: u8) -> CResult<Count> {
        let count = self.pop()?;
        let mask = i32::from(lane_bits) - 1;
        if let Some(bits) = count.loc.const_bits() {
            return Ok(Count::Imm((bits as u32 as i32 & mask) as u8));
        }
        let reg = self.gpr_of(count);
        self.buf.emit(|e| e.alu_ri(isa::x64::Alu::And, Width::W32, g(reg), mask));
        let vec = self.temp();
        self.buf.emit(|e| e.movd_xr(vec, g(reg)));
        self.release_gpr(reg);
        Ok(Count::Reg(vec))
    }

    /// Releases a shift count.
    fn free_count(&mut self, count: Count) {
        if let Count::Reg(r) = count {
            self.free_temp(r);
        }
    }

    /// The lane-wise shifts, whose counts are taken modulo the lane width.
    fn shifts(&mut self, cap: Sse41, shape: Shape, kind: Shift) -> CResult {
        let count = self.shift_count(8 * shape.lane_bytes())?;
        match shape {
            Shape::I16x8 => self.shift_words(
                |e, d, c| match kind {
                    Shift::Left => forms::psllw_xmm_xmmm128(e, d, c),
                    Shift::RightLogical => forms::psrlw_xmm_xmmm128(e, d, c),
                    Shift::RightArithmetic => forms::psraw_xmm_xmmm128(e, d, c),
                },
                |e, d, i| match kind {
                    Shift::Left => forms::psllw_xmm_imm8(e, d, i),
                    Shift::RightLogical => forms::psrlw_xmm_imm8(e, d, i),
                    Shift::RightArithmetic => forms::psraw_xmm_imm8(e, d, i),
                },
                count,
            ),
            Shape::I32x4 => self.shift_words(
                |e, d, c| match kind {
                    Shift::Left => forms::pslld_xmm_xmmm128(e, d, c),
                    Shift::RightLogical => forms::psrld_xmm_xmmm128(e, d, c),
                    Shift::RightArithmetic => forms::psrad_xmm_xmmm128(e, d, c),
                },
                |e, d, i| match kind {
                    Shift::Left => forms::pslld_xmm_imm8(e, d, i),
                    Shift::RightLogical => forms::psrld_xmm_imm8(e, d, i),
                    Shift::RightArithmetic => forms::psrad_xmm_imm8(e, d, i),
                },
                count,
            ),
            Shape::I64x2 => match kind {
                Shift::RightArithmetic => self.shift64_arithmetic(count),
                _ => self.shift_words(
                    |e, d, c| match kind {
                        Shift::Left => forms::psllq_xmm_xmmm128(e, d, c),
                        _ => forms::psrlq_xmm_xmmm128(e, d, c),
                    },
                    |e, d, i| match kind {
                        Shift::Left => forms::psllq_xmm_imm8(e, d, i),
                        _ => forms::psrlq_xmm_imm8(e, d, i),
                    },
                    count,
                ),
            },
            _ => self.shift8(cap, kind, count),
        }
    }

    /// A word, dword or qword shift with the count as a register or an immediate.
    fn shift_words(
        &mut self,
        reg: impl Fn(&mut Emitter<'_>, Xmm, RegMem<Xmm>),
        imm: impl Fn(&mut Emitter<'_>, Xmm, u8),
        count: Count,
    ) -> CResult {
        self.unop(move |c, d| {
            match count {
                Count::Reg(r) => c.buf.emit(|e| reg(e, d, RegMem::Reg(r))),
                Count::Imm(i) => c.buf.emit(|e| imm(e, d, i)),
            }
            Ok(())
        })?;
        self.free_count(count);
        Ok(())
    }

    /// `i8x16` shifts: a 16-bit shift per byte, masked so bits stay inside their lane. The
    /// arithmetic form sign-extends both halves to words and packs the low bytes back.
    fn shift8(&mut self, cap: Sse41, kind: Shift, count: Count) -> CResult {
        let mask = match (count, kind) {
            (Count::Imm(k), Shift::Left) => Some(self.const_temp(Shape::I8x16, 0xFF << k)),
            (Count::Imm(k), Shift::RightLogical) => Some(self.const_temp(Shape::I8x16, 0xFFu64 >> k)),
            // The arithmetic form masks words, not bytes, below.
            _ => None,
        };
        let table = match kind {
            Shift::Left => SHL8_MASKS,
            _ => SHR8_MASKS,
        };
        self.unop(move |c, d| {
            if kind == Shift::RightArithmetic {
                let sign = c.zero_temp();
                c.buf.emit(|e| forms::pcmpgtb_xmm_xmmm128(e, sign, RegMem::Reg(d)));
                let low = c.copy_temp(RegMem::Reg(d));
                c.buf.emit(|e| forms::punpcklbw_xmm_xmmm128(e, low, RegMem::Reg(sign)));
                let high = c.copy_temp(RegMem::Reg(d));
                c.buf.emit(|e| forms::punpckhbw_xmm_xmmm128(e, high, RegMem::Reg(sign)));
                c.free_temp(sign);
                for reg in [low, high] {
                    match count {
                        Count::Reg(r) => c.buf.emit(|e| forms::psraw_xmm_xmmm128(e, reg, RegMem::Reg(r))),
                        Count::Imm(k) => c.buf.emit(|e| forms::psraw_xmm_imm8(e, reg, k)),
                    }
                }
                let byte = c.const_temp(Shape::I16x8, 0xFF);
                c.buf.emit(|e| forms::pand_xmm_xmmm128(e, low, RegMem::Reg(byte)));
                c.buf.emit(|e| forms::pand_xmm_xmmm128(e, high, RegMem::Reg(byte)));
                c.free_temp(byte);
                c.buf.emit(|e| forms::packuswb_xmm_xmmm128(e, low, RegMem::Reg(high)));
                c.free_temp(high);
                c.buf.emit(|e| e.movaps_rr(d, low));
                c.free_temp(low);
                return Ok(());
            }
            match count {
                Count::Reg(r) => c.buf.emit(|e| match kind {
                    Shift::Left => forms::psllw_xmm_xmmm128(e, d, RegMem::Reg(r)),
                    _ => forms::psrlw_xmm_xmmm128(e, d, RegMem::Reg(r)),
                }),
                Count::Imm(k) => c.buf.emit(|e| match kind {
                    Shift::Left => forms::psllw_xmm_imm8(e, d, k),
                    _ => forms::psrlw_xmm_imm8(e, d, k),
                }),
            }
            let mask = if let Some(mask) = mask {
                mask
            } else {
                // Look the per-byte mask up with the broadcast count.
                let Count::Reg(r) = count else { unreachable!("count without an immediate") };
                let lut = c.table_temp(table);
                let broadcast = c.copy_temp(RegMem::Reg(r));
                let zero = c.zero_temp();
                c.buf
                    .emit(|e| forms::pshufb_xmm_xmmm128(e, cap, broadcast, RegMem::Reg(zero)));
                c.free_temp(zero);
                c.buf
                    .emit(|e| forms::pshufb_xmm_xmmm128(e, cap, lut, RegMem::Reg(broadcast)));
                c.free_temp(broadcast);
                lut
            };
            c.buf.emit(|e| forms::pand_xmm_xmmm128(e, d, RegMem::Reg(mask)));
            c.free_temp(mask);
            Ok(())
        })?;
        self.free_count(count);
        Ok(())
    }

    /// `i64x2.shr_s`: a logical shift plus the sign bits shifted back in, using
    /// `~(ones >> k)` as the mask of the vacated bits (empty for a count of zero).
    fn shift64_arithmetic(&mut self, count: Count) -> CResult {
        if matches!(count, Count::Imm(0)) {
            return self.unop(|_, _| Ok(()));
        }
        self.unop(move |c, d| {
            let sign = c.copy_temp(RegMem::Reg(d));
            c.buf
                .emit(|e| forms::pshufd_xmm_xmmm128_imm8(e, sign, RegMem::Reg(sign), 0xF5));
            c.buf.emit(|e| forms::psrad_xmm_imm8(e, sign, 31));
            let fill = c.const_temp(Shape::I64x2, u64::MAX);
            match count {
                Count::Reg(r) => {
                    c.buf.emit(|e| forms::psrlq_xmm_xmmm128(e, fill, RegMem::Reg(r)));
                    c.buf.emit(|e| forms::psrlq_xmm_xmmm128(e, d, RegMem::Reg(r)));
                }
                Count::Imm(k) => {
                    c.buf.emit(|e| forms::psrlq_xmm_imm8(e, fill, k));
                    c.buf.emit(|e| forms::psrlq_xmm_imm8(e, d, k));
                }
            }
            c.not_in_place(fill);
            c.buf.emit(|e| forms::pand_xmm_xmmm128(e, fill, RegMem::Reg(sign)));
            c.free_temp(sign);
            c.buf.emit(|e| forms::por_xmm_xmmm128(e, d, RegMem::Reg(fill)));
            c.free_temp(fill);
            Ok(())
        })?;
        self.free_count(count);
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Widening, narrowing and products.

    /// `*.extend_low/high_*`.
    fn extend(&mut self, cap: Sse41, to: Shape, high: bool, unsigned: bool) -> CResult {
        let op: fn(&mut Emitter<'_>, Sse41, Xmm, RegMem<Xmm>) = match (to, unsigned) {
            (Shape::I16x8, false) => forms::pmovsxbw_xmm_xmmm64,
            (Shape::I16x8, true) => forms::pmovzxbw_xmm_xmmm64,
            (Shape::I32x4, false) => forms::pmovsxwd_xmm_xmmm64,
            (Shape::I32x4, true) => forms::pmovzxwd_xmm_xmmm64,
            (Shape::I64x2, false) => forms::pmovsxdq_xmm_xmmm64,
            _ => forms::pmovzxdq_xmm_xmmm64,
        };
        self.unop(move |c, d| {
            if high {
                c.buf.emit(|e| forms::psrldq_xmm_imm8(e, d, 8));
            }
            c.buf.emit(|e| op(e, cap, d, RegMem::Reg(d)));
            Ok(())
        })
    }

    /// `*.extmul_low/high_*`: a widening multiply of the selected half (the products of the
    /// widened lanes always fit the result lane).
    fn extmul(&mut self, cap: Sse41, to: Shape, high: bool, unsigned: bool) -> CResult {
        let widen: fn(&mut Emitter<'_>, Sse41, Xmm, RegMem<Xmm>) = match (to, unsigned) {
            (Shape::I16x8, false) => forms::pmovsxbw_xmm_xmmm64,
            (Shape::I16x8, true) => forms::pmovzxbw_xmm_xmmm64,
            (Shape::I32x4, false) => forms::pmovsxwd_xmm_xmmm64,
            _ => forms::pmovzxwd_xmm_xmmm64,
        };
        self.binop(Dest::Left, move |c, d, b| {
            let other = c.copy_temp(b);
            if high {
                c.buf.emit(|e| forms::psrldq_xmm_imm8(e, d, 8));
                c.buf.emit(|e| forms::psrldq_xmm_imm8(e, other, 8));
            }
            c.buf.emit(|e| widen(e, cap, d, RegMem::Reg(d)));
            c.buf.emit(|e| widen(e, cap, other, RegMem::Reg(other)));
            match to {
                Shape::I16x8 => c.buf.emit(|e| forms::pmullw_xmm_xmmm128(e, d, RegMem::Reg(other))),
                _ => c.buf.emit(|e| forms::pmulld_xmm_xmmm128(e, cap, d, RegMem::Reg(other))),
            }
            c.free_temp(other);
            Ok(())
        })
    }

    /// `i64x2.extmul_*_i32x4_*`: `pmuldq`/`pmuludq` multiply the even dwords, so both operands
    /// are shuffled to bring the selected pair into those positions.
    fn extmul64(&mut self, cap: Sse41, high: bool, unsigned: bool) -> CResult {
        let lanes = if high { 0b11_11_10_10 } else { 0b01_01_00_00 };
        self.binop(Dest::Left, move |c, d, b| {
            let other = c.copy_temp(b);
            for reg in [d, other] {
                c.buf
                    .emit(|e| forms::pshufd_xmm_xmmm128_imm8(e, reg, RegMem::Reg(reg), lanes));
            }
            if unsigned {
                c.buf.emit(|e| forms::pmuludq_xmm_xmmm128(e, d, RegMem::Reg(other)));
            } else {
                c.buf.emit(|e| forms::pmuldq_xmm_xmmm128(e, cap, d, RegMem::Reg(other)));
            }
            c.free_temp(other);
            Ok(())
        })
    }

    /// `*.extadd_pairwise_*`: widen both halves and add adjacent lane pairs.
    fn extadd_pairwise(&mut self, cap: Sse41, to: Shape, unsigned: bool) -> CResult {
        let widen: fn(&mut Emitter<'_>, Sse41, Xmm, RegMem<Xmm>) = match (to, unsigned) {
            (Shape::I16x8, false) => forms::pmovsxbw_xmm_xmmm64,
            (Shape::I16x8, true) => forms::pmovzxbw_xmm_xmmm64,
            (Shape::I32x4, false) => forms::pmovsxwd_xmm_xmmm64,
            _ => forms::pmovzxwd_xmm_xmmm64,
        };
        self.unop(move |c, d| {
            let high = c.copy_temp(RegMem::Reg(d));
            c.buf.emit(|e| forms::psrldq_xmm_imm8(e, high, 8));
            c.buf.emit(|e| widen(e, cap, d, RegMem::Reg(d)));
            c.buf.emit(|e| widen(e, cap, high, RegMem::Reg(high)));
            match to {
                Shape::I16x8 => c.buf.emit(|e| forms::phaddw_xmm_xmmm128(e, cap, d, RegMem::Reg(high))),
                _ => c.buf.emit(|e| forms::phaddd_xmm_xmmm128(e, cap, d, RegMem::Reg(high))),
            }
            c.free_temp(high);
            Ok(())
        })
    }

    /// `i8x16.popcnt`: a nibble table with `pshufb`, once per nibble.
    fn popcnt8(&mut self, cap: Sse41) -> CResult {
        let nibble = self.const_label(Shape::I8x16, 0x0F);
        let lut_bits = u128::from_le_bytes(POPCNT8_LUT);
        let lut = self.buf.pool_label(lut_bits);
        self.unop(move |c, d| {
            let high = c.copy_temp(RegMem::Reg(d));
            c.buf.emit(|e| forms::psrlw_xmm_imm8(e, high, 4));
            c.buf.emit_rip(nibble, |e, m| forms::pand_xmm_xmmm128(e, high, RegMem::Mem(m)));
            c.buf.emit_rip(nibble, |e, m| forms::pand_xmm_xmmm128(e, d, RegMem::Mem(m)));
            let low_lut = c.temp();
            c.buf
                .emit_rip(lut, |e, m| forms::movdqa_xmm_xmmm128(e, low_lut, RegMem::Mem(m)));
            c.buf
                .emit(|e| forms::pshufb_xmm_xmmm128(e, cap, low_lut, RegMem::Reg(d)));
            let high_lut = c.temp();
            c.buf
                .emit_rip(lut, |e, m| forms::movdqa_xmm_xmmm128(e, high_lut, RegMem::Mem(m)));
            c.buf
                .emit(|e| forms::pshufb_xmm_xmmm128(e, cap, high_lut, RegMem::Reg(high)));
            c.free_temp(high);
            c.buf.emit(|e| forms::paddb_xmm_xmmm128(e, low_lut, RegMem::Reg(high_lut)));
            c.free_temp(high_lut);
            c.buf.emit(|e| e.movaps_rr(d, low_lut));
            c.free_temp(low_lut);
            Ok(())
        })
    }

    /// `i16x8.q15mulr_sat_s`: `pmulhrsw` with the one input pair the spec rounds up fixed up.
    fn q15mulr(&mut self, cap: Sse41) -> CResult {
        let min = self.const_label(Shape::I16x8, 0x8000);
        let rounded = self.const_label(Shape::I16x8, 0x7FFF);
        self.binop(Dest::Left, move |c, d, b| {
            let other = c.copy_temp(b);
            let overflow = c.copy_temp(RegMem::Reg(d));
            c.buf
                .emit_rip(min, |e, m| forms::pcmpeqw_xmm_xmmm128(e, overflow, RegMem::Mem(m)));
            let counterpart = c.copy_temp(RegMem::Reg(other));
            c.buf
                .emit_rip(min, |e, m| forms::pcmpeqw_xmm_xmmm128(e, counterpart, RegMem::Mem(m)));
            c.buf.emit(|e| forms::pand_xmm_xmmm128(e, overflow, RegMem::Reg(counterpart)));
            c.free_temp(counterpart);
            c.buf.emit(|e| forms::pmulhrsw_xmm_xmmm128(e, cap, d, RegMem::Reg(other)));
            c.free_temp(other);
            // `dst = (dst & !overflow) | (overflow & 0x7FFF)`.
            let saturated = c.copy_temp(RegMem::Reg(overflow));
            c.buf
                .emit_rip(rounded, |e, m| forms::pand_xmm_xmmm128(e, saturated, RegMem::Mem(m)));
            c.buf.emit(|e| forms::pandn_xmm_xmmm128(e, overflow, RegMem::Reg(d)));
            c.buf.emit(|e| forms::por_xmm_xmmm128(e, overflow, RegMem::Reg(saturated)));
            c.buf.emit(|e| e.movaps_rr(d, overflow));
            c.free_temp(saturated);
            c.free_temp(overflow);
            Ok(())
        })
    }

    /// `i64x2.mul`: the low 64 bits of the product from three 32×32 products.
    fn mul64(&mut self) -> CResult {
        self.binop(Dest::Left, |c, d, b| {
            let other = c.copy_temp(b);
            let cross_high = c.copy_temp(RegMem::Reg(d));
            c.buf.emit(|e| forms::psrlq_xmm_imm8(e, cross_high, 32));
            c.buf.emit(|e| forms::pmuludq_xmm_xmmm128(e, cross_high, RegMem::Reg(other)));
            let cross_low = c.copy_temp(RegMem::Reg(other));
            c.buf.emit(|e| forms::psrlq_xmm_imm8(e, cross_low, 32));
            c.buf.emit(|e| forms::pmuludq_xmm_xmmm128(e, cross_low, RegMem::Reg(d)));
            c.buf.emit(|e| forms::paddq_xmm_xmmm128(e, cross_high, RegMem::Reg(cross_low)));
            c.free_temp(cross_low);
            c.buf.emit(|e| forms::psllq_xmm_imm8(e, cross_high, 32));
            c.buf.emit(|e| forms::pmuludq_xmm_xmmm128(e, d, RegMem::Reg(other)));
            c.free_temp(other);
            c.buf.emit(|e| forms::paddq_xmm_xmmm128(e, d, RegMem::Reg(cross_high)));
            c.free_temp(cross_high);
            Ok(())
        })
    }

    /// `i64x2.abs`: `(x ^ sign) - sign` with the per-lane sign mask.
    fn abs64(&mut self) -> CResult {
        self.unop(|c, d| {
            let sign = c.copy_temp(RegMem::Reg(d));
            c.buf
                .emit(|e| forms::pshufd_xmm_xmmm128_imm8(e, sign, RegMem::Reg(sign), 0xF5));
            c.buf.emit(|e| forms::psrad_xmm_imm8(e, sign, 31));
            c.buf.emit(|e| forms::pxor_xmm_xmmm128(e, d, RegMem::Reg(sign)));
            c.buf.emit(|e| forms::psubq_xmm_xmmm128(e, d, RegMem::Reg(sign)));
            c.free_temp(sign);
            Ok(())
        })
    }

    // -----------------------------------------------------------------------------------------
    // Float.

    /// `*.abs` / `*.neg` as a bitwise mask.
    fn float_sign_mask(&mut self, shape: Shape, negate: bool) -> CResult {
        let (mask_shape, value) = match (shape, negate) {
            (Shape::F32x4, false) => (Shape::I32x4, u64::from(u32::MAX >> 1)),
            (Shape::F32x4, true) => (Shape::I32x4, u64::from(1u32 << 31)),
            (Shape::F64x2, false) => (Shape::I64x2, u64::MAX >> 1),
            _ => (Shape::I64x2, 1u64 << 63),
        };
        let label = self.const_label(mask_shape, value);
        self.unop(move |c, d| {
            c.buf.emit_rip(label, |e, m| {
                if negate {
                    forms::xorps_xmm_xmmm128(e, d, RegMem::Mem(m));
                } else {
                    forms::andps_xmm_xmmm128(e, d, RegMem::Mem(m));
                }
            });
            Ok(())
        })
    }

    /// `f32x4.demote_f64x2_zero`: `cvtpd2ps` keeps a `NaN` payload, but the spec's demote
    /// yields the canonical `NaN`, so the unordered lanes are replaced with it.
    fn demote_zero(&mut self) -> CResult {
        let canonical = self.buf.pool_label(CANONICAL_F32_PAIR);
        let lanes = self.buf.pool_label(u128::from(u64::MAX));
        self.unop(move |c, d| {
            let src = c.copy_temp(RegMem::Reg(d));
            c.buf.emit(|e| forms::cvtpd2ps_xmm_xmmm128(e, d, RegMem::Reg(src)));
            // `cmppd` marks a whole 64-bit source lane; the converted lanes are 32-bit, so the
            // two masks are moved into the two result dwords first.
            let unordered = c.copy_temp(RegMem::Reg(src));
            c.buf.emit(|e| forms::cmppd_xmm_xmmm128_imm8(e, unordered, RegMem::Reg(src), pred::UNORD));
            c.free_temp(src);
            c.buf
                .emit(|e| forms::pshufd_xmm_xmmm128_imm8(e, unordered, RegMem::Reg(unordered), 0xA8));
            let mask = c.copy_temp(RegMem::Reg(unordered));
            c.buf.emit_rip(lanes, |e, m| forms::pand_xmm_xmmm128(e, mask, RegMem::Mem(m)));
            c.buf.emit_rip(canonical, |e, m| forms::pand_xmm_xmmm128(e, unordered, RegMem::Mem(m)));
            c.buf.emit(|e| forms::pandn_xmm_xmmm128(e, mask, RegMem::Reg(d)));
            c.buf.emit(|e| forms::por_xmm_xmmm128(e, mask, RegMem::Reg(unordered)));
            c.buf.emit(|e| e.movaps_rr(d, mask));
            c.free_temp(mask);
            c.free_temp(unordered);
            Ok(())
        })
    }

    /// `*.min`/`*.max`: the hardware minimum/maximum, with `NaN` propagated (a comparison mask
    /// is all-ones, which is a `NaN` payload) and the equal lanes combined bitwise so `-0`
    /// orders below `+0`.
    fn vector_min_max(&mut self, shape: Shape, max: bool) -> CResult {
        let cmp = move |e: &mut Emitter<'_>, d: Xmm, b: RegMem<Xmm>, imm: u8| match shape {
            Shape::F32x4 => forms::cmpps_xmm_xmmm128_imm8(e, d, b, imm),
            _ => forms::cmppd_xmm_xmmm128_imm8(e, d, b, imm),
        };
        let hardware = move |e: &mut Emitter<'_>, d: Xmm, b: RegMem<Xmm>| match (shape, max) {
            (Shape::F32x4, false) => forms::minps_xmm_xmmm128(e, d, b),
            (Shape::F32x4, true) => forms::maxps_xmm_xmmm128(e, d, b),
            (Shape::F64x2, false) => forms::minpd_xmm_xmmm128(e, d, b),
            _ => forms::maxpd_xmm_xmmm128(e, d, b),
        };
        // The spec's `min`/`max` return the canonical `NaN`, which the testsuite checks
        // exactly.
        let canonical = match shape {
            Shape::F32x4 => self.const_label(Shape::I32x4, 0x7FC0_0000),
            _ => self.const_label(Shape::I64x2, 0x7FF8_0000_0000_0000),
        };
        self.binop(Dest::Left, move |c, d, b| {
            let unordered = c.copy_temp(RegMem::Reg(d));
            c.buf.emit(|e| cmp(e, unordered, b, pred::UNORD));
            let equal = c.copy_temp(RegMem::Reg(d));
            c.buf.emit(|e| cmp(e, equal, b, pred::EQ));
            let combined = c.copy_temp(RegMem::Reg(d));
            if max {
                c.buf.emit(|e| forms::andps_xmm_xmmm128(e, combined, b));
            } else {
                c.buf.emit(|e| forms::orps_xmm_xmmm128(e, combined, b));
            }
            c.buf.emit(|e| hardware(e, d, b));
            let quiet = c.label_temp(canonical);
            c.blend(quiet, unordered, RegMem::Reg(d));
            c.free_temp(unordered);
            c.buf.emit(|e| e.movaps_rr(d, quiet));
            c.free_temp(quiet);
            // The equal lanes take the bitwise combination instead of the hardware result.
            c.blend(combined, equal, RegMem::Reg(d));
            c.free_temp(equal);
            c.buf.emit(|e| e.movaps_rr(d, combined));
            c.free_temp(combined);
            Ok(())
        })
    }

    /// `*.ceil`/`*.floor`/`*.trunc`/`*.nearest`.
    fn round(&mut self, shape: Shape, mode: u8) -> CResult {
        let cap = simd_isa(self.cpu)?;
        self.sse_unop(move |e, d| match shape {
            Shape::F32x4 => forms::roundps_xmm_xmmm128_imm8(e, cap, d, RegMem::Reg(d), mode),
            _ => forms::roundpd_xmm_xmmm128_imm8(e, cap, d, RegMem::Reg(d), mode),
        })
    }

    /// The `*.eq`/`ne`/`lt`/`gt`/`le`/`ge` comparisons: ordered predicates, with the greater
    /// relations comparing the operands the other way round so `NaN` compares false.
    fn compare_float(&mut self, shape: Shape, cmp: Cmp) -> CResult {
        let (imm, dest) = match cmp {
            Cmp::Eq => (pred::EQ, Dest::Left),
            Cmp::Ne => (pred::NEQ, Dest::Left),
            Cmp::Lt => (pred::LT, Dest::Left),
            Cmp::Le => (pred::LE, Dest::Left),
            Cmp::Gt => (pred::LT, Dest::Right),
            Cmp::Ge => (pred::LE, Dest::Right),
        };
        self.sse_binop(dest, move |e, d, rhs| match shape {
            Shape::F32x4 => forms::cmpps_xmm_xmmm128_imm8(e, d, rhs, imm),
            _ => forms::cmppd_xmm_xmmm128_imm8(e, d, rhs, imm),
        })
    }

    /// A temporary loaded from the pool label `label` (`movdqa`).
    fn label_temp(&mut self, label: Label) -> Xmm {
        let t = self.temp();
        self.buf
            .emit_rip(label, |e, m| forms::movdqa_xmm_xmmm128(e, t, RegMem::Mem(m)));
        t
    }

    /// The saturating float-to-`i32` truncations, whose `NaN` and out-of-range results
    /// `cvttps2dq`/`cvttpd2dq` get wrong; the `f64x2` variants zero the upper half.
    ///
    /// A comparison on `f64x2` marks a whole 64-bit source lane, but the converted results are
    /// two 32-bit lanes, so `masks` moves a mask's two halves into the two result dwords.
    fn trunc_sat(&mut self, shape: Shape, signed: bool) -> CResult {
        let convert: fn(&mut Emitter<'_>, Xmm, RegMem<Xmm>) = match shape {
            Shape::F32x4 => forms::cvttps2dq_xmm_xmmm128,
            _ => forms::cvttpd2dq_xmm_xmmm128,
        };
        let sub: fn(&mut Emitter<'_>, Xmm, RegMem<Xmm>) = match shape {
            Shape::F32x4 => forms::subps_xmm_xmmm128,
            _ => forms::subpd_xmm_xmmm128,
        };
        let cmp = move |e: &mut Emitter<'_>, d: Xmm, b: RegMem<Xmm>, imm: u8| match shape {
            Shape::F32x4 => forms::cmpps_xmm_xmmm128_imm8(e, d, b, imm),
            _ => forms::cmppd_xmm_xmmm128_imm8(e, d, b, imm),
        };
        let masks = move |e: &mut Emitter<'_>, m: Xmm| {
            if shape == Shape::F64x2 {
                forms::pshufd_xmm_xmmm128_imm8(e, m, RegMem::Reg(m), 0xA8);
            }
        };
        let (two_31, two_32) = match shape {
            Shape::F32x4 => (F32_2P31, F32_2P32),
            _ => (F64_2P31, F64_2P32),
        };
        let two_31 = self.const_label(shape, two_31);
        let two_32 = self.const_label(shape, two_32);
        let int_max = self.const_label(Shape::I32x4, u64::from(u32::MAX >> 1));
        let ones = self.const_label(Shape::I32x4, u64::from(u32::MAX));
        let sign_bit = self.const_label(Shape::I32x4, u64::from(1u32 << 31));
        let zero = self.const_label(Shape::I32x4, 0);
        let low_half = self.buf.pool_label(u128::from(u64::MAX));
        let zero_high = shape == Shape::F64x2;
        self.unop(move |c, d| {
            let src = c.copy_temp(RegMem::Reg(d));
            if signed {
                // `NaN` becomes zero and everything at or above `2^31` saturates.
                c.buf.emit(|e| convert(e, d, RegMem::Reg(src)));
                let big = c.label_temp(two_31);
                c.buf.emit(|e| cmp(e, big, RegMem::Reg(src), pred::LE));
                c.buf.emit(|e| masks(e, big));
                let unordered = c.copy_temp(RegMem::Reg(src));
                c.buf.emit(|e| cmp(e, unordered, RegMem::Reg(src), pred::UNORD));
                c.buf.emit(|e| masks(e, unordered));
                let keep = c.copy_temp(RegMem::Reg(big));
                c.buf.emit(|e| forms::por_xmm_xmmm128(e, keep, RegMem::Reg(unordered)));
                c.free_temp(unordered);
                c.buf.emit(|e| forms::pandn_xmm_xmmm128(e, keep, RegMem::Reg(d)));
                c.buf
                    .emit_rip(int_max, |e, m| forms::pand_xmm_xmmm128(e, big, RegMem::Mem(m)));
                c.buf.emit(|e| forms::por_xmm_xmmm128(e, keep, RegMem::Reg(big)));
                c.free_temp(big);
                c.buf.emit(|e| e.movaps_rr(d, keep));
                c.free_temp(keep);
            } else {
                // `cvttpd2dq` covers `[0, 2^31)`; adding `2^31` to the biased conversion
                // covers `[2^31, 2^32)`; `NaN`, negatives and larger values are clamped.
                c.buf.emit(|e| convert(e, d, RegMem::Reg(src)));
                let big = c.label_temp(two_31);
                c.buf.emit(|e| cmp(e, big, RegMem::Reg(src), pred::LE));
                c.buf.emit(|e| masks(e, big));
                let biased = c.copy_temp(RegMem::Reg(src));
                c.buf.emit_rip(two_31, |e, m| sub(e, biased, RegMem::Mem(m)));
                c.buf.emit(|e| convert(e, biased, RegMem::Reg(biased)));
                c.buf
                    .emit_rip(sign_bit, |e, m| forms::pxor_xmm_xmmm128(e, biased, RegMem::Mem(m)));
                c.blend(biased, big, RegMem::Reg(d));
                c.free_temp(big);
                c.buf.emit(|e| e.movaps_rr(d, biased));
                c.free_temp(biased);
                let huge = c.label_temp(two_32);
                c.buf.emit(|e| cmp(e, huge, RegMem::Reg(src), pred::LE));
                c.buf.emit(|e| masks(e, huge));
                let saturated = c.label_temp(ones);
                c.blend(saturated, huge, RegMem::Reg(d));
                c.free_temp(huge);
                c.buf.emit(|e| e.movaps_rr(d, saturated));
                c.free_temp(saturated);
                let bad = c.copy_temp(RegMem::Reg(src));
                c.buf.emit(|e| cmp(e, bad, RegMem::Reg(src), pred::UNORD));
                c.buf.emit(|e| masks(e, bad));
                let negative = c.copy_temp(RegMem::Reg(src));
                let zeroed = c.label_temp(zero);
                c.buf.emit(|e| cmp(e, negative, RegMem::Reg(zeroed), pred::LT));
                c.buf.emit(|e| masks(e, negative));
                c.free_temp(zeroed);
                c.buf.emit(|e| forms::por_xmm_xmmm128(e, bad, RegMem::Reg(negative)));
                c.free_temp(negative);
                let cleared = c.label_temp(zero);
                c.blend(cleared, bad, RegMem::Reg(d));
                c.free_temp(bad);
                c.buf.emit(|e| e.movaps_rr(d, cleared));
                c.free_temp(cleared);
            }
            if zero_high {
                c.buf
                    .emit_rip(low_half, |e, m| forms::pand_xmm_xmmm128(e, d, RegMem::Mem(m)));
            }
            c.free_temp(src);
            Ok(())
        })
    }

    /// `f32x4.convert_i32x4_u` / `f64x2.convert_low_i32x4_u`: the unsigned lane is split into
    /// two exactly representable halves, whose (single) rounded sum is the rounded result.
    fn convert_unsigned(&mut self, to: Shape) -> CResult {
        let low_bits = self.const_label(Shape::I32x4, 0xFFFF);
        let scale = self.const_label(
            to,
            match to {
                Shape::F32x4 => u64::from(65536.0f32.to_bits()),
                _ => 65536.0f64.to_bits(),
            },
        );
        let convert: fn(&mut Emitter<'_>, Xmm, RegMem<Xmm>) = match to {
            Shape::F32x4 => forms::cvtdq2ps_xmm_xmmm128,
            _ => forms::cvtdq2pd_xmm_xmmm64,
        };
        let scale_by: fn(&mut Emitter<'_>, Xmm, RegMem<Xmm>) = match to {
            Shape::F32x4 => forms::mulps_xmm_xmmm128,
            _ => forms::mulpd_xmm_xmmm128,
        };
        let add: fn(&mut Emitter<'_>, Xmm, RegMem<Xmm>) = match to {
            Shape::F32x4 => forms::addps_xmm_xmmm128,
            _ => forms::addpd_xmm_xmmm128,
        };
        self.unop(move |c, d| {
            let original = c.copy_temp(RegMem::Reg(d));
            let low = c.copy_temp(RegMem::Reg(original));
            c.buf
                .emit_rip(low_bits, |e, m| forms::pand_xmm_xmmm128(e, low, RegMem::Mem(m)));
            c.buf.emit(|e| forms::psrld_xmm_imm8(e, original, 16));
            c.buf.emit(|e| convert(e, d, RegMem::Reg(original)));
            let scaled = c.label_temp(scale);
            c.buf.emit(|e| scale_by(e, d, RegMem::Reg(scaled)));
            c.free_temp(scaled);
            c.buf.emit(|e| convert(e, low, RegMem::Reg(low)));
            c.buf.emit(|e| add(e, d, RegMem::Reg(low)));
            c.free_temp(low);
            c.free_temp(original);
            Ok(())
        })
    }

    // -----------------------------------------------------------------------------------------
    // Constants, memory, lanes and splats.

    /// Pushes the `v128` constant `bits`, materialised now: `pxor` for zero, `pcmpeqd` for all
    /// ones, else a 16-byte constant-pool load.
    fn v128_const(&mut self, bits: u128) {
        let r = self.alloc_fpr();
        let d = xr(r);
        match bits {
            0 => self.buf.emit(|e| forms::pxor_xmm_xmmm128(e, d, RegMem::Reg(d))),
            u128::MAX => self.buf.emit(|e| forms::pcmpeqd_xmm_xmmm128(e, d, RegMem::Reg(d))),
            _ => {
                let label = self.buf.pool_label(bits);
                self.buf
                    .emit_rip(label, |e, m| forms::movdqa_xmm_xmmm128(e, d, RegMem::Mem(m)));
            }
        }
        self.push_fpr(ValType::V128, r);
    }

    /// An integer scalar operand as a register or frame slot (constants in `r11`).
    fn int_operand(&mut self, slot: StackSlot) -> RegMem<Gpr> {
        match self.int_rhs(slot.ty, slot) {
            Rhs::Reg(r) => RegMem::Reg(r),
            Rhs::Mem(m) => RegMem::Mem(m),
            Rhs::Imm(_) => {
                self.load_gpr(slot.ty, slot.loc, SCRATCH);
                RegMem::Reg(SCRATCH)
            }
        }
    }

    /// A float scalar operand as a register or frame slot (constants in `xmm15`).
    fn float_operand(&mut self, slot: StackSlot) -> RegMem<Xmm> {
        match self.stack_mem(slot.loc) {
            Some(m) => RegMem::Mem(m),
            None => RegMem::Reg(self.float_rhs(slot).0),
        }
    }

    /// `v128.load` and its extending, splatting and zero-filling variants.
    fn v128_load(&mut self, cap: Sse41, op: SimdOp) -> CResult {
        let (memarg, width) = access(op);
        let addr = self.pop()?;
        let r = self.alloc_fpr();
        let d = xr(r);
        let m = self.mem_addr(addr, memarg, width)?;
        let src = RegMem::Mem(m);
        match op {
            SimdOp::V128Load(_) => self.buf.emit(|e| forms::movdqu_xmm_xmmm128(e, d, src)),
            SimdOp::V128Load8x8S(_) => self.buf.emit(|e| forms::pmovsxbw_xmm_xmmm64(e, cap, d, src)),
            SimdOp::V128Load8x8U(_) => self.buf.emit(|e| forms::pmovzxbw_xmm_xmmm64(e, cap, d, src)),
            SimdOp::V128Load16x4S(_) => self.buf.emit(|e| forms::pmovsxwd_xmm_xmmm64(e, cap, d, src)),
            SimdOp::V128Load16x4U(_) => self.buf.emit(|e| forms::pmovzxwd_xmm_xmmm64(e, cap, d, src)),
            SimdOp::V128Load32x2S(_) => self.buf.emit(|e| forms::pmovsxdq_xmm_xmmm64(e, cap, d, src)),
            SimdOp::V128Load32x2U(_) => self.buf.emit(|e| forms::pmovzxdq_xmm_xmmm64(e, cap, d, src)),
            SimdOp::V128Load8Splat(_) => {
                self.buf.emit(|e| forms::pinsrb_xmm_r32m8_imm8(e, cap, d, RegMem::Mem(m), 0));
                self.broadcast_low(cap, Shape::I8x16, d);
            }
            SimdOp::V128Load16Splat(_) => {
                self.buf.emit(|e| forms::pinsrw_xmm_r32m16_imm8(e, d, RegMem::Mem(m), 0));
                self.broadcast_low(cap, Shape::I16x8, d);
            }
            SimdOp::V128Load32Splat(_) => {
                self.buf.emit(|e| forms::movss_xmm_xmmm32(e, d, src));
                self.broadcast_low(cap, Shape::I32x4, d);
            }
            SimdOp::V128Load64Splat(_) => self.buf.emit(|e| forms::movddup_xmm_xmmm64(e, cap, d, src)),
            SimdOp::V128Load32Zero(_) => self.buf.emit(|e| forms::movss_xmm_xmmm32(e, d, src)),
            SimdOp::V128Load64Zero(_) => self.buf.emit(|e| forms::movq_xmm_xmmm64(e, d, src)),
            _ => return Err(internal("not a v128 load")),
        }
        self.vs.release_loc(addr.loc);
        self.push_fpr(ValType::V128, r);
        Ok(())
    }

    /// `v128.store`.
    fn v128_store(&mut self, op: SimdOp) -> CResult {
        let (memarg, width) = access(op);
        let val = self.pop()?;
        let addr = self.pop()?;
        let (src, _) = self.float_rhs(val);
        let m = self.mem_addr(addr, memarg, width)?;
        self.buf.emit(|e| forms::movdqu_xmmm128_xmm(e, RegMem::Mem(m), src));
        self.vs.release_loc(val.loc);
        self.vs.release_loc(addr.loc);
        Ok(())
    }

    /// `v128.load*_lane`: replaces one lane of the vector operand with the loaded bits.
    fn load_lane(&mut self, cap: Sse41, op: SimdOp, lane: u8) -> CResult {
        let (memarg, width) = access(op);
        let vec = self.pop()?;
        let addr = self.pop()?;
        let r = self.fpr_of(vec);
        let d = xr(r);
        let m = self.mem_addr(addr, memarg, width)?;
        let src = RegMem::Mem(m);
        match width {
            1 => self.buf.emit(|e| forms::pinsrb_xmm_r32m8_imm8(e, cap, d, src, lane)),
            2 => self.buf.emit(|e| forms::pinsrw_xmm_r32m16_imm8(e, d, src, lane)),
            4 => self.buf.emit(|e| forms::pinsrd_xmm_rm32_imm8(e, cap, d, src, lane)),
            _ if lane == 0 => self.buf.emit(|e| forms::movlps_xmm_m64(e, d, m)),
            _ => self.buf.emit(|e| forms::movhps_xmm_m64(e, d, m)),
        }
        self.vs.release_loc(addr.loc);
        self.push_fpr(ValType::V128, r);
        Ok(())
    }

    /// `v128.store*_lane`: stores one lane of the vector operand.
    fn store_lane(&mut self, cap: Sse41, op: SimdOp, lane: u8) -> CResult {
        let (memarg, width) = access(op);
        let val = self.pop()?;
        let addr = self.pop()?;
        let (src, _) = self.float_rhs(val);
        let m = self.mem_addr(addr, memarg, width)?;
        let dst = RegMem::Mem(m);
        match width {
            1 => self.buf.emit(|e| forms::pextrb_r32m8_xmm_imm8(e, cap, dst, src, lane)),
            2 => self.buf.emit(|e| forms::pextrw_r32m16_xmm_imm8(e, cap, dst, src, lane)),
            4 if lane == 0 => self.buf.emit(|e| forms::movss_xmmm32_xmm(e, RegMem::Mem(m), src)),
            4 => self.buf.emit(|e| forms::pextrd_rm32_xmm_imm8(e, cap, dst, src, lane)),
            _ if lane == 0 => self.buf.emit(|e| forms::movlps_m64_xmm(e, m, src)),
            _ => self.buf.emit(|e| forms::movhps_m64_xmm(e, m, src)),
        }
        self.vs.release_loc(val.loc);
        self.vs.release_loc(addr.loc);
        Ok(())
    }

    /// Copies lane 0 of `d` to every lane of `shape`.
    fn broadcast_low(&mut self, cap: Sse41, shape: Shape, d: Xmm) {
        let low = RegMem::Reg(d);
        match shape.lane_bytes() {
            1 => {
                let zero = self.zero_temp();
                self.buf
                    .emit(|e| forms::pshufb_xmm_xmmm128(e, cap, d, RegMem::Reg(zero)));
                self.free_temp(zero);
            }
            2 => {
                self.buf.emit(|e| forms::pshuflw_xmm_xmmm128_imm8(e, d, low, 0));
                self.buf.emit(|e| forms::pshufd_xmm_xmmm128_imm8(e, d, low, 0));
            }
            4 => self.buf.emit(|e| forms::pshufd_xmm_xmmm128_imm8(e, d, low, 0)),
            _ => self.buf.emit(|e| forms::punpcklqdq_xmm_xmmm128(e, d, low)),
        }
    }

    /// `*.splat`: constants become pool constants; other scalars move into lane 0 and are
    /// broadcast.
    fn splat(&mut self, cap: Sse41, shape: Shape) -> CResult {
        let x = self.pop()?;
        if let Some(bits) = x.loc.const_bits() {
            self.v128_const(shape.splat(bits));
            return Ok(());
        }
        let r = match x.loc {
            ValLoc::Fpr(r) => r,
            _ => self.alloc_fpr(),
        };
        let d = xr(r);
        match shape {
            Shape::F32x4 => match self.float_operand(x) {
                RegMem::Reg(src) => {
                    self.buf.emit(|e| forms::pshufd_xmm_xmmm128_imm8(e, d, RegMem::Reg(src), 0));
                }
                src => {
                    self.buf.emit(|e| forms::movss_xmm_xmmm32(e, d, src));
                    self.broadcast_low(cap, shape, d);
                }
            },
            Shape::F64x2 => {
                let src = self.float_operand(x);
                self.buf.emit(|e| forms::movddup_xmm_xmmm64(e, cap, d, src));
            }
            Shape::I64x2 => {
                let src = self.int_operand(x);
                self.buf.emit(|e| forms::movq_xmm_rm64(e, d, src));
                self.broadcast_low(cap, shape, d);
                self.vs.release_loc(x.loc);
            }
            _ => {
                let src = self.int_operand(x);
                self.buf.emit(|e| forms::movd_xmm_rm32(e, d, src));
                self.broadcast_low(cap, shape, d);
                self.vs.release_loc(x.loc);
            }
        }
        self.push_fpr(ValType::V128, r);
        Ok(())
    }

    /// `*.extract_lane*`: frame-resident vectors load the lane directly, register ones use
    /// `pextr*` (integers) or a shuffle (floats).
    fn extract_lane(&mut self, cap: Sse41, shape: Shape, lane: u8, signed: bool) -> CResult {
        let vec = self.pop()?;
        let ty = shape.scalar();
        let offset = lane * shape.lane_bytes();
        let src = self.v128_operand(vec.loc);
        if matches!(shape, Shape::F32x4 | Shape::F64x2) {
            let r = match vec.loc {
                ValLoc::Fpr(r) => r,
                _ => self.alloc_fpr(),
            };
            let d = xr(r);
            match src {
                RegMem::Mem(m) => self.buf.emit(|e| load_xmm(e, ty, d, slot_byte(m, offset))),
                RegMem::Reg(x) if lane == 0 => {
                    if x != d {
                        self.buf.emit(|e| e.movaps_rr(d, x));
                    }
                }
                RegMem::Reg(x) => {
                    let lanes = if shape == Shape::F32x4 { lane } else { 0b1110 };
                    self.buf.emit(|e| forms::pshufd_xmm_xmmm128_imm8(e, d, RegMem::Reg(x), lanes));
                }
            }
            self.push_fpr(ty, r);
            return Ok(());
        }
        let r = self.alloc_gpr();
        let d = g(r);
        match src {
            RegMem::Mem(m) => {
                let m = slot_byte(m, offset);
                match (shape, signed) {
                    (Shape::I8x16, true) => self.buf.emit(|e| e.movsx_rm(Width::W32, d, Ext::Byte, m)),
                    (Shape::I8x16, false) => self.buf.emit(|e| e.movzx_rm(Width::W32, d, Ext::Byte, m)),
                    (Shape::I16x8, true) => self.buf.emit(|e| e.movsx_rm(Width::W32, d, Ext::Word, m)),
                    (Shape::I16x8, false) => self.buf.emit(|e| e.movzx_rm(Width::W32, d, Ext::Word, m)),
                    (Shape::I32x4, _) => self.buf.emit(|e| e.mov_rm(Width::W32, d, m)),
                    _ => self.buf.emit(|e| e.mov_rm(Width::W64, d, m)),
                }
            }
            RegMem::Reg(x) => {
                let dst = RegMem::Reg(d);
                match shape {
                    Shape::I8x16 => self.buf.emit(|e| forms::pextrb_r32m8_xmm_imm8(e, cap, dst, x, lane)),
                    Shape::I16x8 => self.buf.emit(|e| forms::pextrw_r32_xmm_imm8(e, d, x, lane)),
                    Shape::I32x4 if lane == 0 => self.buf.emit(|e| e.movd_rx(d, x)),
                    Shape::I32x4 => self.buf.emit(|e| forms::pextrd_rm32_xmm_imm8(e, cap, dst, x, lane)),
                    _ if lane == 0 => self.buf.emit(|e| e.movq_rx(d, x)),
                    _ => self.buf.emit(|e| forms::pextrq_rm64_xmm_imm8(e, cap, dst, x, lane)),
                }
                if signed {
                    let ext = if shape == Shape::I8x16 { Ext::Byte } else { Ext::Word };
                    self.buf.emit(|e| e.movsx_rr(Width::W32, d, ext, d));
                }
            }
        }
        self.vs.release_loc(vec.loc);
        self.push_gpr(ty, r);
        Ok(())
    }

    /// `*.replace_lane`: `pinsr*` for integers, `insertps` / 64-bit half moves for floats.
    fn replace_lane(&mut self, cap: Sse41, shape: Shape, lane: u8) -> CResult {
        let x = self.pop()?;
        let vec = self.pop()?;
        let r = self.fpr_of(vec);
        let d = xr(r);
        match shape {
            Shape::F32x4 => {
                let src = self.float_operand(x);
                self.buf.emit(|e| forms::insertps_xmm_xmmm32_imm8(e, cap, d, src, lane << 4));
            }
            Shape::F64x2 => match (self.float_operand(x), lane) {
                (RegMem::Reg(src), 0) => self.buf.emit(|e| e.movsd_rr(d, src)),
                (RegMem::Reg(src), _) => self.buf.emit(|e| forms::movlhps_xmm_xmm(e, d, src)),
                (RegMem::Mem(m), 0) => self.buf.emit(|e| forms::movlps_xmm_m64(e, d, m)),
                (RegMem::Mem(m), _) => self.buf.emit(|e| forms::movhps_xmm_m64(e, d, m)),
            },
            _ => {
                let src = self.int_operand(x);
                match shape {
                    Shape::I8x16 => self.buf.emit(|e| forms::pinsrb_xmm_r32m8_imm8(e, cap, d, src, lane)),
                    Shape::I16x8 => self.buf.emit(|e| forms::pinsrw_xmm_r32m16_imm8(e, d, src, lane)),
                    Shape::I32x4 => self.buf.emit(|e| forms::pinsrd_xmm_rm32_imm8(e, cap, d, src, lane)),
                    _ => self.buf.emit(|e| forms::pinsrq_xmm_rm64_imm8(e, cap, d, src, lane)),
                }
            }
        }
        self.vs.release_loc(x.loc);
        self.push_fpr(ValType::V128, r);
        Ok(())
    }

    /// `i8x16.swizzle`: `pshufb` selects modulo 16 and zeroes the bytes whose index has its
    /// high bit set, so biasing the indices with a saturating add turns the spec's "16 and up
    /// are zero" into that bit.
    fn swizzle(&mut self, cap: Sse41) -> CResult {
        let bias = self.const_label(Shape::I8x16, 0x70);
        self.binop(Dest::Left, move |c, d, b| {
            let indices = c.copy_temp(b);
            c.buf
                .emit_rip(bias, |e, m| forms::paddusb_xmm_xmmm128(e, indices, RegMem::Mem(m)));
            c.buf
                .emit(|e| forms::pshufb_xmm_xmmm128(e, cap, d, RegMem::Reg(indices)));
            c.free_temp(indices);
            Ok(())
        })
    }

    /// `i8x16.shuffle`: one `pshufb` per operand with the lanes of the other operand masked
    /// off, combined with a `por`.
    fn shuffle(&mut self, cap: Sse41, lanes: [u8; 16]) -> CResult {
        let mut left = [0x80u8; 16];
        let mut right = [0x80u8; 16];
        for (i, &lane) in lanes.iter().enumerate() {
            if lane < 16 {
                left[i] = lane;
            } else {
                right[i] = lane;
            }
        }
        let left = self.table_temp(left);
        let right = self.table_temp(right);
        self.binop(Dest::Left, move |c, d, b| {
            c.buf.emit(|e| forms::pshufb_xmm_xmmm128(e, cap, d, RegMem::Reg(left)));
            let other = c.copy_temp(b);
            c.buf.emit(|e| forms::pshufb_xmm_xmmm128(e, cap, other, RegMem::Reg(right)));
            c.buf.emit(|e| forms::por_xmm_xmmm128(e, d, RegMem::Reg(other)));
            c.free_temp(other);
            Ok(())
        })?;
        self.free_temp(left);
        self.free_temp(right);
        Ok(())
    }
}
