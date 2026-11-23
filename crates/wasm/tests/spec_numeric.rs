//! Numeric semantics of compiled `WebAssembly` on the host backend: every `i32`/`i64`
//! operator (including trapping division and modular shift counts), every `f32`/`f64`
//! operator (`NaN` propagation, signed zeros, ties-to-even rounding), and every conversion
//! (trapping and saturating truncation at exact boundaries). Modules are encoded in-tree with
//! `wasm::test_builder`; each operator is checked against a Rust reference over a sample
//! matrix plus explicit spec edge cases.

use core::fmt::Debug;

use wasm::test_builder::{FuncBuilder, ModuleBuilder};
use wasm::types::Op;
use wasm::{Engine, Imports, Instance, TrapCode, ValType, WasmError, WasmVal};

use ValType::{F32, F64, I32, I64};

/// The result of one call: a value or the trap it raised.
type Outcome = Result<WasmVal, TrapCode>;

/// How float results are compared.
#[derive(Clone, Copy, Debug)]
enum Nan {
    /// Bit-exact, `NaN` payloads and signs included (`abs`, `neg`, `copysign`, reinterpret).
    Exact,
    /// Bit-exact except that any `NaN` matches any `NaN` (arithmetic `NaN` results).
    Any,
}

// ─────────────────────────────────────────────────────────────────────────────
// Harness
// ─────────────────────────────────────────────────────────────────────────────

/// Compiles and instantiates the module `m` describes, without imports.
fn instantiate(m: &ModuleBuilder) -> Instance {
    let module = Engine::new()
        .compile(&m.build())
        .unwrap_or_else(|e| panic!("compile failed: {e}"));
    Instance::new(&module, &Imports::new()).unwrap_or_else(|e| panic!("instantiate failed: {e}"))
}

/// An instance exporting one function `f` with one result.
struct OpFn {
    inst: Instance,
}

impl OpFn {
    /// `f` pushes its parameters in order and applies `op`.
    fn new(params: &[ValType], result: ValType, op: Op) -> Self {
        let count = params.len() as u32;
        Self::with_body(params, result, move |f| {
            for i in 0..count {
                f.local_get(i);
            }
            f.op(op);
        })
    }

    /// `f(x) = op(x, rhs)` with `rhs` an immediate constant (exercises the backends'
    /// constant-operand paths).
    fn const_rhs(ty: ValType, result: ValType, op: Op, rhs: WasmVal) -> Self {
        Self::with_body(&[ty], result, move |f| {
            f.local_get(0);
            push_const(f, rhs);
            f.op(op);
        })
    }

    /// `f(params) -> result` with body `build`.
    fn with_body(params: &[ValType], result: ValType, build: impl FnOnce(&mut FuncBuilder)) -> Self {
        let mut m = ModuleBuilder::new();
        let f = m.func(params, &[result], build);
        m.export_func("f", f);
        Self {
            inst: instantiate(&m),
        }
    }

    /// Calls `f`.
    fn call(&self, args: &[WasmVal]) -> Outcome {
        match self.inst.call("f", args) {
            Ok(results) => {
                assert_eq!(results.len(), 1, "one result expected");
                Ok(results[0])
            }
            Err(WasmError::Trap(trap)) => Err(trap.code),
            Err(other) => panic!("call failed without trapping: {other}"),
        }
    }
}

/// Emits the constant `val`.
fn push_const(f: &mut FuncBuilder, val: WasmVal) {
    match val {
        WasmVal::I32(v) => f.i32_const(v),
        WasmVal::I64(v) => f.i64_const(v),
        WasmVal::F32(v) => f.f32_const(v),
        WasmVal::F64(v) => f.f64_const(v),
        other => panic!("no constant for {other:?}"),
    };
}

/// Whether `got` matches `want` under `nan`.
fn same(got: &Outcome, want: &Outcome, nan: Nan) -> bool {
    match (got, want) {
        (Ok(WasmVal::F32(g)), Ok(WasmVal::F32(w))) => {
            g.to_bits() == w.to_bits() || (matches!(nan, Nan::Any) && g.is_nan() && w.is_nan())
        }
        (Ok(WasmVal::F64(g)), Ok(WasmVal::F64(w))) => {
            g.to_bits() == w.to_bits() || (matches!(nan, Nan::Any) && g.is_nan() && w.is_nan())
        }
        (g, w) => g == w,
    }
}

/// Checks `op` over every pair of `samples` against `reference`, both with two dynamic
/// operands and (for `const_rhs`) with each right operand as an immediate.
fn check_binop<T: Copy + Debug>(
    op: &Op,
    ty: ValType,
    result: ValType,
    samples: &[T],
    wrap: fn(T) -> WasmVal,
    nan: Nan,
    const_rhs: bool,
    reference: impl Fn(T, T) -> Outcome,
) {
    let func = OpFn::new(&[ty, ty], result, op.clone());
    for &a in samples {
        for &b in samples {
            let got = func.call(&[wrap(a), wrap(b)]);
            let want = reference(a, b);
            assert!(same(&got, &want, nan), "{op:?}({a:?}, {b:?}) = {got:?}, expected {want:?}");
        }
    }
    if const_rhs {
        for &b in samples {
            let func = OpFn::const_rhs(ty, result, op.clone(), wrap(b));
            for &a in samples {
                let got = func.call(&[wrap(a)]);
                let want = reference(a, b);
                assert!(
                    same(&got, &want, nan),
                    "{op:?}({a:?}, const {b:?}) = {got:?}, expected {want:?}"
                );
            }
        }
    }
}

/// Checks the unary `op` over `samples` against `reference`.
fn check_unop<T: Copy + Debug>(
    op: &Op,
    ty: ValType,
    result: ValType,
    samples: &[T],
    wrap: fn(T) -> WasmVal,
    nan: Nan,
    reference: impl Fn(T) -> Outcome,
) {
    let func = OpFn::new(&[ty], result, op.clone());
    for &a in samples {
        let got = func.call(&[wrap(a)]);
        let want = reference(a);
        assert!(same(&got, &want, nan), "{op:?}({a:?}) = {got:?}, expected {want:?}");
    }
}

/// One call of a fresh `OpFn` (for explicit edge cases).
fn eval(params: &[ValType], result: ValType, op: Op, args: &[WasmVal]) -> Outcome {
    OpFn::new(params, result, op).call(args)
}

const fn ok_i32(v: i32) -> Outcome {
    Ok(WasmVal::I32(v))
}

const fn ok_i64(v: i64) -> Outcome {
    Ok(WasmVal::I64(v))
}

const fn ok_f32(v: f32) -> Outcome {
    Ok(WasmVal::F32(v))
}

const fn ok_f64(v: f64) -> Outcome {
    Ok(WasmVal::F64(v))
}

fn ok_bool(v: bool) -> Outcome {
    Ok(WasmVal::I32(i32::from(v)))
}

/// Unwraps an `f32` result.
fn f32_of(outcome: Outcome) -> f32 {
    match outcome {
        Ok(WasmVal::F32(v)) => v,
        other => panic!("expected an f32, got {other:?}"),
    }
}

