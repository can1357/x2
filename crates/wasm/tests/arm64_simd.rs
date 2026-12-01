//! arm64 `v128` plumbing: calls whose FP/SIMD-class arguments overflow to the stack (direct and
//! through `call_indirect`), multi-value `v128` results through the return buffer, deep operand
//! spills across calls, control-flow merges, and the memory and lane instructions against a
//! reference model. Exported signatures stay scalar so the tests exercise only compiled code.
#![cfg(target_arch = "aarch64")]

use wasm::compile::disassemble_artifact;
use wasm::test_builder::{FuncBuilder, ModuleBuilder};
use wasm::types::{BlockType, MemArg, Op, SimdOp};
use wasm::{ArchFeatures, Engine, Imports, Instance, TargetArch, TrapCode, ValType, WasmError, WasmVal};

use SimdOp as S;
use ValType::{F64, I32, I64, V128};

fn simd(f: &mut FuncBuilder, op: SimdOp) -> &mut FuncBuilder {
    f.op(Op::Simd(op))
}

const fn mem(offset: u32) -> MemArg {
    MemArg { align: 0, offset }
}

fn instance(m: &ModuleBuilder) -> Instance {
    let compiled = Engine::new().compile(&m.build()).expect("compile failed");
    Instance::new(&compiled, &Imports::new()).expect("instantiate failed")
}

fn call(inst: &Instance, name: &str, args: &[WasmVal]) -> Result<i64, TrapCode> {
    match inst.call(name, args) {
        Ok(results) => match results.as_slice() {
            [WasmVal::I64(v)] => Ok(*v),
            other => panic!("unexpected results {other:?}"),
        },
        Err(WasmError::Trap(trap)) => Err(trap.code),
        Err(other) => panic!("`{name}` failed without trapping: {other}"),
    }
}

/// Pushes `i64x2(lo, hi)` built from the i64 local `seed`: `lo = seed + k`, `hi = seed * k`.
fn push_vec(f: &mut FuncBuilder, seed: u32, k: i64) {
    f.local_get(seed).i64_const(k).op(Op::I64Add);
    simd(f, S::I64x2Splat).local_get(seed).i64_const(k).op(Op::I64Mul);
    simd(f, S::I64x2ReplaceLane(1));
}

const fn vec_of(seed: i64, k: i64) -> (i64, i64) {
    (seed.wrapping_add(k), seed.wrapping_mul(k))
}

/// Pops a `v128` and leaves `lane0 * a + lane1 * b` (an i64), using local `tmp` (v128).
fn fold_vec(f: &mut FuncBuilder, tmp: u32, a: i64, b: i64) {
    f.local_set(tmp).local_get(tmp);
    simd(f, S::I64x2ExtractLane(0)).i64_const(a).op(Op::I64Mul).local_get(tmp);
    simd(f, S::I64x2ExtractLane(1)).i64_const(b).op(Op::I64Mul).op(Op::I64Add);
}

#[test]
fn fpr_class_arguments_overflow_to_stack_words() {
    // f64 + 9 v128 fill v0-v7 and put two v128 (four words) on the stack; i32 stays in w0.
    let mut params = vec![F64];
    params.extend([V128; 9]);
    params.push(I32);
    let mut m = ModuleBuilder::new();
    m.table(ValType::FuncRef, 1, None);
    let callee_ty = m.type_index(&params, &[I64]);
    let callee = m.func_with_type(callee_ty, |f| {
        let tmp = f.local(V128);
        f.local_get(0).op(Op::I64TruncF64S).local_get(10).op(Op::I64ExtendI32S).op(Op::I64Add);
        for i in 0..9 {
            f.local_get(1 + i);
            fold_vec(f, tmp, i64::from(i) + 1, i64::from(i) + 11);
            f.op(Op::I64Add);
        }
    });
    m.active_elem(0, 0, &[callee]);
    for (name, indirect) in [("direct", false), ("indirect", true)] {
        let caller = m.func(&[I64], &[I64], |f| {
            f.f64_const(-7.0);
            for k in 0..9 {
                push_vec(f, 0, k);
            }
            f.i32_const(-3);
            if indirect {
                f.i32_const(0).op(Op::CallIndirect { type_idx: callee_ty, table_idx: 0 });
            } else {
                f.call(callee);
            }
        });
        m.export_func(name, caller);
    }
    let inst = instance(&m);
    let seed = 0x1234_5678_9abc_i64;
    let expected = (0..9).fold(-10i64, |acc, k| {
        let (lo, hi) = vec_of(seed, k);
        acc.wrapping_add(lo.wrapping_mul(k + 1)).wrapping_add(hi.wrapping_mul(k + 11))
    });
    assert_eq!(call(&inst, "direct", &[WasmVal::I64(seed)]), Ok(expected));
    assert_eq!(call(&inst, "indirect", &[WasmVal::I64(seed)]), Ok(expected));
}

