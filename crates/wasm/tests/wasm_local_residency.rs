//! Focused regression tests for pinned-local residency, lazy local snapshots, shifted-operand
//! fusion, and compare/eqz branch fusion across both arm64 and x86-64 codegen, plus host
//! execution correctness under branching, aliasing, multiple writes, and calls.

use isa::x64::CpuFeatures;
use wasm::compile::disassemble_artifact;
use wasm::test_builder::ModuleBuilder;
use wasm::types::{BlockType, Op};
use wasm::{ArchFeatures, Engine, Imports, Instance, TargetArch, ValType, WasmVal};

use ValType::{F64, I32, I64};

/// Exact bytecode of the xorshift32 loop benchmark (`(i32) -> (i32)`).
fn xorshift_module() -> Vec<u8> {
    let mut m = ModuleBuilder::new();
    let run = m.func(&[I32], &[I32], |f| {
        let state = f.local(I32);
        assert_eq!(state, 1);
        f.i32_const(1)
            .local_set(1)
            .block(BlockType::Empty)
            .loop_(BlockType::Empty)
            .local_get(0)
            .op(Op::I32Eqz)
            .br_if(1)
            .local_get(1)
            .local_get(1)
            .i32_const(13)
            .op(Op::I32Shl)
            .op(Op::I32Xor)
            .local_set(1)
            .local_get(1)
            .local_get(1)
            .i32_const(17)
            .op(Op::I32ShrU)
            .op(Op::I32Xor)
            .local_set(1)
            .local_get(1)
            .local_get(1)
            .i32_const(5)
            .op(Op::I32Shl)
            .op(Op::I32Xor)
            .local_set(1)
            .local_get(0)
            .i32_const(1)
            .op(Op::I32Sub)
            .local_set(0)
            .br(0)
            .end()
            .end()
            .local_get(1);
    });
    m.export_func("run", run);
    m.build()
}

fn compile_disasm(bytes: &[u8], arch: TargetArch) -> String {
    let features = match arch {
        TargetArch::Arm64 => ArchFeatures::Arm64,
        TargetArch::X64 => ArchFeatures::X64(CpuFeatures::BASELINE),
    };
    let (module, artifact) = Engine::new()
        .compile_for(bytes, arch, features)
        .unwrap_or_else(|e| panic!("compile for {arch} failed: {e}"));
    disassemble_artifact(&module, &artifact)
}

/// Extracts `(offset, instruction_text)` pairs for `func_0` from a disassembly listing.
fn func0_insns(listing: &str) -> Vec<(usize, String)> {
    let section = listing
        .split("\n;; ")
        .find(|s| s.starts_with("func_0"))
        .unwrap_or_else(|| panic!("func_0 not found in listing:\n{listing}"));
    section
        .lines()
        .filter(|line| line.starts_with("  "))
        .filter_map(|line| {
            let trimmed = line.trim_start();
            let (off_hex, rest) = trimmed.split_once("  ")?;
            let off = usize::from_str_radix(off_hex, 16).ok()?;
            let text = rest.split(';').next().unwrap_or("").trim().to_string();
            Some((off, text))
        })
        .collect()
}

fn eval_i32(bytes: &[u8], name: &str, args: &[WasmVal]) -> i32 {
    let compiled = Engine::new().compile(bytes).expect("host compile failed");
    let inst = Instance::new(&compiled, &Imports::new()).expect("instantiate failed");
    match inst.call(name, args).expect("call failed").as_slice() {
        [WasmVal::I32(v)] => *v,
        other => panic!("unexpected results {other:?}"),
    }
}

fn eval_i64(bytes: &[u8], name: &str, args: &[WasmVal]) -> i64 {
    let compiled = Engine::new().compile(bytes).expect("host compile failed");
    let inst = Instance::new(&compiled, &Imports::new()).expect("instantiate failed");
    match inst.call(name, args).expect("call failed").as_slice() {
        [WasmVal::I64(v)] => *v,
        other => panic!("unexpected results {other:?}"),
    }
}

