//! The x86-64 backend, verified on any host (Apple Silicon included): modules exercising
//! every numeric, float, conversion, memory, bulk-memory, table and control operator are
//! compiled for `TargetArch::X64` with both the SSE2 baseline and the full extension set
//! (SSE4.1, BMI1/2, POPCNT, LZCNT), disassembled with `isa::x64`, and checked for
//! undecodable bytes, `rbp` frames, and the key instruction selections.

use isa::x64::CpuFeatures;
use wasm::compile::disassemble_artifact;
use wasm::test_builder::ModuleBuilder;
use wasm::types::{BlockType, InitExpr, MemArg, Op};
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