#[test]
fn multi_value_v128_results_use_the_return_buffer() {
    let mut m = ModuleBuilder::new();
    // Three v128 results exceed the two FP/SIMD result registers.
    let callee = m.func(&[I64], &[V128, I32, V128, V128], |f| {
        push_vec(f, 0, 1);
        f.i32_const(5);
        push_vec(f, 0, 2);
        push_vec(f, 0, 3);
    });
    // Two v128 results come back in q0/q1, reversed so the shuffle must swap them.
    let pair = m.func(&[V128, V128], &[V128, V128], |f| {
        f.local_get(1).local_get(0);
    });
    let caller = m.func(&[I64], &[I64], |f| {
        let tmp = f.local(V128);
        let n = f.local(I32);
        f.local_get(0).call(callee);
        fold_vec(f, tmp, 1, 2);
        f.local_set(0);
        fold_vec(f, tmp, 3, 4);
        f.local_get(0).op(Op::I64Add).local_set(0);
        f.local_set(n);
        fold_vec(f, tmp, 5, 6);
        f.local_get(0).op(Op::I64Add).local_get(n).op(Op::I64ExtendI32U).op(Op::I64Add).local_set(0);
        // pair(a, b) = (b, a): fold the second result first.
        f.i64_const(10);
        simd(f, S::I64x2Splat).i64_const(20);
        simd(f, S::I64x2Splat).call(pair);
        fold_vec(f, tmp, 1, 1);
        f.local_get(0).op(Op::I64Add).local_set(0);
        fold_vec(f, tmp, 100, 0);
        f.local_get(0).op(Op::I64Add);
    });
    m.export_func("run", caller);
    let inst = instance(&m);
    let seed = -0x0fed_cba9_8765_i64;
    let lane = |k, a: i64, b: i64| {
        let (lo, hi) = vec_of(seed, k);
        lo.wrapping_mul(a).wrapping_add(hi.wrapping_mul(b))
    };
    // Results are popped top-first: v3 (1, 2), v2 (3, 4), n, v1 (5, 6).
    let expected = lane(3, 1, 2)
        .wrapping_add(lane(2, 3, 4))
        .wrapping_add(5)
        .wrapping_add(lane(1, 5, 6))
        .wrapping_add(10 + 10)
        .wrapping_add(20 * 100);
    assert_eq!(call(&inst, "run", &[WasmVal::I64(seed)]), Ok(expected));
}

#[test]
fn deep_v128_operand_stack_spills_across_calls() {
    const DEPTH: i64 = 40;
    let mut m = ModuleBuilder::new();
    let helper = m.func(&[I64], &[I64], |f| {
        f.local_get(0).i64_const(3).op(Op::I64Mul);
    });
    let run = m.func(&[I64], &[I64], |f| {
        let acc = f.local(I64);
        for k in 0..DEPTH {
            push_vec(f, 0, k);
        }
        // A call with every vector live forces them all into 16-byte frame slots.
        f.local_get(0).call(helper).local_set(acc);
        for k in (0..DEPTH).rev() {
            let lane = u8::try_from(k % 2).unwrap();
            simd(f, S::I64x2ExtractLane(lane)).local_get(acc).op(Op::I64Add).local_set(acc);
        }
        f.local_get(acc);
    });
    m.export_func("run", run);
    let inst = instance(&m);
    let seed = 0x7766_5544_3322_1100_i64;
    let expected = (0..DEPTH).fold(seed.wrapping_mul(3), |acc, k| {
        let (lo, hi) = vec_of(seed, k);
        acc.wrapping_add(if k % 2 == 0 { lo } else { hi })
    });
    assert_eq!(call(&inst, "run", &[WasmVal::I64(seed)]), Ok(expected));
}