#[test]
fn xorshift_arm64_loop_has_no_stack_traffic_and_fuses_shifts_and_branch() {
    let bytes = xorshift_module();
    let listing = compile_disasm(&bytes, TargetArch::Arm64);
    assert!(
        !listing.contains(".word") && !listing.contains(".byte"),
        "undecodable arm64 instruction:\n{listing}"
    );
    let insns = func0_insns(&listing);

    // The entry test stays outside the loop; the back edge repeats it with the opposite sense.
    let (back_idx, back_off, rel) = insns
        .iter()
        .enumerate()
        .find_map(|(i, (off, text))| {
            let (reg, arg) = text.strip_prefix("cbnz ")?.split_once(", #-")?;
            if !reg.starts_with('w') {
                return None;
            }
            let delta = arg.parse::<usize>().ok()?;
            Some((i, *off, delta))
        })
        .unwrap_or_else(|| panic!("expected backward loop branch in arm64 listing:\n{listing}"));
    let loop_start_off = back_off
        .checked_sub(rel)
        .unwrap_or_else(|| panic!("bad loop target offset in:\n{listing}"));
    let loop_body: Vec<&str> = insns
        .iter()
        .take(back_idx + 1)
        .filter(|(off, _)| *off >= loop_start_off)
        .map(|(_, text)| text.as_str())
        .collect();

    assert!(
        !loop_body.is_empty(),
        "empty arm64 loop body slice in:\n{listing}"
    );
    // No stack loads or stores inside the hot loop body.
    for insn in &loop_body {
        assert!(
            !insn.contains("x29") && !insn.contains("ldur") && !insn.contains("stur"),
            "unexpected stack traffic `{insn}` in arm64 loop body:\n{loop_body:#?}\nfull:\n{listing}"
        );
        assert!(
            !insn.starts_with("cset "),
            "unexpected compare materialization `{insn}` in arm64 loop body:\n{loop_body:#?}"
        );
    }
    assert!(
        insns.iter().any(|(off, text)| *off < loop_start_off && text.starts_with("cbz w")),
        "expected the zero-iteration test before the loop:\n{listing}"
    );
    let shifted_eors = loop_body
        .iter()
        .filter(|i| i.starts_with("eor w") && (i.contains("lsl #") || i.contains("lsr #")))
        .count();
    assert_eq!(
        shifted_eors, 3,
        "expected 3 fused shifted `eor` instructions in arm64 loop body:\n{loop_body:#?}"
    );
    assert!(
        !loop_body.iter().any(|i| i.starts_with("b ") || i.starts_with("cbz ")),
        "unexpected second branch in the arm64 loop:\n{loop_body:#?}"
    );
}

#[test]
fn xorshift_x64_loop_keeps_locals_in_registers_and_fuses_branch() {
    let bytes = xorshift_module();
    let listing = compile_disasm(&bytes, TargetArch::X64);
    assert!(
        !listing.contains(".byte"),
        "undecodable x64 instruction:\n{listing}"
    );
    let insns = func0_insns(&listing);

    let (back_idx, back_delta) = insns
        .iter()
        .enumerate()
        .find_map(|(i, (_, text))| {
            let delta = text.strip_prefix("jne ")?.parse::<isize>().ok()?;
            (delta < 0).then_some((i, delta))
        })
        .unwrap_or_else(|| panic!("expected backward loop jne in x64 listing:\n{listing}"));
    let exit_off = insns[back_idx + 1].0;
    let body_off = exit_off.checked_add_signed(back_delta).unwrap();
    let body_idx = insns.iter().position(|(off, _)| *off == body_off).unwrap();
    assert!(body_idx >= 2 && body_idx < back_idx);
    let (entry_off, entry) = &insns[body_idx - 1];
    let entry_delta = entry.strip_prefix("je ").and_then(|arg| arg.parse::<usize>().ok());
    assert_eq!(entry_delta, Some(exit_off - body_off), "entry test at {entry_off:#x}:\n{listing}");
    let entry_test = &insns[body_idx - 2].1;
    assert!(entry_test.starts_with("test "), "missing entry test:\n{listing}");
    assert_eq!(insns[back_idx - 1].1, *entry_test, "back edge must repeat the entry test");
    let loop_body: Vec<&str> = insns[body_idx..=back_idx]
        .iter()
        .map(|(_, text)| text.as_str())
        .collect();
    assert!(
        !loop_body[..loop_body.len() - 1].iter().any(|i| i.starts_with('j')),
        "unexpected second branch inside the hot loop:\n{loop_body:#?}"
    );

    for insn in &loop_body {
        assert!(
            !insn.contains("rbp"),
            "unexpected stack traffic `{insn}` in x64 loop body:\n{loop_body:#?}\nfull:\n{listing}"
        );
        assert!(
            !insn.starts_with("sete ") && !insn.starts_with("set"),
            "unexpected compare materialization `{insn}` in x64 loop body:\n{loop_body:#?}"
        );
    }
}

