//! The x86-64 backend, verified on any host (Apple Silicon included): modules exercising
//! every numeric, float, conversion, memory, bulk-memory, table and control operator are
//! compiled for `TargetArch::X64` with both the SSE2 baseline and the full extension set
//! (SSE4.1, BMI1/2, POPCNT, LZCNT), disassembled with `isa::x64`, and checked for
//! undecodable bytes, `rbp` frames, and the key instruction selections.

use isa::x64::CpuFeatures;
use wasm::compile::disassemble_artifact;
use wasm::test_builder::{FuncBuilder, ModuleBuilder};
use wasm::types::{BlockType, InitExpr, MemArg, Op, SimdOp};
use wasm::{ArchFeatures, Engine, TargetArch, ValType, WasmError};

use ValType::{F32, F64, FuncRef, I32, I64};

// ─────────────────────────────────────────────────────────────────────────────
// Harness
// ─────────────────────────────────────────────────────────────────────────────

/// Every optional extension the backend uses.
const FULL: CpuFeatures = CpuFeatures {
    sse4_1: true,
    bmi1: true,
    bmi2: true,
    popcnt: true,
    lzcnt: true,
    ..CpuFeatures::BASELINE
};

/// Compiles `bytes` for x86-64 with `features` and returns the checked listing.
fn listing(bytes: &[u8], features: CpuFeatures) -> String {
    let (module, artifact) = Engine::new()
        .compile_for(bytes, TargetArch::X64, ArchFeatures::X64(features))
        .unwrap_or_else(|e| panic!("x86-64 compilation failed ({features:?}): {e}"));
    assert_eq!(artifact.arch, TargetArch::X64);
    assert_eq!(artifact.func_offsets.len(), module.funcs.len());
    assert_eq!(artifact.func_sizes.len(), module.funcs.len());
    assert!(artifact.func_sizes.iter().all(|&size| size > 0), "every function has code");
    let text = disassemble_artifact(&module, &artifact);
    check_well_formed(&text, features);
    text
}

/// The instruction texts of a listing section (offsets and target annotations removed).
fn insns(section: &str) -> impl Iterator<Item = &str> {
    section
        .lines()
        .filter(|line| line.starts_with("  "))
        .filter_map(|line| line.trim_start().split_once("  "))
        .map(|(_, text)| text.split(';').next().unwrap_or("").trim())
}

/// Whether some instruction of `text` satisfies `pred`.
fn has(text: &str, pred: impl Fn(&str) -> bool) -> bool {
    insns(text).any(pred)
}

/// Whether some instruction of `text` has mnemonic `mnemonic`.
fn has_mnemonic(text: &str, mnemonic: &str) -> bool {
    has(text, |insn| insn.split_whitespace().next() == Some(mnemonic))
}

/// No undecodable bytes or unbalanced frames. Register-only leaves need neither an
/// `rbp` prologue nor frame-relative operands.
fn check_well_formed(text: &str, features: CpuFeatures) {
    let unknown: Vec<&str> = text.lines().filter(|line| line.contains(".byte")).collect();
    assert!(
        unknown.is_empty(),
        "undecodable bytes ({features:?}):\n{}\n\nfull listing:\n{text}",
        unknown.join("\n")
    );
    let mut funcs = 0;
    let mut trampolines = 0;
    for section in text.split("\n;; ").skip(1) {
        let header = section.lines().next().unwrap_or("");
        if section.starts_with("func_") {
            funcs += 1;
            let framed = has(section, |i| i == "push rbp");
            assert_eq!(framed, has(section, |i| i == "pop rbp"), "unbalanced frame in {header}:\n{section}");
            if !framed {
                assert!(!has(section, |i| i.contains("rbp")), "frameless function uses rbp in {header}:\n{section}");
            }
            assert!(has(section, |i| i == "ret"), "no `ret` in {header}:\n{section}");
        } else if section.starts_with("trampoline") {
            trampolines += 1;
            assert!(has(section, |i| i == "ret"), "no `ret` in {header}:\n{section}");
        }
    }
    assert!(funcs > 0, "listing without functions:\n{text}");
    assert!(trampolines > 0, "listing without trampolines:\n{text}");
}

/// Compiles `bytes` with both feature sets.
fn both(bytes: &[u8]) -> (String, String) {
    (listing(bytes, CpuFeatures::BASELINE), listing(bytes, FULL))
}

/// Defines and exports `f(params) = op(params...)`.
fn op_func(m: &mut ModuleBuilder, params: &[ValType], result: ValType, op: Op) {
    let count = params.len() as u32;
    let f = m.func(params, &[result], move |f| {
        for i in 0..count {
            f.local_get(i);
        }
        f.op(op);
    });
    m.export_func(&format!("f{f}"), f);
}

/// Defines and exports `f(x) = op(x, rhs)` with an immediate `rhs`.
fn op_const_rhs(m: &mut ModuleBuilder, ty: ValType, op: Op, rhs: i64) {
    let f = m.func(&[ty], &[ty], move |f| {
        f.local_get(0);
        if ty == I32 {
            f.i32_const(rhs as i32);
        } else {
            f.i64_const(rhs);
        }
        f.op(op);
    });
    m.export_func(&format!("f{f}"), f);
}

const fn mem_arg(align: u32, offset: u32) -> MemArg {
    MemArg { align, offset }
}

// ─────────────────────────────────────────────────────────────────────────────
// Modules
// ─────────────────────────────────────────────────────────────────────────────

fn integer_module() -> Vec<u8> {
    let mut m = ModuleBuilder::new();
    let i32_bin = [
        Op::I32Add,
        Op::I32Sub,
        Op::I32Mul,
        Op::I32DivS,
        Op::I32DivU,
        Op::I32RemS,
        Op::I32RemU,
        Op::I32And,
        Op::I32Or,
        Op::I32Xor,
        Op::I32Shl,
        Op::I32ShrS,
        Op::I32ShrU,
        Op::I32Rotl,
        Op::I32Rotr,
    ];
    let i64_bin = [
        Op::I64Add,
        Op::I64Sub,
        Op::I64Mul,
        Op::I64DivS,
        Op::I64DivU,
        Op::I64RemS,
        Op::I64RemU,
        Op::I64And,
        Op::I64Or,
        Op::I64Xor,
        Op::I64Shl,
        Op::I64ShrS,
        Op::I64ShrU,
        Op::I64Rotl,
        Op::I64Rotr,
    ];
    let i32_cmp = [
        Op::I32Eq,
        Op::I32Ne,
        Op::I32LtS,
        Op::I32LtU,
        Op::I32GtS,
        Op::I32GtU,
        Op::I32LeS,
        Op::I32LeU,
        Op::I32GeS,
        Op::I32GeU,
    ];
    let i64_cmp = [
        Op::I64Eq,
        Op::I64Ne,
        Op::I64LtS,
        Op::I64LtU,
        Op::I64GtS,
        Op::I64GtU,
        Op::I64LeS,
        Op::I64LeU,
        Op::I64GeS,
        Op::I64GeU,
    ];
    for op in i32_bin.iter().chain(&i32_cmp) {
        op_func(&mut m, &[I32, I32], I32, op.clone());
    }
    for op in &i64_bin {
        op_func(&mut m, &[I64, I64], I64, op.clone());
    }
    for op in i64_cmp {
        op_func(&mut m, &[I64, I64], I32, op);
    }
    for op in [Op::I32Clz, Op::I32Ctz, Op::I32Popcnt, Op::I32Eqz, Op::I32Extend8S, Op::I32Extend16S] {
        op_func(&mut m, &[I32], I32, op);
    }
    for op in [Op::I64Clz, Op::I64Ctz, Op::I64Popcnt, Op::I64Extend8S, Op::I64Extend16S, Op::I64Extend32S] {
        op_func(&mut m, &[I64], I64, op);
    }
    op_func(&mut m, &[I64], I32, Op::I64Eqz);
    // Immediate operands: shift counts past the width, negative counts, constant divisors.
    for rhs in [0, 1, -1, 7, 31, 33, 64, 65] {
        for op in &i32_bin[3..] {
            op_const_rhs(&mut m, I32, op.clone(), rhs);
        }
        for op in &i64_bin[3..] {
            op_const_rhs(&mut m, I64, op.clone(), rhs);
        }
    }
    m.build()
}

fn float_module() -> Vec<u8> {
    let mut m = ModuleBuilder::new();
    let f32_bin = [Op::F32Add, Op::F32Sub, Op::F32Mul, Op::F32Div, Op::F32Min, Op::F32Max, Op::F32Copysign];
    let f64_bin = [Op::F64Add, Op::F64Sub, Op::F64Mul, Op::F64Div, Op::F64Min, Op::F64Max, Op::F64Copysign];
    let f32_un = [Op::F32Abs, Op::F32Neg, Op::F32Sqrt, Op::F32Ceil, Op::F32Floor, Op::F32Trunc, Op::F32Nearest];
    let f64_un = [Op::F64Abs, Op::F64Neg, Op::F64Sqrt, Op::F64Ceil, Op::F64Floor, Op::F64Trunc, Op::F64Nearest];
    let f32_cmp = [Op::F32Eq, Op::F32Ne, Op::F32Lt, Op::F32Gt, Op::F32Le, Op::F32Ge];
    let f64_cmp = [Op::F64Eq, Op::F64Ne, Op::F64Lt, Op::F64Gt, Op::F64Le, Op::F64Ge];
    for op in f32_bin {
        op_func(&mut m, &[F32, F32], F32, op);
    }
    for op in f64_bin {
        op_func(&mut m, &[F64, F64], F64, op);
    }
    for op in f32_un {
        op_func(&mut m, &[F32], F32, op);
    }
    for op in f64_un {
        op_func(&mut m, &[F64], F64, op);
    }
    for op in f32_cmp {
        op_func(&mut m, &[F32, F32], I32, op);
    }
    for op in f64_cmp {
        op_func(&mut m, &[F64, F64], I32, op);
    }
    // Float constants (including NaN payloads and -0.0) feeding arithmetic.
    let consts = m.func(&[F64], &[F64], |f| {
        f.local_get(0).f64_const(-0.0).op(Op::F64Min);
        f.f64_const(f64::from_bits(0x7FF4_0000_0000_0001)).op(Op::F64Max);
        f.f32_const(1.5).op(Op::F64PromoteF32).op(Op::F64Copysign);
    });
    m.export_func("consts", consts);
    m.build()
}