/// Unwraps an `f64` result.
fn f64_of(outcome: Outcome) -> f64 {
    match outcome {
        Ok(WasmVal::F64(v)) => v,
        other => panic!("expected an f64, got {other:?}"),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Samples
// ─────────────────────────────────────────────────────────────────────────────

const I32_SAMPLES: &[i32] = &[
    0,
    1,
    -1,
    2,
    -2,
    3,
    7,
    -7,
    31,
    32,
    33,
    63,
    64,
    65,
    -31,
    -32,
    -33,
    0xFF,
    0x8000,
    i32::MIN,
    i32::MIN + 1,
    i32::MAX,
    0x1234_5678,
    0x8765_4321_u32 as i32,
    0x5555_5555,
    0xAAAA_AAAA_u32 as i32,
    0x00F0_0F00,
    0x0000_0080,
    0xFFFF_FF7F_u32 as i32,
];

const I64_SAMPLES: &[i64] = &[
    0,
    1,
    -1,
    2,
    -2,
    7,
    -7,
    31,
    32,
    33,
    63,
    64,
    65,
    -63,
    -64,
    -65,
    0xFF,
    i64::MIN,
    i64::MIN + 1,
    i64::MAX,
    i32::MIN as i64,
    i32::MAX as i64,
    u32::MAX as i64,
    1 << 32,
    0x1234_5678_9ABC_DEF0,
    0x8000_0000_0000_0001_u64 as i64,
    0x5555_5555_5555_5555,
    0xAAAA_AAAA_AAAA_AAAA_u64 as i64,
    0x0020_0000_1000_0001,
    0x8000_0080_0000_0001_u64 as i64,
    0x0000_0000_8000_0000,
    0xFFFF_FFFF_7FFF_FFFF_u64 as i64,
];

/// `2^e` as an `f64` (exact).
fn pow2(e: i32) -> f64 {
    2.0_f64.powi(e)
}

fn f32_samples() -> Vec<f32> {
    let p = |e: i32| pow2(e) as f32;
    vec![
        0.0,
        -0.0,
        1.0,
        -1.0,
        0.5,
        -0.5,
        1.5,
        -1.5,
        2.5,
        -2.5,
        3.75,
        -3.75,
        0.1,
        -0.99,
        123_456.79,
        1e30,
        -1e30,
        f32::MIN_POSITIVE,
        f32::from_bits(1),
        f32::from_bits(0x8000_0001),
        f32::MAX,
        f32::MIN,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::NAN,
        -f32::NAN,
        f32::from_bits(0x7FA0_0000),
        f32::from_bits(0xFFC0_1234),
        p(31) - 128.0,
        p(31),
        -p(31),
        p(32) - 256.0,
        p(32),
        p(63),
        -p(63),
        p(64),
    ]
}

fn f64_samples() -> Vec<f64> {
    vec![
        0.0,
        -0.0,
        1.0,
        -1.0,
        0.5,
        -0.5,
        1.5,
        -1.5,
        2.5,
        -2.5,
        3.75,
        -3.75,
        0.1,
        -0.99,
        1e300,
        -1e300,
        f64::MIN_POSITIVE,
        f64::from_bits(1),
        f64::from_bits(0x8000_0000_0000_0001),
        f64::MAX,
        f64::MIN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NAN,
        -f64::NAN,
        f64::from_bits(0x7FF4_0000_0000_0000),
        f64::from_bits(0xFFF8_0000_0000_1234),
        2_147_483_647.0,
        2_147_483_647.9,
        pow2(31),
        -pow2(31),
        -2_147_483_648.9,
        -2_147_483_649.0,
        4_294_967_295.9,
        pow2(32),
        pow2(63) - 1024.0,
        pow2(63),
        -pow2(63),
        pow2(64) - 2048.0,
        pow2(64),
    ]
}

// ─────────────────────────────────────────────────────────────────────────────
// Integer references
// ─────────────────────────────────────────────────────────────────────────────

/// `div_s` / `rem_s` / `div_u` / `rem_u` per the spec, for one width.
macro_rules! int_division_refs {
    ($div_s:ident, $rem_s:ident, $div_u:ident, $rem_u:ident, $s:ty, $u:ty, $ok:ident) => {
        fn $div_s(a: $s, b: $s) -> Outcome {
            if b == 0 {
                Err(TrapCode::IntDivideByZero)
            } else if a == <$s>::MIN && b == -1 {
                Err(TrapCode::IntOverflow)
            } else {
                $ok(a / b)
            }
        }

        fn $rem_s(a: $s, b: $s) -> Outcome {
            if b == 0 {
                Err(TrapCode::IntDivideByZero)
            } else {
                $ok(a.wrapping_rem(b))
            }
        }

        fn $div_u(a: $s, b: $s) -> Outcome {
            if b == 0 {
                Err(TrapCode::IntDivideByZero)
            } else {
                $ok(((a as $u) / (b as $u)) as $s)
            }
        }

        fn $rem_u(a: $s, b: $s) -> Outcome {
            if b == 0 {
                Err(TrapCode::IntDivideByZero)
            } else {
                $ok(((a as $u) % (b as $u)) as $s)
            }
        }
    };
}

int_division_refs!(i32_div_s, i32_rem_s, i32_div_u, i32_rem_u, i32, u32, ok_i32);
int_division_refs!(i64_div_s, i64_rem_s, i64_div_u, i64_rem_u, i64, u64, ok_i64);

// ─────────────────────────────────────────────────────────────────────────────
// i32
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn i32_arithmetic_and_bitwise() {
    let w: fn(i32) -> WasmVal = WasmVal::I32;
    let cases: [(Op, fn(i32, i32) -> i32); 6] = [
        (Op::I32Add, i32::wrapping_add),
        (Op::I32Sub, i32::wrapping_sub),
        (Op::I32Mul, i32::wrapping_mul),
        (Op::I32And, |a, b| a & b),
        (Op::I32Or, |a, b| a | b),
        (Op::I32Xor, |a, b| a ^ b),
    ];
    for (op, reference) in cases {
        check_binop(&op, I32, I32, I32_SAMPLES, w, Nan::Exact, false, |a, b| ok_i32(reference(a, b)));
    }
    assert_eq!(eval(&[I32, I32], I32, Op::I32Add, &[w(i32::MAX), w(1)]), ok_i32(i32::MIN));
    assert_eq!(eval(&[I32, I32], I32, Op::I32Sub, &[w(i32::MIN), w(1)]), ok_i32(i32::MAX));
    assert_eq!(eval(&[I32, I32], I32, Op::I32Mul, &[w(0x1000_0001), w(16)]), ok_i32(0x10));
}

#[test]
fn i32_division_and_remainder() {
    let w: fn(i32) -> WasmVal = WasmVal::I32;
    let refs: [(Op, fn(i32, i32) -> Outcome); 4] = [
        (Op::I32DivS, i32_div_s),
        (Op::I32RemS, i32_rem_s),
        (Op::I32DivU, i32_div_u),
        (Op::I32RemU, i32_rem_u),
    ];
    for (op, reference) in refs {
        check_binop(&op, I32, I32, I32_SAMPLES, w, Nan::Exact, true, reference);
    }
    let bin = |op: Op, a: i32, b: i32| eval(&[I32, I32], I32, op, &[w(a), w(b)]);
    assert_eq!(bin(Op::I32DivS, 7, 0), Err(TrapCode::IntDivideByZero));
    assert_eq!(bin(Op::I32DivS, i32::MIN, -1), Err(TrapCode::IntOverflow));
    assert_eq!(bin(Op::I32DivS, -7, 2), ok_i32(-3));
    assert_eq!(bin(Op::I32RemS, 7, 0), Err(TrapCode::IntDivideByZero));
    assert_eq!(bin(Op::I32RemS, i32::MIN, -1), ok_i32(0));
    assert_eq!(bin(Op::I32RemS, -7, 2), ok_i32(-1));
    assert_eq!(bin(Op::I32RemS, 7, -2), ok_i32(1));
    assert_eq!(bin(Op::I32DivU, 7, 0), Err(TrapCode::IntDivideByZero));
    assert_eq!(bin(Op::I32DivU, -1, 2), ok_i32(i32::MAX));
    assert_eq!(bin(Op::I32DivU, i32::MIN, -1), ok_i32(0));
    assert_eq!(bin(Op::I32RemU, 7, 0), Err(TrapCode::IntDivideByZero));
    assert_eq!(bin(Op::I32RemU, -1, 10), ok_i32(5));
    // A trap leaves the instance usable.
    let div = OpFn::new(&[I32, I32], I32, Op::I32DivS);
    assert_eq!(div.call(&[w(1), w(0)]), Err(TrapCode::IntDivideByZero));
    assert_eq!(div.call(&[w(9), w(3)]), ok_i32(3));
}

#[test]
fn i32_shifts_and_rotates() {
    let w: fn(i32) -> WasmVal = WasmVal::I32;
    let cases: [(Op, fn(i32, i32) -> i32); 5] = [
        (Op::I32Shl, |a, b| a.wrapping_shl(b as u32)),
        (Op::I32ShrS, |a, b| a.wrapping_shr(b as u32)),
        (Op::I32ShrU, |a, b| (a as u32).wrapping_shr(b as u32) as i32),
        (Op::I32Rotl, |a, b| (a as u32).rotate_left(b as u32 % 32) as i32),
        (Op::I32Rotr, |a, b| (a as u32).rotate_right(b as u32 % 32) as i32),
    ];
    for (op, reference) in cases {
        check_binop(&op, I32, I32, I32_SAMPLES, w, Nan::Exact, true, |a, b| ok_i32(reference(a, b)));
    }
    let bin = |op: Op, a: i32, b: i32| eval(&[I32, I32], I32, op, &[w(a), w(b)]);
    assert_eq!(bin(Op::I32Shl, 1, 32), ok_i32(1));
    assert_eq!(bin(Op::I32Shl, 1, 33), ok_i32(2));
    assert_eq!(bin(Op::I32Shl, 1, -1), ok_i32(i32::MIN));
    assert_eq!(bin(Op::I32ShrS, i32::MIN, 31), ok_i32(-1));
    assert_eq!(bin(Op::I32ShrS, i32::MIN, 32), ok_i32(i32::MIN));
    assert_eq!(bin(Op::I32ShrS, i32::MIN, -1), ok_i32(-1));
    assert_eq!(bin(Op::I32ShrU, i32::MIN, 31), ok_i32(1));
    assert_eq!(bin(Op::I32ShrU, -1, 36), ok_i32(0x0FFF_FFFF));
    let x = 0x8000_0001_u32 as i32;
    let rotl = [(0, x), (1, 3), (31, 0xC000_0000_u32 as i32), (32, x), (33, 3), (63, 0xC000_0000_u32 as i32), (64, x), (65, 3)];
    for (n, want) in rotl {
        assert_eq!(bin(Op::I32Rotl, x, n), ok_i32(want), "rotl by {n}");
    }
    let rotr = [(0, x), (1, 0xC000_0000_u32 as i32), (31, 3), (32, x), (33, 0xC000_0000_u32 as i32), (63, 3), (64, x), (65, 0xC000_0000_u32 as i32)];
    for (n, want) in rotr {
        assert_eq!(bin(Op::I32Rotr, x, n), ok_i32(want), "rotr by {n}");
    }
}

#[test]
fn i32_comparisons() {
    let w: fn(i32) -> WasmVal = WasmVal::I32;
    let cases: [(Op, fn(i32, i32) -> bool); 10] = [
        (Op::I32Eq, |a, b| a == b),
        (Op::I32Ne, |a, b| a != b),
        (Op::I32LtS, |a, b| a < b),
        (Op::I32LtU, |a, b| (a as u32) < (b as u32)),
        (Op::I32GtS, |a, b| a > b),
        (Op::I32GtU, |a, b| (a as u32) > (b as u32)),
        (Op::I32LeS, |a, b| a <= b),
        (Op::I32LeU, |a, b| (a as u32) <= (b as u32)),
        (Op::I32GeS, |a, b| a >= b),
        (Op::I32GeU, |a, b| (a as u32) >= (b as u32)),
    ];
    for (op, reference) in cases {
        check_binop(&op, I32, I32, I32_SAMPLES, w, Nan::Exact, true, |a, b| ok_bool(reference(a, b)));
    }
    check_unop(&Op::I32Eqz, I32, I32, I32_SAMPLES, w, Nan::Exact, |a| ok_bool(a == 0));
}

#[test]
fn i32_bit_counts_and_sign_extension() {
    let w: fn(i32) -> WasmVal = WasmVal::I32;
    let cases: [(Op, fn(i32) -> i32); 5] = [
        (Op::I32Clz, |a| a.leading_zeros() as i32),
        (Op::I32Ctz, |a| a.trailing_zeros() as i32),
        (Op::I32Popcnt, |a| a.count_ones() as i32),
        (Op::I32Extend8S, |a| i32::from(a as i8)),
        (Op::I32Extend16S, |a| i32::from(a as i16)),
    ];
    for (op, reference) in cases {
        check_unop(&op, I32, I32, I32_SAMPLES, w, Nan::Exact, |a| ok_i32(reference(a)));
    }
    let un = |op: Op, a: i32| eval(&[I32], I32, op, &[w(a)]);
    for (a, clz, ctz, popcnt) in [(0, 32, 32, 0), (1, 31, 0, 1), (i32::MIN, 0, 31, 1), (-1, 0, 0, 32), (0x00F0_0F00, 8, 8, 8)] {
        assert_eq!(un(Op::I32Clz, a), ok_i32(clz), "clz {a:#x}");
        assert_eq!(un(Op::I32Ctz, a), ok_i32(ctz), "ctz {a:#x}");
        assert_eq!(un(Op::I32Popcnt, a), ok_i32(popcnt), "popcnt {a:#x}");
    }
    assert_eq!(un(Op::I32Extend8S, 0x7F), ok_i32(0x7F));
    assert_eq!(un(Op::I32Extend8S, 0x80), ok_i32(-128));
    assert_eq!(un(Op::I32Extend8S, 0x1234_56FF), ok_i32(-1));
    assert_eq!(un(Op::I32Extend16S, 0x7FFF), ok_i32(0x7FFF));
    assert_eq!(un(Op::I32Extend16S, 0x8000), ok_i32(-32768));
    assert_eq!(un(Op::I32Extend16S, 0x1234_FFFF), ok_i32(-1));
}

// ─────────────────────────────────────────────────────────────────────────────
// i64
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn i64_arithmetic_and_bitwise() {
    let w: fn(i64) -> WasmVal = WasmVal::I64;
    let cases: [(Op, fn(i64, i64) -> i64); 6] = [
        (Op::I64Add, i64::wrapping_add),
        (Op::I64Sub, i64::wrapping_sub),
        (Op::I64Mul, i64::wrapping_mul),
        (Op::I64And, |a, b| a & b),
        (Op::I64Or, |a, b| a | b),
        (Op::I64Xor, |a, b| a ^ b),
    ];
    for (op, reference) in cases {
        check_binop(&op, I64, I64, I64_SAMPLES, w, Nan::Exact, false, |a, b| ok_i64(reference(a, b)));
    }
    assert_eq!(eval(&[I64, I64], I64, Op::I64Add, &[w(i64::MAX), w(1)]), ok_i64(i64::MIN));
    assert_eq!(eval(&[I64, I64], I64, Op::I64Mul, &[w(1 << 32), w(1 << 32)]), ok_i64(0));
}

#[test]
fn i64_division_and_remainder() {
    let w: fn(i64) -> WasmVal = WasmVal::I64;
    let refs: [(Op, fn(i64, i64) -> Outcome); 4] = [
        (Op::I64DivS, i64_div_s),
        (Op::I64RemS, i64_rem_s),
        (Op::I64DivU, i64_div_u),
        (Op::I64RemU, i64_rem_u),
    ];
    for (op, reference) in refs {
        check_binop(&op, I64, I64, I64_SAMPLES, w, Nan::Exact, true, reference);
    }
    let bin = |op: Op, a: i64, b: i64| eval(&[I64, I64], I64, op, &[w(a), w(b)]);
    assert_eq!(bin(Op::I64DivS, 7, 0), Err(TrapCode::IntDivideByZero));
    assert_eq!(bin(Op::I64DivS, i64::MIN, -1), Err(TrapCode::IntOverflow));
    assert_eq!(bin(Op::I64RemS, 7, 0), Err(TrapCode::IntDivideByZero));
    assert_eq!(bin(Op::I64RemS, i64::MIN, -1), ok_i64(0));
    assert_eq!(bin(Op::I64RemS, -7, 2), ok_i64(-1));
    assert_eq!(bin(Op::I64DivU, 7, 0), Err(TrapCode::IntDivideByZero));
    assert_eq!(bin(Op::I64DivU, -1, 2), ok_i64(i64::MAX));
    assert_eq!(bin(Op::I64RemU, 7, 0), Err(TrapCode::IntDivideByZero));
    assert_eq!(bin(Op::I64RemU, -1, 10), ok_i64(5));
}

#[test]
fn i64_shifts_and_rotates() {
    let w: fn(i64) -> WasmVal = WasmVal::I64;
    let cases: [(Op, fn(i64, i64) -> i64); 5] = [
        (Op::I64Shl, |a, b| a.wrapping_shl(b as u32)),
        (Op::I64ShrS, |a, b| a.wrapping_shr(b as u32)),
        (Op::I64ShrU, |a, b| (a as u64).wrapping_shr(b as u32) as i64),
        (Op::I64Rotl, |a, b| (a as u64).rotate_left((b as u64 % 64) as u32) as i64),
        (Op::I64Rotr, |a, b| (a as u64).rotate_right((b as u64 % 64) as u32) as i64),
    ];
    for (op, reference) in cases {
        check_binop(&op, I64, I64, I64_SAMPLES, w, Nan::Exact, true, |a, b| ok_i64(reference(a, b)));
    }
    let bin = |op: Op, a: i64, b: i64| eval(&[I64, I64], I64, op, &[w(a), w(b)]);
    assert_eq!(bin(Op::I64Shl, 1, 64), ok_i64(1));
    assert_eq!(bin(Op::I64Shl, 1, 65), ok_i64(2));
    assert_eq!(bin(Op::I64Shl, 1, -1), ok_i64(i64::MIN));
    assert_eq!(bin(Op::I64Shl, 1, 32), ok_i64(1 << 32));
    assert_eq!(bin(Op::I64ShrS, i64::MIN, 63), ok_i64(-1));
    assert_eq!(bin(Op::I64ShrS, i64::MIN, 64), ok_i64(i64::MIN));
    assert_eq!(bin(Op::I64ShrU, i64::MIN, 63), ok_i64(1));
    assert_eq!(bin(Op::I64ShrU, -1, -60), ok_i64((u64::MAX >> 4) as i64));
    let x = 0x8000_0000_0000_0001_u64 as i64;
    let top2 = 0xC000_0000_0000_0000_u64 as i64;
    let rotl = [(0, x), (1, 3), (31, (x as u64).rotate_left(31) as i64), (32, (x as u64).rotate_left(32) as i64), (33, (x as u64).rotate_left(33) as i64), (63, top2), (64, x), (65, 3)];
    for (n, want) in rotl {
        assert_eq!(bin(Op::I64Rotl, x, n), ok_i64(want), "rotl by {n}");
    }
    let rotr = [(0, x), (1, top2), (63, 3), (64, x), (65, top2), (32, 0x0000_0001_8000_0000)];
    for (n, want) in rotr {
        assert_eq!(bin(Op::I64Rotr, x, n), ok_i64(want), "rotr by {n}");
    }
}

#[test]
fn i64_comparisons() {
    let w: fn(i64) -> WasmVal = WasmVal::I64;
    let cases: [(Op, fn(i64, i64) -> bool); 10] = [
        (Op::I64Eq, |a, b| a == b),
        (Op::I64Ne, |a, b| a != b),
        (Op::I64LtS, |a, b| a < b),
        (Op::I64LtU, |a, b| (a as u64) < (b as u64)),
        (Op::I64GtS, |a, b| a > b),
        (Op::I64GtU, |a, b| (a as u64) > (b as u64)),
        (Op::I64LeS, |a, b| a <= b),
        (Op::I64LeU, |a, b| (a as u64) <= (b as u64)),
        (Op::I64GeS, |a, b| a >= b),
        (Op::I64GeU, |a, b| (a as u64) >= (b as u64)),
    ];
    for (op, reference) in cases {
        check_binop(&op, I64, I32, I64_SAMPLES, w, Nan::Exact, true, |a, b| ok_bool(reference(a, b)));
    }
    check_unop(&Op::I64Eqz, I64, I32, I64_SAMPLES, w, Nan::Exact, |a| ok_bool(a == 0));
}

#[test]
fn i64_bit_counts_and_sign_extension() {
    let w: fn(i64) -> WasmVal = WasmVal::I64;
    let cases: [(Op, fn(i64) -> i64); 6] = [
        (Op::I64Clz, |a| i64::from(a.leading_zeros())),
        (Op::I64Ctz, |a| i64::from(a.trailing_zeros())),
        (Op::I64Popcnt, |a| i64::from(a.count_ones())),
        (Op::I64Extend8S, |a| i64::from(a as i8)),
        (Op::I64Extend16S, |a| i64::from(a as i16)),
        (Op::I64Extend32S, |a| i64::from(a as i32)),
    ];
    for (op, reference) in cases {
        check_unop(&op, I64, I64, I64_SAMPLES, w, Nan::Exact, |a| ok_i64(reference(a)));
    }
    let un = |op: Op, a: i64| eval(&[I64], I64, op, &[w(a)]);
    for (a, clz, ctz, popcnt) in [(0, 64, 64, 0), (1, 63, 0, 1), (i64::MIN, 0, 63, 1), (-1, 0, 0, 64), (1 << 32, 31, 32, 1)] {
        assert_eq!(un(Op::I64Clz, a), ok_i64(clz), "clz {a:#x}");
        assert_eq!(un(Op::I64Ctz, a), ok_i64(ctz), "ctz {a:#x}");
        assert_eq!(un(Op::I64Popcnt, a), ok_i64(popcnt), "popcnt {a:#x}");
    }
    assert_eq!(un(Op::I64Extend8S, 0x80), ok_i64(-128));
    assert_eq!(un(Op::I64Extend16S, 0x8000), ok_i64(-32768));
    assert_eq!(un(Op::I64Extend32S, 0x8000_0000), ok_i64(i64::from(i32::MIN)));
    assert_eq!(un(Op::I64Extend32S, 0x1_7FFF_FFFF), ok_i64(i64::from(i32::MAX)));
}

// ─────────────────────────────────────────────────────────────────────────────
// Float references
// ─────────────────────────────────────────────────────────────────────────────

/// `fmin`/`fmax` per the spec for one width: `NaN` if either operand is, `-0.0 < +0.0`.
macro_rules! float_min_max_refs {
    ($min:ident, $max:ident, $f:ty) => {
        const fn $min(a: $f, b: $f) -> $f {
            if a.is_nan() || b.is_nan() {
                <$f>::NAN
            } else if a == 0.0 && b == 0.0 {
                if a.is_sign_negative() || b.is_sign_negative() { -0.0 } else { 0.0 }
            } else {
                a.min(b)
            }
        }

        const fn $max(a: $f, b: $f) -> $f {
            if a.is_nan() || b.is_nan() {
                <$f>::NAN
            } else if a == 0.0 && b == 0.0 {
                if a.is_sign_positive() || b.is_sign_positive() { 0.0 } else { -0.0 }
            } else {
                a.max(b)
            }
        }
    };
}

float_min_max_refs!(f32_min, f32_max, f32);
float_min_max_refs!(f64_min, f64_max, f64);

// ─────────────────────────────────────────────────────────────────────────────
// f32
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn f32_arithmetic_min_max_copysign() {
    let w: fn(f32) -> WasmVal = WasmVal::F32;
    let samples = f32_samples();
    let cases: [(Op, fn(f32, f32) -> f32, Nan); 7] = [
        (Op::F32Add, |a, b| a + b, Nan::Any),
        (Op::F32Sub, |a, b| a - b, Nan::Any),
        (Op::F32Mul, |a, b| a * b, Nan::Any),
        (Op::F32Div, |a, b| a / b, Nan::Any),
        (Op::F32Min, f32_min, Nan::Any),
        (Op::F32Max, f32_max, Nan::Any),
        (Op::F32Copysign, f32::copysign, Nan::Exact),
    ];
    for (op, reference, nan) in cases {
        check_binop(&op, F32, F32, &samples, w, nan, false, |a, b| ok_f32(reference(a, b)));
    }
    let bin = |op: Op, a: f32, b: f32| f32_of(eval(&[F32, F32], F32, op, &[w(a), w(b)]));
    assert_eq!(bin(Op::F32Min, 0.0, -0.0).to_bits(), (-0.0_f32).to_bits());
    assert_eq!(bin(Op::F32Min, -0.0, 0.0).to_bits(), (-0.0_f32).to_bits());
    assert_eq!(bin(Op::F32Max, 0.0, -0.0).to_bits(), 0.0_f32.to_bits());
    assert_eq!(bin(Op::F32Max, -0.0, 0.0).to_bits(), 0.0_f32.to_bits());
    let snan = f32::from_bits(0x7FA0_0000);
    for nan in [f32::NAN, snan] {
        assert!(bin(Op::F32Min, nan, 1.0).is_nan());
        assert!(bin(Op::F32Min, 1.0, nan).is_nan());
        assert!(bin(Op::F32Max, nan, 1.0).is_nan());
        assert!(bin(Op::F32Max, 1.0, nan).is_nan());
        assert!(bin(Op::F32Add, nan, 1.0).is_nan());
    }
    assert_eq!(bin(Op::F32Copysign, 0.0, -1.0).to_bits(), (-0.0_f32).to_bits());
    assert_eq!(bin(Op::F32Copysign, -0.0, 1.0).to_bits(), 0.0_f32.to_bits());
    assert_eq!(bin(Op::F32Copysign, 2.0, -0.0).to_bits(), (-2.0_f32).to_bits());
    let payload = f32::from_bits(0x7FC0_1234);
    assert_eq!(bin(Op::F32Copysign, payload, -1.0).to_bits(), 0xFFC0_1234);
    assert_eq!(bin(Op::F32Copysign, f32::from_bits(0xFFC0_1234), 1.0).to_bits(), 0x7FC0_1234);
    assert_eq!(bin(Op::F32Copysign, 1.0, -f32::NAN).to_bits(), (-1.0_f32).to_bits());
}

#[test]
fn f32_unary_and_rounding() {
    let w: fn(f32) -> WasmVal = WasmVal::F32;
    let samples = f32_samples();
    let cases: [(Op, fn(f32) -> f32, Nan); 7] = [
        (Op::F32Abs, f32::abs, Nan::Exact),
        (Op::F32Neg, |a| -a, Nan::Exact),
        (Op::F32Sqrt, f32::sqrt, Nan::Any),
        (Op::F32Ceil, f32::ceil, Nan::Any),
        (Op::F32Floor, f32::floor, Nan::Any),
        (Op::F32Trunc, f32::trunc, Nan::Any),
        (Op::F32Nearest, f32::round_ties_even, Nan::Any),
    ];
    for (op, reference, nan) in cases {
        check_unop(&op, F32, F32, &samples, w, nan, |a| ok_f32(reference(a)));
    }
    let un = |op: Op, a: f32| f32_of(eval(&[F32], F32, op, &[w(a)])).to_bits();
    let nearest = OpFn::new(&[F32], F32, Op::F32Nearest);
    for (a, want) in [(0.5_f32, 0.0_f32), (1.5, 2.0), (2.5, 2.0), (-0.5, -0.0), (-1.5, -2.0), (-2.5, -2.0), (3.5, 4.0)] {
        assert_eq!(f32_of(nearest.call(&[w(a)])).to_bits(), want.to_bits(), "nearest({a})");
    }
    assert_eq!(un(Op::F32Ceil, -0.5), (-0.0_f32).to_bits());
    assert_eq!(un(Op::F32Floor, 0.5), 0.0_f32.to_bits());
    assert_eq!(un(Op::F32Floor, -0.5), (-1.0_f32).to_bits());
    assert_eq!(un(Op::F32Trunc, -0.7), (-0.0_f32).to_bits());
    assert_eq!(un(Op::F32Sqrt, -0.0), (-0.0_f32).to_bits());
    assert!(f32::from_bits(un(Op::F32Sqrt, -1.0)).is_nan());
    assert_eq!(un(Op::F32Abs, -f32::NAN), f32::NAN.to_bits());
    assert_eq!(un(Op::F32Neg, f32::from_bits(0x7FC0_1234)), 0xFFC0_1234);
    assert_eq!(un(Op::F32Neg, 0.0), (-0.0_f32).to_bits());
}

#[test]
fn f32_comparisons_with_nan() {
    let w: fn(f32) -> WasmVal = WasmVal::F32;
    let samples = f32_samples();
    let cases: [(Op, fn(f32, f32) -> bool); 6] = [
        (Op::F32Eq, |a, b| a == b),
        (Op::F32Ne, |a, b| a != b),
        (Op::F32Lt, |a, b| a < b),
        (Op::F32Gt, |a, b| a > b),
        (Op::F32Le, |a, b| a <= b),
        (Op::F32Ge, |a, b| a >= b),
    ];
    for (op, reference) in &cases {
        check_binop(op, F32, I32, &samples, w, Nan::Exact, false, |a, b| ok_bool(reference(a, b)));
    }
    for (op, _) in cases {
        let want = i32::from(op == Op::F32Ne);
        let func = OpFn::new(&[F32, F32], I32, op.clone());
        for (a, b) in [(f32::NAN, 1.0), (1.0, f32::NAN), (f32::NAN, f32::NAN), (-f32::NAN, 0.0)] {
            assert_eq!(func.call(&[w(a), w(b)]), ok_i32(want), "{op:?}({a}, {b})");
        }
    }
    let eq = OpFn::new(&[F32, F32], I32, Op::F32Eq);
    assert_eq!(eq.call(&[w(0.0), w(-0.0)]), ok_i32(1));
}

// ─────────────────────────────────────────────────────────────────────────────
// f64
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn f64_arithmetic_min_max_copysign() {
    let w: fn(f64) -> WasmVal = WasmVal::F64;
    let samples = f64_samples();
    let cases: [(Op, fn(f64, f64) -> f64, Nan); 7] = [
        (Op::F64Add, |a, b| a + b, Nan::Any),
        (Op::F64Sub, |a, b| a - b, Nan::Any),
        (Op::F64Mul, |a, b| a * b, Nan::Any),
        (Op::F64Div, |a, b| a / b, Nan::Any),
        (Op::F64Min, f64_min, Nan::Any),
        (Op::F64Max, f64_max, Nan::Any),
        (Op::F64Copysign, f64::copysign, Nan::Exact),
    ];
    for (op, reference, nan) in cases {
        check_binop(&op, F64, F64, &samples, w, nan, false, |a, b| ok_f64(reference(a, b)));
    }
    let bin = |op: Op, a: f64, b: f64| f64_of(eval(&[F64, F64], F64, op, &[w(a), w(b)]));
    assert_eq!(bin(Op::F64Min, 0.0, -0.0).to_bits(), (-0.0_f64).to_bits());
    assert_eq!(bin(Op::F64Min, -0.0, 0.0).to_bits(), (-0.0_f64).to_bits());
    assert_eq!(bin(Op::F64Max, 0.0, -0.0).to_bits(), 0.0_f64.to_bits());
    assert_eq!(bin(Op::F64Max, -0.0, 0.0).to_bits(), 0.0_f64.to_bits());
    let snan = f64::from_bits(0x7FF4_0000_0000_0000);
    for nan in [f64::NAN, snan] {
        assert!(bin(Op::F64Min, nan, 1.0).is_nan());
        assert!(bin(Op::F64Min, 1.0, nan).is_nan());
        assert!(bin(Op::F64Max, nan, 1.0).is_nan());
        assert!(bin(Op::F64Max, 1.0, nan).is_nan());
        assert!(bin(Op::F64Mul, 1.0, nan).is_nan());
    }
    assert_eq!(bin(Op::F64Copysign, 0.0, -1.0).to_bits(), (-0.0_f64).to_bits());
    assert_eq!(bin(Op::F64Copysign, -0.0, 1.0).to_bits(), 0.0_f64.to_bits());
    let payload = f64::from_bits(0x7FF8_0000_0000_1234);
    assert_eq!(bin(Op::F64Copysign, payload, -1.0).to_bits(), 0xFFF8_0000_0000_1234);
    assert_eq!(bin(Op::F64Copysign, -payload, 0.0).to_bits(), 0x7FF8_0000_0000_1234);
    assert_eq!(bin(Op::F64Copysign, 1.0, -f64::NAN).to_bits(), (-1.0_f64).to_bits());
}

#[test]
fn f64_unary_and_rounding() {
    let w: fn(f64) -> WasmVal = WasmVal::F64;
    let samples = f64_samples();
    let cases: [(Op, fn(f64) -> f64, Nan); 7] = [
        (Op::F64Abs, f64::abs, Nan::Exact),
        (Op::F64Neg, |a| -a, Nan::Exact),
        (Op::F64Sqrt, f64::sqrt, Nan::Any),
        (Op::F64Ceil, f64::ceil, Nan::Any),
        (Op::F64Floor, f64::floor, Nan::Any),
        (Op::F64Trunc, f64::trunc, Nan::Any),
        (Op::F64Nearest, f64::round_ties_even, Nan::Any),
    ];
    for (op, reference, nan) in cases {
        check_unop(&op, F64, F64, &samples, w, nan, |a| ok_f64(reference(a)));
    }
    let un = |op: Op, a: f64| f64_of(eval(&[F64], F64, op, &[w(a)])).to_bits();
    let nearest = OpFn::new(&[F64], F64, Op::F64Nearest);
    for (a, want) in [(0.5_f64, 0.0_f64), (1.5, 2.0), (2.5, 2.0), (-0.5, -0.0), (-1.5, -2.0), (-2.5, -2.0), (4_503_599_627_370_497.0, 4_503_599_627_370_497.0)] {
        assert_eq!(f64_of(nearest.call(&[w(a)])).to_bits(), want.to_bits(), "nearest({a})");
    }
    assert_eq!(un(Op::F64Ceil, -0.5), (-0.0_f64).to_bits());
    assert_eq!(un(Op::F64Floor, -0.5), (-1.0_f64).to_bits());
    assert_eq!(un(Op::F64Trunc, -0.7), (-0.0_f64).to_bits());
    assert_eq!(un(Op::F64Sqrt, 4.0), 2.0_f64.to_bits());
    assert_eq!(un(Op::F64Abs, -f64::NAN), f64::NAN.to_bits());
    assert_eq!(un(Op::F64Neg, f64::from_bits(0x7FF8_0000_0000_1234)), 0xFFF8_0000_0000_1234);
}

#[test]
fn f64_comparisons_with_nan() {
    let w: fn(f64) -> WasmVal = WasmVal::F64;
    let samples = f64_samples();
    let cases: [(Op, fn(f64, f64) -> bool); 6] = [
        (Op::F64Eq, |a, b| a == b),
        (Op::F64Ne, |a, b| a != b),
        (Op::F64Lt, |a, b| a < b),
        (Op::F64Gt, |a, b| a > b),
        (Op::F64Le, |a, b| a <= b),
        (Op::F64Ge, |a, b| a >= b),
    ];
    for (op, reference) in &cases {
        check_binop(op, F64, I32, &samples, w, Nan::Exact, false, |a, b| ok_bool(reference(a, b)));
    }
    for (op, _) in cases {
        let want = i32::from(op == Op::F64Ne);
        let func = OpFn::new(&[F64, F64], I32, op.clone());
        for (a, b) in [(f64::NAN, 1.0), (1.0, f64::NAN), (f64::NAN, f64::NAN), (-f64::NAN, 0.0)] {
            assert_eq!(func.call(&[w(a), w(b)]), ok_i32(want), "{op:?}({a}, {b})");
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Conversions
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn integer_width_conversions() {
    check_unop(&Op::I32WrapI64, I64, I32, I64_SAMPLES, WasmVal::I64, Nan::Exact, |a| ok_i32(a as i32));
    check_unop(&Op::I64ExtendI32S, I32, I64, I32_SAMPLES, WasmVal::I32, Nan::Exact, |a| ok_i64(i64::from(a)));
    check_unop(&Op::I64ExtendI32U, I32, I64, I32_SAMPLES, WasmVal::I32, Nan::Exact, |a| ok_i64(i64::from(a as u32)));
    assert_eq!(eval(&[I64], I32, Op::I32WrapI64, &[WasmVal::I64(0x1_2345_6789)]), ok_i32(0x2345_6789));
    assert_eq!(eval(&[I32], I64, Op::I64ExtendI32U, &[WasmVal::I32(-1)]), ok_i64(0xFFFF_FFFF));
    assert_eq!(eval(&[I32], I64, Op::I64ExtendI32S, &[WasmVal::I32(-1)]), ok_i64(-1));
}

#[test]
fn float_width_conversions_and_reinterpret() {
    let f32s = f32_samples();
    let f64s = f64_samples();
    check_unop(&Op::F32DemoteF64, F64, F32, &f64s, WasmVal::F64, Nan::Any, |a| ok_f32(a as f32));
    check_unop(&Op::F64PromoteF32, F32, F64, &f32s, WasmVal::F32, Nan::Any, |a| ok_f64(f64::from(a)));
    check_unop(&Op::I32ReinterpretF32, F32, I32, &f32s, WasmVal::F32, Nan::Exact, |a| ok_i32(a.to_bits() as i32));
    check_unop(&Op::I64ReinterpretF64, F64, I64, &f64s, WasmVal::F64, Nan::Exact, |a| ok_i64(a.to_bits() as i64));
    check_unop(&Op::F32ReinterpretI32, I32, F32, I32_SAMPLES, WasmVal::I32, Nan::Exact, |a| ok_f32(f32::from_bits(a as u32)));
    check_unop(&Op::F64ReinterpretI64, I64, F64, I64_SAMPLES, WasmVal::I64, Nan::Exact, |a| ok_f64(f64::from_bits(a as u64)));
    let demote = OpFn::new(&[F64], F32, Op::F32DemoteF64);
    assert_eq!(f32_of(demote.call(&[WasmVal::F64(1e300)])), f32::INFINITY);
    assert_eq!(f32_of(demote.call(&[WasmVal::F64(-0.0)])).to_bits(), (-0.0_f32).to_bits());
    assert_eq!(f32_of(demote.call(&[WasmVal::F64(f64::from_bits(1))])).to_bits(), 0);
    // Reinterpreting a signaling NaN keeps its exact bits.
    let reinterpret = OpFn::new(&[I32], F32, Op::F32ReinterpretI32);
    assert_eq!(f32_of(reinterpret.call(&[WasmVal::I32(0x7FA0_0001)])).to_bits(), 0x7FA0_0001);
}

#[test]
fn integer_to_float_conversions() {
    let cases_i32: [(Op, ValType, fn(i32) -> WasmVal); 4] = [
        (Op::F32ConvertI32S, F32, |a| WasmVal::F32(a as f32)),
        (Op::F32ConvertI32U, F32, |a| WasmVal::F32(a as u32 as f32)),
        (Op::F64ConvertI32S, F64, |a| WasmVal::F64(f64::from(a))),
        (Op::F64ConvertI32U, F64, |a| WasmVal::F64(f64::from(a as u32))),
    ];
    for (op, result, reference) in cases_i32 {
        check_unop(&op, I32, result, I32_SAMPLES, WasmVal::I32, Nan::Exact, |a| Ok(reference(a)));
    }
    let cases_i64: [(Op, ValType, fn(i64) -> WasmVal); 4] = [
        (Op::F32ConvertI64S, F32, |a| WasmVal::F32(a as f32)),
        (Op::F32ConvertI64U, F32, |a| WasmVal::F32(a as u64 as f32)),
        (Op::F64ConvertI64S, F64, |a| WasmVal::F64(a as f64)),
        (Op::F64ConvertI64U, F64, |a| WasmVal::F64(a as u64 as f64)),
    ];
    for (op, result, reference) in cases_i64 {
        check_unop(&op, I64, result, I64_SAMPLES, WasmVal::I64, Nan::Exact, |a| Ok(reference(a)));
    }
    let u64_max = WasmVal::I64(-1);
    let above_2_63 = WasmVal::I64(((1_u64 << 63) + 1) as i64);
    assert_eq!(eval(&[I64], F64, Op::F64ConvertI64U, &[u64_max]), ok_f64(pow2(64)));
    assert_eq!(eval(&[I64], F64, Op::F64ConvertI64U, &[above_2_63]), ok_f64(pow2(63)));
    assert_eq!(eval(&[I64], F32, Op::F32ConvertI64U, &[u64_max]), ok_f32(pow2(64) as f32));
    assert_eq!(eval(&[I64], F32, Op::F32ConvertI64U, &[above_2_63]), ok_f32(pow2(63) as f32));
    assert_eq!(eval(&[I32], F64, Op::F64ConvertI32U, &[WasmVal::I32(-1)]), ok_f64(4_294_967_295.0));
    assert_eq!(eval(&[I32], F32, Op::F32ConvertI32U, &[WasmVal::I32(-1)]), ok_f32(4_294_967_296.0));
    assert_eq!(eval(&[I64], F64, Op::F64ConvertI64S, &[WasmVal::I64(i64::MIN)]), ok_f64(-pow2(63)));
}

/// The trapping truncation of `x` (exactly widened to `f64`): `NaN` traps
/// `InvalidConversionToInt`, values whose truncation `in_range` rejects trap `IntOverflow`.
fn trunc_ref(x: f64, in_range: fn(f64) -> bool, ok: impl FnOnce() -> WasmVal) -> Outcome {
    if x.is_nan() {
        Err(TrapCode::InvalidConversionToInt)
    } else if in_range(x) {
        Ok(ok())
    } else {
        Err(TrapCode::IntOverflow)
    }
}

const fn i32_s_range(x: f64) -> bool {
    x > -2_147_483_649.0 && x < 2_147_483_648.0
}

const fn i32_u_range(x: f64) -> bool {
    x > -1.0 && x < 4_294_967_296.0
}

fn i64_s_range(x: f64) -> bool {
    x >= -pow2(63) && x < pow2(63)
}

fn i64_u_range(x: f64) -> bool {
    x > -1.0 && x < pow2(64)
}

#[test]
fn trapping_float_to_int_matrix() {
    let f32s = f32_samples();
    let f64s = f64_samples();
    let w32: fn(f32) -> WasmVal = WasmVal::F32;
    let w64: fn(f64) -> WasmVal = WasmVal::F64;
    check_unop(&Op::I32TruncF32S, F32, I32, &f32s, w32, Nan::Exact, |a| trunc_ref(f64::from(a), i32_s_range, || WasmVal::I32(a as i32)));
    check_unop(&Op::I32TruncF32U, F32, I32, &f32s, w32, Nan::Exact, |a| trunc_ref(f64::from(a), i32_u_range, || WasmVal::I32(a as u32 as i32)));
    check_unop(&Op::I64TruncF32S, F32, I64, &f32s, w32, Nan::Exact, |a| trunc_ref(f64::from(a), i64_s_range, || WasmVal::I64(a as i64)));
    check_unop(&Op::I64TruncF32U, F32, I64, &f32s, w32, Nan::Exact, |a| trunc_ref(f64::from(a), i64_u_range, || WasmVal::I64(a as u64 as i64)));
    check_unop(&Op::I32TruncF64S, F64, I32, &f64s, w64, Nan::Exact, |a| trunc_ref(a, i32_s_range, || WasmVal::I32(a as i32)));
    check_unop(&Op::I32TruncF64U, F64, I32, &f64s, w64, Nan::Exact, |a| trunc_ref(a, i32_u_range, || WasmVal::I32(a as u32 as i32)));
    check_unop(&Op::I64TruncF64S, F64, I64, &f64s, w64, Nan::Exact, |a| trunc_ref(a, i64_s_range, || WasmVal::I64(a as i64)));
    check_unop(&Op::I64TruncF64U, F64, I64, &f64s, w64, Nan::Exact, |a| trunc_ref(a, i64_u_range, || WasmVal::I64(a as u64 as i64)));
}

#[test]
fn trapping_float_to_int_boundaries() {
    let w: fn(f64) -> WasmVal = WasmVal::F64;
    let i32_s = OpFn::new(&[F64], I32, Op::I32TruncF64S);
    assert_eq!(i32_s.call(&[w(-2_147_483_648.0)]), ok_i32(i32::MIN));
    assert_eq!(i32_s.call(&[w(-2_147_483_648.9)]), ok_i32(i32::MIN));
    assert_eq!(i32_s.call(&[w(2_147_483_647.9)]), ok_i32(i32::MAX));
    assert_eq!(i32_s.call(&[w(2_147_483_648.0)]), Err(TrapCode::IntOverflow));
    assert_eq!(i32_s.call(&[w(-2_147_483_649.0)]), Err(TrapCode::IntOverflow));
    assert_eq!(i32_s.call(&[w(-0.99)]), ok_i32(0));
    assert_eq!(i32_s.call(&[w(f64::NAN)]), Err(TrapCode::InvalidConversionToInt));
    assert_eq!(i32_s.call(&[w(f64::INFINITY)]), Err(TrapCode::IntOverflow));
    assert_eq!(i32_s.call(&[w(f64::NEG_INFINITY)]), Err(TrapCode::IntOverflow));

    let i32_u = OpFn::new(&[F64], I32, Op::I32TruncF64U);
    assert_eq!(i32_u.call(&[w(-0.99)]), ok_i32(0));
    assert_eq!(i32_u.call(&[w(-0.0)]), ok_i32(0));
    assert_eq!(i32_u.call(&[w(-1.0)]), Err(TrapCode::IntOverflow));
    assert_eq!(i32_u.call(&[w(4_294_967_295.9)]), ok_i32(-1));
    assert_eq!(i32_u.call(&[w(4_294_967_296.0)]), Err(TrapCode::IntOverflow));
    assert_eq!(i32_u.call(&[w(2_147_483_648.0)]), ok_i32(i32::MIN));
    assert_eq!(i32_u.call(&[w(-f64::NAN)]), Err(TrapCode::InvalidConversionToInt));

    let i64_s = OpFn::new(&[F64], I64, Op::I64TruncF64S);
    assert_eq!(i64_s.call(&[w(-pow2(63))]), ok_i64(i64::MIN));
    assert_eq!(i64_s.call(&[w(pow2(63) - 1024.0)]), ok_i64(i64::MAX - 1023));
    assert_eq!(i64_s.call(&[w(pow2(63))]), Err(TrapCode::IntOverflow));
    assert_eq!(i64_s.call(&[w(-pow2(63) - 2048.0)]), Err(TrapCode::IntOverflow));
    assert_eq!(i64_s.call(&[w(f64::NAN)]), Err(TrapCode::InvalidConversionToInt));

    let i64_u = OpFn::new(&[F64], I64, Op::I64TruncF64U);
    assert_eq!(i64_u.call(&[w(-0.99)]), ok_i64(0));
    assert_eq!(i64_u.call(&[w(-1.0)]), Err(TrapCode::IntOverflow));
    assert_eq!(i64_u.call(&[w(pow2(63))]), ok_i64(i64::MIN));
    assert_eq!(i64_u.call(&[w(pow2(64) - 2048.0)]), ok_i64((u64::MAX - 2047) as i64));
    assert_eq!(i64_u.call(&[w(pow2(64))]), Err(TrapCode::IntOverflow));
    assert_eq!(i64_u.call(&[w(f64::NAN)]), Err(TrapCode::InvalidConversionToInt));

    let wf: fn(f32) -> WasmVal = WasmVal::F32;
    let i32_s_f32 = OpFn::new(&[F32], I32, Op::I32TruncF32S);
    assert_eq!(i32_s_f32.call(&[wf(-2_147_483_648.0)]), ok_i32(i32::MIN));
    assert_eq!(i32_s_f32.call(&[wf(2_147_483_648.0)]), Err(TrapCode::IntOverflow));
    assert_eq!(i32_s_f32.call(&[wf(f32::NAN)]), Err(TrapCode::InvalidConversionToInt));
    let i32_u_f32 = OpFn::new(&[F32], I32, Op::I32TruncF32U);
    assert_eq!(i32_u_f32.call(&[wf(-0.99)]), ok_i32(0));
    assert_eq!(i32_u_f32.call(&[wf(-1.0)]), Err(TrapCode::IntOverflow));
    assert_eq!(i32_u_f32.call(&[wf(4_294_967_296.0)]), Err(TrapCode::IntOverflow));
    let i64_u_f32 = OpFn::new(&[F32], I64, Op::I64TruncF32U);
    assert_eq!(i64_u_f32.call(&[wf(pow2(64) as f32)]), Err(TrapCode::IntOverflow));
    assert_eq!(i64_u_f32.call(&[wf(pow2(63) as f32)]), ok_i64(i64::MIN));
}

#[test]
fn saturating_float_to_int() {
    let f32s = f32_samples();
    let f64s = f64_samples();
    let w32: fn(f32) -> WasmVal = WasmVal::F32;
    let w64: fn(f64) -> WasmVal = WasmVal::F64;
    // Rust's `as` casts saturate and map `NaN` to 0, exactly like `trunc_sat`.
    check_unop(&Op::I32TruncSatF32S, F32, I32, &f32s, w32, Nan::Exact, |a| ok_i32(a as i32));
    check_unop(&Op::I32TruncSatF32U, F32, I32, &f32s, w32, Nan::Exact, |a| ok_i32(a as u32 as i32));
    check_unop(&Op::I32TruncSatF64S, F64, I32, &f64s, w64, Nan::Exact, |a| ok_i32(a as i32));
    check_unop(&Op::I32TruncSatF64U, F64, I32, &f64s, w64, Nan::Exact, |a| ok_i32(a as u32 as i32));
    check_unop(&Op::I64TruncSatF32S, F32, I64, &f32s, w32, Nan::Exact, |a| ok_i64(a as i64));
    check_unop(&Op::I64TruncSatF32U, F32, I64, &f32s, w32, Nan::Exact, |a| ok_i64(a as u64 as i64));
    check_unop(&Op::I64TruncSatF64S, F64, I64, &f64s, w64, Nan::Exact, |a| ok_i64(a as i64));
    check_unop(&Op::I64TruncSatF64U, F64, I64, &f64s, w64, Nan::Exact, |a| ok_i64(a as u64 as i64));

    let sat = |op: Op, param: ValType, result: ValType, x: f64| {
        let arg = if param == F32 { WasmVal::F32(x as f32) } else { WasmVal::F64(x) };
        eval(&[param], result, op, &[arg])
    };
    for param in [F32, F64] {
        let (s32, u32_, s64, u64_) = if param == F32 {
            (Op::I32TruncSatF32S, Op::I32TruncSatF32U, Op::I64TruncSatF32S, Op::I64TruncSatF32U)
        } else {
            (Op::I32TruncSatF64S, Op::I32TruncSatF64U, Op::I64TruncSatF64S, Op::I64TruncSatF64U)
        };
        assert_eq!(sat(s32.clone(), param, I32, f64::NAN), ok_i32(0));
        assert_eq!(sat(s32.clone(), param, I32, f64::INFINITY), ok_i32(i32::MAX));
        assert_eq!(sat(s32, param, I32, f64::NEG_INFINITY), ok_i32(i32::MIN));
        assert_eq!(sat(u32_.clone(), param, I32, f64::NAN), ok_i32(0));
        assert_eq!(sat(u32_.clone(), param, I32, f64::INFINITY), ok_i32(-1));
        assert_eq!(sat(u32_.clone(), param, I32, f64::NEG_INFINITY), ok_i32(0));
        assert_eq!(sat(u32_, param, I32, -0.99), ok_i32(0));
        assert_eq!(sat(s64.clone(), param, I64, f64::NAN), ok_i64(0));
        assert_eq!(sat(s64.clone(), param, I64, f64::INFINITY), ok_i64(i64::MAX));
        assert_eq!(sat(s64, param, I64, f64::NEG_INFINITY), ok_i64(i64::MIN));
        assert_eq!(sat(u64_.clone(), param, I64, f64::NAN), ok_i64(0));
        assert_eq!(sat(u64_.clone(), param, I64, f64::INFINITY), ok_i64(-1));
        assert_eq!(sat(u64_, param, I64, f64::NEG_INFINITY), ok_i64(0));
    }
    assert_eq!(sat(Op::I32TruncSatF64S, F64, I32, 2_147_483_648.0), ok_i32(i32::MAX));
    assert_eq!(sat(Op::I32TruncSatF64S, F64, I32, -2_147_483_649.0), ok_i32(i32::MIN));
    assert_eq!(sat(Op::I32TruncSatF64U, F64, I32, 4_294_967_296.0), ok_i32(-1));
}
