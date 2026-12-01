//! Fixed-width SIMD semantics of the compiled backends: every instruction of the `0xFD`
//! table ([`SimdOp`], 236 of them) is compiled into a small module by `wasm::test_builder` and
//! checked against a Rust reference implementation of its lane semantics.
//!
//! Each instruction gets a module whose exported `run` takes one `i32` address per `v128`
//! operand — the `v128` values are written into the module's memory by the host, so nothing
//! depends on a `v128` crossing `Instance::call` — applies the instruction under test and
//! stores a `v128` result back into memory; scalar results are returned directly. The operands
//! are sample vectors chosen for lane boundaries, `NaN` payloads, signed zeros, infinities,
//! saturation and shift-count edges; memory instructions run over unaligned addresses, every
//! lane index and every alignment hint, and just past the end of the page.
//!
//! The reference `match` over [`SimdOp`] has no wildcard arm, so a missing instruction is a
//! compile error as well as a test failure. Integration tests have no access to crate-private
//! items, so the module table is walked through [`SimdOp::immediates`].

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use isa::x64::CpuFeatures;
use wasm::test_builder::{FuncBuilder, ModuleBuilder};
use wasm::types::{MemArg, Op, SimdImm, SimdOp};
use wasm::{
    ArchFeatures, Engine, FuncType, HostTrap, Imports, Instance, LinearMemory, TargetArch, TrapCode, ValType,
    WasmError, WasmVal,
};

// ─────────────────────────────────────────────────────────────────────────────
// Layout
// ─────────────────────────────────────────────────────────────────────────────

/// One memory page: the module under test is given exactly one.
const PAGE: usize = 64 << 10;

/// Where the host writes the `v128` operands (one 16-byte slot each).
const IN: i32 = 0x100;

/// Where the instruction under test's `v128` result is stored.
const OUT: i32 = 0x200;

/// The lowest address a memory instruction is pointed at: above [`OUT`], so an operand slot
/// never overlaps the bytes a load reads or a store writes.
const LOWEST_MEMORY_ADDRESS: i32 = 0x1000;

/// Addresses memory instructions run at: aligned, unaligned and near the end of the page.
const ADDRESSES: &[i32] = &[0x1000, 0x1001, 0x1010, 0xff00];

/// The instruction under test's memory background: every byte of the page, so an address
/// error shows up in the loaded value.
fn mem_byte(offset: usize) -> u8 {
    u8::try_from((offset.wrapping_mul(37).wrapping_add(11)) & 0xff).expect("masked to a byte")
}

// ─────────────────────────────────────────────────────────────────────────────
// Lanes
// ─────────────────────────────────────────────────────────────────────────────

/// A lane type of a 128-bit vector: a fixed width, read and written little-endian.
trait Lane: Copy {
    /// Bytes per lane (1, 2, 4 or 8).
    const SIZE: usize;

    /// The lane at `index`.
    fn read(bytes: &[u8; 16], index: usize) -> Self;

    /// Writes `self` as the lane at `index`.
    fn write(self, bytes: &mut [u8; 16], index: usize);
}

/// Implements [`Lane`] for a little-endian scalar type.
macro_rules! lane_impl {
    ($($ty:ty: $size:literal),* $(,)?) => {$(
        impl Lane for $ty {
            const SIZE: usize = $size;

            fn read(bytes: &[u8; 16], index: usize) -> Self {
                let start = index * $size;
                Self::from_le_bytes(bytes[start..start + $size].try_into().expect("lane in range"))
            }

            fn write(self, bytes: &mut [u8; 16], index: usize) {
                let start = index * $size;
                bytes[start..start + $size].copy_from_slice(&self.to_le_bytes());
            }
        }
    )*};
}

lane_impl!(i8: 1, u8: 1, i16: 2, u16: 2, i32: 4, u32: 4, i64: 8, u64: 8, f32: 4, f64: 8);

/// An `f32` or `f64` lane: the bit patterns an arithmetic result may take.
trait FloatLane: Lane {
    /// The bit pattern of a quiet `NaN` with a zero payload.
    const ARITHMETIC_NAN: u64;

    /// Bits that must equal [`Self::ARITHMETIC_NAN`] in an arithmetic (quiet) `NaN`.
    const ARITHMETIC_MASK: u64;

    /// Bits that must equal [`Self::ARITHMETIC_NAN`] in a canonical `NaN`.
    const CANONICAL_MASK: u64;

    /// The lane's bits.
    fn bits(self) -> u64;

    /// Whether the lane is a `NaN`.
    fn is_nan(self) -> bool;
}

impl FloatLane for f32 {
    const ARITHMETIC_NAN: u64 = 0x7fc0_0000;
    const ARITHMETIC_MASK: u64 = 0x7fc0_0000;
    const CANONICAL_MASK: u64 = 0x7fff_ffff;

    fn bits(self) -> u64 {
        u64::from(self.to_bits())
    }

    fn is_nan(self) -> bool {
        Self::is_nan(self)
    }
}

impl FloatLane for f64 {
    const ARITHMETIC_NAN: u64 = 0x7ff8_0000_0000_0000;
    const ARITHMETIC_MASK: u64 = 0x7ff8_0000_0000_0000;
    const CANONICAL_MASK: u64 = 0x7fff_ffff_ffff_ffff;

    fn bits(self) -> u64 {
        self.to_bits()
    }

    fn is_nan(self) -> bool {
        Self::is_nan(self)
    }
}

/// `lanes` written into a 16-byte vector, lane 0 first.
fn bytes_of<T: Lane>(lanes: &[T]) -> [u8; 16] {
    let mut bytes = [0; 16];
    for (index, &lane) in lanes.iter().enumerate() {
        lane.write(&mut bytes, index);
    }
    bytes
}

/// A 16-byte vector holding `lanes` repeated to fill it.
fn packed<T: Lane>(lanes: &[T]) -> [u8; 16] {
    let mut bytes = [0; 16];
    for index in 0..(16 / T::SIZE) {
        lanes[index % lanes.len()].write(&mut bytes, index);
    }
    bytes
}

/// The result of mapping `map` over the lanes of `a`.
fn map1<T: Lane>(a: &[u8; 16], map: impl Fn(T) -> T) -> [u8; 16] {
    let mut bytes = [0; 16];
    for index in 0..(16 / T::SIZE) {
        map(T::read(a, index)).write(&mut bytes, index);
    }
    bytes
}

/// The result of mapping `map` over the lanes of `a`, each lane changing type.
fn cast1<T: Lane, U: Lane>(a: &[u8; 16], map: impl Fn(T) -> U) -> [u8; 16] {
    let mut bytes = [0; 16];
    for index in 0..(16 / T::SIZE) {
        map(T::read(a, index)).write(&mut bytes, index);
    }
    bytes
}

/// The result of mapping `map` over the lanes of `a` and `b`.
fn map2<T: Lane>(a: &[u8; 16], b: &[u8; 16], map: impl Fn(T, T) -> T) -> [u8; 16] {
    let mut bytes = [0; 16];
    for index in 0..(16 / T::SIZE) {
        map(T::read(a, index), T::read(b, index)).write(&mut bytes, index);
    }
    bytes
}

// ─────────────────────────────────────────────────────────────────────────────
// Operands, expectations
// ─────────────────────────────────────────────────────────────────────────────

/// One operand of an instruction under test: a `v128` delivered through memory, or a scalar
/// passed to the call directly.
#[derive(Clone, Copy, Debug)]
enum Operand {
    /// A `v128`, written into the module's memory and passed as its address.
    Vec([u8; 16]),
    /// A scalar argument.
    Scalar(WasmVal),
}

/// How one lane of a `v128` result is compared: `(actual ^ bits) & mask == 0`.
#[derive(Clone, Copy, Debug)]
struct LaneExpect {
    /// The expected bits (or the meaningful bits of an accepted `NaN`).
    bits: u64,
    /// Which bits are compared.
    mask: u64,
}

/// What the reference implementation expects of one run.
#[derive(Debug)]
enum Expected {
    /// A `v128` result compared lane-exactly; `lane` is the lane width in bytes.
    Int { lane: usize, bytes: [u8; 16] },
    /// A `v128` result whose lanes are compared with per-lane masks.
    Float { lane: usize, lanes: Vec<LaneExpect> },
    /// A scalar result.
    Scalar(WasmVal),
    /// `bytes` written into memory at the effective address of the memory operand.
    Stored(Vec<u8>),
}

/// A lane-exact `v128` result.
const fn int_result<T: Lane>(bytes: [u8; 16]) -> Expected {
    Expected::Int { lane: T::SIZE, bytes }
}

/// The float lanes of `bytes`: exact bits, except that a `NaN` lane is accepted as any
/// arithmetic (or, when `canonical`, canonical) `NaN` of the lane width.
fn float_result<T: FloatLane>(bytes: [u8; 16], canonical: bool) -> Expected {
    let lanes = (0..(16 / T::SIZE))
        .map(|index| {
            let lane = T::read(&bytes, index);
            if lane.is_nan() {
                LaneExpect {
                    bits: T::ARITHMETIC_NAN,
                    mask: if canonical { T::CANONICAL_MASK } else { T::ARITHMETIC_MASK },
                }
            } else {
                LaneExpect { bits: lane.bits(), mask: u64::MAX }
            }
        })
        .collect();
    Expected::Float { lane: T::SIZE, lanes }
}

/// The float lanes of `bytes`, with `NaN` results accepted as arithmetic `NaN`s.
fn float<T: FloatLane>(bytes: [u8; 16]) -> Expected {
    float_result::<T>(bytes, false)
}

/// The `v128` operand at `index`.
fn vec_operand(operands: &[Operand], index: usize) -> [u8; 16] {
    match operands.get(index) {
        Some(&Operand::Vec(bytes)) => bytes,
        other => panic!("operand {index} is not a v128: {other:?}"),
    }
}

/// The scalar operand at `index`.
fn scalar_operand(operands: &[Operand], index: usize) -> WasmVal {
    match operands.get(index) {
        Some(&Operand::Scalar(val)) => val,
        other => panic!("operand {index} is not a scalar: {other:?}"),
    }
}

/// The `i32` scalar operand at `index`.
fn scalar_i32(operands: &[Operand], index: usize) -> i32 {
    match scalar_operand(operands, index) {
        WasmVal::I32(v) => v,
        other => panic!("operand {index} is not an i32: {other:?}"),
    }
}

/// The `i64` scalar operand at `index`.
fn scalar_i64(operands: &[Operand], index: usize) -> i64 {
    match scalar_operand(operands, index) {
        WasmVal::I64(v) => v,
        other => panic!("operand {index} is not an i64: {other:?}"),
    }
}

/// The `f32` scalar operand at `index`.
fn scalar_f32(operands: &[Operand], index: usize) -> f32 {
    match scalar_operand(operands, index) {
        WasmVal::F32(v) => v,
        other => panic!("operand {index} is not an f32: {other:?}"),
    }
}