fn conversion_module() -> Vec<u8> {
    let mut m = ModuleBuilder::new();
    let ops = [
        (Op::I32WrapI64, I64, I32),
        (Op::I32TruncF32S, F32, I32),
        (Op::I32TruncF32U, F32, I32),
        (Op::I32TruncF64S, F64, I32),
        (Op::I32TruncF64U, F64, I32),
        (Op::I64ExtendI32S, I32, I64),
        (Op::I64ExtendI32U, I32, I64),
        (Op::I64TruncF32S, F32, I64),
        (Op::I64TruncF32U, F32, I64),
        (Op::I64TruncF64S, F64, I64),
        (Op::I64TruncF64U, F64, I64),
        (Op::F32ConvertI32S, I32, F32),
        (Op::F32ConvertI32U, I32, F32),
        (Op::F32ConvertI64S, I64, F32),
        (Op::F32ConvertI64U, I64, F32),
        (Op::F32DemoteF64, F64, F32),
        (Op::F64ConvertI32S, I32, F64),
        (Op::F64ConvertI32U, I32, F64),
        (Op::F64ConvertI64S, I64, F64),
        (Op::F64ConvertI64U, I64, F64),
        (Op::F64PromoteF32, F32, F64),
        (Op::I32ReinterpretF32, F32, I32),
        (Op::I64ReinterpretF64, F64, I64),
        (Op::F32ReinterpretI32, I32, F32),
        (Op::F64ReinterpretI64, I64, F64),
        (Op::I32TruncSatF32S, F32, I32),
        (Op::I32TruncSatF32U, F32, I32),
        (Op::I32TruncSatF64S, F64, I32),
        (Op::I32TruncSatF64U, F64, I32),
        (Op::I64TruncSatF32S, F32, I64),
        (Op::I64TruncSatF32U, F32, I64),
        (Op::I64TruncSatF64S, F64, I64),
        (Op::I64TruncSatF64U, F64, I64),
    ];
    for (op, param, result) in ops {
        op_func(&mut m, &[param], result, op);
    }
    m.build()
}

fn memory_module() -> Vec<u8> {
    let mut m = ModuleBuilder::new();
    m.memory(1, Some(4));
    m.active_data(0, 16, b"active");
    let seg = m.passive_data(b"passive");
    let loads: [(fn(MemArg) -> Op, ValType, u32); 14] = [
        (Op::I32Load, I32, 2),
        (Op::I64Load, I64, 3),
        (Op::F32Load, F32, 2),
        (Op::F64Load, F64, 3),
        (Op::I32Load8S, I32, 0),
        (Op::I32Load8U, I32, 0),
        (Op::I32Load16S, I32, 1),
        (Op::I32Load16U, I32, 1),
        (Op::I64Load8S, I64, 0),
        (Op::I64Load8U, I64, 0),
        (Op::I64Load16S, I64, 1),
        (Op::I64Load16U, I64, 1),
        (Op::I64Load32S, I64, 2),
        (Op::I64Load32U, I64, 2),
    ];
    let stores: [(fn(MemArg) -> Op, ValType, u32); 9] = [
        (Op::I32Store, I32, 2),
        (Op::I64Store, I64, 3),
        (Op::F32Store, F32, 2),
        (Op::F64Store, F64, 3),
        (Op::I32Store8, I32, 0),
        (Op::I32Store16, I32, 1),
        (Op::I64Store8, I64, 0),
        (Op::I64Store16, I64, 1),
        (Op::I64Store32, I64, 2),
    ];
    for offset in [0, 3, 0x1_0000, u32::MAX] {
        for &(load, ty, align) in &loads {
            let f = m.func(&[I32], &[ty], |f| {
                f.local_get(0).op(load(mem_arg(align, offset)));
            });
            m.export_func(&format!("f{f}"), f);
            // Constant address.
            let f = m.func(&[], &[ty], |f| {
                f.i32_const(100).op(load(mem_arg(0, offset)));
            });
            m.export_func(&format!("f{f}"), f);
        }
        for &(store, ty, align) in &stores {
            let f = m.func(&[I32, ty], &[], |f| {
                f.local_get(0).local_get(1).op(store(mem_arg(align, offset)));
            });
            m.export_func(&format!("f{f}"), f);
        }
    }
    let bulk = m.func(&[I32, I32, I32], &[I32], |f| {
        f.local_get(0).local_get(1).local_get(2).op(Op::MemoryCopy { dst: 0, src: 0 });
        f.local_get(0).local_get(1).local_get(2).op(Op::MemoryFill(0));
        f.local_get(0).local_get(1).local_get(2).op(Op::MemoryInit {
            data_idx: seg,
            mem_idx: 0,
        });
        f.op(Op::DataDrop(seg));
        f.local_get(0).op(Op::MemoryGrow(0));
        f.op(Op::MemorySize(0)).op(Op::I32Add);
        // A load after `memory.grow` (base and size reloaded).
        f.local_get(1).op(Op::I32Load(mem_arg(2, 4))).op(Op::I32Add);
    });
    m.export_func("bulk", bulk);
    m.build()
}

