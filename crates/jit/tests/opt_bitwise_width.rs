//! Focused regressions for bitwise/shift width-fact folding, redundant guard elimination,
//! loop-carried raw narrowing, and native 32-bit ARM64/x86-64 encodings.

use std::collections::HashMap;

use abi::Value;
use jit::asm::arm64::Arm64;
use jit::asm::x64::X64;
use jit::asm::{Input, Marks, assemble};
use jit::ir::dump::dump;
use jit::ir::interp::{self, Config, Env, ExitKind, Outcome, Width};
use jit::ir::ops::{SLOAD_TYPECHECK, conv_mode};
use jit::ir::parse::parse;
use jit::ir::verify::verify;
use jit::ir::{CallId, IrBuf, IrOp, IrRef, IrType, Operand, SnapEntry};
use jit::opt::{Opt, OptFlags, dce, loop_, narrow};

#[derive(Default)]
struct Frame(HashMap<u64, u64>);

impl Env for Frame {
    fn load(&mut self, addr: u64, _width: Width) -> u64 {
        self.0.get(&addr).copied().unwrap_or(0)
    }

    fn store(&mut self, addr: u64, _width: Width, bits: u64) {
        self.0.insert(addr, bits);
    }

    fn alloc(&mut self, op: IrOp, _type_addr: u64, _count: u16) -> u64 {
        panic!("unexpected allocation: {op:?}")
    }

    fn call(&mut self, id: CallId, _args: &[u64]) -> u64 {
        panic!("unexpected helper call: {id:?}")
    }

    fn barrier(&mut self, owner: u64) {
        panic!("unexpected write barrier for {owner:#x}");
    }

    fn step(&mut self, pc: u32) {
        panic!("unexpected interpreter step at {pc}");
    }
}

fn run_ir(buf: &IrBuf, slots: &[Value], max_iterations: u64) -> Outcome {
    let mut env = Frame::default();
    for (i, v) in slots.iter().enumerate() {
        env.0.insert(0x1000 + 8 * i as u64, v.to_bits());
    }
    let cfg = Config {
        base: 0x1000,
        th: 0x2000,
        max_iterations,
    };
    interp::run(buf, &mut env, &cfg).expect("ir interp succeeds")
}

fn exit_slot_i64(outcome: &Outcome, slot: u32) -> Option<i64> {
    let Outcome::Exit(exit) = outcome else {
        return None;
    };
    let entry = exit.slots.iter().find(|s| s.slot == slot)?;
    if entry.big {
        Some(entry.bits as i64)
    } else {
        let value = Value::from_bits(entry.bits);
        value.is_int().then(|| value.as_int())
    }
}

fn replay(input: &IrBuf) -> IrBuf {
    let base = input.ins(IrRef::BASE);
    let mut out = IrBuf::new(input.id, input.start_pc, base.op1, base.op2);
    let mut opt = Opt::with_flags(OptFlags::ALL);
    let mut map: HashMap<u16, u16> = HashMap::new();
    map.insert(0, 0);
    map.insert(IrRef::BASE.0, IrRef::BASE.0);
    map.insert(IrRef::TH.0, IrRef::TH.0);
    for r in input.const_refs() {
        let ins = input.ins(r);
        let payload = input.payload(r);
        let mapped = match ins.op() {
            IrOp::KPRI => r,
            IrOp::K32 => out
                .k32(ins.t, ins.op1 as u32 | ((ins.op2 as u32) << 16))
                .expect("k32"),
            IrOp::KINT => out.kint(payload as i64).expect("kint"),
            IrOp::KFLT => out.kflt(f64::from_bits(payload)).expect("kflt"),
            IrOp::KOBJ => out.kobj(ins.t, payload).expect("kobj"),
            IrOp::KPTR => out.kptr(payload).expect("kptr"),
            IrOp::KVAL => out.kval(payload).expect("kval"),
            IrOp::KI64 => out.ki64(payload as i64).expect("ki64"),
            op => panic!("unexpected const {}", op.name()),
        };
        map.insert(r.0, mapped.0);
    }
    let snaps = input.snaps();
    let mut next = 0;
    for r in input.inst_refs().skip(2) {
        while let Some(snap) = snaps.get(next)
            && snap.ins <= r
        {
            let mut entries = input.snap_entries(next as u32).to_vec();
            for e in jit::ir::snap::records_mut(&mut entries) {
                *e = e.with_value(IrRef(map[&e.value().0]));
            }
            out.snapshot(snap.pc, snap.topslot, snap.depth, snap.flags, &entries)
                .expect("snap");
            next += 1;
        }
        let ins = input.ins(r);
        let info = ins.op().info();
        let op1 = if info.op1 == Operand::Ref {
            map[&ins.op1]
        } else {
            ins.op1
        };
        let op2 = if info.op2 == Operand::Ref {
            map[&ins.op2]
        } else {
            ins.op2
        };
        let folded = opt.emit(&mut out, ins.op(), ins.t, op1, op2).expect("emit");
        map.insert(r.0, folded.r().0);
    }
    while next < snaps.len() {
        let snap = snaps[next];
        let mut entries = input.snap_entries(next as u32).to_vec();
        for e in jit::ir::snap::records_mut(&mut entries) {
            *e = e.with_value(IrRef(map[&e.value().0]));
        }
        out.snapshot(snap.pc, snap.topslot, snap.depth, snap.flags, &entries)
            .expect("snap");
        next += 1;
    }
    out
}