/// The `f64` scalar operand at `index`.
fn scalar_f64(operands: &[Operand], index: usize) -> f64 {
    match scalar_operand(operands, index) {
        WasmVal::F64(v) => v,
        other => panic!("operand {index} is not an f64: {other:?}"),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Reference implementation
// ─────────────────────────────────────────────────────────────────────────────

/// `sat_s` of a wider value into `i8`.
fn sat_i8(x: i16) -> i8 {
    i8::try_from(x.clamp(i16::from(i8::MIN), i16::from(i8::MAX))).expect("clamped to i8")
}

/// `sat_u` of a wider value into `u8`.
fn sat_u8(x: i16) -> u8 {
    u8::try_from(x.clamp(0, i16::from(u8::MAX))).expect("clamped to u8")
}

/// `sat_s` of a wider value into `i16`.
fn sat_i16(x: i32) -> i16 {
    i16::try_from(x.clamp(i32::from(i16::MIN), i32::from(i16::MAX))).expect("clamped to i16")
}

/// `sat_u` of a wider value into `u16`.
fn sat_u16(x: i32) -> u16 {
    u16::try_from(x.clamp(0, i32::from(u16::MAX))).expect("clamped to u16")
}

/// `(x + y + 1) / 2` without overflow.
fn avgr_u8(x: u8, y: u8) -> u8 {
    u8::try_from((u16::from(x) + u16::from(y)).div_ceil(2)).expect("average of two bytes")
}

/// `(x + y + 1) / 2` without overflow.
fn avgr_u16(x: u16, y: u16) -> u16 {
    u16::try_from((u32::from(x) + u32::from(y)).div_ceil(2)).expect("average of two halves")
}

/// The expected `v128` of a lane-wise comparison: all-ones lanes wherever `holds`.
fn compare<T: Lane>(operands: &[Operand], holds: impl Fn(T, T) -> bool) -> Expected {
    let a = vec_operand(operands, 0);
    let b = vec_operand(operands, 1);
    let mut bytes = [0u8; 16];
    for index in 0..(16 / T::SIZE) {
        if holds(T::read(&a, index), T::read(&b, index)) {
            bytes[index * T::SIZE..(index + 1) * T::SIZE].fill(0xff);
        }
    }
    int_result::<T>(bytes)
}

/// The expected `v128` of `map` over the lanes of the two `v128` operands.
fn lanes2<T: Lane>(operands: &[Operand], map: impl Fn(T, T) -> T) -> Expected {
    int_result::<T>(map2::<T>(&vec_operand(operands, 0), &vec_operand(operands, 1), map))
}

/// The expected `v128` of `map` over the lanes of the `v128` operand.
fn lanes1<T: Lane>(operands: &[Operand], map: impl Fn(T) -> T) -> Expected {
    int_result::<T>(map1::<T>(&vec_operand(operands, 0), map))
}

/// The expected `v128` of a shift by the `i32` operand, taken modulo the lane width.
fn lanes_shift<T: Lane>(operands: &[Operand], shift: impl Fn(T, u32) -> T) -> Expected {
    let count = u32::from_le_bytes(scalar_i32(operands, 1).to_le_bytes()) % (u32::try_from(T::SIZE * 8).expect("lane bits"));
    int_result::<T>(map1::<T>(&vec_operand(operands, 0), |lane| shift(lane, count)))
}

/// The expected float `v128` of `map` over the lanes of the two operands.
fn floats2<T: FloatLane>(operands: &[Operand], map: impl Fn(T, T) -> T) -> Expected {
    float::<T>(map2::<T>(&vec_operand(operands, 0), &vec_operand(operands, 1), map))
}

/// The expected float `v128` of `map` over the lanes of the operand.
fn floats1<T: FloatLane>(operands: &[Operand], map: impl Fn(T) -> T) -> Expected {
    float::<T>(map1::<T>(&vec_operand(operands, 0), map))
}

/// `all_true` of the operand's lanes.
fn all_true<T: Lane>(operands: &[Operand]) -> Expected {
    let a = vec_operand(operands, 0);
    let all = a.chunks_exact(T::SIZE).all(|lane| lane.iter().any(|&byte| byte != 0));
    Expected::Scalar(WasmVal::I32(i32::from(all)))
}

/// `bitmask`: one bit per lane, the lane's sign bit.
fn bitmask<T: Lane>(operands: &[Operand]) -> Expected {
    let a = vec_operand(operands, 0);
    let mask = a
        .chunks_exact(T::SIZE)
        .enumerate()
        .filter(|(_, lane)| lane[T::SIZE - 1] & 0x80 != 0)
        .fold(0i32, |mask, (index, _)| mask | 1 << index);
    Expected::Scalar(WasmVal::I32(mask))
}

/// The bytes written to memory by a store of a lane, and the effective address.
fn effective_address(operands: &[Operand], op: &SimdOp) -> u32 {
    let offset = op.memarg().expect("memory operand").offset;
    u32::from_le_bytes(scalar_i32(operands, 0).to_le_bytes()).wrapping_add(offset)
}

/// The `length` bytes the memory background holds at the operand's effective address.
fn memory_bytes(operands: &[Operand], op: &SimdOp, length: usize) -> Vec<u8> {
    let address = usize::try_from(effective_address(operands, op)).expect("address fits usize");
    (0..length).map(|index| mem_byte(address + index)).collect()
}

/// The reference implementation of `op` over `operands`. The match is exhaustive: a new
/// instruction cannot be added to [`SimdOp`] without a reference here.
fn reference(op: &SimdOp, operands: &[Operand]) -> Expected {
    use SimdOp::*;
    match *op {
        // ── Bytes and splats ────────────────────────────────────────────────
        V128Const(bytes) => int_result::<u8>(bytes),
        I8x16Shuffle(lanes) => {
            let a = vec_operand(operands, 0);
            let b = vec_operand(operands, 1);
            let mut bytes = [0u8; 16];
            for (index, &lane) in lanes.iter().enumerate() {
                let source = usize::from(lane);
                bytes[index] = if source < 16 { a[source] } else { b[source - 16] };
            }
            int_result::<u8>(bytes)
        }
        I8x16Swizzle => {
            let a = vec_operand(operands, 0);
            let s = vec_operand(operands, 1);
            let mut bytes = [0u8; 16];
            for index in 0..16 {
                let lane = usize::from(s[index]);
                bytes[index] = if lane < 16 { a[lane] } else { 0 };
            }
            int_result::<u8>(bytes)
        }
        I8x16Splat => {
            let low = u8::try_from(u32::from_le_bytes(scalar_i32(operands, 0).to_le_bytes()) & 0xff).expect("low byte");
            int_result::<u8>(packed(&[low]))
        }
        I16x8Splat => {
            let low = u16::try_from(u32::from_le_bytes(scalar_i32(operands, 0).to_le_bytes()) & 0xffff).expect("low half");
            int_result::<u16>(packed(&[low]))
        }
        I32x4Splat => int_result::<i32>(packed(&[scalar_i32(operands, 0)])),
        I64x2Splat => int_result::<i64>(packed(&[scalar_i64(operands, 0)])),
        F32x4Splat => int_result::<f32>(packed(&[scalar_f32(operands, 0)])),
        F64x2Splat => int_result::<f64>(packed(&[scalar_f64(operands, 0)])),

        // ── Comparisons ─────────────────────────────────────────────────────
        I8x16Eq => compare::<i8>(operands, |x, y| x == y),
        I8x16Ne => compare::<i8>(operands, |x, y| x != y),
        I8x16LtS => compare::<i8>(operands, |x, y| x < y),
        I8x16LtU => compare::<u8>(operands, |x, y| x < y),
        I8x16GtS => compare::<i8>(operands, |x, y| x > y),
        I8x16GtU => compare::<u8>(operands, |x, y| x > y),
        I8x16LeS => compare::<i8>(operands, |x, y| x <= y),
        I8x16LeU => compare::<u8>(operands, |x, y| x <= y),
        I8x16GeS => compare::<i8>(operands, |x, y| x >= y),
        I8x16GeU => compare::<u8>(operands, |x, y| x >= y),
        I16x8Eq => compare::<i16>(operands, |x, y| x == y),
        I16x8Ne => compare::<i16>(operands, |x, y| x != y),
        I16x8LtS => compare::<i16>(operands, |x, y| x < y),
        I16x8LtU => compare::<u16>(operands, |x, y| x < y),
        I16x8GtS => compare::<i16>(operands, |x, y| x > y),
        I16x8GtU => compare::<u16>(operands, |x, y| x > y),
        I16x8LeS => compare::<i16>(operands, |x, y| x <= y),
        I16x8LeU => compare::<u16>(operands, |x, y| x <= y),
        I16x8GeS => compare::<i16>(operands, |x, y| x >= y),
        I16x8GeU => compare::<u16>(operands, |x, y| x >= y),
        I32x4Eq => compare::<i32>(operands, |x, y| x == y),
        I32x4Ne => compare::<i32>(operands, |x, y| x != y),
        I32x4LtS => compare::<i32>(operands, |x, y| x < y),
        I32x4LtU => compare::<u32>(operands, |x, y| x < y),
        I32x4GtS => compare::<i32>(operands, |x, y| x > y),
        I32x4GtU => compare::<u32>(operands, |x, y| x > y),
        I32x4LeS => compare::<i32>(operands, |x, y| x <= y),
        I32x4LeU => compare::<u32>(operands, |x, y| x <= y),
        I32x4GeS => compare::<i32>(operands, |x, y| x >= y),
        I32x4GeU => compare::<u32>(operands, |x, y| x >= y),
        I64x2Eq => compare::<i64>(operands, |x, y| x == y),
        I64x2Ne => compare::<i64>(operands, |x, y| x != y),
        I64x2LtS => compare::<i64>(operands, |x, y| x < y),
        I64x2GtS => compare::<i64>(operands, |x, y| x > y),
        I64x2LeS => compare::<i64>(operands, |x, y| x <= y),
        I64x2GeS => compare::<i64>(operands, |x, y| x >= y),
        F32x4Eq => compare::<f32>(operands, |x, y| x == y),
        F32x4Ne => compare::<f32>(operands, |x, y| x != y),
        F32x4Lt => compare::<f32>(operands, |x, y| x < y),
        F32x4Gt => compare::<f32>(operands, |x, y| x > y),
        F32x4Le => compare::<f32>(operands, |x, y| x <= y),
        F32x4Ge => compare::<f32>(operands, |x, y| x >= y),
        F64x2Eq => compare::<f64>(operands, |x, y| x == y),
        F64x2Ne => compare::<f64>(operands, |x, y| x != y),
        F64x2Lt => compare::<f64>(operands, |x, y| x < y),
        F64x2Gt => compare::<f64>(operands, |x, y| x > y),
        F64x2Le => compare::<f64>(operands, |x, y| x <= y),
        F64x2Ge => compare::<f64>(operands, |x, y| x >= y),

        // ── Bitwise ─────────────────────────────────────────────────────────
        V128Not => {
            let mut bytes = vec_operand(operands, 0);
            for byte in &mut bytes {
                *byte = !*byte;
            }
            int_result::<u32>(bytes)
        }
        V128And | V128Or | V128Xor | V128AndNot => {
            let a = vec_operand(operands, 0);
            let b = vec_operand(operands, 1);
            let mut bytes = [0u8; 16];
            for index in 0..16 {
                bytes[index] = match *op {
                    V128And => a[index] & b[index],
                    V128Or => a[index] | b[index],
                    V128Xor => a[index] ^ b[index],
                    _ => a[index] & !b[index],
                };
            }
            int_result::<u32>(bytes)
        }
        V128Bitselect => {
            let a = vec_operand(operands, 0);
            let b = vec_operand(operands, 1);
            let c = vec_operand(operands, 2);
            let mut bytes = [0u8; 16];
            for index in 0..16 {
                bytes[index] = (a[index] & c[index]) | (b[index] & !c[index]);
            }
            int_result::<u32>(bytes)
        }
        V128AnyTrue => {
            let a = vec_operand(operands, 0);
            Expected::Scalar(WasmVal::I32(i32::from(a.iter().any(|&byte| byte != 0))))
        }

        // ── Integer lane arithmetic ─────────────────────────────────────────
        I8x16Abs => lanes1::<i8>(operands, i8::wrapping_abs),
        I8x16Neg => lanes1::<i8>(operands, i8::wrapping_neg),
        I8x16Popcnt => lanes1::<i8>(operands, |x| i8::try_from(x.to_le_bytes()[0].count_ones()).expect("≤8")),
        I8x16AllTrue => all_true::<i8>(operands),
        I8x16Bitmask => bitmask::<i8>(operands),
        I8x16Add => lanes2::<i8>(operands, i8::wrapping_add),
        I8x16AddSatS => lanes2::<i8>(operands, i8::saturating_add),
        I8x16AddSatU => lanes2::<u8>(operands, u8::saturating_add),
        I8x16Sub => lanes2::<i8>(operands, i8::wrapping_sub),
        I8x16SubSatS => lanes2::<i8>(operands, i8::saturating_sub),
        I8x16SubSatU => lanes2::<u8>(operands, u8::saturating_sub),
        I8x16MinS => lanes2::<i8>(operands, i8::min),
        I8x16MinU => lanes2::<u8>(operands, u8::min),
        I8x16MaxS => lanes2::<i8>(operands, i8::max),
        I8x16MaxU => lanes2::<u8>(operands, u8::max),
        I8x16AvgrU => lanes2::<u8>(operands, avgr_u8),
        I8x16Shl => lanes_shift::<i8>(operands, i8::wrapping_shl),
        I8x16ShrS => lanes_shift::<i8>(operands, i8::wrapping_shr),
        I8x16ShrU => lanes_shift::<u8>(operands, u8::wrapping_shr),
        I16x8Abs => lanes1::<i16>(operands, i16::wrapping_abs),
        I16x8Neg => lanes1::<i16>(operands, i16::wrapping_neg),
        I16x8AllTrue => all_true::<i16>(operands),
        I16x8Bitmask => bitmask::<i16>(operands),
        I16x8Add => lanes2::<i16>(operands, i16::wrapping_add),
        I16x8AddSatS => lanes2::<i16>(operands, i16::saturating_add),
        I16x8AddSatU => lanes2::<u16>(operands, u16::saturating_add),
        I16x8Sub => lanes2::<i16>(operands, i16::wrapping_sub),
        I16x8SubSatS => lanes2::<i16>(operands, i16::saturating_sub),
        I16x8SubSatU => lanes2::<u16>(operands, u16::saturating_sub),
        I16x8Mul => lanes2::<i16>(operands, i16::wrapping_mul),
        I16x8MinS => lanes2::<i16>(operands, i16::min),
        I16x8MinU => lanes2::<u16>(operands, u16::min),
        I16x8MaxS => lanes2::<i16>(operands, i16::max),
        I16x8MaxU => lanes2::<u16>(operands, u16::max),
        I16x8AvgrU => lanes2::<u16>(operands, avgr_u16),
        I16x8Shl => lanes_shift::<i16>(operands, i16::wrapping_shl),
        I16x8ShrS => lanes_shift::<i16>(operands, i16::wrapping_shr),
        I16x8ShrU => lanes_shift::<u16>(operands, u16::wrapping_shr),
        I32x4Abs => lanes1::<i32>(operands, i32::wrapping_abs),
        I32x4Neg => lanes1::<i32>(operands, i32::wrapping_neg),
        I32x4AllTrue => all_true::<i32>(operands),
        I32x4Bitmask => bitmask::<i32>(operands),
        I32x4Add => lanes2::<i32>(operands, i32::wrapping_add),
        I32x4Sub => lanes2::<i32>(operands, i32::wrapping_sub),
        I32x4Mul => lanes2::<i32>(operands, i32::wrapping_mul),
        I32x4MinS => lanes2::<i32>(operands, i32::min),
        I32x4MinU => lanes2::<u32>(operands, u32::min),
        I32x4MaxS => lanes2::<i32>(operands, i32::max),
        I32x4MaxU => lanes2::<u32>(operands, u32::max),
        I32x4Shl => lanes_shift::<i32>(operands, i32::wrapping_shl),
        I32x4ShrS => lanes_shift::<i32>(operands, i32::wrapping_shr),
        I32x4ShrU => lanes_shift::<u32>(operands, u32::wrapping_shr),
        I64x2Abs => lanes1::<i64>(operands, i64::wrapping_abs),
        I64x2Neg => lanes1::<i64>(operands, i64::wrapping_neg),
        I64x2AllTrue => all_true::<i64>(operands),
        I64x2Bitmask => bitmask::<i64>(operands),
        I64x2Add => lanes2::<i64>(operands, i64::wrapping_add),
        I64x2Sub => lanes2::<i64>(operands, i64::wrapping_sub),
        I64x2Mul => lanes2::<i64>(operands, i64::wrapping_mul),
        I64x2Shl => lanes_shift::<i64>(operands, i64::wrapping_shl),
        I64x2ShrS => lanes_shift::<i64>(operands, i64::wrapping_shr),
        I64x2ShrU => lanes_shift::<u64>(operands, u64::wrapping_shr),
        I16x8Q15mulrSatS => lanes2::<i16>(operands, |x, y| {
            sat_i16(((i32::from(x) * i32::from(y)) + 0x4000) >> 15)
        }),
        I32x4DotI16x8S => {
            let a = vec_operand(operands, 0);
            let b = vec_operand(operands, 1);
            let lanes = (0..4)
                .map(|index| {
                    let low = i32::from(i16::read(&a, 2 * index)) * i32::from(i16::read(&b, 2 * index));
                    let high = i32::from(i16::read(&a, 2 * index + 1)) * i32::from(i16::read(&b, 2 * index + 1));
                    low.wrapping_add(high)
                })
                .collect::<Vec<_>>();
            int_result::<i32>(bytes_of(&lanes))
        }

        // ── Narrowing, widening and pairwise arithmetic ──────────────────────
        I8x16NarrowI16x8S => narrow_to_i8::<i16>(operands, sat_i8),
        I8x16NarrowI16x8U => narrow_to_u8(operands),
        I16x8NarrowI32x4S => narrow_to_i16(operands),
        I16x8NarrowI32x4U => narrow_to_u16(operands),
        I16x8ExtendLowI8x16S => extend::<i8, i16>(operands, false),
        I16x8ExtendHighI8x16S => extend::<i8, i16>(operands, true),
        I16x8ExtendLowI8x16U => extend::<u8, u16>(operands, false),
        I16x8ExtendHighI8x16U => extend::<u8, u16>(operands, true),
        I32x4ExtendLowI16x8S => extend::<i16, i32>(operands, false),
        I32x4ExtendHighI16x8S => extend::<i16, i32>(operands, true),
        I32x4ExtendLowI16x8U => extend::<u16, u32>(operands, false),
        I32x4ExtendHighI16x8U => extend::<u16, u32>(operands, true),
        I64x2ExtendLowI32x4S => extend::<i32, i64>(operands, false),
        I64x2ExtendHighI32x4S => extend::<i32, i64>(operands, true),
        I64x2ExtendLowI32x4U => extend::<u32, u64>(operands, false),
        I64x2ExtendHighI32x4U => extend::<u32, u64>(operands, true),
        I16x8ExtmulLowI8x16S => extmul::<i8, i16>(operands, false),
        I16x8ExtmulHighI8x16S => extmul::<i8, i16>(operands, true),
        I16x8ExtmulLowI8x16U => extmul::<u8, u16>(operands, false),
        I16x8ExtmulHighI8x16U => extmul::<u8, u16>(operands, true),
        I32x4ExtmulLowI16x8S => extmul::<i16, i32>(operands, false),
        I32x4ExtmulHighI16x8S => extmul::<i16, i32>(operands, true),
        I32x4ExtmulLowI16x8U => extmul::<u16, u32>(operands, false),
        I32x4ExtmulHighI16x8U => extmul::<u16, u32>(operands, true),
        I64x2ExtmulLowI32x4S => extmul::<i32, i64>(operands, false),
        I64x2ExtmulHighI32x4S => extmul::<i32, i64>(operands, true),
        I64x2ExtmulLowI32x4U => extmul::<u32, u64>(operands, false),
        I64x2ExtmulHighI32x4U => extmul::<u32, u64>(operands, true),
        I16x8ExtaddPairwiseI8x16S => add_pairwise::<i8, i16>(operands),
        I16x8ExtaddPairwiseI8x16U => add_pairwise::<u8, u16>(operands),
        I32x4ExtaddPairwiseI16x8S => add_pairwise::<i16, i32>(operands),
        I32x4ExtaddPairwiseI16x8U => add_pairwise::<u16, u32>(operands),

        // ── Floating point ──────────────────────────────────────────────────
        F32x4Abs => int_result::<f32>(clear_sign(&vec_operand(operands, 0), 4)),
        F32x4Neg => int_result::<f32>(flip_sign(&vec_operand(operands, 0), 4)),
        F64x2Abs => int_result::<f64>(clear_sign(&vec_operand(operands, 0), 8)),
        F64x2Neg => int_result::<f64>(flip_sign(&vec_operand(operands, 0), 8)),
        F32x4Sqrt => floats1::<f32>(operands, f32::sqrt),
        F32x4Ceil => floats1::<f32>(operands, f32::ceil),
        F32x4Floor => floats1::<f32>(operands, f32::floor),
        F32x4Trunc => floats1::<f32>(operands, f32::trunc),
        F32x4Nearest => floats1::<f32>(operands, f32::round_ties_even),
        F32x4Add => floats2::<f32>(operands, |x, y| x + y),
        F32x4Sub => floats2::<f32>(operands, |x, y| x - y),
        F32x4Mul => floats2::<f32>(operands, |x, y| x * y),
        F32x4Div => floats2::<f32>(operands, |x, y| x / y),
        F32x4Min => floats2::<f32>(operands, f32_min),
        F32x4Max => floats2::<f32>(operands, f32_max),
        F32x4Pmin => int_result::<f32>(pmin(&vec_operand(operands, 0), &vec_operand(operands, 1), 4)),
        F32x4Pmax => int_result::<f32>(pmax(&vec_operand(operands, 0), &vec_operand(operands, 1), 4)),
        F64x2Sqrt => floats1::<f64>(operands, f64::sqrt),
        F64x2Ceil => floats1::<f64>(operands, f64::ceil),
        F64x2Floor => floats1::<f64>(operands, f64::floor),
        F64x2Trunc => floats1::<f64>(operands, f64::trunc),
        F64x2Nearest => floats1::<f64>(operands, f64::round_ties_even),
        F64x2Add => floats2::<f64>(operands, |x, y| x + y),
        F64x2Sub => floats2::<f64>(operands, |x, y| x - y),
        F64x2Mul => floats2::<f64>(operands, |x, y| x * y),
        F64x2Div => floats2::<f64>(operands, |x, y| x / y),
        F64x2Min => floats2::<f64>(operands, f64_min),
        F64x2Max => floats2::<f64>(operands, f64_max),
        F64x2Pmin => int_result::<f64>(pmin(&vec_operand(operands, 0), &vec_operand(operands, 1), 8)),
        F64x2Pmax => int_result::<f64>(pmax(&vec_operand(operands, 0), &vec_operand(operands, 1), 8)),
        F32x4DemoteF64x2Zero => {
            let a = vec_operand(operands, 0);
            // The spec's demote turns a `NaN` into the canonical `NaN`.
            let lanes: Vec<f32> = (0..2)
                .map(|index| {
                    let value = f64::read(&a, index);
                    if value.is_nan() { f32::NAN } else { value as f32 }
                })
                .collect();
            float_result::<f32>(bytes_of(&lanes), true)
        }
        F64x2PromoteLowF32x4 => {
            let a = vec_operand(operands, 0);
            let lanes = vec![f64::from(f32::read(&a, 0)), f64::from(f32::read(&a, 1))];
            float::<f64>(bytes_of(&lanes))
        }
        I32x4TruncSatF32x4S => int_result::<i32>(cast1::<f32, i32>(&vec_operand(operands, 0), |x| x as i32)),
        I32x4TruncSatF32x4U => int_result::<u32>(cast1::<f32, u32>(&vec_operand(operands, 0), |x| x as u32)),
        I32x4TruncSatF64x2SZero => {
            let a = vec_operand(operands, 0);
            int_result::<i32>(bytes_of(&[f64::read(&a, 0) as i32, f64::read(&a, 1) as i32, 0, 0]))
        }
        I32x4TruncSatF64x2UZero => {
            let a = vec_operand(operands, 0);
            int_result::<u32>(bytes_of(&[f64::read(&a, 0) as u32, f64::read(&a, 1) as u32, 0, 0]))
        }
        F32x4ConvertI32x4S => int_result::<f32>(cast1::<i32, f32>(&vec_operand(operands, 0), |x| x as f32)),
        F32x4ConvertI32x4U => int_result::<f32>(cast1::<u32, f32>(&vec_operand(operands, 0), |x| x as f32)),
        F64x2ConvertLowI32x4S => {
            let a = vec_operand(operands, 0);
            int_result::<f64>(bytes_of(&[f64::from(i32::read(&a, 0)), f64::from(i32::read(&a, 1))]))
        }
        F64x2ConvertLowI32x4U => {
            let a = vec_operand(operands, 0);
            int_result::<f64>(bytes_of(&[f64::from(u32::read(&a, 0)), f64::from(u32::read(&a, 1))]))
        }

        // ── Lane access ─────────────────────────────────────────────────────
        I8x16ExtractLaneS(lane) => Expected::Scalar(WasmVal::I32(i32::from(i8::read(&vec_operand(operands, 0), usize::from(lane))))),
        I8x16ExtractLaneU(lane) => Expected::Scalar(WasmVal::I32(i32::from(u8::read(&vec_operand(operands, 0), usize::from(lane))))),
        I16x8ExtractLaneS(lane) => Expected::Scalar(WasmVal::I32(i32::from(i16::read(&vec_operand(operands, 0), usize::from(lane))))),
        I16x8ExtractLaneU(lane) => Expected::Scalar(WasmVal::I32(i32::from(u16::read(&vec_operand(operands, 0), usize::from(lane))))),
        I32x4ExtractLane(lane) => Expected::Scalar(WasmVal::I32(i32::read(&vec_operand(operands, 0), usize::from(lane)))),
        I64x2ExtractLane(lane) => Expected::Scalar(WasmVal::I64(i64::read(&vec_operand(operands, 0), usize::from(lane)))),
        F32x4ExtractLane(lane) => Expected::Scalar(WasmVal::F32(f32::read(&vec_operand(operands, 0), usize::from(lane)))),
        F64x2ExtractLane(lane) => Expected::Scalar(WasmVal::F64(f64::read(&vec_operand(operands, 0), usize::from(lane)))),
        I8x16ReplaceLane(lane) => {
            let mut bytes = vec_operand(operands, 0);
            u8::write(replace_byte(scalar_i32(operands, 1)), &mut bytes, usize::from(lane));
            int_result::<i8>(bytes)
        }
        I16x8ReplaceLane(lane) => {
            let mut bytes = vec_operand(operands, 0);
            u16::write(replace_half(scalar_i32(operands, 1)), &mut bytes, usize::from(lane));
            int_result::<i16>(bytes)
        }
        I32x4ReplaceLane(lane) => {
            let mut bytes = vec_operand(operands, 0);
            i32::write(scalar_i32(operands, 1), &mut bytes, usize::from(lane));
            int_result::<i32>(bytes)
        }
        I64x2ReplaceLane(lane) => {
            let mut bytes = vec_operand(operands, 0);
            i64::write(scalar_i64(operands, 1), &mut bytes, usize::from(lane));
            int_result::<i64>(bytes)
        }
        F32x4ReplaceLane(lane) => {
            let mut bytes = vec_operand(operands, 0);
            f32::write(scalar_f32(operands, 1), &mut bytes, usize::from(lane));
            int_result::<f32>(bytes)
        }
        F64x2ReplaceLane(lane) => {
            let mut bytes = vec_operand(operands, 0);
            f64::write(scalar_f64(operands, 1), &mut bytes, usize::from(lane));
            int_result::<f64>(bytes)
        }

        // ── Memory ──────────────────────────────────────────────────────────
        V128Load(_) => int_result::<u8>(memory_bytes(operands, op, 16).try_into().expect("16 bytes")),
        V128Load8x8S(_) => int_result::<i16>(bytes_of(&memory_bytes(operands, op, 8).iter().map(|&byte| i16::from(i8::from_ne_bytes([byte]))).collect::<Vec<_>>())),
        V128Load8x8U(_) => int_result::<u16>(bytes_of(&memory_bytes(operands, op, 8).iter().map(|&byte| u16::from(byte)).collect::<Vec<_>>())),
        V128Load16x4S(_) => int_result::<i32>(bytes_of(&memory_u16(operands, op, 4).iter().map(|&half| i32::from(i16::from_le_bytes(half.to_le_bytes()))).collect::<Vec<_>>())),
        V128Load16x4U(_) => int_result::<u32>(bytes_of(&memory_u16(operands, op, 4).iter().map(|&half| u32::from(half)).collect::<Vec<_>>())),
        V128Load32x2S(_) => int_result::<i64>(bytes_of(&memory_u32(operands, op, 2).iter().map(|&word| i64::from(i32::from_le_bytes(word.to_le_bytes()))).collect::<Vec<_>>())),
        V128Load32x2U(_) => int_result::<u64>(bytes_of(&memory_u32(operands, op, 2).iter().map(|&word| u64::from(word)).collect::<Vec<_>>())),
        V128Load8Splat(_) => int_result::<u8>(packed(&memory_bytes(operands, op, 1))),
        V128Load16Splat(_) => int_result::<u16>(packed(&memory_u16(operands, op, 1))),
        V128Load32Splat(_) => int_result::<u32>(packed(&memory_u32(operands, op, 1))),
        V128Load64Splat(_) => int_result::<u64>(packed(&memory_u64(operands, op, 1))),
        V128Load32Zero(_) => int_result::<u32>(bytes_of(&[memory_u32(operands, op, 1)[0], 0, 0, 0])),
        V128Load64Zero(_) => int_result::<u64>(bytes_of(&[memory_u64(operands, op, 1)[0], 0])),
        V128Store(_) => Expected::Stored(vec_operand(operands, 1).to_vec()),
        V128Load8Lane(_, lane) => {
            let mut bytes = vec_operand(operands, 1);
            let value = memory_bytes(operands, op, 1)[0];
            u8::write(value, &mut bytes, usize::from(lane));
            int_result::<i8>(bytes)
        }
        V128Load16Lane(_, lane) => {
            let mut bytes = vec_operand(operands, 1);
            let value = memory_u16(operands, op, 1)[0];
            u16::write(value, &mut bytes, usize::from(lane));
            int_result::<i16>(bytes)
        }
        V128Load32Lane(_, lane) => {
            let mut bytes = vec_operand(operands, 1);
            let value = memory_u32(operands, op, 1)[0];
            u32::write(value, &mut bytes, usize::from(lane));
            int_result::<i32>(bytes)
        }
        V128Load64Lane(_, lane) => {
            let mut bytes = vec_operand(operands, 1);
            let value = memory_u64(operands, op, 1)[0];
            u64::write(value, &mut bytes, usize::from(lane));
            int_result::<i64>(bytes)
        }
        V128Store8Lane(_, lane) => Expected::Stored(vec![u8::read(&vec_operand(operands, 1), usize::from(lane))]),
        V128Store16Lane(_, lane) => Expected::Stored(u16::read(&vec_operand(operands, 1), usize::from(lane)).to_le_bytes().to_vec()),
        V128Store32Lane(_, lane) => Expected::Stored(u32::read(&vec_operand(operands, 1), usize::from(lane)).to_le_bytes().to_vec()),
        V128Store64Lane(_, lane) => Expected::Stored(u64::read(&vec_operand(operands, 1), usize::from(lane)).to_le_bytes().to_vec()),
    }
}

/// The low byte of an `i32` (an `i8x16` lane argument).
fn replace_byte(value: i32) -> u8 {
    u8::try_from(u32::from_le_bytes(value.to_le_bytes()) & 0xff).expect("low byte")
}

/// The low half of an `i32` (an `i16x8` lane argument).
fn replace_half(value: i32) -> u16 {
    u16::try_from(u32::from_le_bytes(value.to_le_bytes()) & 0xffff).expect("low half")
}

/// The `i16` values of `count` lanes read from memory as pairs of bytes.
fn memory_u16(operands: &[Operand], op: &SimdOp, count: usize) -> Vec<u16> {
    memory_bytes(operands, op, count * 2).as_chunks::<2>().0.iter().map(|pair| u16::from_le_bytes(*pair)).collect()
}

/// The `u32` values of `count` lanes read from memory.
fn memory_u32(operands: &[Operand], op: &SimdOp, count: usize) -> Vec<u32> {
    memory_bytes(operands, op, count * 4).as_chunks::<4>().0.iter().map(|word| u32::from_le_bytes(*word)).collect()
}

/// The `u64` values of `count` lanes read from memory.
fn memory_u64(operands: &[Operand], op: &SimdOp, count: usize) -> Vec<u64> {
    memory_bytes(operands, op, count * 8).as_chunks::<8>().0.iter().map(|word| u64::from_le_bytes(*word)).collect()
}

/// `narrow_i16x8_s`/`narrow_i32x4_s`: both operands' lanes saturated into the narrower type.
fn narrow_to_i8<T: Lane>(operands: &[Operand], sat: impl Fn(T) -> i8) -> Expected {
    let a = vec_operand(operands, 0);
    let b = vec_operand(operands, 1);
    let count = 16 / T::SIZE;
    let mut lanes = Vec::with_capacity(16);
    lanes.extend((0..count).map(|index| sat(T::read(&a, index))));
    lanes.extend((0..count).map(|index| sat(T::read(&b, index))));
    int_result::<i8>(bytes_of(&lanes))
}

/// `narrow_i16x8_u`.
fn narrow_to_u8(operands: &[Operand]) -> Expected {
    let a = vec_operand(operands, 0);
    let b = vec_operand(operands, 1);
    let mut lanes = Vec::with_capacity(16);
    lanes.extend((0..8).map(|index| sat_u8(i16::read(&a, index))));
    lanes.extend((0..8).map(|index| sat_u8(i16::read(&b, index))));
    int_result::<i8>(bytes_of(&lanes))
}

/// `narrow_i32x4_s`.
fn narrow_to_i16(operands: &[Operand]) -> Expected {
    let a = vec_operand(operands, 0);
    let b = vec_operand(operands, 1);
    let mut lanes = Vec::with_capacity(8);
    lanes.extend((0..4).map(|index| sat_i16(i32::read(&a, index))));
    lanes.extend((0..4).map(|index| sat_i16(i32::read(&b, index))));
    int_result::<i16>(bytes_of(&lanes))
}

/// `narrow_i32x4_u`.
fn narrow_to_u16(operands: &[Operand]) -> Expected {
    let a = vec_operand(operands, 0);
    let b = vec_operand(operands, 1);
    let mut lanes = Vec::with_capacity(8);
    lanes.extend((0..4).map(|index| sat_u16(i32::read(&a, index))));
    lanes.extend((0..4).map(|index| sat_u16(i32::read(&b, index))));
    int_result::<i16>(bytes_of(&lanes))
}

/// `extend_low_*`/`extend_high_*`: the low or high half's lanes widened. `T`'s lanes are
/// exactly half of `U`'s, so the high half starts at the result's lane count.
fn extend<T: Lane + Into<U>, U: Widen>(operands: &[Operand], high: bool) -> Expected {
    let a = vec_operand(operands, 0);
    let count = 16 / U::SIZE;
    let start = if high { count } else { 0 };
    let lanes = (0..count).map(|index| U::from_lane(T::read(&a, start + index))).collect::<Vec<_>>();
    int_result::<U>(bytes_of(&lanes))
}

/// `extmul_low_*`/`extmul_high_*`: the low or high half's lanes widened and multiplied.
fn extmul<T: Lane + Into<U>, U: Widen>(operands: &[Operand], high: bool) -> Expected {
    let a = vec_operand(operands, 0);
    let b = vec_operand(operands, 1);
    let count = 16 / U::SIZE;
    let start = if high { count } else { 0 };
    let lanes = (0..count)
        .map(|index| U::multiply(U::from_lane(T::read(&a, start + index)), U::from_lane(T::read(&b, start + index))))
        .collect::<Vec<_>>();
    int_result::<U>(bytes_of(&lanes))
}

/// `extadd_pairwise_*`: each result lane is the sum of a pair of widened lanes.
fn add_pairwise<T: Lane + Into<U>, U: Widen>(operands: &[Operand]) -> Expected {
    let a = vec_operand(operands, 0);
    let count = 16 / U::SIZE;
    let lanes = (0..count)
        .map(|index| U::add(U::from_lane(T::read(&a, 2 * index)), U::from_lane(T::read(&a, 2 * index + 1))))
        .collect::<Vec<_>>();
    int_result::<U>(bytes_of(&lanes))
}

/// A widening lane: how a narrower lane becomes it.
trait Widen: Lane {
    /// This lane's value from a narrower lane's widened value.
    fn from_lane<T>(lane: T) -> Self
    where
        T: Lane + Into<Self>,
        Self: Sized;

    /// The sum of two lanes (exact for these widths).
    fn add(x: Self, y: Self) -> Self;

    /// The product of two lanes (exact for these widths).
    fn multiply(x: Self, y: Self) -> Self;
}

/// Implements [`Widen`] for the widened types; the `Into` bound carries the sign.
macro_rules! widen_impl {
    ($($ty:ty),*) => {$(
        impl Widen for $ty {
            fn from_lane<T>(lane: T) -> Self
            where
                T: Lane + Into<Self>,
            {
                lane.into()
            }

            fn add(x: Self, y: Self) -> Self {
                x + y
            }

            fn multiply(x: Self, y: Self) -> Self {
                x * y
            }
        }
    )*};
}

widen_impl!(i16, u16, i32, u32, i64, u64);

/// Whether `x` and `y` are both zeros, and one of them is negative.
fn f32_min(x: f32, y: f32) -> f32 {
    if x.is_nan() || y.is_nan() {
        f32::NAN
    } else if x == 0.0 && y == 0.0 {
        if x.is_sign_negative() || y.is_sign_negative() { -0.0 } else { 0.0 }
    } else if x < y {
        x
    } else {
        y
    }
}

/// The same as [`f32_min`] for `f64`.
fn f64_min(x: f64, y: f64) -> f64 {
    if x.is_nan() || y.is_nan() {
        f64::NAN
    } else if x == 0.0 && y == 0.0 {
        if x.is_sign_negative() || y.is_sign_negative() { -0.0 } else { 0.0 }
    } else if x < y {
        x
    } else {
        y
    }
}

/// The maximum of `x` and `y`, `NaN` propagated and `-0 < +0`.
fn f32_max(x: f32, y: f32) -> f32 {
    if x.is_nan() || y.is_nan() {
        f32::NAN
    } else if x == 0.0 && y == 0.0 {
        if x.is_sign_positive() || y.is_sign_positive() { 0.0 } else { -0.0 }
    } else if x > y {
        x
    } else {
        y
    }
}

/// The same as [`f32_max`] for `f64`.
fn f64_max(x: f64, y: f64) -> f64 {
    if x.is_nan() || y.is_nan() {
        f64::NAN
    } else if x == 0.0 && y == 0.0 {
        if x.is_sign_positive() || y.is_sign_positive() { 0.0 } else { -0.0 }
    } else if x > y {
        x
    } else {
        y
    }
}

/// The lanes of `clear_sign`/`flip_sign`/`pmin`/`pmax`: bit operations on the top byte.
fn mask_lanes(a: &[u8; 16], width: usize, map: impl Fn(u8) -> u8) -> [u8; 16] {
    let mut bytes = *a;
    for lane in 0..(16 / width) {
        bytes[(lane + 1) * width - 1] = map(bytes[(lane + 1) * width - 1]);
    }
    bytes
}

/// `f32x4.abs`/`f64x2.abs`.
fn clear_sign(a: &[u8; 16], width: usize) -> [u8; 16] {
    mask_lanes(a, width, |top| top & 0x7f)
}

/// `f32x4.neg`/`f64x2.neg`.
fn flip_sign(a: &[u8; 16], width: usize) -> [u8; 16] {
    mask_lanes(a, width, |top| top ^ 0x80)
}

/// `f32x4.pmin`/`f64x2.pmin`: `b < a ? b : a`, so a `NaN` operand is returned unchanged.
fn pmin(a: &[u8; 16], b: &[u8; 16], width: usize) -> [u8; 16] {
    let mut bytes = *a;
    for lane in 0..(16 / width) {
        let start = lane * width;
        let (x, y) = (&a[start..start + width], &b[start..start + width]);
        let less = if width == 4 {
            f32::from_le_bytes(y.try_into().expect("lane")) < f32::from_le_bytes(x.try_into().expect("lane"))
        } else {
            f64::from_le_bytes(y.try_into().expect("lane")) < f64::from_le_bytes(x.try_into().expect("lane"))
        };
        if less {
            bytes[start..start + width].copy_from_slice(y);
        }
    }
    bytes
}

/// `f32x4.pmax`/`f64x2.pmax`: `a < b ? b : a`.
fn pmax(a: &[u8; 16], b: &[u8; 16], width: usize) -> [u8; 16] {
    let mut bytes = *a;
    for lane in 0..(16 / width) {
        let start = lane * width;
        let (x, y) = (&a[start..start + width], &b[start..start + width]);
        let less = if width == 4 {
            f32::from_le_bytes(x.try_into().expect("lane")) < f32::from_le_bytes(y.try_into().expect("lane"))
        } else {
            f64::from_le_bytes(x.try_into().expect("lane")) < f64::from_le_bytes(y.try_into().expect("lane"))
        };
        if less {
            bytes[start..start + width].copy_from_slice(y);
        }
    }
    bytes
}

// Float-to-integer conversions use `as`: it is the round-toward-zero saturating conversion
// the spec's `trunc_sat` (and `NaN` to zero) requires, and no typed API exists for it.

// ─────────────────────────────────────────────────────────────────────────────
// Modules under test
// ─────────────────────────────────────────────────────────────────────────────

/// Builds and instantiates the module exercising `op`: `run(address...) -> result`.
///
/// Every `v128` operand becomes an `i32` address the host fills in; a `v128` result is stored
/// at [`OUT`], and scalar results are returned.
fn module_for(op: SimdOp) -> Result<Instance, WasmError> {
    let mut module = ModuleBuilder::new();
    module.memory(1, Some(1));
    let (params, results) = op.signature();
    let fn_params: Vec<ValType> = params
        .iter()
        .map(|&ty| if ty == ValType::V128 { ValType::I32 } else { ty })
        .collect();
    let returns_vector = results.first() == Some(&ValType::V128);
    let fn_results: Vec<ValType> = if returns_vector { Vec::new() } else { results.to_vec() };
    let index = module.func(&fn_params, &fn_results, |f: &mut FuncBuilder| {
        for (position, &ty) in params.iter().enumerate() {
            f.local_get(u32::try_from(position).expect("few operands"));
            if ty == ValType::V128 {
                f.op(Op::Simd(SimdOp::V128Load(MemArg { align: 4, offset: 0 })));
            }
        }
        f.op(Op::Simd(op));
        if returns_vector {
            let slot = f.local(ValType::V128);
            f.local_set(slot);
            f.i32_const(OUT);
            f.local_get(slot);
            f.op(Op::Simd(SimdOp::V128Store(MemArg { align: 4, offset: 0 })));
        }
    });
    module.export_func("run", index);
    module.export_memory("mem", 0);
    let compiled = Engine::new().compile(&module.build())?;
    Instance::new(&compiled, &Imports::new())
}

// ─────────────────────────────────────────────────────────────────────────────
// Harness
// ─────────────────────────────────────────────────────────────────────────────

/// How many failures a run reports before it stops collecting.
const MAX_FAILURES: usize = 200;

/// Runs instructions under test, caching their modules and collecting failures.
struct Harness {
    modules: HashMap<SimdOp, Option<Instance>>,
    failures: Vec<String>,
    /// The memory background, written before every memory instruction.
    pattern: Vec<u8>,
}

impl Harness {
    /// A harness with the page-wide memory background.
    fn new() -> Self {
        Self {
            modules: HashMap::new(),
            failures: Vec::new(),
            pattern: (0..PAGE).map(mem_byte).collect(),
        }
    }

    /// The instance exercising `op`, compiled on first use.
    fn instance(&mut self, op: SimdOp) -> Option<Instance> {
        if let Some(cached) = self.modules.get(&op) {
            return cached.clone();
        }
        let built = match module_for(op) {
            Ok(instance) => Some(instance),
            Err(error) => {
                self.fail(format!("{}: cannot compile or instantiate: {error}", op.name()));
                None
            }
        };
        self.modules.insert(op, built.clone());
        built
    }

    /// Records a failure, up to [`MAX_FAILURES`].
    fn fail(&mut self, message: String) {
        if self.failures.len() < MAX_FAILURES {
            self.failures.push(message);
        }
    }

    /// Runs `op` on `operands` and compares against the reference.
    ///
    /// The reference is computed first, so a hole in it surfaces as a `panic!` even while a
    /// backend cannot compile the module yet.
    fn check(&mut self, op: SimdOp, operands: &[Operand]) {
        let expected = reference(&op, operands);
        let Some(instance) = self.instance(op) else { return };
        let memory = instance.memory("mem").expect("the module exports its memory");
        if op.access_width().is_some() {
            memory.borrow_mut().as_mut_slice().copy_from_slice(&self.pattern);
        }
        let mut args = Vec::new();
        let mut slot = 0i32;
        for (operand, &ty) in operands.iter().zip(op.signature().0) {
            match *operand {
                Operand::Vec(bytes) => {
                    assert_eq!(ty, ValType::V128, "{}: operand type", op.name());
                    let address = IN + 16 * slot;
                    memory.borrow_mut().write(usize::try_from(address).expect("address"), &bytes).expect("inside the page");
                    args.push(WasmVal::I32(address));
                    slot += 1;
                }
                Operand::Scalar(value) => {
                    assert_eq!(ty, value.val_type(), "{}: operand type", op.name());
                    args.push(value);
                }
            }
        }
        let before = op.is_store().then(|| memory.borrow().as_slice().to_vec());
        let result = instance.call("run", &args);
        let failure = match expected {
            Expected::Int { lane, bytes } => call_error(result).unwrap_or_else(|| {
                let out = out_bytes(&memory);
                if out == bytes {
                    String::new()
                } else {
                    format!("expected {} got {}", show_lanes(&bytes, lane), show_lanes(&out, lane))
                }
            }),
            Expected::Float { lane, lanes } => call_error(result).unwrap_or_else(|| {
                let out = out_bytes(&memory);
                let mut failure = String::new();
                for (index, expect) in lanes.iter().enumerate() {
                    // A lane is 4 or 8 bytes; zero-extend it to compare with the 64-bit pattern.
                    let mut word = [0; 8];
                    word[..lane].copy_from_slice(&out[index * lane..][..lane]);
                    let actual = u64::from_le_bytes(word);
                    if (actual ^ expect.bits) & expect.mask != 0 {
                        let want = if expect.mask == u64::MAX {
                            format!("0x{:x}", expect.bits)
                        } else {
                            "a NaN".to_owned()
                        };
                        failure = format!("expected {want} in lane {index}, got {}", show_lanes(&out, lane));
                        break;
                    }
                }
                failure
            }),
            Expected::Scalar(want) => match result {
                Ok(values) if values.len() == 1 && scalar_bits(values[0]) == scalar_bits(want) => String::new(),
                Ok(values) => format!("expected {want:?}, got {values:?}"),
                Err(error) => format!("trapped: {error}"),
            },
            Expected::Stored(bytes) => call_error(result).unwrap_or_else(|| {
                let address = usize::try_from(effective_address(operands, &op)).expect("address");
                let mut want = before.expect("snapshot");
                want[address..address + bytes.len()].copy_from_slice(&bytes);
                let after = memory.borrow().as_slice().to_vec();
                if after == want {
                    String::new()
                } else {
                    format!(
                        "expected bytes {} at {address:#x}, got {}",
                        hex(&bytes),
                        hex(&after[address..address + bytes.len()])
                    )
                }
            }),
        };
        if !failure.is_empty() {
            let operands = operands.iter().map(show_operand).collect::<Vec<_>>().join(", ");
            self.fail(format!("{} [{}]: {failure}", op.name(), operands));
        }
    }

    /// Runs `op` on `operands`, expecting a trap with `code`.
    fn check_trap(&mut self, op: SimdOp, operands: &[Operand], code: TrapCode) {
        let Some(instance) = self.instance(op) else { return };
        let memory = instance.memory("mem").expect("the module exports its memory");
        memory.borrow_mut().as_mut_slice().copy_from_slice(&self.pattern);
        let mut args = Vec::new();
        let mut slot = 0i32;
        for (operand, _) in operands.iter().zip(op.signature().0) {
            match *operand {
                Operand::Vec(bytes) => {
                    let address = IN + 16 * slot;
                    memory.borrow_mut().write(usize::try_from(address).expect("address"), &bytes).expect("inside the page");
                    args.push(WasmVal::I32(address));
                    slot += 1;
                }
                Operand::Scalar(value) => args.push(value),
            }
        }
        let failure = match instance.call("run", &args) {
            Err(WasmError::Trap(trap)) if trap.code == code => String::new(),
            Err(error) => format!("expected a {code} trap, got `{error}`"),
            Ok(values) => format!("expected a {code} trap, returned {values:?}"),
        };
        if !failure.is_empty() {
            let operands = operands.iter().map(show_operand).collect::<Vec<_>>().join(", ");
            self.fail(format!("{} [{}]: {failure}", op.name(), operands));
        }
    }

    /// Fails the test with every collected failure.
    fn finish(self) {
        if self.failures.is_empty() {
            return;
        }
        let total = self.failures.len();
        let mut shown = String::new();
        for failure in self.failures.iter().take(24) {
            shown.push_str("\n  ");
            shown.push_str(failure);
        }
        panic!("{total} SIMD check(s) failed:{shown}");
    }
}

/// The 16 bytes stored at [`OUT`].
fn out_bytes(memory: &Rc<RefCell<LinearMemory>>) -> [u8; 16] {
    let memory = memory.borrow();
    memory.read(usize::try_from(OUT).expect("address"), 16).expect("inside the page").try_into().expect("16 bytes")
}

/// The trap message of a call that failed, or `None` when the call returned.
fn call_error(result: Result<Vec<WasmVal>, WasmError>) -> Option<String> {
    match result {
        Ok(_) => None,
        Err(error) => Some(format!("trapped: {error}")),
    }
}

/// A scalar's value for bit-exact comparison.
fn scalar_bits(value: WasmVal) -> (ValType, u128) {
    (value.val_type(), value.to_bits())
}

/// A lane listing of `bytes`.
fn show_lanes(bytes: &[u8], lane: usize) -> String {
    let lanes = bytes
        .chunks_exact(lane)
        .map(|lane_bytes| {
            let mut bits = [0u8; 8];
            bits[..lane].copy_from_slice(lane_bytes);
            if lane == 4 {
                format!("{:08x}", u32::from_le_bytes(bits[..4].try_into().expect("4 bytes")))
            } else {
                format!("{:016x}", u64::from_le_bytes(bits))
            }
        })
        .collect::<Vec<_>>();
    format!("[{}]", lanes.join(" "))
}

/// Hex bytes.
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect::<Vec<_>>().join(" ")
}

/// An operand for a failure message.
fn show_operand(operand: &Operand) -> String {
    match operand {
        Operand::Vec(bytes) => format!("v128[{}]", hex(bytes)),
        Operand::Scalar(value) => format!("{value:?}"),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Samples
// ─────────────────────────────────────────────────────────────────────────────

/// The sample vectors used as `v128` operands: lane boundaries, `NaN` payloads, signed
/// zeros, infinities and the saturation and shift-count edges of every lane width.
fn samples() -> Vec<[u8; 16]> {
    vec![
        [0; 16],
        [0xff; 16],
        std::array::from_fn(|index| u8::try_from(index).expect("byte")),
        std::array::from_fn(|index| u8::try_from(index * 2 + 1).expect("byte")),
        packed(&[0u8, 1, 0xff, 0x7f, 0x80, 2, 0xfe, 0x55, 0xaa, 0x10, 0xf0, 0x0f, 0x33, 0xcc, 0x01, 0x80]),
        packed(&[0x80u8, 0xff, 0x00, 0x01, 0x7f, 0x81, 0x40, 0xc0, 0x8f, 0x70, 0x12, 0xed, 0x03, 0xfc, 0x64, 0x9c]),
        packed(&[0i8, 1, -1, 127, -128, 2, -2, 64, -64, 85, -86, 15, -16, -127, 126, 3]),
        packed(&[0u16, 1, 0xffff, 0x7fff, 0x8000, 2, 0xfffe, 0x1234]),
        packed(&[-32768i16, 32767, -1, 1, 127, 128, -128, -129]),
        packed(&[0u32, 1, 0xffff_ffff, 0x7fff_ffff, 0x8000_0000, 0x00ff_00ff]),
        packed(&[-1i32, 0, 1, i32::MIN, i32::MAX, 0x0001_0000]),
        packed(&[0u64, u64::MAX, 0x8000_0000_0000_0000, 0x0000_0001_0000_0000]),
        packed(&[i64::MIN, i64::MAX]),
        packed(&[0.0f32, -0.0, 1.0, -1.0]),
        packed(&[f32::INFINITY, f32::NEG_INFINITY, f32::NAN, -f32::NAN]),
        packed(&[f32::from_bits(0x7fa0_0000), f32::from_bits(0xffc0_1234), f32::from_bits(0x0000_0001), f32::from_bits(0x807f_ffff)]),
        packed(&[f32::MIN_POSITIVE, f32::MAX, 0.5, 1.5]),
        packed(&[16_777_216.0f32, -16_777_216.0, 8_388_608.5, 2_147_483_648.0]),
        packed(&[4_294_967_295.0f32, -2_147_483_649.0, 4_294_967_296.0, -0.5]),
        packed(&[0.0f64, -0.0]),
        packed(&[1.0f64, -1.0]),
        packed(&[f64::INFINITY, f64::NEG_INFINITY]),
        packed(&[f64::NAN, -f64::NAN]),
        packed(&[f64::from_bits(0x7ff4_0000_0000_0000), f64::from_bits(0xfff8_0000_0000_0001)]),
        packed(&[f64::MIN_POSITIVE, f64::MAX]),
        packed(&[0.5f64, 2.5]),
        packed(&[2_147_483_648.0f64, 4_294_967_296.0]),
        packed(&[127.5f64, -128.5]),
    ]
}

/// The `i32` scalars: splat sources, shift counts and lane arguments.
fn i32_scalars() -> Vec<i32> {
    vec![0, 1, -1, 2, 3, 7, -8, 15, 16, 31, 32, 33, 63, 64, 65, 127, 128, 255, 256, 0x1234, -32768, i32::MIN, i32::MAX]
}

/// The `i64` scalars.
fn i64_scalars() -> Vec<i64> {
    vec![0, 1, -1, 2, 7, -8, 31, 32, 63, 64, 65, 0x1234_5678, i64::MIN, i64::MAX]
}

/// The `f32` scalars.
fn f32_scalars() -> Vec<f32> {
    vec![0.0, -0.0, 1.0, -1.0, 0.5, f32::INFINITY, f32::NEG_INFINITY, f32::NAN, -f32::NAN, f32::MIN_POSITIVE, f32::MAX, -3.5]
}

/// The `f64` scalars.
fn f64_scalars() -> Vec<f64> {
    vec![0.0, -0.0, 1.0, -1.0, 0.5, f64::INFINITY, f64::NEG_INFINITY, f64::NAN, -f64::NAN, f64::MIN_POSITIVE, f64::MAX, -3.5]
}

/// The candidate operands for a parameter of type `ty`.
fn candidates(ty: ValType, vectors: &[[u8; 16]]) -> Vec<Operand> {
    match ty {
        ValType::V128 => vectors.iter().map(|&bytes| Operand::Vec(bytes)).collect(),
        ValType::I32 => i32_scalars().into_iter().map(|v| Operand::Scalar(WasmVal::I32(v))).collect(),
        ValType::I64 => i64_scalars().into_iter().map(|v| Operand::Scalar(WasmVal::I64(v))).collect(),
        ValType::F32 => f32_scalars().into_iter().map(|v| Operand::Scalar(WasmVal::F32(v))).collect(),
        ValType::F64 => f64_scalars().into_iter().map(|v| Operand::Scalar(WasmVal::F64(v))).collect(),
        other => panic!("no samples for {other}"),
    }
}

/// How many operand combinations one instruction gets.
const MAX_CASES: usize = 1500;

/// Every combination of the per-parameter candidate operands, capped at [`MAX_CASES`].
fn combinations(lists: &mut [Vec<Operand>]) -> Vec<Vec<Operand>> {
    let mut count = lists.iter().map(Vec::len).product::<usize>();
    while count > MAX_CASES {
        for list in lists.iter_mut() {
            if list.len() > 1 {
                list.truncate(list.len().div_ceil(2));
            }
        }
        count = lists.iter().map(Vec::len).product();
    }
    let mut out = vec![Vec::new()];
    for list in lists.iter() {
        let mut next = Vec::new();
        for prefix in &out {
            for item in list {
                let mut combination = prefix.clone();
                combination.push(*item);
                next.push(combination);
            }
        }
        out = next;
    }
    out
}

/// The `(align, offset)` immediates a memory instruction is exercised with.
fn memargs(width: u32) -> Vec<(u32, u32)> {
    let natural = width.ilog2();
    vec![(natural, 0), (0, 0), (natural, 1), (0, 3), (natural, 7), (0, 7)]
}

/// Every `(instruction, operands)` case exercising `sub`.
fn cases(sub: u32) -> Vec<(SimdOp, Vec<Operand>)> {
    let Some(shape) = SimdOp::immediates(sub) else { return Vec::new() };
    let vectors = samples();
    match shape {
        SimdImm::None => {
            let Some(op) = SimdOp::from_plain_opcode(sub) else { return Vec::new() };
            let params = op.signature().0;
            let v128_count = params.iter().filter(|&&ty| ty == ValType::V128).count();
            let list = if v128_count > 1 { 12 } else { vectors.len() };
            let mut lists: Vec<Vec<Operand>> = params.iter().map(|&ty| {
                if ty == ValType::V128 { candidates(ty, &vectors[..list]) } else { candidates(ty, &vectors) }
            }).collect();
            combinations(&mut lists).into_iter().map(|operands| (op, operands)).collect()
        }
        SimdImm::MemArg => {
            let Some(width) = SimdOp::from_mem_opcode(sub, MemArg::default()).and_then(|op| op.access_width()) else {
                return Vec::new();
            };
            let mut out = Vec::new();
            for (align, offset) in memargs(width) {
                let Some(op) = SimdOp::from_mem_opcode(sub, MemArg { align, offset }) else { continue };
                for &address in ADDRESSES {
                    assert!(address >= LOWEST_MEMORY_ADDRESS, "memory addresses stay clear of the operand slots");
                    if op.is_store() {
                        for vector in vectors.iter().take(6) {
                            out.push((op, vec![Operand::Scalar(WasmVal::I32(address)), Operand::Vec(*vector)]));
                        }
                    } else {
                        out.push((op, vec![Operand::Scalar(WasmVal::I32(address))]));
                    }
                }
            }
            out
        }
        SimdImm::Lane => {
            let Some(count) = SimdOp::from_lane_opcode(sub, 0).and_then(|op| op.lane_count()) else { return Vec::new() };
            let mut out = Vec::new();
            for lane in 0..count {
                let Some(op) = SimdOp::from_lane_opcode(sub, lane) else { continue };
                let params = op.signature().0;
                let mut lists: Vec<Vec<Operand>> = params.iter().map(|&ty| candidates(ty, &vectors)).collect();
                for operands in combinations(&mut lists) {
                    out.push((op, operands));
                }
            }
            out
        }
        SimdImm::MemArgLane => {
            let Some(width) = SimdOp::from_mem_lane_opcode(sub, MemArg::default(), 0).and_then(|op| op.access_width()) else {
                return Vec::new();
            };
            let Some(count) = SimdOp::from_mem_lane_opcode(sub, MemArg::default(), 0).and_then(|op| op.lane_count()) else {
                return Vec::new();
            };
            let mut out = Vec::new();
            for (align, offset) in memargs(width).into_iter().take(4) {
                for lane in 0..count {
                    let Some(op) = SimdOp::from_mem_lane_opcode(sub, MemArg { align, offset }, lane) else { continue };
                    for &address in ADDRESSES {
                        let mut lists = vec![vec![Operand::Scalar(WasmVal::I32(address))]];
                        lists.extend(op.signature().0.iter().skip(1).map(|&ty| candidates(ty, &vectors[..6])));
                        for operands in combinations(&mut lists) {
                            out.push((op, operands));
                        }
                    }
                }
            }
            out
        }
        SimdImm::Bytes16 => {
            if sub == 12 {
                vectors.iter().map(|&bytes| (SimdOp::V128Const(bytes), Vec::new())).collect()
            } else {
                let shuffles: [[u8; 16]; 6] = [
                    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
                    [16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31],
                    [31, 30, 29, 28, 27, 26, 25, 24, 23, 22, 21, 20, 19, 18, 17, 16],
                    [0, 16, 1, 17, 2, 18, 3, 19, 4, 20, 5, 21, 6, 22, 7, 23],
                    [15, 31, 14, 30, 13, 29, 12, 28, 11, 27, 10, 26, 9, 25, 8, 24],
                    [0, 31, 1, 30, 2, 29, 3, 28, 4, 27, 5, 26, 6, 25, 7, 24],
                ];
                let mut out = Vec::new();
                for lanes in shuffles {
                    let op = SimdOp::I8x16Shuffle(lanes);
                    let mut lists = vec![
                        vectors.iter().take(12).map(|&bytes| Operand::Vec(bytes)).collect(),
                        vectors.iter().take(12).map(|&bytes| Operand::Vec(bytes)).collect(),
                    ];
                    for operands in combinations(&mut lists) {
                        out.push((op, operands));
                    }
                }
                out
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

/// Every instruction of the table, with the cases that exercise it.
fn every_instruction() -> Vec<(SimdOp, Vec<Vec<Operand>>)> {
    let mut instructions: Vec<(SimdOp, Vec<Vec<Operand>>)> = Vec::new();
    let mut sub_opcodes = 0;
    for sub in 0..=255u32 {
        if SimdOp::immediates(sub).is_none() {
            assert!(SimdOp::from_plain_opcode(sub).is_none(), "sub-opcode {sub} is half-known");
            continue;
        }
        sub_opcodes += 1;
        let cases = cases(sub);
        assert!(!cases.is_empty(), "sub-opcode {sub} has no cases");
        for (op, operands) in cases {
            match instructions.iter_mut().find(|(known, _)| *known == op) {
                Some((_, known)) => known.push(operands),
                None => instructions.push((op, vec![operands])),
            }
        }
    }
    // The fixed-width SIMD feature has 236 instructions; the sub-opcode gaps are reserved.
    assert_eq!(sub_opcodes, 236, "the table holds 236 instructions");
    instructions
}

/// The module that runs `op` [`REPEATS`] times on fresh operands while more `v128` values
/// stay live than either backend has FP/SIMD registers, dropping every result.
fn pressure_module(op: SimdOp) -> Vec<u8> {
    /// More live vectors than the allocatable FP/SIMD registers of either backend.
    const LIVE: usize = 24;
    /// Enough runs that one leaked temporary per run exhausts any register pool.
    const REPEATS: usize = 40;
    let mut module = ModuleBuilder::new();
    module.memory(1, Some(1));
    let (params, results) = op.signature();
    let index = module.func(&[], &[], |f: &mut FuncBuilder| {
        for live in 0..LIVE {
            f.op(Op::Simd(SimdOp::V128Const([u8::try_from(live).expect("few"); 16])));
        }
        for _ in 0..REPEATS {
            for &ty in params {
                match ty {
                    ValType::V128 => f.op(Op::Simd(SimdOp::V128Const([7; 16]))),
                    ValType::I64 => f.i64_const(3),
                    ValType::F32 => f.f32_const(1.5),
                    ValType::F64 => f.f64_const(2.5),
                    _ => f.i32_const(LOWEST_MEMORY_ADDRESS),
                };
            }
            f.op(Op::Simd(op));
            for _ in results {
                f.op(Op::Drop);
            }
        }
        for _ in 0..LIVE {
            f.op(Op::Drop);
        }
    });
    module.export_func("run", index);
    module.build()
}

/// A leaked temporary register only shows once a function runs out of registers, which one
/// instruction per module never does: compile every instruction many times, under pressure,
/// for both backends.
#[test]
fn every_simd_instruction_compiles_repeatedly_under_register_pressure() {
    let x64 = ArchFeatures::X64(CpuFeatures { sse4_1: true, ..CpuFeatures::BASELINE });
    let targets = [(TargetArch::Arm64, ArchFeatures::Arm64), (TargetArch::X64, x64)];
    let mut failures = Vec::new();
    for (op, _) in every_instruction() {
        let bytes = pressure_module(op);
        for (arch, features) in targets {
            let outcome =
                std::panic::catch_unwind(|| Engine::new().compile_for(&bytes, arch, features).map(drop));
            match outcome {
                Ok(Ok(())) => {}
                Ok(Err(error)) => failures.push(format!("{} on {arch}: {error}", op.name())),
                Err(panic) => {
                    let message = panic
                        .downcast_ref::<String>()
                        .map(String::as_str)
                        .or_else(|| panic.downcast_ref::<&str>().copied())
                        .unwrap_or("panic");
                    failures.push(format!("{} on {arch}: panicked: {message}", op.name()));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{} failures:\n{}", failures.len(), failures.join("\n"));
}

/// Pushes the constant `value`.
fn push_const(f: &mut FuncBuilder, value: WasmVal) {
    match value {
        WasmVal::I32(v) => f.i32_const(v),
        WasmVal::I64(v) => f.i64_const(v),
        WasmVal::F32(v) => f.f32_const(v),
        WasmVal::F64(v) => f.f64_const(v),
        other => panic!("no constant for {other:?}"),
    };
}

/// An instruction must leave the locals it reads unchanged, also where a backend keeps them
/// in registers (x86-64 pins the hot locals of call-free functions): `run` copies its operands
/// into locals, applies `op` to them, then stores the `v128` locals at [`OUT`] and returns the
/// scalar ones.
#[test]
fn every_simd_instruction_preserves_its_local_operands() {
    let vectors = samples();
    let mut failures = Vec::new();
    for (op, _) in every_instruction() {
        let (params, results) = op.signature();
        let scalar = |ty: ValType| match ty {
            ValType::I64 => WasmVal::I64(3),
            ValType::F32 => WasmVal::F32(1.5),
            ValType::F64 => WasmVal::F64(-2.5),
            _ if op.memarg().is_some() => WasmVal::I32(LOWEST_MEMORY_ADDRESS),
            _ => WasmVal::I32(3),
        };
        let inputs: Vec<[u8; 16]> = (0..params.iter().filter(|&&ty| ty == ValType::V128).count())
            .map(|slot| vectors[4 + slot])
            .collect();
        let scalar_types: Vec<ValType> = params.iter().copied().filter(|&ty| ty != ValType::V128).collect();
        let mut module = ModuleBuilder::new();
        module.memory(1, Some(1));
        let index = module.func(&[], &scalar_types, |f: &mut FuncBuilder| {
            let locals: Vec<(ValType, u32)> = params.iter().map(|&ty| (ty, f.local(ty))).collect();
            let mut slot = 0;
            for &(ty, local) in &locals {
                if ty == ValType::V128 {
                    f.i32_const(IN + 16 * slot);
                    f.op(Op::Simd(SimdOp::V128Load(MemArg { align: 4, offset: 0 })));
                    slot += 1;
                } else {
                    push_const(f, scalar(ty));
                }
                f.local_set(local);
            }
            for &(_, local) in &locals {
                f.local_get(local);
            }
            f.op(Op::Simd(op));
            for _ in results {
                f.op(Op::Drop);
            }
            let mut slot = 0;
            for &(ty, local) in &locals {
                if ty == ValType::V128 {
                    f.i32_const(OUT + 16 * slot);
                    f.local_get(local);
                    f.op(Op::Simd(SimdOp::V128Store(MemArg { align: 4, offset: 0 })));
                    slot += 1;
                }
            }
            for &(ty, local) in &locals {
                if ty != ValType::V128 {
                    f.local_get(local);
                }
            }
        });
        module.export_func("run", index);
        module.export_memory("mem", 0);
        let instance = Engine::new()
            .compile(&module.build())
            .and_then(|compiled| Instance::new(&compiled, &Imports::new()))
            .unwrap_or_else(|error| panic!("{}: {error}", op.name()));
        let memory = instance.memory("mem").expect("memory export");
        for (slot, bytes) in inputs.iter().enumerate() {
            memory.borrow_mut().write(usize::try_from(IN).expect("address") + 16 * slot, bytes).expect("inside");
        }
        let returned = match instance.call("run", &[]) {
            Ok(values) => values,
            Err(error) => {
                failures.push(format!("{}: {error}", op.name()));
                continue;
            }
        };
        for (slot, bytes) in inputs.iter().enumerate() {
            let at = usize::try_from(OUT).expect("address") + 16 * slot;
            let after = memory.borrow().read(at, 16).expect("inside").to_vec();
            if after != bytes {
                failures.push(format!("{}: v128 operand {slot} changed to {}", op.name(), hex(&after)));
            }
        }
        let expected: Vec<(ValType, u128)> = scalar_types.iter().map(|&ty| scalar_bits(scalar(ty))).collect();
        let got: Vec<(ValType, u128)> = returned.into_iter().map(scalar_bits).collect();
        if got != expected {
            failures.push(format!("{}: scalar operands changed: {got:?}", op.name()));
        }
    }
    assert!(failures.is_empty(), "{} failures:\n{}", failures.len(), failures.join("\n"));
}

#[test]
fn every_simd_instruction_matches_the_reference() {
    let mut harness = Harness::new();
    let instructions = every_instruction();
    assert!(instructions.len() >= 236, "every instruction gets a module");
    for (op, cases) in instructions {
        for operands in cases {
            harness.check(op, &operands);
        }
    }
    harness.finish();
}

#[test]
fn memory_instructions_run_at_every_alignment_and_offset() {
    let mut harness = Harness::new();
    for sub in 0..=255u32 {
        for (op, operands) in cases(sub) {
            if op.access_width().is_some() {
                harness.check(op, &operands);
            }
        }
    }
    harness.finish();
}

#[test]
fn memory_instructions_trap_just_past_the_end_of_memory() {
    let mut harness = Harness::new();
    let page = i32::try_from(PAGE).expect("page address");
    let vector = samples()[4];
    for sub in 0..=255u32 {
        let plain = SimdOp::from_mem_opcode(sub, MemArg::default());
        let lane = SimdOp::from_mem_lane_opcode(sub, MemArg::default(), 0);
        let Some(width) = plain.or(lane).and_then(|op| op.access_width()) else { continue };
        let lanes = lane.and_then(|op| op.lane_count()).unwrap_or(1);
        let width = i32::try_from(width).expect("small width");
        for (align, offset) in memargs(u32::try_from(width).expect("small width")).into_iter().take(2) {
            let memarg = MemArg { align, offset };
            let step = i32::try_from(offset).expect("small offset");
            // The last address whose access stays inside the page, and one past it.
            let last = page - width - step;
            for (address, traps) in [(last, false), (last + 1, true)] {
                if let Some(op) = SimdOp::from_mem_opcode(sub, memarg) {
                    let operands = vec![Operand::Scalar(WasmVal::I32(address)), Operand::Vec(vector)];
                    if traps {
                        harness.check_trap(op, &operands, TrapCode::MemoryOutOfBounds);
                    } else {
                        harness.check(op, &operands);
                    }
                }
                for lane in 0..lanes {
                    let Some(op) = SimdOp::from_mem_lane_opcode(sub, memarg, lane) else { continue };
                    let operands = vec![Operand::Scalar(WasmVal::I32(address)), Operand::Vec(vector)];
                    if traps {
                        harness.check_trap(op, &operands, TrapCode::MemoryOutOfBounds);
                    } else {
                        harness.check(op, &operands);
                    }
                }
            }
        }
    }
    harness.finish();
}

/// A module mixing `v128` parameters, results and a host import with `v128` on both sides.
fn call_module() -> Instance {
    let mut module = ModuleBuilder::new();
    let mix = module.import_func("host", "mix", &[ValType::V128, ValType::V128], &[ValType::V128]);
    let pass = module.func(&[ValType::V128], &[ValType::V128], |f| {
        f.local_get(0);
    });
    let pair = module.func(&[ValType::V128, ValType::V128], &[ValType::V128, ValType::V128], |f| {
        f.local_get(0);
        f.local_get(1);
    });
    let through_host = module.func(&[ValType::V128, ValType::V128], &[ValType::V128], |f| {
        f.local_get(0);
        f.local_get(1);
        f.call(mix);
    });
    // More `v128` parameters than there are FP/SIMD argument registers, so the tail arrives
    // on the stack; the result folds them all together.
    let many_params = vec![ValType::V128; 12];
    let many = module.func(&many_params, &[ValType::V128], |f| {
        f.local_get(0);
        for index in 1..12 {
            f.local_get(index);
            f.op(Op::Simd(SimdOp::I32x4Add));
        }
    });
    module.export_func("pass", pass);
    module.export_func("pair", pair);
    module.export_func("through_host", through_host);
    module.export_func("many", many);
    let compiled = Engine::new().compile(&module.build()).expect("compile");
    let mut imports = Imports::new();
    imports.define_func(
        "host",
        "mix",
        FuncType::new(&[ValType::V128, ValType::V128], &[ValType::V128]),
        Box::new(|_, args, results| {
            let (WasmVal::V128(a), WasmVal::V128(b)) = (args[0], args[1]) else {
                return Err(HostTrap::HostError);
            };
            results[0] = WasmVal::V128(a ^ b);
            Ok(())
        }),
    );
    Instance::new(&compiled, &imports).expect("instantiate")
}

#[test]
fn v128_crosses_calls_and_host_imports() {
    let instance = call_module();
    let a = 0x0102_0304_0506_0708_090a_0b0c_0d0e_0f10u128;
    let b = 0x1112_1314_1516_1718_191a_1b1c_1d1e_1f20u128;
    let bits = |value: WasmVal| match value {
        WasmVal::V128(v) => v,
        other => panic!("expected a v128, got {other:?}"),
    };
    assert_eq!(bits(instance.call("pass", &[WasmVal::V128(a)]).expect("pass")[0]), a);
    let results = instance.call("pair", &[WasmVal::V128(a), WasmVal::V128(b)]).expect("pair");
    assert_eq!((bits(results[0]), bits(results[1])), (a, b));
    let results = instance.call("through_host", &[WasmVal::V128(a), WasmVal::V128(b)]).expect("through_host");
    assert_eq!(bits(results[0]), a ^ b);
    // Twelve `v128`s pass more arguments than the FP/SIMD argument registers hold, so the
    // tail arrives on the stack; the module folds them all with `i32x4.add`.
    let many: Vec<WasmVal> = (0..12i32).map(|index| WasmVal::V128(u128::try_from(index).expect("small"))).collect();
    let results = instance.call("many", &many).expect("many");
    let expected: u32 = (0..12u32).sum();
    // Each argument holds its index in lane 0 only, so the sum lands in lane 0 alone.
    assert_eq!(bits(results[0]), u128::from(expected), "stack-passed v128 arguments");
}