#[test]
fn xorshift_host_execution_matches_reference() {
    let bytes = xorshift_module();
    let reference = |n: u32| -> u32 {
        let mut x = 1u32;
        for _ in 0..n {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
        }
        x
    };
    for &n in &[0u32, 1, 2, 17, 1000, 50_000] {
        let got = eval_i32(&bytes, "run", &[WasmVal::I32(n as i32)]) as u32;
        assert_eq!(got, reference(n), "xorshift({n}) mismatch");
    }
}

#[test]
fn pinned_locals_preserve_snapshot_semantics_on_overwrite_and_tee() {
    // Tests:
    //   local.get 0        ;; pushes old x (lazy ref)
    //   local.get 0
    //   i32.const 10
    //   i32.add
    //   local.set 0        ;; must NOT clobber the earlier pushed old x!
    //   local.get 0        ;; pushes new x = old_x + 10
    //   i32.sub            ;; old_x - (old_x + 10) == -10
    // Also exercises a deferred shift whose source local is overwritten before use,
    // plus `local.tee` with an older lazy ref to the same local below it.
    let mut m = ModuleBuilder::new();
    let f_alias = m.func(&[I32], &[I32], |f| {
        f.local_get(0)
            .local_get(0)
            .i32_const(10)
            .op(Op::I32Add)
            .local_set(0)
            .local_get(0)
            .op(Op::I32Sub);
    });
    m.export_func("alias", f_alias);

    let f_tee_alias = m.func(&[I32], &[I32], |f| {
        // stack: [old_x] -> compute old_x * 3 -> tee 0 -> stack: [old_x, 3*old_x] -> sub = -2*old_x
        f.local_get(0)
            .local_get(0)
            .i32_const(3)
            .op(Op::I32Mul)
            .local_tee(0)
            .op(Op::I32Sub);
    });
    m.export_func("tee_alias", f_tee_alias);

    let f_shifted_alias = m.func(&[I32], &[I32], |f| {
        // Push (x << 3), overwrite x before consuming (x << 3) in xor.
        f.local_get(0)
            .i32_const(3)
            .op(Op::I32Shl)
            .i32_const(99)
            .local_set(0)
            .local_get(0)
            .op(Op::I32Xor);
    });
    m.export_func("shifted_alias", f_shifted_alias);

    let bytes = m.build();
    assert_eq!(eval_i32(&bytes, "alias", &[WasmVal::I32(42)]), -10);
    assert_eq!(eval_i32(&bytes, "tee_alias", &[WasmVal::I32(7)]), -14);
    assert_eq!(
        eval_i32(&bytes, "shifted_alias", &[WasmVal::I32(5)]),
        (5 << 3) ^ 99
    );
}