/// Builds one recorded iteration of xorshift32:
/// `x ^= x << 13; x ^= x >>> 17; x ^= x << 5; i += 1; if i < n`
/// mirroring the exact IR shape emitted by `record/js.rs`.
fn build_xorshift32_plain() -> IrBuf {
    let mut buf = IrBuf::new(1, 5, 0, 0);
    let mut opt = Opt::new();
    let k13 = buf.ki64(13).expect("k");
    let k17 = buf.ki64(17).expect("k");
    let k5 = buf.ki64(5).expect("k");
    let k1 = buf.kint(1).expect("k");

    buf.snapshot(5, 4, 0, 0, &[]).expect("snap");
    let x0 = opt
        .emit(&mut buf, IrOp::SLOAD, IrType::INT.guarded(), 1, SLOAD_TYPECHECK)
        .expect("sload")
        .r();

    let emit_conv = |buf: &mut IrBuf, opt: &mut Opt, r: IrRef, from: IrType, to: IrType, guard: bool| {
        let t = if guard { to.guarded() } else { to };
        opt.emit(buf, IrOp::CONV, t, r.0, conv_mode(from, to))
            .expect("conv")
            .r()
    };
    let int32_res = |buf: &mut IrBuf, opt: &mut Opt, r: IrRef| {
        let low = emit_conv(buf, opt, r, IrType::I64, IrType::I32, false);
        let wide = emit_conv(buf, opt, low, IrType::I32, IrType::I64, false);
        emit_conv(buf, opt, wide, IrType::I64, IrType::INT, true)
    };

    // x << 13
    let a = emit_conv(&mut buf, &mut opt, x0, IrType::INT, IrType::I64, false);
    let shl13 = opt.emit(&mut buf, IrOp::BSHL, IrType::I64, a.0, k13.0).expect("shl").r();
    let t1 = int32_res(&mut buf, &mut opt, shl13);
    // x ^= t1
    buf.snapshot(7, 4, 0, 0, &[SnapEntry::new(3, t1, 0)]).expect("snap");
    let a2 = emit_conv(&mut buf, &mut opt, x0, IrType::INT, IrType::I64, false);
    let b2 = emit_conv(&mut buf, &mut opt, t1, IrType::INT, IrType::I64, false);
    let xor1 = opt.emit(&mut buf, IrOp::BXOR, IrType::I64, a2.0, b2.0).expect("xor").r();
    let x1 = int32_res(&mut buf, &mut opt, xor1);

    // x >>> 17
    buf.snapshot(9, 4, 0, 0, &[SnapEntry::new(1, x1, 0)]).expect("snap");
    let a3 = emit_conv(&mut buf, &mut opt, x1, IrType::INT, IrType::I64, false);
    let u3 = emit_conv(&mut buf, &mut opt, a3, IrType::I64, IrType::U32, false);
    let u3w = emit_conv(&mut buf, &mut opt, u3, IrType::U32, IrType::I64, false);
    let shr17 = opt.emit(&mut buf, IrOp::BSHR, IrType::I64, u3w.0, k17.0).expect("shr").r();
    let t2 = emit_conv(&mut buf, &mut opt, shr17, IrType::I64, IrType::INT, true);

    // x ^= t2
    buf.snapshot(11, 4, 0, 0, &[SnapEntry::new(1, x1, 0), SnapEntry::new(3, t2, 0)])
        .expect("snap");
    let a4 = emit_conv(&mut buf, &mut opt, x1, IrType::INT, IrType::I64, false);
    let b4 = emit_conv(&mut buf, &mut opt, t2, IrType::INT, IrType::I64, false);
    let xor2 = opt.emit(&mut buf, IrOp::BXOR, IrType::I64, a4.0, b4.0).expect("xor").r();
    let x2 = int32_res(&mut buf, &mut opt, xor2);

    // x << 5
    buf.snapshot(13, 4, 0, 0, &[SnapEntry::new(1, x2, 0)]).expect("snap");
    let a5 = emit_conv(&mut buf, &mut opt, x2, IrType::INT, IrType::I64, false);
    let shl5 = opt.emit(&mut buf, IrOp::BSHL, IrType::I64, a5.0, k5.0).expect("shl").r();
    let t3 = int32_res(&mut buf, &mut opt, shl5);

    // x ^= t3
    buf.snapshot(15, 4, 0, 0, &[SnapEntry::new(1, x2, 0), SnapEntry::new(3, t3, 0)])
        .expect("snap");
    let a6 = emit_conv(&mut buf, &mut opt, x2, IrType::INT, IrType::I64, false);
    let b6 = emit_conv(&mut buf, &mut opt, t3, IrType::INT, IrType::I64, false);
    let xor3 = opt.emit(&mut buf, IrOp::BXOR, IrType::I64, a6.0, b6.0).expect("xor").r();
    let x3 = int32_res(&mut buf, &mut opt, xor3);

    // i += 1; i < n
    buf.snapshot(17, 3, 0, 0, &[SnapEntry::new(1, x3, 0)]).expect("snap");
    let i0 = opt
        .emit(&mut buf, IrOp::SLOAD, IrType::INT.guarded(), 2, SLOAD_TYPECHECK)
        .expect("sload i")
        .r();
    let i1 = opt
        .emit(&mut buf, IrOp::ADDOV, IrType::INT.guarded(), i0.0, k1.0)
        .expect("addov")
        .r();
    buf.snapshot(19, 3, 0, 0, &[SnapEntry::new(1, x3, 0), SnapEntry::new(2, i1, 0)])
        .expect("snap");
    let n0 = opt
        .emit(&mut buf, IrOp::SLOAD, IrType::INT.guarded(), 0, SLOAD_TYPECHECK)
        .expect("sload n")
        .r();
    buf.snapshot(21, 4, 0, 0, &[SnapEntry::new(1, x3, 0), SnapEntry::new(2, i1, 0)])
        .expect("snap");
    opt.emit(&mut buf, IrOp::LT, IrType::NIL.guarded(), i1.0, n0.0)
        .expect("lt");
    buf.snapshot(5, 4, 0, 0, &[SnapEntry::new(1, x3, 0), SnapEntry::new(2, i1, 0)])
        .expect("loop snap");
    buf
}