#[test]
fn v128_flows_through_blocks_select_br_table_and_locals() {
    let mut m = ModuleBuilder::new();
    let bt = m.type_index(&[V128], &[V128, V128]);
    let run = m.func(&[I32, I64, I64], &[I64], |f| {
        let (v, zero, tmp) = (f.local(V128), f.local(V128), f.local(V128));
        // if (v128) c then splat a else splat b
        f.local_get(0).if_(BlockType::Value(V128)).local_get(1);
        simd(f, S::I64x2Splat).else_().local_get(2);
        simd(f, S::I64x2Splat).end().local_tee(v);
        // select(v, replace_lane(v, 1, 99), c)
        f.local_get(v).i64_const(99);
        simd(f, S::I64x2ReplaceLane(1)).local_get(0).op(Op::Select);
        // A two-result block with a v128 parameter, left through br_table.
        f.block(BlockType::TypeIdx(bt)).local_get(zero).local_get(0).op(Op::BrTable { targets: vec![0, 0].into(), default: 0 }).end();
        fold_vec(f, tmp, 1000, 7);
        f.local_set(1);
        fold_vec(f, tmp, 1, 3);
        f.local_get(1).op(Op::I64Add);
    });
    m.export_func("run", run);
    let inst = instance(&m);
    let run = |c: i32, a: i64, b: i64| call(&inst, "run", &[WasmVal::I32(c), WasmVal::I64(a), WasmVal::I64(b)]);
    // c != 0: selected = (a, a); the zeroed local contributes nothing.
    assert_eq!(run(1, 5, 6), Ok(5 + 3 * 5));
    // c == 0: selected = (b, 99).
    assert_eq!(run(0, 5, 6), Ok(6 + 3 * 99));
}

const DATA_LEN: usize = 48;

fn data() -> [u8; DATA_LEN] {
    core::array::from_fn(|i| (i * 37 + 0x85) as u8)
}

/// Reference model of the vector each load kind produces at `addr + offset`.
fn reference(op: SimdOp, at: usize) -> [u8; 16] {
    let bytes = data();
    let base = [0xa5u8; 16];
    let read = |n: usize| &bytes[at..at + n];
    let mut out = [0u8; 16];
    match op {
        S::V128Load(_) => out.copy_from_slice(read(16)),
        S::V128Load8x8S(_) | S::V128Load8x8U(_) => {
            for (i, &b) in read(8).iter().enumerate() {
                let v = if matches!(op, S::V128Load8x8S(_)) { i16::from(b as i8) as u16 } else { u16::from(b) };
                out[2 * i..2 * i + 2].copy_from_slice(&v.to_le_bytes());
            }
        }
        S::V128Load16x4S(_) | S::V128Load16x4U(_) => {
            for i in 0..4 {
                let h = u16::from_le_bytes([read(8)[2 * i], read(8)[2 * i + 1]]);
                let v = if matches!(op, S::V128Load16x4S(_)) { i32::from(h as i16) as u32 } else { u32::from(h) };
                out[4 * i..4 * i + 4].copy_from_slice(&v.to_le_bytes());
            }
        }
        S::V128Load32x2S(_) | S::V128Load32x2U(_) => {
            for i in 0..2 {
                let w = u32::from_le_bytes(read(8)[4 * i..4 * i + 4].try_into().unwrap());
                let v = if matches!(op, S::V128Load32x2S(_)) { i64::from(w as i32) as u64 } else { u64::from(w) };
                out[8 * i..8 * i + 8].copy_from_slice(&v.to_le_bytes());
            }
        }
        S::V128Load8Splat(_) | S::V128Load16Splat(_) | S::V128Load32Splat(_) | S::V128Load64Splat(_) => {
            let n = op.access_width().unwrap() as usize;
            for chunk in out.chunks_mut(n) {
                chunk.copy_from_slice(read(n));
            }
        }
        S::V128Load32Zero(_) | S::V128Load64Zero(_) => {
            let n = op.access_width().unwrap() as usize;
            out[..n].copy_from_slice(read(n));
        }
        _ => {
            let n = op.access_width().unwrap() as usize;
            let lane = usize::from(op.lane().unwrap());
            out = base;
            out[n * lane..n * (lane + 1)].copy_from_slice(read(n));
        }
    }
    out
}