fn control_module() -> Vec<u8> {
    let mut m = ModuleBuilder::new();
    let host = m.import_func("env", "host", &[I32, F64], &[I64]);
    let g_i32 = m.global(I32, true, InitExpr::I32Const(1));
    let g_f64 = m.global(F64, true, InitExpr::F64Const(2.5_f64.to_bits()));
    let t_bin = m.type_index(&[I32, I32], &[I32]);
    let t_2_2 = m.type_index(&[I32, I64], &[I32, I64]);
    let tab = m.table(FuncRef, 4, Some(16));
    let add = m.func(&[I32, I32], &[I32], |f| {
        f.local_get(0).local_get(1).op(Op::I32Add);
    });
    m.active_elem(tab, 0, &[add]);
    let passive = m.passive_elem(&[add, add]);

    let br_table = m.func(&[I32], &[I32], |f| {
        f.block(BlockType::Value(I32));
        f.block(BlockType::Value(I32));
        f.block(BlockType::Value(I32));
        f.i32_const(7).local_get(0);
        f.op(Op::BrTable {
            targets: [0, 1, 2, 1, 0].into(),
            default: 2,
        });
        f.end();
        f.i32_const(1).op(Op::I32Add);
        f.end();
        f.i32_const(2).op(Op::I32Mul);
        f.end();
    });
    m.export_func("br_table", br_table);

    let indirect = m.func(&[I32, I32, I32], &[I32], |f| {
        f.local_get(0).local_get(1).local_get(2).op(Op::CallIndirect {
            type_idx: t_bin,
            table_idx: 0,
        });
    });
    m.export_func("indirect", indirect);

    let tables = m.func(&[I32], &[I32], |f| {
        f.local_get(0).op(Op::RefFunc(add)).op(Op::TableSet(0));
        f.op(Op::RefNull(FuncRef)).i32_const(2).op(Op::TableGrow(0)).op(Op::Drop);
        f.i32_const(1).op(Op::RefFunc(add)).i32_const(2).op(Op::TableFill(0));
        f.i32_const(0).i32_const(1).i32_const(2).op(Op::TableCopy { dst: 0, src: 0 });
        f.i32_const(0).i32_const(0).i32_const(2).op(Op::TableInit {
            elem_idx: passive,
            table_idx: 0,
        });
        f.op(Op::ElemDrop(passive));
        f.local_get(0).op(Op::TableGet(0)).op(Op::RefIsNull);
        f.op(Op::TableSize(0)).op(Op::I32Add);
    });
    m.export_func("tables", tables);

    let multi = m.func(&[I32, I64], &[I32, I64], |f| {
        f.local_get(0).local_get(1);
        f.block(BlockType::TypeIdx(t_2_2));
        f.loop_(BlockType::TypeIdx(t_2_2));
        f.br(1);
        f.end();
        f.end();
        f.local_get(0).if_(BlockType::TypeIdx(t_2_2)).else_().end();
    });
    m.export_func("multi", multi);

    let many_params = [I32, I64, F32, F64, I32, I64, F32, F64, I32, I64, F32, F64, I32, F64];
    let many = m.func(&many_params, &[F64, I64, I32, F32], |f| {
        f.local_get(13).local_get(11).op(Op::F64Add);
        f.local_get(9).local_get(5).op(Op::I64Add);
        f.local_get(12).local_get(8).op(Op::I32Sub);
        f.local_get(10);
    });
    let caller = m.func(&[], &[F64], |f| {
        let last = f.local(F64);
        f.i32_const(1).i64_const(2).f32_const(3.0).f64_const(4.0);
        f.i32_const(5).i64_const(6).f32_const(7.0).f64_const(8.0);
        f.i32_const(9).i64_const(10).f32_const(11.0).f64_const(12.0);
        f.i32_const(13).f64_const(14.0);
        f.call(many);
        f.op(Op::F64PromoteF32).local_set(last).op(Op::Drop).op(Op::Drop);
        f.local_get(last).op(Op::F64Add);
    });
    m.export_func("caller", caller);

    let fib = m.next_func_index();
    m.func(&[I32], &[I32], |f| {
        f.local_get(0).i32_const(2).op(Op::I32LtS);
        f.if_(BlockType::Value(I32)).local_get(0).else_();
        f.local_get(0).i32_const(1).op(Op::I32Sub).call(fib);
        f.local_get(0).i32_const(2).op(Op::I32Sub).call(fib);
        f.op(Op::I32Add).end();
    });
    m.export_func("fib", fib);

    let misc = m.func(&[I32, F64], &[I64], |f| {
        f.global_get(g_i32).local_get(0).op(Op::I32Add).global_set(g_i32);
        f.global_get(g_f64).local_get(1).op(Op::F64Mul).global_set(g_f64);
        f.local_get(0).global_get(g_f64).call(host);
        f.i64_const(5).local_get(0).op(Op::SelectTyped(I64));
        f.local_get(0).op(Op::I32Eqz).if_(BlockType::Empty).op(Op::Unreachable).end();
        f.i64_const(1).i64_const(2).local_get(0).op(Op::Select).op(Op::I64Add);
    });
    m.export_func("misc", misc);
    m.build()
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[test]
fn integer_ops_select_extensions_or_fallbacks() {
    let (base, full) = both(&integer_module());
    for text in [&base, &full] {
        assert!(has_mnemonic(text, "idiv"), "signed division uses idiv");
        assert!(has_mnemonic(text, "div"), "unsigned division uses div");
        assert!(has_mnemonic(text, "cmp"), "INT_MIN / -1 and zero-divisor guards compare");
    }
    for mnemonic in ["popcnt", "lzcnt", "tzcnt"] {
        assert!(has_mnemonic(&full, mnemonic), "full features select {mnemonic}");
        assert!(!has_mnemonic(&base, mnemonic), "baseline must not use {mnemonic}");
    }
    assert!(
        has_mnemonic(&base, "bsr") || has_mnemonic(&base, "call"),
        "baseline clz needs a bsr or helper fallback"
    );
    assert!(
        has_mnemonic(&base, "bsf") || has_mnemonic(&base, "call"),
        "baseline ctz needs a bsf or helper fallback"
    );
    assert_ne!(base, full);
}

#[test]
fn float_ops_select_extensions_or_fallbacks() {
    let (base, full) = both(&float_module());
    for text in [&base, &full] {
        for mnemonic in ["minsd", "maxsd", "ucomisd", "minss", "maxss", "ucomiss", "sqrtsd", "sqrtss"] {
            assert!(has_mnemonic(text, mnemonic), "float ops use {mnemonic}");
        }
    }
    assert!(has_mnemonic(&full, "roundsd"), "SSE4.1 rounds f64 with roundsd");
    assert!(has_mnemonic(&full, "roundss"), "SSE4.1 rounds f32 with roundss");
    assert!(!has_mnemonic(&base, "roundsd"), "baseline must not use roundsd");
    assert!(!has_mnemonic(&base, "roundss"), "baseline must not use roundss");
    assert!(has_mnemonic(&base, "call"), "baseline rounding calls a helper");
    assert_ne!(base, full);
}

#[test]
fn leaf_frames_follow_hardware_and_preserve_overlapping_argument_homes() {
    let mut m = ModuleBuilder::new();
    let calc = m.func(&[I32, I32], &[I32], |f| {
        // `b` outranks `a`, reversing the incoming rdi/rsi assignment.
        f.local_get(0).local_get(1).local_get(1).op(Op::I32Mul).op(Op::I32Sub);
    });
    m.export_func("calc", calc);
    let accum = m.func(&[F64, F64], &[F64], |f| {
        // The first update must snapshot a; the second may update its XMM in place.
        f.local_get(0).local_get(0).local_get(1).op(Op::F64Add).local_set(0)
            .local_get(0).local_get(1).op(Op::F64Mul).local_tee(0).op(Op::F64Sub);
    });
    m.export_func("accum", accum);
    op_func(&mut m, &[F64], F64, Op::F64Floor);
    op_func(&mut m, &[I32], I32, Op::I32Popcnt);
    let bytes = m.build();
    let (base, full) = both(&bytes);
    for (text, extensions) in [(&base, false), (&full, true)] {
        let mut functions = text.split("\n;; ").filter(|s| s.starts_with("func_"));
        let calc = functions.next().unwrap();
        assert!(!has(calc, |i| i.contains("rbp")), "pure integer leaf:\n{calc}");
        let accum = functions.next().unwrap();
        assert!(!has(accum, |i| i.contains("rbp")), "float accumulator leaf:\n{accum}");
        assert!(has(accum, |i| i.starts_with("mulsd xmm") && !i.contains('[')), "XMM update:\n{accum}");
        for f in functions {
            assert_eq!(has(f, |i| i == "push rbp"), !extensions, "helper fallback:\n{f}");
            assert_eq!(has_mnemonic(f, "call"), !extensions, "helper fallback:\n{f}");
        }
    }
    #[cfg(target_arch = "x86_64")]
    {
        use wasm::{Imports, Instance, WasmVal};
        let compiled = Engine::new().compile(&bytes).unwrap();
        let instance = Instance::new(&compiled, &Imports::new()).unwrap();
        let result = instance.call("calc", &[WasmVal::I32(25), WasmVal::I32(4)]).unwrap();
        assert!(matches!(result.as_slice(), [WasmVal::I32(9)]));
        let result = instance.call("accum", &[WasmVal::F64(3.0), WasmVal::F64(2.0)]).unwrap();
        assert_eq!(result.as_slice(), &[WasmVal::F64(-7.0)]);
    }
}

#[test]
fn conversions_compile_and_decode() {
    let (base, full) = both(&conversion_module());
    for text in [&base, &full] {
        assert!(has(text, |i| i.starts_with("cvt")), "conversions use cvt* instructions");
        assert!(has_mnemonic(text, "ucomisd") || has_mnemonic(text, "ucomiss"), "range checks compare");
    }
}

#[test]
fn memory_and_bulk_memory_compile_and_decode() {
    let (base, full) = both(&memory_module());
    for text in [&base, &full] {
        assert!(has(text, |i| i.starts_with("mov")), "loads and stores move");
        assert!(has_mnemonic(text, "call"), "bulk memory calls runtime helpers");
    }
}

#[test]
fn control_flow_tables_and_calls_compile_and_decode() {
    let (base, full) = both(&control_module());
    for text in [&base, &full] {
        assert!(has(text, |i| i == "jmp r11"), "br_table jumps through r11:\n{text}");
        assert!(has_mnemonic(text, "call"), "direct, indirect and host calls");
    }
}

#[test]
fn features_must_match_the_target() {
    let bytes = integer_module();
    let engine = Engine::new();
    assert!(matches!(
        engine.compile_for(&bytes, TargetArch::X64, ArchFeatures::Arm64),
        Err(WasmError::Compile(_))
    ));
    assert!(matches!(
        engine.compile_for(&bytes, TargetArch::Arm64, ArchFeatures::X64(FULL)),
        Err(WasmError::Compile(_))
    ));
}

// ─────────────────────────────────────────────────────────────────────────────
// SIMD
// ─────────────────────────────────────────────────────────────────────────────

const V128: ValType = ValType::V128;

/// A recognisable `v128` with distinct bytes (byte `i` is `0xA0 ^ 17i`).
const PATTERN: u128 = {
    let mut bytes = [0u8; 16];
    let mut i = 0;
    while i < 16 {
        bytes[i] = 0xA0 ^ (17 * i as u8);
        i += 1;
    }
    u128::from_le_bytes(bytes)
};

const fn simd(op: SimdOp) -> Op {
    Op::Simd(op)
}

const fn v128_const(bits: u128) -> Op {
    simd(SimdOp::V128Const(bits.to_le_bytes()))
}

/// Defines and exports `name(params) -> (lane0: i64, lane1: i64)` running `body`, which leaves
/// one `v128` on the stack (local `params.len()` is a `v128` scratch local).
fn v128_probe(m: &mut ModuleBuilder, name: &str, params: &[ValType], body: impl FnOnce(&mut FuncBuilder)) -> u32 {
    let tmp = params.len() as u32;
    let f = m.func(params, &[I64, I64], |f| {
        f.local(V128);
        body(f);
        f.local_set(tmp).local_get(tmp).op(simd(SimdOp::I64x2ExtractLane(0)));
        f.local_get(tmp).op(simd(SimdOp::I64x2ExtractLane(1)));
    });
    m.export_func(name, f);
    f
}

/// `(PATTERN.lo, -1)` assembled from the three kinds of `v128.const`.
fn const_lanes(f: &mut FuncBuilder) {
    f.op(v128_const(0)).op(v128_const(u128::MAX)).op(simd(SimdOp::I64x2ExtractLane(1)));
    f.op(simd(SimdOp::I64x2ReplaceLane(1)));
    f.op(v128_const(PATTERN)).op(simd(SimdOp::I64x2ExtractLane(0)));
    f.op(simd(SimdOp::I64x2ReplaceLane(0)));
}

/// The SSE4.1 baseline plus nothing else.
const SSE41: CpuFeatures = CpuFeatures { sse4_1: true, ..CpuFeatures::BASELINE };

/// The section of function `idx` in a listing.
fn func_section(text: &str, idx: u32) -> &str {
    let header = format!("func_{idx}");
    text.split("\n;; ")
        .find(|s| s.split_whitespace().next().is_some_and(|h| h.trim_end_matches(':') == header))
        .unwrap_or_else(|| panic!("{header} not found in listing:\n{text}"))
}

#[test]
fn simd_without_sse41_is_rejected() {
    let mut m = ModuleBuilder::new();
    v128_probe(&mut m, "zero", &[], |f| {
        f.op(v128_const(0));
    });
    let err = Engine::new()
        .compile_for(&m.build(), TargetArch::X64, ArchFeatures::X64(CpuFeatures::BASELINE))
        .expect_err("v128 code without SSE4.1");
    assert!(err.to_string().contains("WebAssembly SIMD requires SSE4.1"), "{err}");
    // A module that only mentions `v128` in an unused type still compiles.
    let mut m = ModuleBuilder::new();
    m.type_index(&[V128], &[V128]);
    op_func(&mut m, &[I32], I32, Op::I32Eqz);
    listing(&m.build(), CpuFeatures::BASELINE);
}

#[test]
fn simd_constants_memory_and_lanes_select_sse_forms() {
    let mut m = ModuleBuilder::new();
    m.memory(1, None);
    let consts = v128_probe(&mut m, "consts", &[], const_lanes);
    let mem = v128_probe(&mut m, "mem", &[I32], |f| {
        f.local_get(0).local_get(0).op(simd(SimdOp::V128Load(mem_arg(4, 0))));
        f.op(simd(SimdOp::V128Store(mem_arg(0, 16))));
        f.local_get(0).local_get(0).op(simd(SimdOp::V128Load8x8S(mem_arg(3, 0))));
        f.op(simd(SimdOp::V128Load8Lane(mem_arg(0, 0), 3)));
    });
    let lanes = m.func(&[I32, F64], &[I32], |f| {
        f.local_get(0).op(simd(SimdOp::I8x16Splat));
        f.local_get(1).op(simd(SimdOp::F64x2ReplaceLane(1)));
        f.op(simd(SimdOp::I8x16ExtractLaneS(9)));
    });
    m.export_func("lanes", lanes);
    // A spilled vector moves as a whole 16-byte slot.
    let spills = v128_probe(&mut m, "spills", &[I64], |f| {
        for _ in 0..18 {
            f.local_get(0).op(simd(SimdOp::I64x2Splat));
        }
        for _ in 0..17 {
            f.op(Op::Drop);
        }
    });
    let bytes = m.build();
    let text = listing(&bytes, SSE41);

    let consts = func_section(&text, consts);
    assert!(has(consts, |i| i.starts_with("pxor xmm")), "zero idiom:\n{consts}");
    assert!(has(consts, |i| i.starts_with("pcmpeqd xmm")), "all-ones idiom:\n{consts}");
    assert!(has(consts, |i| i.starts_with("movdqa xmm") && i.contains("[rip")), "pool constant:\n{consts}");

    let mem = func_section(&text, mem);
    assert!(has(mem, |i| i.starts_with("movdqu xmm") && i.contains("[r13")), "unaligned load:\n{mem}");
    assert!(has(mem, |i| i.starts_with("movdqu xmmword") && i.contains("[r13")), "unaligned store:\n{mem}");
    assert!(has_mnemonic(mem, "pmovsxbw"), "extending load:\n{mem}");
    assert!(has(mem, |i| i.starts_with("pinsrb xmm") && i.contains("[r13")), "lane load:\n{mem}");

    let lanes = func_section(&text, lanes);
    assert!(has_mnemonic(lanes, "pshufb"), "byte splat:\n{lanes}");
    assert!(has_mnemonic(lanes, "movlhps"), "f64 lane 1 replace:\n{lanes}");
    assert!(has_mnemonic(lanes, "pextrb"), "byte extract:\n{lanes}");

    let spills = func_section(&text, spills);
    assert!(has(spills, |i| i.starts_with("movups xmmword ptr [rbp")), "16-byte spill:\n{spills}");
    for f in [consts, mem, lanes, spills] {
        assert!(!has(f, |i| i.starts_with("movsd") || i.starts_with("movss")), "scalar move of a v128:\n{f}");
    }
}

#[test]
fn simd_globals_and_leaf_locals_use_whole_registers() {
    let mut m = ModuleBuilder::new();
    let g = m.global(V128, true, InitExpr::V128Const(PATTERN.to_le_bytes()));
    let globals = v128_probe(&mut m, "globals", &[], |f| {
        f.global_get(g).global_set(g).global_get(g);
    });
    // Hot `v128` locals of a call-free function live in xmm8-xmm14.
    let leaf = m.func(&[I32], &[I64], |f| {
        let v = f.local(V128);
        f.op(v128_const(PATTERN)).local_set(v);
        f.loop_(BlockType::Empty)
            .local_get(v)
            .local_get(v)
            .op(simd(SimdOp::I64x2ExtractLane(1)))
            .op(simd(SimdOp::I64x2ReplaceLane(0)))
            .local_set(v)
            .local_get(0)
            .i32_const(1)
            .op(Op::I32Sub)
            .local_tee(0)
            .br_if(0)
            .end();
        f.local_get(v).op(simd(SimdOp::I64x2ExtractLane(0)));
    });
    m.export_func("leaf", leaf);
    let text = listing(&m.build(), SSE41);
    let globals = func_section(&text, globals);
    assert!(has(globals, |i| i.starts_with("movups xmm") && i.contains("[r11]")), "16-byte global load:\n{globals}");
    assert!(has(globals, |i| i.starts_with("movups xmmword ptr [r11]")), "16-byte global store:\n{globals}");
    let leaf = func_section(&text, leaf);
    assert!(has(leaf, |i| i.starts_with("movaps xmm8")), "pinned v128 local:\n{leaf}");
    assert!(!has(leaf, |i| i.contains("xmmword ptr [rbp")), "v128 local in a frame slot:\n{leaf}");
}

/// Instantiates `bytes` for the host and returns a caller of its `(…) -> (i64, i64)` probes as
/// one `u128`.
#[cfg(target_arch = "x86_64")]
fn probe_runner(bytes: &[u8]) -> impl Fn(&str, &[wasm::WasmVal]) -> u128 {
    use wasm::{Imports, Instance, WasmVal};
    let compiled = Engine::new().compile(bytes).unwrap();
    let instance = Instance::new(&compiled, &Imports::new()).unwrap();
    move |name, args| match instance.call(name, args).unwrap().as_slice() {
        [WasmVal::I64(lo), WasmVal::I64(hi)] => u128::from(*lo as u64) | u128::from(*hi as u64) << 64,
        other => panic!("{name}: unexpected results {other:?}"),
    }
}

/// Sign-extends the low `bits` of `v`.
#[cfg(target_arch = "x86_64")]
const fn sext(v: u64, bits: u32) -> u64 {
    ((v << (64 - bits)) as i64 >> (64 - bits)) as u64
}

/// The `v128` whose lanes of `lane_bits` are `lanes`, lane 0 first.
#[cfg(target_arch = "x86_64")]
fn from_lanes(lane_bits: u32, lanes: impl IntoIterator<Item = u64>) -> u128 {
    let mask = u128::MAX >> (128 - lane_bits);
    lanes
        .into_iter()
        .enumerate()
        .fold(0, |acc, (i, lane)| acc | (u128::from(lane) & mask) << (lane_bits * i as u32))
}

#[cfg(target_arch = "x86_64")]
#[test]
fn simd_memory_and_lane_instructions_execute() {
    use wasm::{Trap, WasmError, WasmVal};
    let data: Vec<u8> = (0..64u32).map(|i| (i * 37 + 200) as u8).collect();
    let mut m = ModuleBuilder::new();
    m.memory(1, None);
    m.active_data(0, 0, &data);
    let loads = [
        ("load", SimdOp::V128Load(mem_arg(0, 3))),
        ("8x8s", SimdOp::V128Load8x8S(mem_arg(0, 0))),
        ("8x8u", SimdOp::V128Load8x8U(mem_arg(0, 0))),
        ("16x4s", SimdOp::V128Load16x4S(mem_arg(0, 0))),
        ("16x4u", SimdOp::V128Load16x4U(mem_arg(0, 0))),
        ("32x2s", SimdOp::V128Load32x2S(mem_arg(0, 0))),
        ("32x2u", SimdOp::V128Load32x2U(mem_arg(0, 0))),
        ("8splat", SimdOp::V128Load8Splat(mem_arg(0, 0))),
        ("16splat", SimdOp::V128Load16Splat(mem_arg(0, 0))),
        ("32splat", SimdOp::V128Load32Splat(mem_arg(0, 0))),
        ("64splat", SimdOp::V128Load64Splat(mem_arg(0, 0))),
        ("32zero", SimdOp::V128Load32Zero(mem_arg(0, 0))),
        ("64zero", SimdOp::V128Load64Zero(mem_arg(0, 0))),
    ];
    for (name, op) in loads {
        v128_probe(&mut m, name, &[I32], |f| {
            f.local_get(0).op(simd(op));
        });
    }
    let lane_loads = [
        ("ld8lane", SimdOp::V128Load8Lane(mem_arg(0, 0), 9)),
        ("ld16lane", SimdOp::V128Load16Lane(mem_arg(0, 0), 3)),
        ("ld32lane", SimdOp::V128Load32Lane(mem_arg(0, 0), 2)),
        ("ld64lane0", SimdOp::V128Load64Lane(mem_arg(0, 0), 0)),
        ("ld64lane1", SimdOp::V128Load64Lane(mem_arg(0, 0), 1)),
    ];
    for (name, op) in lane_loads {
        v128_probe(&mut m, name, &[I32], |f| {
            f.local_get(0).op(v128_const(PATTERN)).op(simd(op));
        });
    }
    // Lane stores into a cleared area, read back as two words.
    v128_probe(&mut m, "stores", &[I32], |f| {
        let stores = [
            (0, SimdOp::V128Store8Lane(mem_arg(0, 0), 5)),
            (1, SimdOp::V128Store16Lane(mem_arg(0, 0), 3)),
            (3, SimdOp::V128Store32Lane(mem_arg(0, 0), 0)),
            (7, SimdOp::V128Store32Lane(mem_arg(0, 0), 2)),
            (11, SimdOp::V128Store64Lane(mem_arg(0, 0), 1)),
            (19, SimdOp::V128Store64Lane(mem_arg(0, 0), 0)),
        ];
        for (at, op) in stores {
            f.local_get(0).i32_const(at).op(Op::I32Add).op(v128_const(PATTERN)).op(simd(op));
        }
        // Bytes 0..16 back as a vector, through a whole store and load.
        f.i32_const(1000).local_get(0).op(simd(SimdOp::V128Load(mem_arg(0, 0))));
        f.op(simd(SimdOp::V128Store(mem_arg(0, 0))));
        f.i32_const(1000).op(simd(SimdOp::V128Load(mem_arg(0, 0))));
    });
    v128_probe(&mut m, "stores_tail", &[I32], |f| {
        f.local_get(0).op(simd(SimdOp::V128Load(mem_arg(0, 11))));
    });
    v128_probe(&mut m, "consts", &[], const_lanes);
    // Splats and replacements from register, slot and constant scalars.
    v128_probe(&mut m, "splat8", &[I32], |f| {
        f.local_get(0).op(simd(SimdOp::I8x16Splat));
    });
    v128_probe(&mut m, "splat16", &[I32], |f| {
        f.local_get(0).op(simd(SimdOp::I16x8Splat));
    });
    v128_probe(&mut m, "splat32", &[I32], |f| {
        f.local_get(0).op(simd(SimdOp::I32x4Splat));
    });
    v128_probe(&mut m, "splat64", &[I64], |f| {
        f.local_get(0).op(simd(SimdOp::I64x2Splat));
    });
    v128_probe(&mut m, "splatf32", &[F32], |f| {
        f.local_get(0).op(simd(SimdOp::F32x4Splat));
    });
    v128_probe(&mut m, "splatf64", &[F64], |f| {
        f.local_get(0).op(simd(SimdOp::F64x2Splat));
    });
    v128_probe(&mut m, "splatconst", &[], |f| {
        f.i32_const(-3).op(simd(SimdOp::I16x8Splat));
    });
    v128_probe(&mut m, "replace", &[I32, I64, F32, F64], |f| {
        f.op(v128_const(PATTERN));
        f.local_get(0).op(simd(SimdOp::I8x16ReplaceLane(7)));
        f.local_get(0).op(simd(SimdOp::I16x8ReplaceLane(6)));
        f.local_get(2).op(simd(SimdOp::F32x4ReplaceLane(1)));
        f.local_get(3).op(simd(SimdOp::F64x2ReplaceLane(0)));
    });
    v128_probe(&mut m, "replace2", &[I32, I64, F64], |f| {
        f.op(v128_const(PATTERN));
        f.local_get(0).op(simd(SimdOp::I32x4ReplaceLane(1)));
        f.local_get(1).op(simd(SimdOp::I64x2ReplaceLane(1)));
        f.local_get(2).op(simd(SimdOp::F64x2ReplaceLane(1)));
        f.i32_const(0x55).op(simd(SimdOp::I8x16ReplaceLane(0)));
    });
    // Extracts from a register vector and from a non-leaf function's frame-slot locals.
    let extracts = |m: &mut ModuleBuilder, name: &str, from_slot: bool| {
        let f = m.func(&[], &[I64], |f| {
            let v = f.local(V128);
            f.op(v128_const(PATTERN)).local_set(v);
            let get = |f: &mut FuncBuilder| {
                if from_slot {
                    f.local_get(v);
                } else {
                    f.op(v128_const(PATTERN));
                }
            };
            let lanes = [
                (SimdOp::I8x16ExtractLaneS(13), false),
                (SimdOp::I8x16ExtractLaneU(14), false),
                (SimdOp::I16x8ExtractLaneS(5), false),
                (SimdOp::I16x8ExtractLaneU(2), false),
                (SimdOp::I32x4ExtractLane(3), false),
                (SimdOp::I32x4ExtractLane(0), false),
                (SimdOp::F32x4ExtractLane(2), true),
                (SimdOp::F64x2ExtractLane(1), true),
                (SimdOp::F64x2ExtractLane(0), true),
                (SimdOp::I64x2ExtractLane(1), false),
            ];
            f.i64_const(0);
            for (k, (op, float)) in lanes.into_iter().enumerate() {
                get(f);
                f.op(simd(op));
                match op {
                    SimdOp::F32x4ExtractLane(_) => {
                        f.op(Op::I32ReinterpretF32).op(Op::I64ExtendI32U);
                    }
                    SimdOp::F64x2ExtractLane(_) => {
                        f.op(Op::I64ReinterpretF64);
                    }
                    SimdOp::I64x2ExtractLane(_) => {}
                    _ => {
                        f.op(Op::I64ExtendI32S);
                    }
                }
                assert!(float || !matches!(op, SimdOp::F32x4ExtractLane(_) | SimdOp::F64x2ExtractLane(_)));
                f.i64_const(k as i64 + 1).op(Op::I64Rotl).op(Op::I64Xor);
            }
            if from_slot {
                // A call keeps the local in its frame slot (without growing the memory).
                f.i32_const(0).op(Op::MemoryGrow(0)).op(Op::Drop);
            }
        });
        m.export_func(name, f);
    };
    extracts(&mut m, "extract_reg", false);
    extracts(&mut m, "extract_slot", true);
    let bytes = m.build();
    let probe = probe_runner(&bytes);

    let mem = |at: usize| u128::from_le_bytes(data[at..at + 16].try_into().unwrap());
    let word = |at: usize, n: usize| (0..n).fold(0u64, |acc, i| acc | u64::from(data[at + i]) << (8 * i));
    let a = 5usize;
    let arg = [WasmVal::I32(a as i32)];
    let expect = |lane_bits: u32, n: usize, signed: bool| {
        let bytes = (lane_bits / 16) as usize;
        from_lanes(lane_bits, (0..n).map(|i| {
            let v = word(a + bytes * i, bytes);
            if signed { sext(v, lane_bits / 2) } else { v }
        }))
    };
    assert_eq!(probe("load", &arg), mem(a + 3));
    assert_eq!(probe("8x8s", &arg), expect(16, 8, true));
    assert_eq!(probe("8x8u", &arg), expect(16, 8, false));
    assert_eq!(probe("16x4s", &arg), expect(32, 4, true));
    assert_eq!(probe("16x4u", &arg), expect(32, 4, false));
    assert_eq!(probe("32x2s", &arg), expect(64, 2, true));
    assert_eq!(probe("32x2u", &arg), expect(64, 2, false));
    for (name, n) in [("8splat", 1), ("16splat", 2), ("32splat", 4), ("64splat", 8)] {
        assert_eq!(probe(name, &arg), from_lanes(8 * n, core::iter::repeat_n(word(a, n as usize), 16 / n as usize)), "{name}");
    }
    assert_eq!(probe("32zero", &arg), u128::from(word(a, 4)));
    assert_eq!(probe("64zero", &arg), u128::from(word(a, 8)));
    let replace = |v: u128, lane_bits: u32, lane: u32, x: u64| {
        let mask = (u128::MAX >> (128 - lane_bits)) << (lane_bits * lane);
        v & !mask | (u128::from(x) << (lane_bits * lane)) & mask
    };
    assert_eq!(probe("ld8lane", &arg), replace(PATTERN, 8, 9, word(a, 1)));
    assert_eq!(probe("ld16lane", &arg), replace(PATTERN, 16, 3, word(a, 2)));
    assert_eq!(probe("ld32lane", &arg), replace(PATTERN, 32, 2, word(a, 4)));
    assert_eq!(probe("ld64lane0", &arg), replace(PATTERN, 64, 0, word(a, 8)));
    assert_eq!(probe("ld64lane1", &arg), replace(PATTERN, 64, 1, word(a, 8)));

    let pattern = PATTERN.to_le_bytes();
    let mut stored = [0u8; 27];
    stored[0] = pattern[5];
    stored[1..3].copy_from_slice(&pattern[6..8]);
    stored[3..7].copy_from_slice(&pattern[0..4]);
    stored[7..11].copy_from_slice(&pattern[8..12]);
    stored[11..19].copy_from_slice(&pattern[8..16]);
    stored[19..27].copy_from_slice(&pattern[0..8]);
    let at = [WasmVal::I32(2000)];
    assert_eq!(probe("stores", &at), u128::from_le_bytes(stored[..16].try_into().unwrap()));
    assert_eq!(probe("stores_tail", &at), u128::from_le_bytes(stored[11..27].try_into().unwrap()));
    assert_eq!(probe("consts", &[]), u128::from(PATTERN as u64) | u128::from(u64::MAX) << 64);

    let x = 0x89ab_cdefu32;
    assert_eq!(probe("splat8", &[WasmVal::I32(x as i32)]), from_lanes(8, [u64::from(x); 16]));
    assert_eq!(probe("splat16", &[WasmVal::I32(x as i32)]), from_lanes(16, [u64::from(x); 8]));
    assert_eq!(probe("splat32", &[WasmVal::I32(x as i32)]), from_lanes(32, [u64::from(x); 4]));
    let y = 0x0123_4567_89ab_cdefu64;
    assert_eq!(probe("splat64", &[WasmVal::I64(y as i64)]), from_lanes(64, [y; 2]));
    let fx = -1.25f32;
    assert_eq!(probe("splatf32", &[WasmVal::F32(fx)]), from_lanes(32, [u64::from(fx.to_bits()); 4]));
    let fy = 3.0e300f64;
    assert_eq!(probe("splatf64", &[WasmVal::F64(fy)]), from_lanes(64, [fy.to_bits(); 2]));
    assert_eq!(probe("splatconst", &[]), from_lanes(16, [0xfffd; 8]));

    let args = [WasmVal::I32(x as i32), WasmVal::I64(y as i64), WasmVal::F32(fx), WasmVal::F64(fy)];
    let mut v = replace(PATTERN, 8, 7, u64::from(x));
    v = replace(v, 16, 6, u64::from(x));
    v = replace(v, 32, 1, u64::from(fx.to_bits()));
    v = replace(v, 64, 0, fy.to_bits());
    assert_eq!(probe("replace", &args), v);
    let args = [WasmVal::I32(x as i32), WasmVal::I64(y as i64), WasmVal::F64(fy)];
    let mut v = replace(PATTERN, 32, 1, u64::from(x));
    v = replace(v, 64, 1, y);
    v = replace(v, 64, 1, fy.to_bits());
    v = replace(v, 8, 0, 0x55);
    assert_eq!(probe("replace2", &args), v);

    let lane = |bits: u32, i: u32| (PATTERN >> (bits * i)) as u64 & (u64::MAX >> (64 - bits));
    let expected = [
        sext(lane(8, 13), 8),
        lane(8, 14),
        sext(lane(16, 5), 16),
        lane(16, 2),
        sext(lane(32, 3), 32),
        sext(lane(32, 0), 32),
        lane(32, 2),
        lane(64, 1),
        lane(64, 0),
        lane(64, 1),
    ]
    .into_iter()
    .enumerate()
    .fold(0u64, |acc, (k, v)| acc ^ v.rotate_left(k as u32 + 1));
    let compiled = Engine::new().compile(&bytes).unwrap();
    let instance = wasm::Instance::new(&compiled, &wasm::Imports::new()).unwrap();
    for name in ["extract_reg", "extract_slot"] {
        let result = instance.call(name, &[]).unwrap();
        assert_eq!(result.as_slice(), &[WasmVal::I64(expected as i64)], "{name}");
    }
    // Every access is bounds-checked with its own width.
    assert_eq!(probe("64splat", &[WasmVal::I32(65536 - 8)]), from_lanes(64, [0; 2]));
    let err = instance.call("64splat", &[WasmVal::I32(65536 - 7)]).unwrap_err();
    assert!(matches!(err, WasmError::Trap(Trap { code: wasm::TrapCode::MemoryOutOfBounds, .. })), "{err}");
    let err = instance.call("load", &[WasmVal::I32(65536 - 18)]).unwrap_err();
    assert!(matches!(err, WasmError::Trap(Trap { code: wasm::TrapCode::MemoryOutOfBounds, .. })), "{err}");
}

// ─────────────────────────────────────────────────────────────────────────────
// v128 calls, control flow and register pressure
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(target_arch = "x86_64")]
const MANY: usize = 10;