fn ref_xorshift32(mut x: i64, n: usize) -> i32 {
    let mut v = x as i32;
    for _ in 0..n {
        v ^= v << 13;
        v ^= ((v as u32) >> 17) as i32;
        v ^= v << 5;
    }
    x = i64::from(v);
    x as i32
}

#[test]
fn xorshift32_eliminates_conv_guards_and_matches_semantics() {
    let mut ir = build_xorshift32_plain();
    dce::dce(&mut ir);
    let mut opt = Opt::new();
    loop_::optimize(&mut ir, &mut opt).expect("loops");
    narrow::narrow(&mut ir);
    dce::dce(&mut ir);
    verify(&ir, None).expect("optimized IR verifies");

    let text = dump(&ir);
    // Every `CONV i64.int` / `CONV i32.int` / `CONV u32.int` inside the trace must have no
    // guard bit (`> int CONV`) because every operand is proven within 32-bit range.
    assert!(
        !text.contains("> int CONV") && !text.contains("> + int CONV"),
        "expected all CONV -> int range guards eliminated:\n{text}"
    );

    // Check semantic equivalence for zero, negative, boundary, and values outside i32.
    let seeds = [
        0_i64,
        1,
        -1,
        123_456_789,
        i64::from(i32::MIN),
        i64::from(i32::MAX),
        i64::from(u32::MAX),
        (1_i64 << 35) + 0x1234_5678,
        -(1_i64 << 35) - 7,
    ];
    for seed in seeds {
        let n = 10_i64;
        let out = run_ir(
            &ir,
            &[
                Value::int(n).expect("n"),
                Value::int(seed).expect("seed"),
                Value::int(0).expect("i"),
            ],
            100,
        );
        let expected = i64::from(ref_xorshift32(seed, n as usize));
        assert_eq!(
            exit_slot_i64(&out, 1),
            Some(expected),
            "seed={seed} mismatch"
        );
    }

    // Verify both ARM64 and x86-64 backends assemble the optimized trace cleanly and shrink
    // the hot loop body drastically.
    let mut ir_arm = ir.clone();
    let mut arm_buf = [0_u8; 8192];
    let arm_be = Arm64::new(&mut arm_buf, 0, 1, 0, isa::arm64::CpuFeatures::BASELINE);
    let input = Input {
        calls: jit::helpers::table(),
        code_addr: 0,
        parent: None,
        link: None,
        rebase: false,
        job_end: false,
        uprec: None,
        downrec: None,
        alloc: None,
        room_check: None,
        marks: true,
        samples: 0,
        vector_header: None,
    };
    let (arm_asm, _) = assemble(&mut ir_arm, arm_be, input).expect("arm64 assembles");
    let arm_marks: Marks = arm_asm.marks.expect("marks");
    let loop_ref = ir
        .inst_refs()
        .find(|r| ir.op(*r) == IrOp::LOOP)
        .expect("LOOP");
    let arm_loop_start = arm_asm.loop_start.expect("arm loop_start");
    let arm_loop_bytes = arm_marks.tail - arm_loop_start;
    // Prior loop body on ARM64 was 168 bytes (42 instructions); after folding + 32-bit
    // shifted-operand fusion it should be under 64 bytes (<= 15 instructions).
    assert!(
        arm_loop_bytes <= 64,
        "ARM64 hot loop body too large ({arm_loop_bytes} bytes, loop_ref={:?}):\n{text}",
        loop_ref
    );

    let mut ir_x64 = ir.clone();
    let mut x64_buf = [0_u8; 8192];
    let x64_be = X64::new(&mut x64_buf, 0, 1, 0, isa::x64::CpuFeatures::BASELINE);
    let (x64_asm, _) = assemble(&mut ir_x64, x64_be, input).expect("x64 assembles");
    let x64_marks: Marks = x64_asm.marks.expect("marks");
    let x64_loop_start = x64_asm.loop_start.expect("x64 loop_start");
    let x64_loop_bytes = x64_marks.tail - x64_loop_start;
    assert!(
        x64_loop_bytes <= 96,
        "x86-64 hot loop body too large ({x64_loop_bytes} bytes):\n{text}"
    );
}