fn fold_bytes(v: [u8; 16]) -> i64 {
    let lo = i64::from_le_bytes(v[..8].try_into().unwrap());
    let hi = i64::from_le_bytes(v[8..].try_into().unwrap());
    lo.wrapping_mul(3).wrapping_add(hi.wrapping_mul(5))
}

/// The `--wasm-dump=asm` listing of a `v128` function: every instruction the backend emits for
/// these forms decodes to a mnemonic, and none is left as raw data.
#[test]
fn arm64_listings_show_decoded_simd_instructions() {
    let mut m = ModuleBuilder::new();
    m.memory(1, None);
    m.active_data(0, 0, &data());
    // Copies memory through a `v128` local, then accumulates one lane from each load form.
    let run = m.func(&[I32], &[I64], |f| {
        let (acc, tmp) = (f.local(I64), f.local(V128));
        f.i64_const(0).local_set(acc);
        f.local_get(0);
        simd(f, S::V128Load(mem(0)));
        f.local_set(tmp);
        f.local_get(0).local_get(tmp);
        simd(f, S::V128Store(mem(0x40)));
        // Widening load (sxtl), signed byte lane (smov), unsigned byte lane (umov).
        f.local_get(0);
        simd(f, S::V128Load8x8S(mem(1)));
        simd(f, S::I8x16ExtractLaneS(2));
        f.op(Op::I64ExtendI32S).local_get(acc).op(Op::I64Add).local_set(acc);
        f.local_get(0);
        simd(f, S::V128Load8x8U(mem(1)));
        simd(f, S::I8x16ExtractLaneU(3));
        f.op(Op::I64ExtendI32U).local_get(acc).op(Op::I64Add).local_set(acc);
        // Splat from a GPR (dup), a splice of a loaded lane (ld1), and a wide lane move.
        f.local_get(0);
        simd(f, S::V128Load16Splat(mem(7)));
        simd(f, S::I16x8ExtractLaneS(1));
        f.op(Op::I64ExtendI32S).local_get(acc).op(Op::I64Add).local_set(acc);
        f.local_get(0);
        f.local_get(0);
        simd(f, S::I8x16Splat);
        f.i64_const(3);
        simd(f, S::I64x2ReplaceLane(1));
        simd(f, S::V128Load8Lane(mem(3), 5));
        simd(f, S::I64x2ExtractLane(0));
        f.local_get(acc).op(Op::I64Add).local_set(acc);
        f.local_get(0);
        simd(f, S::V128Load32x2U(mem(4)));
        simd(f, S::I32x4ExtractLane(2));
        f.op(Op::I64ExtendI32U).local_get(acc).op(Op::I64Add);
    });
    m.export_func("run", run);
    // A leaf keeps its `v128` parameters in `q` registers and copies them for lane writes.
    let leaf = m.func(&[V128, V128], &[V128], |f| {
        f.local_get(1).local_get(0);
        simd(f, S::I64x2ExtractLane(0)).i64_const(2).op(Op::I64Mul);
        simd(f, S::I64x2ReplaceLane(1));
    });
    m.export_func("leaf", leaf);
    let bytes = m.build();
    let (module, artifact) = Engine::new()
        .compile_for(&bytes, TargetArch::Arm64, ArchFeatures::Arm64)
        .expect("arm64 compile failed");
    let listing = disassemble_artifact(&module, &artifact);
    assert!(!listing.contains(".word"), "undecoded instruction in listing:");
    for needle in ["ldr q", "str q", "ld1r", "ld1 {", "dup v", "sxtl", "uxtl", "smov ", "umov ", "mov v"] {
        assert!(listing.contains(needle), "no `{needle}` in listing");
    }
    let leaf = listing.split("\n;; ").find(|s| s.starts_with("func_1")).expect("func_1 section");
    assert!(!leaf.contains(".word"), "undecoded instruction in the leaf");
    assert!(leaf.contains("mov v"), "leaf does not copy vector registers");
}