/// A `v128` whose lane 0 is `lo` and whose lane 1 is `hi`.
#[cfg(target_arch = "x86_64")]
fn vec2(lo: i64, hi: i64) -> u128 {
    u128::from(lo as u64) | u128::from(hi as u64) << 64
}

/// Pushes `splat(lo)` with lane 1 replaced by `lo * 3 - 1` (a distinct value per lane).
#[cfg(target_arch = "x86_64")]
fn asym(f: &mut FuncBuilder, lo: i32) {
    f.i64_const(i64::from(lo)).op(simd(SimdOp::I64x2Splat));
    f.i32_const(lo).i32_const(3).op(Op::I32Mul).i32_const(1).op(Op::I32Sub);
    f.op(Op::I64ExtendI32S).op(simd(SimdOp::I64x2ReplaceLane(1)));
}

/// `(x: i32) -> (i64, i64)`: folds the `v128` local `v` down to its two lanes.
#[cfg(target_arch = "x86_64")]
fn v128_result(f: &mut FuncBuilder, v: u32) {
    f.local_get(v).op(simd(SimdOp::I64x2ExtractLane(0)));
    f.local_get(v).op(simd(SimdOp::I64x2ExtractLane(1)));
}

/// Defines one callee per calling-convention case plus a scalar-only wrapper for each (the
/// harness cannot pass `v128`), so every case can be run for real.
#[cfg(target_arch = "x86_64")]
fn simd_calls_module() -> Vec<u8> {
    let mut m = ModuleBuilder::new();
    // Ten vector parameters: eight in `xmm0`-`xmm7`, `v8`/`v9` on the stack.
    let wide = m.func(&[V128; MANY], &[I64, I64], |f| {
        let (lo, hi) = (f.local(I64), f.local(I64));
        f.i64_const(0).local_set(lo).i64_const(0).local_set(hi);
        for i in 0..MANY as u32 {
            f.local_get(lo).local_get(i).op(simd(SimdOp::I64x2ExtractLane(0))).op(Op::I64Add);
            f.local_set(lo);
            f.local_get(hi).local_get(i).op(simd(SimdOp::I64x2ExtractLane(1))).op(Op::I64Add);
            f.local_set(hi);
        }
        f.local_get(lo).local_get(hi);
    });
    // `(v0, x, v1, _) -> (v1, x, v0, v1)`: four results, so three through the return buffer.
    let mixed = m.func(&[V128, I32, V128, F64], &[V128, I32, V128, V128], |f| {
        f.local_get(2).local_get(1).local_get(0).local_get(2);
    });
    // `(a, b) -> (b, a)`: two vector results travel in `xmm0`/`xmm1`.
    let pair = m.func(&[V128, V128], &[V128, V128], |f| {
        f.local_get(1).local_get(0);
    });
    // `(a, x, b) -> (a.lane0, b, x)`: interleaved result register classes.
    let obj = m.func(&[V128, I32, V128], &[I64, V128, I64], |f| {
        f.local_get(0).op(simd(SimdOp::I64x2ExtractLane(0)));
        f.local_get(2);
        f.local_get(1).op(Op::I64ExtendI32U);
    });
    // `(v, n) -> v` with lane 1 set to `n`, the `call_indirect` target.
    let swap1 = m.func(&[V128, I32], &[V128], |f| {
        f.local_get(0).local_get(1).op(Op::I64ExtendI32U).op(simd(SimdOp::I64x2ReplaceLane(1)));
    });
    let ty_swap = m.type_index(&[V128, I32], &[V128]);
    let tab = m.table(FuncRef, 1, None);
    m.active_elem(tab, 0, &[swap1]);
    let indirect = m.func(&[V128, I32], &[V128], |f| {
        f.local_get(0).local_get(1).i32_const(0).op(Op::CallIndirect {
            type_idx: ty_swap,
            table_idx: 0,
        });
    });
    // `(i32) -> i32`: the returning call in the middle of the pressure test.
    let noop = m.func(&[I32], &[I32], |f| {
        f.local_get(0);
    });
    // Twenty live vectors (each with distinct lanes), a call that spills them all, then a
    // `select` and a `local.tee` over the spilled values.
    let pressure = m.func(&[I32], &[I64, I64], |f| {
        let (lo, hi, sel) = (f.local(I64), f.local(I64), f.local(V128));
        let locals: Vec<u32> = (0..20).map(|_| f.local(V128)).collect();
        for k in 0..20i64 {
            f.local_get(0).op(Op::I64ExtendI32S).i64_const(k).op(Op::I64Add);
            f.op(simd(SimdOp::I64x2Splat));
            f.local_get(0).op(Op::I64ExtendI32S).i64_const(k).op(Op::I64Sub);
            f.op(simd(SimdOp::I64x2ReplaceLane(1)));
        }
        f.local_get(0).call(noop).op(Op::Drop);
        for &v in locals.iter().rev() {
            f.local_set(v);
        }
        f.i64_const(0).local_set(lo).i64_const(0).local_set(hi);
        f.local_get(lo).local_get(locals[0]).op(v128_const(PATTERN));
        f.local_get(0).i32_const(1).op(Op::I32And).op(Op::SelectTyped(V128));
        f.local_tee(sel).op(simd(SimdOp::I64x2ExtractLane(0))).op(Op::I64Add).local_set(lo);
        f.local_get(hi).local_get(sel).op(simd(SimdOp::I64x2ExtractLane(1))).op(Op::I64Add).local_set(hi);
        for &v in &locals {
            f.local_get(lo).local_get(v).op(simd(SimdOp::I64x2ExtractLane(0))).op(Op::I64Add);
            f.local_set(lo);
            f.local_get(hi).local_get(v).op(simd(SimdOp::I64x2ExtractLane(1))).op(Op::I64Add);
            f.local_set(hi);
        }
        f.local_get(lo).local_get(hi);
    });
    // A vector parameter and result of `block`, `if`, `loop` and `br_table`.
    let tvec = m.type_index(&[V128], &[V128]);
    let control = m.func(&[I32, V128], &[I64, I64], |f| {
        let (tmp, ctr) = (f.local(V128), f.local(I32));
        // Identity through a block with a vector result and one with a vector parameter.
        f.block(BlockType::Value(V128)).local_get(1).end().local_set(tmp);
        f.local_get(tmp).block(BlockType::TypeIdx(tvec)).end().local_set(tmp);
        // The `if` arm replaces lane 1; the parameter is the result either way.
        f.local_get(tmp)
            .local_get(0)
            .i32_const(1)
            .op(Op::I32And)
            .if_(BlockType::TypeIdx(tvec))
            .local_get(0)
            .op(Op::I64ExtendI32U)
            .op(simd(SimdOp::I64x2ReplaceLane(1)))
            .else_()
            .end()
            .local_set(tmp);
        // A loop with a vector parameter and result, carried three times.
        f.i32_const(0).local_set(ctr);
        f.local_get(tmp)
            .loop_(BlockType::TypeIdx(tvec))
            .local_get(ctr)
            .i32_const(1)
            .op(Op::I32Add)
            .local_tee(ctr)
            .i32_const(3)
            .op(Op::I32LtU)
            .if_(BlockType::Empty)
            .local_get(tmp)
            .br(1)
            .end()
            .end()
            .local_set(tmp);
        // `br_table` to three arms, each carrying a vector.
        f.block(BlockType::Value(V128))
            .block(BlockType::Value(V128))
            .block(BlockType::Value(V128))
            .local_get(tmp)
            .local_get(0)
            .i32_const(3)
            .op(Op::I32RemU)
            .op(Op::BrTable {
                targets: Box::new([2, 1]),
                default: 0,
            })
            .end()
            .local_get(0)
            .op(Op::I64ExtendI32U)
            .op(simd(SimdOp::I64x2ReplaceLane(1)))
            .br(0)
            .end()
            .end()
            .local_set(tmp);
        v128_result(f, tmp);
    });

    let w_wide = m.func(&[I32], &[I64, I64], |f| {
        for k in 0..MANY as i32 {
            asym(f, k);
        }
        f.call(wide);
    });
    m.export_func("w_wide", w_wide);
    let w_mixed = m.func(&[I32], &[I64, I64], |f| {
        let (top, mid, bot, x) = (f.local(V128), f.local(V128), f.local(V128), f.local(I32));
        asym(f, 0);
        f.local_get(0);
        asym(f, 1);
        f.f64_const(0.5);
        f.call(mixed);
        // Results, bottom first: `(v1, x, v0, v1)`.
        f.local_set(top).local_set(mid).local_set(x).local_set(bot);
        f.local_get(bot).op(simd(SimdOp::I64x2ExtractLane(0)));
        f.local_get(mid).op(simd(SimdOp::I64x2ExtractLane(0))).i64_const(1000).op(Op::I64Mul);
        f.op(Op::I64Add);
        f.local_get(top).op(simd(SimdOp::I64x2ExtractLane(1))).i64_const(100_000).op(Op::I64Mul);
        f.op(Op::I64Add);
        f.local_get(x).op(Op::I64ExtendI32U).op(Op::I64Add);
        f.local_get(bot).op(simd(SimdOp::I64x2ExtractLane(1)));
        f.local_get(mid).op(simd(SimdOp::I64x2ExtractLane(1))).i64_const(1000).op(Op::I64Mul);
        f.op(Op::I64Sub);
        f.local_get(top).op(simd(SimdOp::I64x2ExtractLane(0))).i64_const(100_000).op(Op::I64Mul);
        f.op(Op::I64Add);
        f.local_get(x).op(Op::I64ExtendI32U).op(Op::I64Sub);
    });
    m.export_func("w_mixed", w_mixed);
    let w_pair = m.func(&[I32], &[I64, I64], |f| {
        let (top, bot) = (f.local(V128), f.local(V128));
        asym(f, 0);
        asym(f, 1);
        f.call(pair);
        f.local_set(top).local_set(bot);
        f.local_get(bot).op(simd(SimdOp::I64x2ExtractLane(0))).i64_const(1000).op(Op::I64Mul);
        f.local_get(top).op(simd(SimdOp::I64x2ExtractLane(0))).op(Op::I64Add);
        f.local_get(bot).op(simd(SimdOp::I64x2ExtractLane(1)));
        f.local_get(top).op(simd(SimdOp::I64x2ExtractLane(1))).op(Op::I64Sub);
    });
    m.export_func("w_pair", w_pair);
    let w_obj = m.func(&[I32], &[I64, I64], |f| {
        let (v, x) = (f.local(V128), f.local(I64));
        asym(f, 0);
        f.i32_const(7);
        asym(f, 2);
        f.call(obj);
        // Results, bottom first: `(a.lane0, b, x)`.
        f.local_set(x).local_set(v);
        f.local_get(v).op(simd(SimdOp::I64x2ExtractLane(1))).op(Op::I64Add);
        f.local_get(x);
        f.local_get(v).op(simd(SimdOp::I64x2ExtractLane(1))).op(Op::I64Sub);
    });
    m.export_func("w_obj", w_obj);
    let w_pressure = m.func(&[I32], &[I64, I64], |f| {
        f.local_get(0).call(pressure);
    });
    m.export_func("w_pressure", w_pressure);
    let w_control = m.func(&[I32], &[I64, I64], |f| {
        f.local_get(0);
        asym(f, 0);
        f.call(control);
    });
    m.export_func("w_control", w_control);
    let w_indirect = m.func(&[I32], &[I64, I64], |f| {
        let v = f.local(V128);
        asym(f, 0);
        f.local_get(0).i32_const(5).op(Op::I32Add).call(indirect).local_set(v);
        v128_result(f, v);
    });
    m.export_func("w_indirect", w_indirect);
    m.build()
}