#[test]
fn unguarded_conv_preserves_guard_when_i64_exceeds_int_range() {
    // A raw `i64` left shift without 32-bit truncation can exceed 47-bit `int` range; the
    // `CONV i64.int` guard MUST remain and fail at runtime when the value overflows `int`.
    let text = "trace 1 start 0
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 i64 KI64 20
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 2 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 i64 CONV 0002 int.i64
0004 i64 BSHL 0003 K004
0005 > int CONV 0004 i64.int
snap 1 ins 0006 pc 1 top 2 depth 0 flags 0 count 0 mcofs 0 [ 1:0005 ]
";
    let input = parse(text).expect("parses");
    let mut folded = replay(&input);
    narrow::narrow(&mut folded);
    verify(&folded, None).expect("verifies");
    assert!(
        dump(&folded).contains("> int CONV"),
        "guard must remain when i64 may exceed 47-bit int:\n{}",
        dump(&folded)
    );
    // `1 << 40` shifted left by 20 leaves 47-bit signed range -> guard must exit.
    let out = run_ir(&folded, &[Value::int(1_i64 << 40).expect("big"), Value::int(0).unwrap()], 10);
    match out {
        Outcome::Exit(exit) => assert_eq!(exit.kind, ExitKind::Guard),
        Outcome::Limit { .. } => panic!("expected guard exit"),
    }
}

