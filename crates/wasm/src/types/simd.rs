//! The fixed-width SIMD instructions (`0xFD` prefix): one [`SimdOp`] per instruction, with the
//! sub-opcode, mnemonic, immediates and operand types of each generated from one table, so the
//! decoder, the validator, the encoder and the backends agree.

use core::fmt;

use super::{MemArg, ValType, fmt_memarg};
use ValType::{F32, F64, I32, I64, V128};

/// The prefix byte of the SIMD instructions, whose sub-opcode follows as a `u32` LEB128.
pub const PREFIX_FD: u8 = 0xFD;

/// The immediates that follow a SIMD sub-opcode in the binary format.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum SimdImm {
    /// None.
    None,
    /// A `memarg`.
    MemArg,
    /// A lane index byte.
    Lane,
    /// A `memarg`, then a lane index byte.
    MemArgLane,
    /// 16 raw bytes (`v128.const`, `i8x16.shuffle`).
    Bytes16,
}

/// Operand and result types, as [`SimdOp::signature`] returns them.
type Signature = (&'static [ValType], &'static [ValType]);

const V_V: Signature = (&[V128], &[V128]);
const VV_V: Signature = (&[V128, V128], &[V128]);
const VVV_V: Signature = (&[V128, V128, V128], &[V128]);
const V_I32: Signature = (&[V128], &[I32]);
const V_I64: Signature = (&[V128], &[I64]);
const V_F32: Signature = (&[V128], &[F32]);
const V_F64: Signature = (&[V128], &[F64]);
const I32_V: Signature = (&[I32], &[V128]);
const I64_V: Signature = (&[I64], &[V128]);
const F32_V: Signature = (&[F32], &[V128]);
const F64_V: Signature = (&[F64], &[V128]);
const VI32_V: Signature = (&[V128, I32], &[V128]);
const VI64_V: Signature = (&[V128, I64], &[V128]);
const VF32_V: Signature = (&[V128, F32], &[V128]);
const VF64_V: Signature = (&[V128, F64], &[V128]);
const I32V_V: Signature = (&[I32, V128], &[V128]);
const I32V_NONE: Signature = (&[I32, V128], &[]);
const NONE_V: Signature = (&[], &[V128]);