#[cfg(target_arch = "x86_64")]
#[test]
fn simd_calls_control_flow_and_register_pressure_execute() {
    use wasm::WasmVal;
    let bytes = simd_calls_module();
    let probe = probe_runner(&bytes);
    let arg = |x: i32| [WasmVal::I32(x)];
    let pack = |v: u128| {
        u128::from(v as u64 as i64 as u64) | u128::from((v >> 64) as u64 as i64 as u64) << 64
    };
    // The vector `asym(k)` builds.
    let asym = |k: i64| vec2(k, k * 3 - 1);

    // `w_wide`: ten distinct vectors, the last two passed on the stack.
    let (mut lo, mut hi) = (0i64, 0i64);
    for k in 0..MANY as i64 {
        let v = asym(k);
        lo = lo.wrapping_add(v as u64 as i64);
        hi = hi.wrapping_add((v >> 64) as u64 as i64);
    }
    assert_eq!(probe("w_wide", &arg(0)), pack(vec2(lo, hi)));

    // `w_mixed`: `(v1, x, v0, v1)` in the documented result positions.
    let (t0, t1) = (1i64, 2i64); // asym(1)
    let (b0, b1) = (0i64, -1i64); // asym(0)
    let x = 7i64;
    let lo = t0.wrapping_add(b0.wrapping_mul(1000)).wrapping_add(t1.wrapping_mul(100_000)).wrapping_add(x);
    let hi = t1.wrapping_sub(b1.wrapping_mul(1000)).wrapping_add(t0.wrapping_mul(100_000)).wrapping_sub(x);
    assert_eq!(probe("w_mixed", &arg(x as i32)), pack(vec2(lo, hi)));

    // `w_pair`: `(b, a)` in `xmm0`/`xmm1`.
    let (a0, a1) = (0i64, -1i64); // asym(0)
    assert_eq!(probe("w_pair", &arg(0)), pack(vec2(1i64.wrapping_mul(1000).wrapping_add(a0), 2i64.wrapping_sub(a1))));

    // `w_obj`: `(a.lane0, b, 7)` with interleaved integer and vector result registers.
    assert_eq!(probe("w_obj", &arg(0)), pack(vec2(0i64.wrapping_add(5), 7i64.wrapping_sub(5))));

    // `w_pressure`: twenty spilled vectors, then `select` and `local.tee`.
    for x in [7i32, 8] {
        let mut lo = 0i64;
        let mut hi = 0i64;
        for k in 0..20i64 {
            lo = lo.wrapping_add(i64::from(x).wrapping_add(k));
            hi = hi.wrapping_add(i64::from(x).wrapping_sub(k));
        }
        let sel = if x & 1 != 0 { vec2(i64::from(x), i64::from(x)) } else { PATTERN };
        lo = lo.wrapping_add(sel as u64 as i64);
        hi = hi.wrapping_add((sel >> 64) as u64 as i64);
        assert_eq!(probe("w_pressure", &arg(x)), pack(vec2(lo, hi)), "x={x}");
    }

    // `w_control`: `block`, `if`, `loop` and `br_table` carry a vector parameter.
    for x in [0i32, 1, 2, 3, 4, 5] {
        // Index 0 branches to the outer label, 1 to the middle one, 2 (and up) to the
        // default, whose arm replaces lane 1.
        let after_if = if x & 1 != 0 { vec2(0, i64::from(x)) } else { asym(0) };
        let expected = if x % 3 == 2 { vec2(0, i64::from(x)) } else { after_if };
        assert_eq!(probe("w_control", &arg(x)), pack(expected), "x={x}");
    }

    // `w_indirect`: the table call sets lane 1 to `x + 5`.
    assert_eq!(probe("w_indirect", &arg(0)), pack(vec2(0, 5)));
}