/// Every instruction the vector lowering emits must decode to a mnemonic in the `asm` listing,
/// with the forms the shared reference test does not exercise through the decoder.
#[test]
fn arm64_listings_show_decoded_vector_instructions() {
    let mut m = ModuleBuilder::new();
    m.memory(1, None);
    let ops = [
        S::V128Not, S::V128And, S::V128AndNot, S::V128Or, S::V128Xor, S::V128Bitselect,
        S::V128AnyTrue, S::I8x16AllTrue, S::I16x8AllTrue, S::I32x4AllTrue, S::I64x2AllTrue,
        S::I8x16Bitmask, S::I16x8Bitmask, S::I32x4Bitmask, S::I64x2Bitmask,
        S::I8x16Add, S::I16x8Mul, S::I32x4Add, S::I64x2Add, S::I64x2Sub,
        S::I8x16AddSatS, S::I16x8SubSatU, S::I8x16MinS, S::I16x8MaxU, S::I32x4MinU,
        S::I8x16AvgrU, S::I16x8Q15mulrSatS, S::I32x4DotI16x8S, S::I64x2Mul,
        S::I8x16Eq, S::I16x8LtS, S::I32x4GtU, S::I64x2GeS, S::F32x4Ne, S::F64x2Lt,
        S::I8x16Abs, S::I16x8Neg, S::I32x4Abs, S::I64x2Neg, S::I8x16Popcnt,
        S::I16x8ExtaddPairwiseI8x16S, S::I32x4ExtaddPairwiseI16x8U,
        S::I8x16NarrowI16x8S, S::I8x16NarrowI16x8U, S::I16x8NarrowI32x4S, S::I16x8NarrowI32x4U,
        S::I16x8ExtendLowI8x16S, S::I32x4ExtendHighI16x8U, S::I64x2ExtendLowI32x4U,
        S::I16x8ExtmulLowI8x16S, S::I32x4ExtmulHighI16x8U, S::I64x2ExtmulLowI32x4S,
        S::I8x16Shl, S::I16x8ShrS, S::I32x4ShrU, S::I64x2Shl, S::I64x2ShrS,
        S::I8x16Swizzle,
        S::I8x16Shuffle([0, 1, 2, 3, 4, 5, 6, 7, 16, 17, 18, 19, 20, 21, 22, 23]),
        S::F32x4Abs, S::F64x2Neg, S::F32x4Sqrt, S::F64x2Ceil, S::F32x4Floor, S::F64x2Trunc,
        S::F32x4Nearest, S::F64x2Add, S::F32x4Sub, S::F64x2Mul, S::F32x4Div, S::F64x2Min,
        S::F32x4Max, S::F64x2Pmin, S::F32x4Pmax,
        S::I32x4TruncSatF32x4S, S::I32x4TruncSatF32x4U, S::F32x4ConvertI32x4S,
        S::F32x4ConvertI32x4U, S::I32x4TruncSatF64x2SZero, S::I32x4TruncSatF64x2UZero,
        S::F64x2ConvertLowI32x4S, S::F64x2ConvertLowI32x4U, S::F32x4DemoteF64x2Zero,
        S::F64x2PromoteLowF32x4,
    ];
    for (index, op) in ops.iter().enumerate() {
        let func = m.func(&[I32], &[I32], |f| {
            for &ty in op.signature().0 {
                f.local_get(0);
                if ty == V128 {
                    simd(f, S::V128Load(mem(0)));
                }
            }
            simd(f, *op);
            if op.signature().1 == [V128] {
                simd(f, S::I32x4Bitmask);
            }
        });
        m.export_func(&format!("op{index}"), func);
    }
    let bytes = m.build();
    let (module, artifact) = Engine::new()
        .compile_for(&bytes, TargetArch::Arm64, ArchFeatures::Arm64)
        .expect("arm64 compile failed");
    let listing = disassemble_artifact(&module, &artifact);
    assert!(!listing.contains(".word"), "undecoded instruction in listing");
    for needle in [
        "mul v", "urhadd", "sqrdmulh", "sqxtn", "sqxtun", "uqxtn", "ushr ", "sshl", "ushl", "shl ", "neg v",
        "tbl v", "smull", "umull", "uzp", "addp", "bsl", "fcvtn", "fcvtl", "frintn", "frintp",
        "frintz", "fcvtzs", "scvtf", "ucvtf", "umaxv", "uminv", "addv", "cnt", "saddlp",
        "uaddlp", "eor", "and v", "bic", "orr", "not v", "fadd", "fsub", "fdiv", "fmax",
        "fcmgt", "cmgt", "cmhi", "uxtl", "sxtl", "mov v",
    ] {
        assert!(listing.contains(needle), "no `{needle}` in listing");
    }
}