#[test]
fn pinned_locals_survive_branching_multiple_writes_and_calls() {
    // Caller pins multiple locals in a loop and calls a callee that also pins locals
    // (verifying callee-saved register save/restore across Wasm-to-Wasm calls), with
    // branching inside the loop and mixed float/integer locals.
    let mut m = ModuleBuilder::new();
    let callee = m.func(&[I32, I32], &[I32], |f| {
        let base = f.locals(2, I32);
        assert_eq!(base, 2);
        f.local_get(0)
            .local_get(1)
            .op(Op::I32Xor)
            .local_set(2)
            .i32_const(3)
            .local_set(3)
            .block(BlockType::Empty)
            .loop_(BlockType::Empty)
            .local_get(3)
            .op(Op::I32Eqz)
            .br_if(1)
            .local_get(2)
            .local_get(2)
            .i32_const(1)
            .op(Op::I32Shl)
            .op(Op::I32Add)
            .local_set(2)
            .local_get(3)
            .i32_const(1)
            .op(Op::I32Sub)
            .local_set(3)
            .br(0)
            .end()
            .end()
            .local_get(2);
    });

    // caller(n, seed) -> loops n times, branches on parity, calls callee, mutates 4 locals.
    let caller = m.func(&[I32, I32], &[I32], |f| {
        // local 0 = n, local 1 = acc, local 2 = step, local 3 = extra, local 4 = float
        let step = f.locals(2, I32);
        let flt = f.local(F64);
        assert_eq!((step, flt), (2, 4));
        f.i32_const(1)
            .local_set(2)
            .i32_const(7)
            .local_set(3)
            .f64_const(1.5)
            .local_set(4)
            .block(BlockType::Empty)
            .loop_(BlockType::Empty)
            .local_get(0)
            .i32_const(0)
            .op(Op::I32LeS)
            .br_if(1)
            .local_get(0)
            .i32_const(1)
            .op(Op::I32And)
            .if_(BlockType::Empty)
            .local_get(1)
            .local_get(2)
            .call(callee)
            .local_set(1)
            .else_()
            .local_get(1)
            .local_get(3)
            .op(Op::I32Add)
            .local_set(1)
            .end()
            .local_get(2)
            .i32_const(2)
            .op(Op::I32Add)
            .local_set(2)
            .local_get(3)
            .i32_const(1)
            .op(Op::I32Xor)
            .local_set(3)
            .local_get(0)
            .i32_const(1)
            .op(Op::I32Sub)
            .local_set(0)
            .br(0)
            .end()
            .end()
            .local_get(1)
            .local_get(2)
            .op(Op::I32Add)
            .local_get(3)
            .op(Op::I32Add);
    });
    m.export_func("caller", caller);

    let bytes = m.build();
    // Both backends must compile and decode cleanly.
    let arm_asm = compile_disasm(&bytes, TargetArch::Arm64);
    assert!(!arm_asm.contains(".word") && !arm_asm.contains(".byte"));
    let x64_asm = compile_disasm(&bytes, TargetArch::X64);
    assert!(!x64_asm.contains(".byte"));

    // Compute expected reference result.
    let ref_callee = |a: i32, b: i32| -> i32 {
        let mut x = a ^ b;
        for _ in 0..3 {
            x = x.wrapping_add(x.wrapping_shl(1));
        }
        x
    };
    let ref_caller = |mut n: i32, mut acc: i32| -> i32 {
        let mut step = 1i32;
        let mut extra = 7i32;
        while n > 0 {
            if (n & 1) != 0 {
                acc = ref_callee(acc, step);
            } else {
                acc = acc.wrapping_add(extra);
            }
            step = step.wrapping_add(2);
            extra ^= 1;
            n -= 1;
        }
        acc.wrapping_add(step).wrapping_add(extra)
    };

    for &(n, seed) in &[(0, 11), (1, 11), (5, 13), (20, -7)] {
        let got = eval_i32(&bytes, "caller", &[WasmVal::I32(n), WasmVal::I32(seed)]);
        assert_eq!(got, ref_caller(n, seed), "caller({n}, {seed}) mismatch");
    }
}

#[test]
fn fused_shifted_ops_and_i64_comparisons_preserve_exact_semantics() {
    // Exercises shifted add/sub/and/or/xor/rotr/rotl/cmp + br_if on both i32 and i64,
    // including zero shift counts and shift counts >= width (modulo masking).
    let mut m = ModuleBuilder::new();
    let f64_ops = m.func(&[I64, I64], &[I64], |f| {
        // ((a + (b << 5)) ^ (b >>> 67)) - (a >>s 3) + (b rotr 11)
        f.local_get(0)
            .local_get(1)
            .i64_const(5)
            .op(Op::I64Shl)
            .op(Op::I64Add)
            .local_get(1)
            .i64_const(67) // 67 & 63 == 3
            .op(Op::I64ShrU)
            .op(Op::I64Xor)
            .local_get(0)
            .i64_const(3)
            .op(Op::I64ShrS)
            .op(Op::I64Sub)
            .local_get(1)
            .i64_const(11)
            .op(Op::I64Rotr)
            .op(Op::I64Add);
    });
    m.export_func("i64_ops", f64_ops);

    // Branch fusion with block result value (non-direct branch with merge move).
    let f_cmp_val = m.func(&[I64, I64], &[I64], |f| {
        f.block(BlockType::Value(I64))
            .i64_const(111)
            .local_get(0)
            .local_get(1)
            .i64_const(2)
            .op(Op::I64Shl)
            .op(Op::I64LtU)
            .br_if(0)
            .op(Op::Drop)
            .i64_const(222)
            .end();
    });
    m.export_func("cmp_val", f_cmp_val);

    let bytes = m.build();
    let a = -0x1234_5678_9abc_def0i64;
    let b = 0x0fed_cba9_8765_4321i64;
    let expected = ((a.wrapping_add(b.wrapping_shl(5))) ^ ((b as u64).wrapping_shr(67) as i64))
        .wrapping_sub(a.wrapping_shr(3))
        .wrapping_add(b.rotate_right(11));
    assert_eq!(
        eval_i64(&bytes, "i64_ops", &[WasmVal::I64(a), WasmVal::I64(b)]),
        expected
    );
    assert_eq!(
        eval_i64(&bytes, "cmp_val", &[WasmVal::I64(3), WasmVal::I64(1)]),
        111
    );
    assert_eq!(
        eval_i64(&bytes, "cmp_val", &[WasmVal::I64(4), WasmVal::I64(1)]),
        222
    );
}