#[cfg(target_arch = "x86_64")]
#[test]
fn simd_calls_cross_instances() {
    use wasm::{Imports, Instance, WasmVal};
    let mut b = ModuleBuilder::new();
    let b_fn = b.func(&[V128, I64], &[V128], |f| {
        f.local_get(0).local_get(1).op(simd(SimdOp::I64x2ReplaceLane(1)));
    });
    b.export_func("b_fn", b_fn);
    let b = Engine::new().compile(&b.build()).unwrap();
    let other = Instance::new(&b, &Imports::new()).unwrap();

    let mut m = ModuleBuilder::new();
    let imported = m.import_func("env", "b_fn", &[V128, I64], &[V128]);
    let w_cross = m.func(&[I32], &[I64, I64], |f| {
        let v = f.local(V128);
        f.op(v128_const(PATTERN)).local_get(0).op(Op::I64ExtendI32S).call(imported).local_set(v);
        v128_result(f, v);
    });
    m.export_func("w_cross", w_cross);
    let mut imports = Imports::new();
    imports.define("env", "b_fn", other.export("b_fn").expect("exported function"));
    let compiled = Engine::new().compile(&m.build()).unwrap();
    let instance = Instance::new(&compiled, &imports).unwrap();
    let expected = vec2(PATTERN as u64 as i64, 9);
    let result = instance.call("w_cross", &[WasmVal::I32(9)]).unwrap();
    assert_eq!(
        result.as_slice(),
        &[WasmVal::I64(expected as u64 as i64), WasmVal::I64((expected >> 64) as u64 as i64)]
    );
}