#[test]
fn memory_loads_match_the_reference_model() {
    let ops = [
        S::V128Load(mem(3)),
        S::V128Load8x8S(mem(1)),
        S::V128Load8x8U(mem(1)),
        S::V128Load16x4S(mem(2)),
        S::V128Load16x4U(mem(2)),
        S::V128Load32x2S(mem(5)),
        S::V128Load32x2U(mem(5)),
        S::V128Load8Splat(mem(7)),
        S::V128Load16Splat(mem(7)),
        S::V128Load32Splat(mem(7)),
        S::V128Load64Splat(mem(7)),
        S::V128Load32Zero(mem(9)),
        S::V128Load64Zero(mem(9)),
        S::V128Load8Lane(mem(4), 13),
        S::V128Load16Lane(mem(4), 5),
        S::V128Load32Lane(mem(4), 2),
        S::V128Load64Lane(mem(4), 1),
    ];
    let mut m = ModuleBuilder::new();
    m.memory(1, None);
    m.active_data(0, 0, &data());
    for (i, &op) in ops.iter().enumerate() {
        for (suffix, constant) in [("", false), ("_const", true)] {
            let func = m.func(&[I32], &[I64], |f| {
                let tmp = f.local(V128);
                if constant {
                    f.i32_const(6);
                } else {
                    f.local_get(0);
                }
                if op.lane().is_some() {
                    f.i64_const(0xa5a5_a5a5_a5a5_a5a5_u64 as i64);
                    simd(f, S::I64x2Splat);
                }
                simd(f, op);
                fold_vec(f, tmp, 3, 5);
            });
            m.export_func(&format!("load{i}{suffix}"), func);
        }
    }
    let inst = instance(&m);
    for (i, &op) in ops.iter().enumerate() {
        let offset = op.memarg().unwrap().offset as usize;
        for at in [0usize, 6, 11] {
            let got = call(&inst, &format!("load{i}"), &[WasmVal::I32(at as i32)]);
            assert_eq!(got, Ok(fold_bytes(reference(op, at + offset))), "{} at {at}", op.name());
        }
        let got = call(&inst, &format!("load{i}_const"), &[WasmVal::I32(0)]);
        assert_eq!(got, Ok(fold_bytes(reference(op, 6 + offset))), "{} at constant 6", op.name());
    }
}