#[test]
fn shift_width_boundaries_and_signed_vs_unsigned_right_shifts() {
    // Test shift counts 0, 1, 31, 32, and variable counts masked by 31 for both signed `>>`
    // (BSAR on i32) and unsigned `>>>` (BSHR on u32) with values: 0, -1, i32::MIN, i32::MAX,
    // and values outside i32 (`1 << 35 | 0x8000_0001`).
    let text = "trace 1 start 0
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 i64 KI64 31
k K006 i64 KI64 0
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 5 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 > int SLOAD #1 #0x1
0004 i64 CONV 0002 int.i64
0005 i64 CONV 0003 int.i64
0006 i64 BAND 0005 K004
0007 i32 CONV 0004 i64.i32
0008 i64 CONV 0007 i32.i64
0009 i64 BSAR 0008 0006
0010 > int CONV 0009 i64.int
0011 u32 CONV 0004 i64.u32
0012 i64 CONV 0011 u32.i64
0013 i64 BSHR 0012 0006
0014 > int CONV 0013 i64.int
0015 i64 BSHR 0012 K006
0016 > int CONV 0015 i64.int
0017 i64 BSHL 0004 0006
0018 i32 CONV 0017 i64.i32
0019 i64 CONV 0018 i32.i64
0020 > int CONV 0019 i64.int
snap 1 ins 0021 pc 1 top 5 depth 0 flags 0 count 0 mcofs 0 [ 2:0010 3:0014 4:0016 1:0020 ]
";
    let input = parse(text).expect("parses");
    let mut folded = replay(&input);
    narrow::narrow(&mut folded);
    dce::dce(&mut folded);
    verify(&folded, None).expect("verifies");
    assert!(
        !dump(&folded).contains("> int CONV"),
        "all 32-bit shift results fit int without guards:\n{}",
        dump(&folded)
    );

    let vals = [
        0_i64,
        1,
        -1,
        i64::from(i32::MIN),
        i64::from(i32::MAX),
        i64::from(u32::MAX),
        (1_i64 << 35) | 0x8000_0001_i64,
        -(1_i64 << 35) | 0x7fff_ffff_i64,
    ];
    let counts = [0_i64, 1, 5, 17, 31, 32, 33, -1, 63, 64];
    for &v in &vals {
        for &c in &counts {
            let slots = [
                Value::int(v).unwrap(),
                Value::int(c).unwrap(),
                Value::int(0).unwrap(),
                Value::int(0).unwrap(),
                Value::int(0).unwrap(),
            ];
            let expected = run_ir(&input, &slots, 10);
            let actual = run_ir(&folded, &slots, 10);
            assert_eq!(
                exit_slot_i64(&actual, 1),
                exit_slot_i64(&expected, 1),
                "shl v={v:#x} c={c}"
            );
            assert_eq!(
                exit_slot_i64(&actual, 2),
                exit_slot_i64(&expected, 2),
                "sar v={v:#x} c={c}"
            );
            assert_eq!(
                exit_slot_i64(&actual, 3),
                exit_slot_i64(&expected, 3),
                "ushr v={v:#x} c={c}"
            );
            assert_eq!(
                exit_slot_i64(&actual, 4),
                exit_slot_i64(&expected, 4),
                "ushr0 v={v:#x} c={c}"
            );
            // Cross-check against JS ToInt32 / ToUint32 definitions directly.
            let sh = (c as u32) & 31;
            assert_eq!(exit_slot_i64(&actual, 1), Some(i64::from((v as i32).wrapping_shl(sh))));
            assert_eq!(exit_slot_i64(&actual, 2), Some(i64::from((v as i32).wrapping_shr(sh))));
            assert_eq!(exit_slot_i64(&actual, 3), Some(i64::from((v as u32).wrapping_shr(sh))));
            assert_eq!(exit_slot_i64(&actual, 4), Some(i64::from(v as u32)));
        }
    }

    // Both backends assemble the variable-shift trace (including BMI2 and non-BMI2 on x64).
    let input_cfg = Input {
        calls: jit::helpers::table(),
        code_addr: 0,
        parent: None,
        link: None,
        rebase: false,
        job_end: false,
        uprec: None,
        downrec: None,
        alloc: None,
        room_check: None,
        marks: true,
        samples: 0,
        vector_header: None,
    };
    let mut arm_ir = folded.clone();
    let mut arm_buf = [0_u8; 8192];
    assemble(
        &mut arm_ir,
        Arm64::new(&mut arm_buf, 0, 1, 0, isa::arm64::CpuFeatures::BASELINE),
        input_cfg,
    )
    .expect("arm64 assembles variable 32-bit shifts");
    for bmi2 in [false, true] {
        let mut x64_ir = folded.clone();
        let mut x64_buf = [0_u8; 8192];
        let feats = isa::x64::CpuFeatures {
            bmi2,
            ..isa::x64::CpuFeatures::BASELINE
        };
        assemble(
            &mut x64_ir,
            X64::new(&mut x64_buf, 0, 1, 0, feats),
            input_cfg,
        )
        .expect("x64 assembles variable 32-bit shifts");
    }
}