#[test]
fn simd_arithmetic_selects_sse41_sequences() {
    let mut m = ModuleBuilder::new();
    let mut ops: Vec<(&str, SimdOp)> = Vec::new();
    for (name, op) in [
        ("q15mulr", SimdOp::I16x8Q15mulrSatS),
        ("extadd8", SimdOp::I16x8ExtaddPairwiseI8x16S),
        ("extadd16", SimdOp::I32x4ExtaddPairwiseI16x8U),
        ("extmul64", SimdOp::I64x2ExtmulHighI32x4S),
        ("mul64", SimdOp::I64x2Mul),
        ("popcnt8", SimdOp::I8x16Popcnt),
        ("swizzle", SimdOp::I8x16Swizzle),
        ("shuffle", SimdOp::I8x16Shuffle([0, 1, 2, 3, 16, 17, 18, 19, 4, 5, 6, 7, 20, 21, 22, 23])),
        ("shl8", SimdOp::I8x16Shl),
        ("shifts16", SimdOp::I16x8ShrS),
        ("shr64", SimdOp::I64x2ShrS),
        ("minf32", SimdOp::F32x4Min),
        ("ceilf32", SimdOp::F32x4Ceil),
        ("truncsat", SimdOp::I32x4TruncSatF32x4U),
        ("convertu", SimdOp::F64x2ConvertLowI32x4U),
        ("demote", SimdOp::F32x4DemoteF64x2Zero),
        ("gt64", SimdOp::I64x2GtS),
        ("not64", SimdOp::V128Not),
    ] {
        ops.push((name, op));
    }
    let mut names: Vec<(&str, u32)> = Vec::new();
    for (name, op) in ops {
        let index = match op {
            // The lane-wise shifts take their count from an operand, so the module passes it.
            SimdOp::I8x16Shl | SimdOp::I16x8ShrS | SimdOp::I64x2ShrS => {
                v128_probe(&mut m, name, &[I32], |f| {
                    f.op(v128_const(PATTERN));
                    f.local_get(0);
                    f.op(simd(op));
                })
            }
            SimdOp::I8x16Shuffle(_) => v128_probe(&mut m, name, &[], |f| {
                f.op(v128_const(PATTERN));
                f.op(v128_const(0));
                f.op(simd(op));
            }),
            _ if op.signature().1 == [ValType::V128] => v128_probe(&mut m, name, &[], |f| {
                f.op(v128_const(PATTERN));
                match op.signature().0.len() {
                    2 => {
                        f.op(v128_const(u128::MAX));
                    }
                    3 => {
                        f.op(v128_const(u128::MAX));
                        f.op(v128_const(0));
                    }
                    _ => {}
                }
                f.op(simd(op));
            }),
            _ => m.func(&[], &[I32], |f| {
                f.op(v128_const(PATTERN));
                f.op(simd(op));
            }),
        };
        names.push((name, index));
    }
    let text = listing(&m.build(), SSE41);
    let section = |name: &str| {
        let idx = names.iter().find(|(n, _)| *n == name).expect("probe").1;
        func_section(&text, idx)
    };
    // The one sequence per shape that has no direct SSE4.1 instruction.
    assert!(has_mnemonic(section("q15mulr"), "pmulhrsw"), "q15mulr");
    assert!(has_mnemonic(section("extadd8"), "phaddw"), "extadd8");
    assert!(has_mnemonic(section("extadd16"), "phaddd"), "extadd16");
    assert!(has_mnemonic(section("extmul64"), "pmuldq"), "extmul64");
    assert!(has_mnemonic(section("mul64"), "pmuludq"), "mul64");
    assert!(has_mnemonic(section("popcnt8"), "pshufb"), "popcnt8");
    let swizzle = section("swizzle");
    assert!(has_mnemonic(swizzle, "paddusb") && has_mnemonic(swizzle, "pshufb"), "swizzle:\n{swizzle}");
    let shuffle = section("shuffle");
    assert_eq!(
        insns(shuffle).filter(|i| i.starts_with("pshufb")).count(),
        2,
        "shuffle:\n{shuffle}"
    );
    assert!(has_mnemonic(shuffle, "por"), "shuffle:\n{shuffle}");
    // Byte shifts mask a 16-bit shift; the variable count looks its mask up in a table.
    let shl8 = section("shl8");
    assert!(has_mnemonic(shl8, "psllw") && has_mnemonic(shl8, "pshufb"), "shl8:\n{shl8}");
    assert!(has_mnemonic(section("shifts16"), "psraw"), "shifts16");
    let shr64 = section("shr64");
    assert!(has_mnemonic(shr64, "psrlq") && has_mnemonic(shr64, "psrad"), "shr64:\n{shr64}");
    // `i64x2.gt_s` emulates `pcmpgtq`, which SSE4.1 lacks.
    let gt64 = section("gt64");
    assert!(has_mnemonic(gt64, "psubq") && has_mnemonic(gt64, "pcmpgtd"), "gt64:\n{gt64}");
    // Floats.
    let minf32 = section("minf32");
    assert!(has_mnemonic(minf32, "minps") && has_mnemonic(minf32, "cmpps"), "minf32:\n{minf32}");
    assert!(has_mnemonic(section("ceilf32"), "roundps"), "ceilf32");
    assert!(has_mnemonic(section("truncsat"), "cvttps2dq"), "truncsat");
    let convertu = section("convertu");
    assert!(
        has_mnemonic(convertu, "cvtdq2pd") && has_mnemonic(convertu, "mulpd") && has_mnemonic(convertu, "addpd"),
        "convertu:\n{convertu}"
    );
    assert!(has_mnemonic(section("demote"), "cvtpd2ps"), "demote");
    assert!(has_mnemonic(section("not64"), "pandn"), "not64");
    // Scalars never travel through a `v128` slot, so no scalar move appears.
    for (name, _) in &names {
        assert!(
            !has(section(name), |i| i.starts_with("movsd xmm") || i.starts_with("movss xmm")),
            "{name} moves a v128 with a scalar move:\n{}",
            section(name)
        );
    }
}