#[test]
fn stores_and_bounds_checks_cover_the_access_width() {
    const PAGE: i32 = 65536;
    let mut m = ModuleBuilder::new();
    m.memory(1, None);
    m.active_data(0, 0, &data());
    // Copies 16 bytes from 0 to `addr` (offset 0x200 exercises a computed address), then reads
    // back the first eight.
    let copy = m.func(&[I32], &[I64], |f| {
        f.local_get(0).i32_const(0);
        simd(f, S::V128Load(mem(0)));
        simd(f, S::V128Store(mem(0x200)));
        f.local_get(0).op(Op::I64Load(mem(0x200)));
    });
    m.export_func("copy", copy);
    for (name, op) in [
        ("store8", S::V128Store8Lane(mem(0), 13)),
        ("store16", S::V128Store16Lane(mem(0), 6)),
        ("store32", S::V128Store32Lane(mem(0), 3)),
        ("store64", S::V128Store64Lane(mem(0), 1)),
    ] {
        let func = m.func(&[I32], &[I64], |f| {
            f.local_get(0).i32_const(16);
            simd(f, S::V128Load(mem(0)));
            simd(f, op);
            f.local_get(0).op(Op::I64Load(mem(0)));
        });
        m.export_func(name, func);
    }
    let inst = instance(&m);
    let bytes = data();
    let le = |b: &[u8]| {
        let mut word = [0u8; 8];
        word[..b.len()].copy_from_slice(b);
        i64::from_le_bytes(word)
    };
    assert_eq!(call(&inst, "copy", &[WasmVal::I32(100)]), Ok(le(&bytes[..8])));
    let at = 200usize;
    for (name, width, lane) in [("store8", 1, 13), ("store16", 2, 6), ("store32", 4, 3), ("store64", 8, 1)] {
        let src = 16 + width * lane;
        let mut word = [0u8; 8];
        word[..width].copy_from_slice(&bytes[src..src + width]);
        assert_eq!(call(&inst, name, &[WasmVal::I32(at as i32)]), Ok(i64::from_le_bytes(word)), "{name}");
    }
    // The last in-bounds address of a 16-byte store at offset 0x200 is PAGE - 0x210.
    assert!(call(&inst, "copy", &[WasmVal::I32(PAGE - 0x210)]).is_ok());
    assert_eq!(call(&inst, "copy", &[WasmVal::I32(PAGE - 0x20f)]), Err(TrapCode::MemoryOutOfBounds));
    assert_eq!(call(&inst, "store64", &[WasmVal::I32(PAGE - 7)]), Err(TrapCode::MemoryOutOfBounds));
}

#[test]
fn lane_extraction_extends_and_replacement_keeps_other_lanes() {
    let mut m = ModuleBuilder::new();
    // v = i8x16 splat 0x80 with lane 3 replaced by 0x7f; checks signed/unsigned extraction of
    // every width plus float lanes, combined into one i64.
    let run = m.func(&[I32, F64], &[I64], |f| {
        let v = f.local(V128);
        f.local_get(0);
        simd(f, S::I8x16Splat).i32_const(0x7f);
        simd(f, S::I8x16ReplaceLane(3)).local_get(1);
        simd(f, S::F64x2ReplaceLane(1)).local_tee(v);
        simd(f, S::I8x16ExtractLaneS(2)).op(Op::I64ExtendI32U).local_get(v);
        simd(f, S::I8x16ExtractLaneU(3)).op(Op::I64ExtendI32U).i64_const(32).op(Op::I64Shl).op(Op::I64Add);
        f.local_get(v);
        simd(f, S::I16x8ExtractLaneS(0)).op(Op::I64ExtendI32S).op(Op::I64Add).local_get(v);
        simd(f, S::I16x8ExtractLaneU(1)).op(Op::I64ExtendI32U).op(Op::I64Add).local_get(v);
        simd(f, S::F64x2ExtractLane(1)).op(Op::I64TruncF64S).op(Op::I64Add).local_get(v);
        simd(f, S::F32x4ExtractLane(0)).op(Op::I32ReinterpretF32).op(Op::I64ExtendI32U).op(Op::I64Add);
    });
    m.export_func("run", run);
    let inst = instance(&m);
    let got = call(&inst, "run", &[WasmVal::I32(0x180), WasmVal::F64(-12.5)]);
    // i16x8 lane 1 spans bytes 2 (0x80) and 3 (0x7f, replaced): 0x7f80.
    let expected = i64::from((-128i32) as u32) + (0x7f_i64 << 32) - 32640 + 0x7f80 - 12 + 0x7f80_8080;
    assert_eq!(got, Ok(expected));
}