#[test]
fn phi_with_wide_back_edge_keeps_conv_guard() {
    // Pre-roll value is `i32` (fits `int`), but loop back-edge produces an unconstrained `i64`
    // (`ADD` in `i64`): `narrow` must NOT drop the `CONV i64.int` guard because the PHI fixed
    // point widens to `Any`.
    let text = "trace 1 start 4
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 i64 KI64 1099511627776
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 4 top 2 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 i64 CONV 0002 int.i64
0004 i32 CONV 0003 i64.i32
0005 + i64 CONV 0004 i32.i64
snap 1 ins 0006 pc 4 top 2 depth 0 flags 0 count 0 mcofs 0 [ 0:0005 ]
0006 > nil LOOP
0007 + i64 ADD 0005 K004
0008 > int CONV 0007 i64.int
snap 2 ins 0009 pc 4 top 2 depth 0 flags 0 count 0 mcofs 0 [ 0:0008 ]
0009 > nil POLL
0010 i64 PHI 0005 0007
";
    let mut buf = parse(text).expect("parses");
    verify(&buf, None).expect("verifies");
    narrow::narrow(&mut buf);
    verify(&buf, None).expect("still verifies");
    assert!(
        dump(&buf).contains("> int CONV 0007 i64.int"),
        "guard on wide PHI-derived i64 must be preserved:\n{}",
        dump(&buf)
    );
}

#[test]
fn python_shifts_remain_guarded_and_distinct() {
    // Python `PSHL`/`PSAR` must not be touched by raw 32-bit bitwise/shift optimizations.
    let text = "trace 1 start 0
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 4 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 > int SLOAD #1 #0x1
0004 i64 CONV 0003 int.i64
0005 > int PSHL 0002 0004
0006 > int PSAR 0002 0004
snap 1 ins 0007 pc 1 top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0005 3:0006 ]
";
    let input = parse(text).expect("parses");
    let mut folded = replay(&input);
    narrow::narrow(&mut folded);
    verify(&folded, None).expect("verifies");
    let d = dump(&folded);
    assert!(d.contains("> int PSHL") && d.contains("> int PSAR"));
    // Negative shift count must fail guard.
    let out = run_ir(
        &folded,
        &[Value::int(8).unwrap(), Value::int(-1).unwrap(), Value::int(0).unwrap(), Value::int(0).unwrap()],
        10,
    );
    assert!(matches!(out, Outcome::Exit(e) if e.kind == ExitKind::Guard));
    // Overflowing left shift must fail guard.
    let out2 = run_ir(
        &folded,
        &[Value::int(1).unwrap(), Value::int(50).unwrap(), Value::int(0).unwrap(), Value::int(0).unwrap()],
        10,
    );
    assert!(matches!(out2, Outcome::Exit(e) if e.kind == ExitKind::Guard));
}