/// Generates [`SimdOp`] and its tables from one list per immediate shape. Each entry names
/// the variant, the sub-opcode, the access width in bytes (memory shapes) or the lane count
/// (lane shapes), the mnemonic and the [`Signature`].
macro_rules! simd_ops {
    (
        plain { $($pv:ident = $pb:literal => $pn:literal, $ps:ident;)* }
        mem { $($mv:ident = $mb:literal, $mw:literal => $mn:literal, $ms:ident;)* }
        lane { $($lv:ident = $lb:literal, $lc:literal => $ln:literal, $ls:ident;)* }
        mem_lane { $($nv:ident = $nb:literal, $nw:literal => $nn:literal, $ns:ident;)* }
    ) => {
        /// A fixed-width SIMD instruction with its immediates.
        ///
        /// Lane immediates are only decoded as bytes: the validator rejects lanes at or above
        /// [`SimdOp::lane_count`]. `v128` values are 16 bytes in memory order, lane 0 in the
        /// lowest bytes.
        #[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
        pub enum SimdOp {
            /// `v128.const` (`0xFD 12`): the 16 bytes in memory order.
            V128Const([u8; 16]),
            /// `i8x16.shuffle` (`0xFD 13`): result byte `i` is byte `lanes[i]` of the 32 bytes
            /// of both operands (the first operand's first).
            I8x16Shuffle([u8; 16]),
            $(#[doc = concat!("`", $pn, "` (`0xFD ", stringify!($pb), "`).")] $pv,)*
            $(#[doc = concat!("`", $mn, "` (`0xFD ", stringify!($mb), "`).")] $mv(MemArg),)*
            $(#[doc = concat!("`", $ln, "` (`0xFD ", stringify!($lb), "`).")] $lv(u8),)*
            $(#[doc = concat!("`", $nn, "` (`0xFD ", stringify!($nb), "`).")] $nv(MemArg, u8),)*
        }

        impl SimdOp {
            /// The immediates following sub-opcode `sub`; `None` for unknown sub-opcodes.
            pub const fn immediates(sub: u32) -> Option<SimdImm> {
                Some(match sub {
                    12 | 13 => SimdImm::Bytes16,
                    $($pb)|* => SimdImm::None,
                    $($mb)|* => SimdImm::MemArg,
                    $($lb)|* => SimdImm::Lane,
                    $($nb)|* => SimdImm::MemArgLane,
                    _ => return None,
                })
            }

            /// The instruction for sub-opcode `sub` taking no immediates.
            pub const fn from_plain_opcode(sub: u32) -> Option<Self> {
                match sub {
                    $($pb => Some(Self::$pv),)*
                    _ => None,
                }
            }

            /// The load or store for sub-opcode `sub` with immediate `memarg`.
            pub const fn from_mem_opcode(sub: u32, memarg: MemArg) -> Option<Self> {
                match sub {
                    $($mb => Some(Self::$mv(memarg)),)*
                    _ => None,
                }
            }

            /// The lane extract or replace for sub-opcode `sub` with lane immediate `lane`.
            pub const fn from_lane_opcode(sub: u32, lane: u8) -> Option<Self> {
                match sub {
                    $($lb => Some(Self::$lv(lane)),)*
                    _ => None,
                }
            }

            /// The lane load or store for sub-opcode `sub` with immediates `memarg` and `lane`.
            pub const fn from_mem_lane_opcode(sub: u32, memarg: MemArg, lane: u8) -> Option<Self> {
                match sub {
                    $($nb => Some(Self::$nv(memarg, lane)),)*
                    _ => None,
                }
            }

            /// The sub-opcode after the `0xFD` prefix.
            pub const fn opcode(&self) -> u32 {
                match self {
                    Self::V128Const(_) => 12,
                    Self::I8x16Shuffle(_) => 13,
                    $(Self::$pv => $pb,)*
                    $(Self::$mv(_) => $mb,)*
                    $(Self::$lv(_) => $lb,)*
                    $(Self::$nv(..) => $nb,)*
                }
            }

            /// The text-format mnemonic (`i8x16.add`, `v128.load32_lane`, ...).
            pub const fn name(&self) -> &'static str {
                match self {
                    Self::V128Const(_) => "v128.const",
                    Self::I8x16Shuffle(_) => "i8x16.shuffle",
                    $(Self::$pv => $pn,)*
                    $(Self::$mv(_) => $mn,)*
                    $(Self::$lv(_) => $ln,)*
                    $(Self::$nv(..) => $nn,)*
                }
            }

            /// The immediate of a load or store, lane accesses included.
            pub const fn memarg(&self) -> Option<MemArg> {
                match *self {
                    $(Self::$mv(memarg) => Some(memarg),)*
                    $(Self::$nv(memarg, _) => Some(memarg),)*
                    _ => None,
                }
            }

            /// Bytes a load or store reads or writes in memory (its natural alignment, so a
            /// valid `memarg.align` satisfies `1 << align <= width`).
            pub const fn access_width(&self) -> Option<u32> {
                match self {
                    $(Self::$mv(_) => Some($mw),)*
                    $(Self::$nv(..) => Some($nw),)*
                    _ => None,
                }
            }

            /// The lane immediate of a lane extract, replace, load or store.
            pub const fn lane(&self) -> Option<u8> {
                match *self {
                    $(Self::$lv(lane) => Some(lane),)*
                    $(Self::$nv(_, lane) => Some(lane),)*
                    _ => None,
                }
            }

            /// How many lanes the lane immediate indexes (it must be below this).
            pub const fn lane_count(&self) -> Option<u8> {
                match self {
                    $(Self::$lv(_) => Some($lc),)*
                    $(Self::$nv(..) => Some(16 / $nw),)*
                    _ => None,
                }
            }

            /// The operand types it pops (the deepest first) and the result types it pushes.
            pub const fn signature(&self) -> (&'static [ValType], &'static [ValType]) {
                match self {
                    Self::V128Const(_) => NONE_V,
                    Self::I8x16Shuffle(_) => VV_V,
                    $(Self::$pv => $ps,)*
                    $(Self::$mv(_) => $ms,)*
                    $(Self::$lv(_) => $ls,)*
                    $(Self::$nv(..) => $ns,)*
                }
            }
        }

        #[cfg(test)]
        const ALL_SUB_OPCODES: &[u32] = &[12, 13, $($pb,)* $($mb,)* $($lb,)* $($nb,)*];
    };
}

simd_ops! {
    plain {
        I8x16Swizzle = 14 => "i8x16.swizzle", VV_V;
        I8x16Splat = 15 => "i8x16.splat", I32_V;
        I16x8Splat = 16 => "i16x8.splat", I32_V;
        I32x4Splat = 17 => "i32x4.splat", I32_V;
        I64x2Splat = 18 => "i64x2.splat", I64_V;
        F32x4Splat = 19 => "f32x4.splat", F32_V;
        F64x2Splat = 20 => "f64x2.splat", F64_V;
        I8x16Eq = 35 => "i8x16.eq", VV_V;
        I8x16Ne = 36 => "i8x16.ne", VV_V;
        I8x16LtS = 37 => "i8x16.lt_s", VV_V;
        I8x16LtU = 38 => "i8x16.lt_u", VV_V;
        I8x16GtS = 39 => "i8x16.gt_s", VV_V;
        I8x16GtU = 40 => "i8x16.gt_u", VV_V;
        I8x16LeS = 41 => "i8x16.le_s", VV_V;
        I8x16LeU = 42 => "i8x16.le_u", VV_V;
        I8x16GeS = 43 => "i8x16.ge_s", VV_V;
        I8x16GeU = 44 => "i8x16.ge_u", VV_V;
        I16x8Eq = 45 => "i16x8.eq", VV_V;
        I16x8Ne = 46 => "i16x8.ne", VV_V;
        I16x8LtS = 47 => "i16x8.lt_s", VV_V;
        I16x8LtU = 48 => "i16x8.lt_u", VV_V;
        I16x8GtS = 49 => "i16x8.gt_s", VV_V;
        I16x8GtU = 50 => "i16x8.gt_u", VV_V;
        I16x8LeS = 51 => "i16x8.le_s", VV_V;
        I16x8LeU = 52 => "i16x8.le_u", VV_V;
        I16x8GeS = 53 => "i16x8.ge_s", VV_V;
        I16x8GeU = 54 => "i16x8.ge_u", VV_V;
        I32x4Eq = 55 => "i32x4.eq", VV_V;
        I32x4Ne = 56 => "i32x4.ne", VV_V;
        I32x4LtS = 57 => "i32x4.lt_s", VV_V;
        I32x4LtU = 58 => "i32x4.lt_u", VV_V;
        I32x4GtS = 59 => "i32x4.gt_s", VV_V;
        I32x4GtU = 60 => "i32x4.gt_u", VV_V;
        I32x4LeS = 61 => "i32x4.le_s", VV_V;
        I32x4LeU = 62 => "i32x4.le_u", VV_V;
        I32x4GeS = 63 => "i32x4.ge_s", VV_V;
        I32x4GeU = 64 => "i32x4.ge_u", VV_V;
        F32x4Eq = 65 => "f32x4.eq", VV_V;
        F32x4Ne = 66 => "f32x4.ne", VV_V;
        F32x4Lt = 67 => "f32x4.lt", VV_V;
        F32x4Gt = 68 => "f32x4.gt", VV_V;
        F32x4Le = 69 => "f32x4.le", VV_V;
        F32x4Ge = 70 => "f32x4.ge", VV_V;
        F64x2Eq = 71 => "f64x2.eq", VV_V;
        F64x2Ne = 72 => "f64x2.ne", VV_V;
        F64x2Lt = 73 => "f64x2.lt", VV_V;
        F64x2Gt = 74 => "f64x2.gt", VV_V;
        F64x2Le = 75 => "f64x2.le", VV_V;
        F64x2Ge = 76 => "f64x2.ge", VV_V;
        V128Not = 77 => "v128.not", V_V;
        V128And = 78 => "v128.and", VV_V;
        V128AndNot = 79 => "v128.andnot", VV_V;
        V128Or = 80 => "v128.or", VV_V;
        V128Xor = 81 => "v128.xor", VV_V;
        V128Bitselect = 82 => "v128.bitselect", VVV_V;
        V128AnyTrue = 83 => "v128.any_true", V_I32;
        F32x4DemoteF64x2Zero = 94 => "f32x4.demote_f64x2_zero", V_V;
        F64x2PromoteLowF32x4 = 95 => "f64x2.promote_low_f32x4", V_V;
        I8x16Abs = 96 => "i8x16.abs", V_V;
        I8x16Neg = 97 => "i8x16.neg", V_V;
        I8x16Popcnt = 98 => "i8x16.popcnt", V_V;
        I8x16AllTrue = 99 => "i8x16.all_true", V_I32;
        I8x16Bitmask = 100 => "i8x16.bitmask", V_I32;
        I8x16NarrowI16x8S = 101 => "i8x16.narrow_i16x8_s", VV_V;
        I8x16NarrowI16x8U = 102 => "i8x16.narrow_i16x8_u", VV_V;
        F32x4Ceil = 103 => "f32x4.ceil", V_V;
        F32x4Floor = 104 => "f32x4.floor", V_V;
        F32x4Trunc = 105 => "f32x4.trunc", V_V;
        F32x4Nearest = 106 => "f32x4.nearest", V_V;
        I8x16Shl = 107 => "i8x16.shl", VI32_V;
        I8x16ShrS = 108 => "i8x16.shr_s", VI32_V;
        I8x16ShrU = 109 => "i8x16.shr_u", VI32_V;
        I8x16Add = 110 => "i8x16.add", VV_V;
        I8x16AddSatS = 111 => "i8x16.add_sat_s", VV_V;
        I8x16AddSatU = 112 => "i8x16.add_sat_u", VV_V;
        I8x16Sub = 113 => "i8x16.sub", VV_V;
        I8x16SubSatS = 114 => "i8x16.sub_sat_s", VV_V;
        I8x16SubSatU = 115 => "i8x16.sub_sat_u", VV_V;
        F64x2Ceil = 116 => "f64x2.ceil", V_V;
        F64x2Floor = 117 => "f64x2.floor", V_V;
        I8x16MinS = 118 => "i8x16.min_s", VV_V;
        I8x16MinU = 119 => "i8x16.min_u", VV_V;
        I8x16MaxS = 120 => "i8x16.max_s", VV_V;
        I8x16MaxU = 121 => "i8x16.max_u", VV_V;
        F64x2Trunc = 122 => "f64x2.trunc", V_V;
        I8x16AvgrU = 123 => "i8x16.avgr_u", VV_V;
        I16x8ExtaddPairwiseI8x16S = 124 => "i16x8.extadd_pairwise_i8x16_s", V_V;
        I16x8ExtaddPairwiseI8x16U = 125 => "i16x8.extadd_pairwise_i8x16_u", V_V;
        I32x4ExtaddPairwiseI16x8S = 126 => "i32x4.extadd_pairwise_i16x8_s", V_V;
        I32x4ExtaddPairwiseI16x8U = 127 => "i32x4.extadd_pairwise_i16x8_u", V_V;
        I16x8Abs = 128 => "i16x8.abs", V_V;
        I16x8Neg = 129 => "i16x8.neg", V_V;
        I16x8Q15mulrSatS = 130 => "i16x8.q15mulr_sat_s", VV_V;
        I16x8AllTrue = 131 => "i16x8.all_true", V_I32;
        I16x8Bitmask = 132 => "i16x8.bitmask", V_I32;
        I16x8NarrowI32x4S = 133 => "i16x8.narrow_i32x4_s", VV_V;
        I16x8NarrowI32x4U = 134 => "i16x8.narrow_i32x4_u", VV_V;
        I16x8ExtendLowI8x16S = 135 => "i16x8.extend_low_i8x16_s", V_V;
        I16x8ExtendHighI8x16S = 136 => "i16x8.extend_high_i8x16_s", V_V;
        I16x8ExtendLowI8x16U = 137 => "i16x8.extend_low_i8x16_u", V_V;
        I16x8ExtendHighI8x16U = 138 => "i16x8.extend_high_i8x16_u", V_V;
        I16x8Shl = 139 => "i16x8.shl", VI32_V;
        I16x8ShrS = 140 => "i16x8.shr_s", VI32_V;
        I16x8ShrU = 141 => "i16x8.shr_u", VI32_V;
        I16x8Add = 142 => "i16x8.add", VV_V;
        I16x8AddSatS = 143 => "i16x8.add_sat_s", VV_V;
        I16x8AddSatU = 144 => "i16x8.add_sat_u", VV_V;
        I16x8Sub = 145 => "i16x8.sub", VV_V;
        I16x8SubSatS = 146 => "i16x8.sub_sat_s", VV_V;
        I16x8SubSatU = 147 => "i16x8.sub_sat_u", VV_V;
        F64x2Nearest = 148 => "f64x2.nearest", V_V;
        I16x8Mul = 149 => "i16x8.mul", VV_V;
        I16x8MinS = 150 => "i16x8.min_s", VV_V;
        I16x8MinU = 151 => "i16x8.min_u", VV_V;
        I16x8MaxS = 152 => "i16x8.max_s", VV_V;
        I16x8MaxU = 153 => "i16x8.max_u", VV_V;
        I16x8AvgrU = 155 => "i16x8.avgr_u", VV_V;
        I16x8ExtmulLowI8x16S = 156 => "i16x8.extmul_low_i8x16_s", VV_V;
        I16x8ExtmulHighI8x16S = 157 => "i16x8.extmul_high_i8x16_s", VV_V;
        I16x8ExtmulLowI8x16U = 158 => "i16x8.extmul_low_i8x16_u", VV_V;
        I16x8ExtmulHighI8x16U = 159 => "i16x8.extmul_high_i8x16_u", VV_V;
        I32x4Abs = 160 => "i32x4.abs", V_V;
        I32x4Neg = 161 => "i32x4.neg", V_V;
        I32x4AllTrue = 163 => "i32x4.all_true", V_I32;
        I32x4Bitmask = 164 => "i32x4.bitmask", V_I32;
        I32x4ExtendLowI16x8S = 167 => "i32x4.extend_low_i16x8_s", V_V;
        I32x4ExtendHighI16x8S = 168 => "i32x4.extend_high_i16x8_s", V_V;
        I32x4ExtendLowI16x8U = 169 => "i32x4.extend_low_i16x8_u", V_V;
        I32x4ExtendHighI16x8U = 170 => "i32x4.extend_high_i16x8_u", V_V;
        I32x4Shl = 171 => "i32x4.shl", VI32_V;
        I32x4ShrS = 172 => "i32x4.shr_s", VI32_V;
        I32x4ShrU = 173 => "i32x4.shr_u", VI32_V;
        I32x4Add = 174 => "i32x4.add", VV_V;
        I32x4Sub = 177 => "i32x4.sub", VV_V;
        I32x4Mul = 181 => "i32x4.mul", VV_V;
        I32x4MinS = 182 => "i32x4.min_s", VV_V;
        I32x4MinU = 183 => "i32x4.min_u", VV_V;
        I32x4MaxS = 184 => "i32x4.max_s", VV_V;
        I32x4MaxU = 185 => "i32x4.max_u", VV_V;
        I32x4DotI16x8S = 186 => "i32x4.dot_i16x8_s", VV_V;
        I32x4ExtmulLowI16x8S = 188 => "i32x4.extmul_low_i16x8_s", VV_V;
        I32x4ExtmulHighI16x8S = 189 => "i32x4.extmul_high_i16x8_s", VV_V;
        I32x4ExtmulLowI16x8U = 190 => "i32x4.extmul_low_i16x8_u", VV_V;
        I32x4ExtmulHighI16x8U = 191 => "i32x4.extmul_high_i16x8_u", VV_V;
        I64x2Abs = 192 => "i64x2.abs", V_V;
        I64x2Neg = 193 => "i64x2.neg", V_V;
        I64x2AllTrue = 195 => "i64x2.all_true", V_I32;
        I64x2Bitmask = 196 => "i64x2.bitmask", V_I32;
        I64x2ExtendLowI32x4S = 199 => "i64x2.extend_low_i32x4_s", V_V;
        I64x2ExtendHighI32x4S = 200 => "i64x2.extend_high_i32x4_s", V_V;
        I64x2ExtendLowI32x4U = 201 => "i64x2.extend_low_i32x4_u", V_V;
        I64x2ExtendHighI32x4U = 202 => "i64x2.extend_high_i32x4_u", V_V;
        I64x2Shl = 203 => "i64x2.shl", VI32_V;
        I64x2ShrS = 204 => "i64x2.shr_s", VI32_V;
        I64x2ShrU = 205 => "i64x2.shr_u", VI32_V;
        I64x2Add = 206 => "i64x2.add", VV_V;
        I64x2Sub = 209 => "i64x2.sub", VV_V;
        I64x2Mul = 213 => "i64x2.mul", VV_V;
        I64x2Eq = 214 => "i64x2.eq", VV_V;
        I64x2Ne = 215 => "i64x2.ne", VV_V;
        I64x2LtS = 216 => "i64x2.lt_s", VV_V;
        I64x2GtS = 217 => "i64x2.gt_s", VV_V;
        I64x2LeS = 218 => "i64x2.le_s", VV_V;
        I64x2GeS = 219 => "i64x2.ge_s", VV_V;
        I64x2ExtmulLowI32x4S = 220 => "i64x2.extmul_low_i32x4_s", VV_V;
        I64x2ExtmulHighI32x4S = 221 => "i64x2.extmul_high_i32x4_s", VV_V;
        I64x2ExtmulLowI32x4U = 222 => "i64x2.extmul_low_i32x4_u", VV_V;
        I64x2ExtmulHighI32x4U = 223 => "i64x2.extmul_high_i32x4_u", VV_V;
        F32x4Abs = 224 => "f32x4.abs", V_V;
        F32x4Neg = 225 => "f32x4.neg", V_V;
        F32x4Sqrt = 227 => "f32x4.sqrt", V_V;
        F32x4Add = 228 => "f32x4.add", VV_V;
        F32x4Sub = 229 => "f32x4.sub", VV_V;
        F32x4Mul = 230 => "f32x4.mul", VV_V;
        F32x4Div = 231 => "f32x4.div", VV_V;
        F32x4Min = 232 => "f32x4.min", VV_V;
        F32x4Max = 233 => "f32x4.max", VV_V;
        F32x4Pmin = 234 => "f32x4.pmin", VV_V;
        F32x4Pmax = 235 => "f32x4.pmax", VV_V;
        F64x2Abs = 236 => "f64x2.abs", V_V;
        F64x2Neg = 237 => "f64x2.neg", V_V;
        F64x2Sqrt = 239 => "f64x2.sqrt", V_V;
        F64x2Add = 240 => "f64x2.add", VV_V;
        F64x2Sub = 241 => "f64x2.sub", VV_V;
        F64x2Mul = 242 => "f64x2.mul", VV_V;
        F64x2Div = 243 => "f64x2.div", VV_V;
        F64x2Min = 244 => "f64x2.min", VV_V;
        F64x2Max = 245 => "f64x2.max", VV_V;
        F64x2Pmin = 246 => "f64x2.pmin", VV_V;
        F64x2Pmax = 247 => "f64x2.pmax", VV_V;
        I32x4TruncSatF32x4S = 248 => "i32x4.trunc_sat_f32x4_s", V_V;
        I32x4TruncSatF32x4U = 249 => "i32x4.trunc_sat_f32x4_u", V_V;
        F32x4ConvertI32x4S = 250 => "f32x4.convert_i32x4_s", V_V;
        F32x4ConvertI32x4U = 251 => "f32x4.convert_i32x4_u", V_V;
        I32x4TruncSatF64x2SZero = 252 => "i32x4.trunc_sat_f64x2_s_zero", V_V;
        I32x4TruncSatF64x2UZero = 253 => "i32x4.trunc_sat_f64x2_u_zero", V_V;
        F64x2ConvertLowI32x4S = 254 => "f64x2.convert_low_i32x4_s", V_V;
        F64x2ConvertLowI32x4U = 255 => "f64x2.convert_low_i32x4_u", V_V;
    }
    mem {
        V128Load = 0, 16 => "v128.load", I32_V;
        V128Load8x8S = 1, 8 => "v128.load8x8_s", I32_V;
        V128Load8x8U = 2, 8 => "v128.load8x8_u", I32_V;
        V128Load16x4S = 3, 8 => "v128.load16x4_s", I32_V;
        V128Load16x4U = 4, 8 => "v128.load16x4_u", I32_V;
        V128Load32x2S = 5, 8 => "v128.load32x2_s", I32_V;
        V128Load32x2U = 6, 8 => "v128.load32x2_u", I32_V;
        V128Load8Splat = 7, 1 => "v128.load8_splat", I32_V;
        V128Load16Splat = 8, 2 => "v128.load16_splat", I32_V;
        V128Load32Splat = 9, 4 => "v128.load32_splat", I32_V;
        V128Load64Splat = 10, 8 => "v128.load64_splat", I32_V;
        V128Store = 11, 16 => "v128.store", I32V_NONE;
        V128Load32Zero = 92, 4 => "v128.load32_zero", I32_V;
        V128Load64Zero = 93, 8 => "v128.load64_zero", I32_V;
    }
    lane {
        I8x16ExtractLaneS = 21, 16 => "i8x16.extract_lane_s", V_I32;
        I8x16ExtractLaneU = 22, 16 => "i8x16.extract_lane_u", V_I32;
        I8x16ReplaceLane = 23, 16 => "i8x16.replace_lane", VI32_V;
        I16x8ExtractLaneS = 24, 8 => "i16x8.extract_lane_s", V_I32;
        I16x8ExtractLaneU = 25, 8 => "i16x8.extract_lane_u", V_I32;
        I16x8ReplaceLane = 26, 8 => "i16x8.replace_lane", VI32_V;
        I32x4ExtractLane = 27, 4 => "i32x4.extract_lane", V_I32;
        I32x4ReplaceLane = 28, 4 => "i32x4.replace_lane", VI32_V;
        I64x2ExtractLane = 29, 2 => "i64x2.extract_lane", V_I64;
        I64x2ReplaceLane = 30, 2 => "i64x2.replace_lane", VI64_V;
        F32x4ExtractLane = 31, 4 => "f32x4.extract_lane", V_F32;
        F32x4ReplaceLane = 32, 4 => "f32x4.replace_lane", VF32_V;
        F64x2ExtractLane = 33, 2 => "f64x2.extract_lane", V_F64;
        F64x2ReplaceLane = 34, 2 => "f64x2.replace_lane", VF64_V;
    }
    mem_lane {
        V128Load8Lane = 84, 1 => "v128.load8_lane", I32V_V;
        V128Load16Lane = 85, 2 => "v128.load16_lane", I32V_V;
        V128Load32Lane = 86, 4 => "v128.load32_lane", I32V_V;
        V128Load64Lane = 87, 8 => "v128.load64_lane", I32V_V;
        V128Store8Lane = 88, 1 => "v128.store8_lane", I32V_NONE;
        V128Store16Lane = 89, 2 => "v128.store16_lane", I32V_NONE;
        V128Store32Lane = 90, 4 => "v128.store32_lane", I32V_NONE;
        V128Store64Lane = 91, 8 => "v128.store64_lane", I32V_NONE;
    }
}

impl SimdOp {
    /// Whether it writes memory (`v128.store`, `v128.store*_lane`).
    pub const fn is_store(&self) -> bool {
        matches!(
            self,
            Self::V128Store(_)
                | Self::V128Store8Lane(..)
                | Self::V128Store16Lane(..)
                | Self::V128Store32Lane(..)
                | Self::V128Store64Lane(..)
        )
    }

    /// Writes the immediates as the text format prints them after the mnemonic (with a
    /// leading space): ` offset=N align=N`, a lane, the 16 shuffle lanes, or a constant as
    /// `i32x4` hex words.
    pub(super) fn fmt_immediates(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::V128Const(bytes) => {
                f.write_str(" i32x4")?;
                for word in bytes.as_chunks::<4>().0 {
                    write!(f, " 0x{:08x}", u32::from_le_bytes(*word))?;
                }
                Ok(())
            }
            Self::I8x16Shuffle(lanes) => lanes.iter().try_for_each(|lane| write!(f, " {lane}")),
            _ => {
                if let Some(memarg) = self.memarg() {
                    fmt_memarg(f, memarg)?;
                }
                match self.lane() {
                    Some(lane) => write!(f, " {lane}"),
                    None => Ok(()),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_sub_opcode_round_trips_through_its_shape() {
        let memarg = MemArg { align: 2, offset: 9 };
        for &sub in ALL_SUB_OPCODES {
            let op = match SimdOp::immediates(sub).expect("known sub-opcode") {
                SimdImm::None => SimdOp::from_plain_opcode(sub),
                SimdImm::MemArg => SimdOp::from_mem_opcode(sub, memarg),
                SimdImm::Lane => SimdOp::from_lane_opcode(sub, 1),
                SimdImm::MemArgLane => SimdOp::from_mem_lane_opcode(sub, memarg, 1),
                SimdImm::Bytes16 => Some(if sub == 12 {
                    SimdOp::V128Const([0; 16])
                } else {
                    SimdOp::I8x16Shuffle([0; 16])
                }),
            }
            .unwrap_or_else(|| panic!("sub-opcode {sub} does not build its own shape"));
            assert_eq!(op.opcode(), sub, "{op:?}");
        }
        // 236 instructions; the gaps (154, 162, 165, 166, ...) are reserved.
        assert_eq!(ALL_SUB_OPCODES.len(), 236);
        assert_eq!(SimdOp::immediates(154), None);
        assert_eq!(SimdOp::immediates(256), None);
    }
}