/// Compiles one function per instruction of the `0xFD` table and checks every emitted byte
/// disassembles: the table is walked through [`SimdOp::immediates`], so a missing lowering or
/// an unencodable sequence fails here as well as in the reference test.
#[test]
fn simd_every_instruction_compiles_and_decodes() {
    let mut m = ModuleBuilder::new();
    m.memory(1, None);
    let mut count = 0usize;
    for sub in 0..=0xFFu32 {
        let mut ops: Vec<SimdOp> = [SimdOp::from_plain_opcode(sub), SimdOp::from_mem_opcode(sub, mem_arg(0, 0))]
            .into_iter()
            .chain([SimdOp::from_lane_opcode(sub, 0), SimdOp::from_mem_lane_opcode(sub, mem_arg(0, 0), 0)])
            .flatten()
            .collect();
        match sub {
            12 => ops.push(SimdOp::V128Const(PATTERN.to_le_bytes())),
            13 => ops.push(SimdOp::I8x16Shuffle([3, 7, 11, 15, 19, 23, 27, 31, 2, 6, 10, 14, 18, 22, 26, 30])),
            _ => {}
        }
        assert!(ops.len() <= 1, "sub-opcode {sub} matches several shapes");
        for op in ops {
            count += 1;
            let params: Vec<ValType> = op.signature().0.to_vec();
            let results = op.signature().1.len();
            let (pushed, name) = (params.clone(), op.name());
            m.func(&params, &[], move |f| {
                for ty in pushed {
                    match ty {
                        ValType::V128 => {
                            f.op(simd(SimdOp::V128Const(PATTERN.to_le_bytes())));
                        }
                        ValType::I32 => {
                            f.i32_const(0x1000);
                        }
                        I64 => {
                            f.i64_const(4);
                        }
                        F32 => {
                            f.f32_const(1.0);
                        }
                        F64 => {
                            f.f64_const(1.0);
                        }
                        other => panic!("{name}: unexpected operand type {other}"),
                    }
                }
                f.op(simd(op));
                for _ in 0..results {
                    f.op(Op::Drop);
                }
            });
        }
    }
    // Every instruction of the table: the reference test's `match` has no wildcard arm.
    assert_eq!(count, 236, "instructions in the 0xFD table");
    listing(&m.build(), SSE41);
}
