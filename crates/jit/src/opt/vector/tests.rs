use std::collections::BTreeMap;

use abi::Value;
use vm::js_runtime::buffers::BackingCell;

use super::{
    Alias, ElemMode, MapPlan, Node, Reject, VecBinOp, VecShiftOp, VecUnOp, VectorTarget, price_map,
};
use crate::ir::interp::{self, Config, Env, Outcome, Width};
use crate::ir::parse::parse;
use crate::ir::snap::SnapEntry;
use crate::ir::{CallId, Field, IrBuf, IrOp, IrRef, RID_SINK};

fn plan_map(ir: &IrBuf, lp: IrRef, header: u32) -> Result<MapPlan, Reject> {
    super::plan_map(ir, lp, header, VectorTarget::Neon)
}

#[derive(Default)]
struct Memory {
    words: BTreeMap<u64, u64>,
}

impl Env for Memory {
    fn load(&mut self, addr: u64, width: Width) -> u64 {
        let word = self.words.get(&addr).copied().unwrap_or(0);
        match width {
            Width::W64 => word,
            _ => word & ((1_u64 << (width.bytes() * 8)) - 1),
        }
    }

    fn store(&mut self, addr: u64, _width: Width, bits: u64) {
        self.words.insert(addr, bits);
    }

    fn alloc(&mut self, op: IrOp, _type_addr: u64, _count: u16) -> u64 {
        panic!("{} in a vector plan test", op.name())
    }

    fn call(&mut self, id: CallId, _args: &[u64]) -> u64 {
        panic!("call {} in a vector plan test", id.0)
    }

    fn step(&mut self, pc: u32) {
        panic!("CALLG at {pc} in a vector plan test")
    }

    fn barrier(&mut self, _owner: u64) {}
}

impl Memory {
    fn frame(slots: &[u64]) -> Self {
        let mut memory = Self::default();
        for (index, &bits) in slots.iter().enumerate() {
            memory.words.insert(FRAME + 8 * index as u64, bits);
        }
        memory
    }

    fn restore(&mut self, exit: &interp::Exit) {
        for slot in &exit.slots {
            assert!(!slot.big, "unexpected big int restore in vector plan test");
            self.words.insert(FRAME + 8 * u64::from(slot.slot), slot.bits);
        }
    }
}

const FRAME: u64 = 0x1000_0000;
const THREAD: u64 = 0x2000_0000;
const VIEW_ADDR: u64 = 0x3000_0000;
const CELL_ADDR: u64 = 0x4000_0000;
const DATA_ADDR: u64 = 0x5000_0000;
const HEADER_PC: u32 = 4;
const EXIT_PC: u32 = 16;

fn find_loop(buf: &IrBuf) -> IrRef {
    buf.inst_refs()
        .find(|&r| buf.op(r) == IrOp::LOOP)
        .expect("LOOP instruction")
}

/// Builds a canonical post-narrowing `Float64Array` map IR with configurable strip size `s`,
/// pre-test vs post-test guards, ABC retention, and lane expression kind.
#[derive(Clone, Copy)]
enum ExprKind {
    /// `x * x` (repeated lane operand, no uniform).
    Square,
    /// `x * k + k` (uniform on right).
    Affine,
    /// `(k - x) * k - x`? No, chain consumes previous lane: `((k - x) * k) + k` (k-left noncommutative).
    KLeftSubChain,
}

fn build_map_ir(s: usize, post_test: bool, keep_abc: bool, expr: ExprKind) -> String {
    assert!(matches!(s, 1 | 2 | 4));
    let mut out = String::new();
    out.push_str(&format!("trace 1 start {HEADER_PC}\n"));
    out.push_str("k K001 none KPRI\n");
    out.push_str("k K002 false KPRI\n");
    out.push_str("k K003 true KPRI\n");
    out.push_str("k K004 i64 KI64 1\n");
    out.push_str("k K006 i64 KI64 0\n");
    out.push_str("0000 ptr BASE #0 #0\n");
    out.push_str("0001 ptr TH\n");
    out.push_str(&format!(
        "snap 0 ins 0002 pc {HEADER_PC} top 4 depth 0 flags 0 count 0 mcofs 0 [ ]\n"
    ));
    // Pre-LOOP setup:
    // 0002: view (obj)
    // 0003: n_int (int) -> 0004: n (i64)
    // 0005: i0_int (int) -> 0006: left (i64)
    // 0007: k (flt)
    // 0008: cell, 0009: off, 0010: len, 0011: data, 0012: first
    // 0013: LOOP
    out.push_str("0002 > obj SLOAD #0 #0x21\n");
    out.push_str("0003 > int SLOAD #1 #0x21\n");
    out.push_str("0004 i64 CONV 0003 int.i64\n");
    out.push_str("0005 > int SLOAD #2 #0x21\n");
    out.push_str("0006 + i64 CONV 0005 int.i64\n");
    out.push_str("0007 > flt SLOAD #3 #0x21\n");
    out.push_str("0008 ptr FLOAD 0002 jsta.cell\n");
    out.push_str("0009 i64 FLOAD 0002 jsta.byte_offset\n");
    out.push_str("0010 i64 FLOAD 0002 jsta.length\n");
    out.push_str("0011 ptr FLOAD 0008 backing.data\n");
    out.push_str("0012 ptr ADD 0011 0009\n");
    out.push_str(&format!(
        "snap 1 ins 0013 pc {HEADER_PC} top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0006 ]\n"
    ));
    out.push_str("0013 > nil LOOP\n");

    let mut next_ins = 14_u32;
    let mut next_snap = 2_u32;
    let mut cur_idx = 6_u32; // left

    for k in 0..s {
        if !post_test {
            out.push_str(&format!(
                "snap {next_snap} ins {next_ins:04} pc {EXIT_PC} top 4 depth 0 flags 16 count 0 mcofs 0 [ 2:{cur_idx:04} ]\n"
            ));
            next_snap += 1;
            out.push_str(&format!("{next_ins:04} > nil LT {cur_idx:04} 0004\n"));
            next_ins += 1;
        }
        if keep_abc {
            out.push_str(&format!(
                "snap {next_snap} ins {next_ins:04} pc 8 top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:{cur_idx:04} ]\n"
            ));
            next_snap += 1;
            out.push_str(&format!("{next_ins:04} > nil ABC 0010 {cur_idx:04}\n"));
            next_ins += 1;
        }
        let aref = next_ins;
        out.push_str(&format!("{aref:04} ptr AREF 0012 {cur_idx:04}\n"));
        next_ins += 1;
        let xload = next_ins;
        out.push_str(&format!("{xload:04} flt XLOAD {aref:04} #0x3\n"));
        next_ins += 1;
        let y = match expr {
            ExprKind::Square => {
                let mul = next_ins;
                out.push_str(&format!("{mul:04} flt MUL {xload:04} {xload:04}\n"));
                next_ins += 1;
                mul
            }
            ExprKind::Affine => {
                let mul = next_ins;
                out.push_str(&format!("{mul:04} flt MUL {xload:04} 0007\n"));
                next_ins += 1;
                let add = next_ins;
                out.push_str(&format!("{add:04} flt ADD {mul:04} 0007\n"));
                next_ins += 1;
                add
            }
            ExprKind::KLeftSubChain => {
                let sub = next_ins;
                out.push_str(&format!("{sub:04} flt SUB 0007 {xload:04}\n"));
                next_ins += 1;
                let mul = next_ins;
                out.push_str(&format!("{mul:04} flt MUL {sub:04} 0007\n"));
                next_ins += 1;
                let add = next_ins;
                out.push_str(&format!("{add:04} flt ADD 0007 {mul:04}\n"));
                next_ins += 1;
                add
            }
        };
        out.push_str(&format!("{next_ins:04} nil XSTORE {aref:04} {y:04}\n"));
        next_ins += 1;
        let adv = next_ins;
        let mark = if k + 1 == s { "+ " } else { "" };
        out.push_str(&format!("{adv:04} {mark}i64 ADD {cur_idx:04} K004\n"));
        next_ins += 1;
        cur_idx = adv;
        if post_test {
            out.push_str(&format!(
                "snap {next_snap} ins {next_ins:04} pc {EXIT_PC} top 4 depth 0 flags 16 count 0 mcofs 0 [ 2:{cur_idx:04} ]\n"
            ));
            next_snap += 1;
            out.push_str(&format!("{next_ins:04} > nil LT {cur_idx:04} 0004\n"));
            next_ins += 1;
        }
    }

    out.push_str(&format!(
        "snap {next_snap} ins {next_ins:04} pc {HEADER_PC} top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:{cur_idx:04} ]\n"
    ));
    out.push_str(&format!("{next_ins:04} > nil POLL\n"));
    next_ins += 1;
    out.push_str(&format!("{next_ins:04} i64 PHI 0006 {cur_idx:04}\n"));
    out
}

/// Evaluates a planned vector step in Rust over the same bounded `Memory` as `ir::interp`,
/// verifying that executing `MapPlan` at `advance` matches pure scalar `ir::interp::run`.
fn eval_plan_step(plan: &MapPlan, mem: &mut Memory, j: i64, limit: i64, uniform_f64: f64) -> i64 {
    let mut j = j;
    if j == 0 || (j as u64) >= (limit as u64) || ((limit as u64) >> 31) != 0 {
        return j;
    }
    if (limit as u64) - (j as u64) < u64::from(plan.threshold) {
        return j;
    }
    let flags_addr = VIEW_ADDR + u64::from(Field::JsTaFlags.offset());
    let flags = mem.words.get(&flags_addr).copied().unwrap_or(0) & 0xff;
    if flags != 0 {
        return j;
    }
    let len_addr = VIEW_ADDR + u64::from(Field::JsTaLength.offset());
    let view_len = mem.words.get(&len_addr).copied().unwrap_or(0);
    if (limit as u64) > view_len {
        return j;
    }
    let cell_addr = mem
        .words
        .get(&(VIEW_ADDR + u64::from(Field::JsTaCell.offset())))
        .copied()
        .unwrap_or(0);
    let state = mem
        .words
        .get(&(cell_addr + BackingCell::STATE_OFFSET as u64))
        .copied()
        .unwrap_or(0)
        & 0xff;
    if state != u64::from(BackingCell::PRIVATE_STATE) {
        return j;
    }
    let exports = mem
        .words
        .get(&(cell_addr + BackingCell::EXPORT_COUNT_OFFSET as u64))
        .copied()
        .unwrap_or(0);
    if exports != 0 {
        return j;
    }
    let byte_end = mem
        .words
        .get(&(VIEW_ADDR + u64::from(Field::JsTaByteEnd.offset())))
        .copied()
        .unwrap_or(0);
    let backing_len = mem
        .words
        .get(&(cell_addr + u64::from(Field::BackingByteLen.offset())))
        .copied()
        .unwrap_or(0);
    if byte_end > backing_len {
        return j;
    }
    let data = mem
        .words
        .get(&(cell_addr + u64::from(Field::BackingData.offset())))
        .copied()
        .unwrap_or(0);
    let byte_offset = mem
        .words
        .get(&(VIEW_ADDR + u64::from(Field::JsTaByteOffset.offset())))
        .copied()
        .unwrap_or(0);
    let first = data + byte_offset;
    let poll_addr = THREAD + u64::from(Field::ThPoll.offset());

    loop {
        if mem.words.get(&poll_addr).copied().unwrap_or(0) & 0xffff != 0 {
            break;
        }
        for lane in 0..4_i64 {
            let addr = first + ((j + lane) as u64) * 8;
            let mut vals = [0.0_f64; 16];
            for (ni, node) in plan.nodes[..usize::from(plan.node_count)].iter().enumerate() {
                vals[ni] = match *node {
                    Node::Load(_) => f64::from_bits(mem.words.get(&addr).copied().unwrap_or(0)),
                    Node::Uniform(_) => uniform_f64,
                    Node::Bin { op, a, b } => {
                        let (lhs, rhs) = (vals[usize::from(a)], vals[usize::from(b)]);
                        match op {
                            VecBinOp::Fadd => lhs + rhs,
                            VecBinOp::Fsub => lhs - rhs,
                            VecBinOp::Fmul => lhs * rhs,
                            _ => unreachable!(),
                        }
                    }
                    _ => unreachable!(),
                };
            }
            let v = vals[usize::from(plan.node_count) - 1];
            // `ir::interp::execute` canonicalizes NaNs via `Value::from_f64`; native AArch64
            // tests verify exact raw NaN payload preservation against scalar JIT.
            mem.words.insert(addr, Value::from_f64(v).to_bits());
        }
        j += 4;
        if (limit as u64) - (j as u64) < 4 {
            break;
        }
    }
    j
}

struct ViewFixture {
    flags: u8,
    state: u8,
    exports: u64,
    byte_offset: u64,
    view_len: u64,
    backing_byte_len: u64,
    poll: u64,
}

impl Default for ViewFixture {
    fn default() -> Self {
        Self {
            flags: 0,
            state: BackingCell::PRIVATE_STATE,
            exports: 0,
            byte_offset: 8,
            view_len: 32,
            backing_byte_len: 8 + 32 * 8 + 16,
            poll: 0,
        }
    }
}

fn make_memory(
    fixture: &ViewFixture,
    start: i64,
    limit: i64,
    k: f64,
    values: &[f64],
) -> Memory {
    let view = crate::ir::types::box_bits(crate::ir::IrType::OBJ, VIEW_ADDR).unwrap();
    let int = |v| Value::int(v).unwrap().to_bits();
    let mut mem = Memory::frame(&[view, int(limit), int(start), Value::from_f64(k).to_bits()]);
    mem.words.extend([
        (VIEW_ADDR + u64::from(Field::JsTaCell.offset()), CELL_ADDR),
        (
            VIEW_ADDR + u64::from(Field::JsTaByteOffset.offset()),
            fixture.byte_offset,
        ),
        (
            VIEW_ADDR + u64::from(Field::JsTaLength.offset()),
            fixture.view_len,
        ),
        (
            VIEW_ADDR + u64::from(Field::JsTaByteEnd.offset()),
            fixture.byte_offset + fixture.view_len * 8,
        ),
        (
            VIEW_ADDR + u64::from(Field::JsTaFlags.offset()),
            u64::from(fixture.flags),
        ),
        (CELL_ADDR + u64::from(Field::BackingData.offset()), DATA_ADDR),
        (
            CELL_ADDR + u64::from(Field::BackingByteLen.offset()),
            fixture.backing_byte_len,
        ),
        (
            CELL_ADDR + BackingCell::STATE_OFFSET as u64,
            u64::from(fixture.state),
        ),
        (
            CELL_ADDR + BackingCell::EXPORT_COUNT_OFFSET as u64,
            fixture.exports,
        ),
        (THREAD + u64::from(Field::ThPoll.offset()), fixture.poll),
    ]);
    // Canary words before and after the view.
    mem.words.insert(DATA_ADDR, 0xdead_beef_cafe_babe);
    for (idx, &val) in values.iter().enumerate() {
        let addr = DATA_ADDR + fixture.byte_offset + (idx as u64) * 8;
        mem.words.insert(addr, val.to_bits());
    }
    let after = DATA_ADDR + fixture.byte_offset + (values.len() as u64) * 8;
    mem.words.insert(after, 0x0123_4567_89ab_cdef);
    mem
}

/// Runs `buf` in scalar mode vs simulating one scalar strip + `eval_plan_step` + scalar remainder.
fn compare_plan_against_interp(
    buf: &IrBuf,
    plan: &MapPlan,
    fixture: &ViewFixture,
    start: i64,
    limit: i64,
    k: f64,
    values: &[f64],
) {
    let cfg = Config {
        base: FRAME,
        th: THREAD,
        max_iterations: 200,
    };

    let mut scalar_mem = make_memory(fixture, start, limit, k, values);
    let scalar_out = interp::run(buf, &mut scalar_mem, &cfg).expect("scalar interp");
    let Outcome::Exit(scalar_exit) = scalar_out else {
        panic!("expected scalar exit");
    };
    scalar_mem.restore(&scalar_exit);

    // Simulated vector execution: run one scalar body iteration (limit = 1), apply `eval_plan_step`
    // at `advance` if the trace reached POLL (i.e. did not exit inside the first strip), then
    // resume scalar execution from the updated frame until exit.
    let mut vec_mem = make_memory(fixture, start, limit, k, values);
    // Run one body iteration by forcing a poll only? No: we can run directly with `max_iterations: 1`,
    // which stops at `Outcome::Limit` right after one body iteration (after `advance` and `POLL`)!
    // Wait: if `post_test` fails on the first strip (or pre_test fails), `Outcome::Exit` happens immediately.
    let step1_cfg = Config {
        base: FRAME,
        th: THREAD,
        max_iterations: 1,
    };
    let final_exit = match interp::run(buf, &mut vec_mem, &step1_cfg).expect("vec step 1") {
        Outcome::Exit(exit) => {
            vec_mem.restore(&exit);
            exit
        }
        Outcome::Limit { .. } => {
            // One full scalar strip ran (start..start+S) and reached POLL with j = start + S.
            let j_after_strip = start + i64::from(plan.scalar_strip);
            // Actually, wait: for post-test, the final LT(j_after_strip, limit) already succeeded
            // during iteration 1; our real native code runs the vector loop BEFORE that final LT.
            // So running `eval_plan_step` on `j_after_strip` produces `j_next <= limit`.
            let j_next = eval_plan_step(plan, &mut vec_mem, j_after_strip, limit, k);
            // Write `j_next` into frame slot 2 and resume scalar execution from `j_next`.
            // Note: for post-test when `j_next == limit`, the real native code runs the final
            // `LT(j_next, limit)` right after `done:` and exits at EXIT_PC with `i = limit`!
            let post_test = buf
                .inst_refs()
                .any(|r| r > plan.advance && buf.ty(r).is_guard() && buf.op(r) != IrOp::POLL);
            if post_test && j_next == limit {
                // Emulate the final `LT(limit, limit)` exit at EXIT_PC with slot 2 = limit.
                vec_mem
                    .words
                    .insert(FRAME + 2 * 8, Value::int(j_next).unwrap().to_bits());
                assert_eq!(scalar_exit.pc, EXIT_PC);
                assert_eq!(
                    scalar_mem.words.get(&(FRAME + 2 * 8)),
                    vec_mem.words.get(&(FRAME + 2 * 8))
                );
                assert_eq!(scalar_mem.words, vec_mem.words);
                return;
            }
            vec_mem
                .words
                .insert(FRAME + 2 * 8, Value::int(j_next).unwrap().to_bits());
            let Outcome::Exit(exit) = interp::run(buf, &mut vec_mem, &cfg).expect("vec remainder")
            else {
                panic!("expected remainder exit");
            };
            vec_mem.restore(&exit);
            exit
        }
    };

    assert_eq!(final_exit.pc, scalar_exit.pc, "exit pc mismatch");
    assert_eq!(
        vec_mem.words, scalar_mem.words,
        "memory/frame mismatch (start={start}, limit={limit})"
    );
}

#[test]
fn accepts_legal_strips_phases_abc_and_operand_orientations() {
    for s in [1, 2, 4] {
        for post_test in [false, true] {
            for keep_abc in [false, true] {
                for expr in [ExprKind::Square, ExprKind::Affine, ExprKind::KLeftSubChain] {
                    let text = build_map_ir(s, post_test, keep_abc, expr);
                    let buf = parse(&text).unwrap_or_else(|e| panic!("parse failed: {e}\n{text}"));
                    let lp = find_loop(&buf);
                    let plan = plan_map(&buf, lp, HEADER_PC).unwrap_or_else(|e| {
                        panic!("expected accept (s={s} post={post_test} abc={keep_abc}): {e:?}\n{text}")
                    });
                    assert_eq!(plan.mode, ElemMode::F64);
                    assert_eq!(plan.scalar_strip, s as u8);
                    assert_eq!(plan.delta, 1);
                    assert_eq!(plan.write.view, IrRef(0x8002));
                    assert_eq!(plan.write.first, IrRef(0x800c));
                    assert_eq!(plan.read_count, 1);
                    assert_eq!(plan.read_alias[0], Alias::IdenticalInPlace);
                    assert_eq!(plan.limit, IrRef(0x8004));
                    let nodes = &plan.nodes[..usize::from(plan.node_count)];
                    match expr {
                        ExprKind::Square => {
                            assert_eq!(plan.uniform_count, 0);
                            assert_eq!(plan.alu_ops, 1);
                            assert_eq!(
                                nodes,
                                &[
                                    Node::Load(0),
                                    Node::Bin {
                                        op: VecBinOp::Fmul,
                                        a: 0,
                                        b: 0
                                    }
                                ]
                            );
                        }
                        ExprKind::Affine => {
                            assert_eq!(plan.uniform_count, 1);
                            assert_eq!(plan.uniforms[0], IrRef(0x8007));
                            assert_eq!(plan.alu_ops, 2);
                            assert_eq!(
                                nodes,
                                &[
                                    Node::Load(0),
                                    Node::Uniform(0),
                                    Node::Bin {
                                        op: VecBinOp::Fmul,
                                        a: 0,
                                        b: 1
                                    },
                                    Node::Bin {
                                        op: VecBinOp::Fadd,
                                        a: 2,
                                        b: 1
                                    },
                                ]
                            );
                        }
                        ExprKind::KLeftSubChain => {
                            assert_eq!(plan.uniform_count, 1);
                            assert_eq!(plan.uniforms[0], IrRef(0x8007));
                            assert_eq!(plan.alu_ops, 3);
                            assert_eq!(
                                nodes,
                                &[
                                    Node::Load(0),
                                    Node::Uniform(0),
                                    Node::Bin {
                                        op: VecBinOp::Fsub,
                                        a: 1,
                                        b: 0
                                    },
                                    Node::Bin {
                                        op: VecBinOp::Fmul,
                                        a: 2,
                                        b: 1
                                    },
                                    Node::Bin {
                                        op: VecBinOp::Fadd,
                                        a: 1,
                                        b: 3
                                    },
                                ]
                            );
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn accepts_abc_only_pre_test_and_direct_left_plus_k() {
    let text = format!(
        "\
trace 1 start {HEADER_PC}
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 i64 KI64 1
k K006 i64 KI64 2
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc {HEADER_PC} top 4 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > obj SLOAD #0 #0x21
0003 > int SLOAD #2 #0x21
0004 + i64 CONV 0003 int.i64
0005 ptr FLOAD 0002 jsta.cell
0006 i64 FLOAD 0002 jsta.byte_offset
0007 i64 FLOAD 0002 jsta.length
0008 ptr FLOAD 0005 backing.data
0009 ptr ADD 0008 0006
snap 1 ins 0010 pc {HEADER_PC} top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0004 ]
0010 > nil LOOP
snap 2 ins 0011 pc 8 top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0004 ]
0011 > nil ABC 0007 0004
0012 ptr AREF 0009 0004
0013 flt XLOAD 0012 #0x3
0014 flt MUL 0013 0013
0015 nil XSTORE 0012 0014
0016 i64 ADD 0004 K004
snap 3 ins 0017 pc 8 top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0016 ]
0017 > nil ABC 0007 0016
0018 ptr AREF 0009 0016
0019 flt XLOAD 0018 #0x3
0020 flt MUL 0019 0019
0021 nil XSTORE 0018 0020
0022 + i64 ADD 0004 K006
snap 4 ins 0023 pc {HEADER_PC} top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0022 ]
0023 > nil POLL
0024 i64 PHI 0004 0022
"
    );
    let buf = parse(&text).expect("parses");
    let plan = plan_map(&buf, find_loop(&buf), HEADER_PC).expect("accepts ABC-only pre-test");
    assert_eq!(plan.limit, IrRef(0x8007));
    assert_eq!(plan.prev, IrRef(0x8004));
    assert_eq!(plan.delta, 2);
    assert_eq!(plan.scalar_strip, 2);
}

#[test]
fn rejects_single_prerequisite_mutations() {
    // 1. i - 1 load (out-of-order / backward dependence)
    let base = build_map_ir(1, false, false, ExprKind::Square);
    let i_minus_1 = base.replace(
        "k K006 i64 KI64 0\n",
        "k K006 i64 KI64 -1\n",
    ).replace(
        "0015 ptr AREF 0012 0006\n0016 flt XLOAD 0015 #0x3\n",
        "0015 i64 ADD 0006 K006\n0016 ptr AREF 0012 0015\n0017 flt XLOAD 0016 #0x3\n",
    );
    // Build a clean explicit IR for i-1 load instead of fragile numbering shift.
    let i_minus_1_ir = format!(
        "\
trace 1 start {HEADER_PC}
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 i64 KI64 1
k K006 i64 KI64 -1
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc {HEADER_PC} top 4 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > obj SLOAD #0 #0x21
0003 > int SLOAD #1 #0x21
0004 i64 CONV 0003 int.i64
0005 > int SLOAD #2 #0x21
0006 + i64 CONV 0005 int.i64
0007 ptr FLOAD 0002 jsta.cell
0008 i64 FLOAD 0002 jsta.byte_offset
0009 ptr FLOAD 0007 backing.data
0010 ptr ADD 0009 0008
snap 1 ins 0011 pc {HEADER_PC} top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0006 ]
0011 > nil LOOP
snap 2 ins 0012 pc {EXIT_PC} top 4 depth 0 flags 16 count 0 mcofs 0 [ 2:0006 ]
0012 > nil LT 0006 0004
0013 i64 ADD 0006 K006
0014 ptr AREF 0010 0013
0015 flt XLOAD 0014 #0x3
0016 flt MUL 0015 0015
0017 ptr AREF 0010 0006
0018 nil XSTORE 0017 0016
0019 + i64 ADD 0006 K004
snap 3 ins 0020 pc {HEADER_PC} top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0019 ]
0020 > nil POLL
0021 i64 PHI 0006 0019
"
    );
    let _ = i_minus_1;
    let buf = parse(&i_minus_1_ir).expect("i-1 parses");
    assert!(plan_map(&buf, find_loop(&buf), HEADER_PC).is_err());

    // 2. Mismatched base / offset (offset comes from a different view)
    let bad_offset = format!(
        "\
trace 1 start {HEADER_PC}
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 i64 KI64 1
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc {HEADER_PC} top 4 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > obj SLOAD #0 #0x21
0003 > obj SLOAD #3 #0x21
0004 > int SLOAD #1 #0x21
0005 i64 CONV 0004 int.i64
0006 > int SLOAD #2 #0x21
0007 + i64 CONV 0006 int.i64
0008 ptr FLOAD 0002 jsta.cell
0009 i64 FLOAD 0003 jsta.byte_offset
0010 ptr FLOAD 0008 backing.data
0011 ptr ADD 0010 0009
snap 1 ins 0012 pc {HEADER_PC} top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0007 ]
0012 > nil LOOP
snap 2 ins 0013 pc {EXIT_PC} top 4 depth 0 flags 16 count 0 mcofs 0 [ 2:0007 ]
0013 > nil LT 0007 0005
0014 ptr AREF 0011 0007
0015 flt XLOAD 0014 #0x3
0016 flt MUL 0015 0015
0017 nil XSTORE 0014 0016
0018 + i64 ADD 0007 K004
snap 3 ins 0019 pc {HEADER_PC} top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0018 ]
0019 > nil POLL
0020 i64 PHI 0007 0018
"
    );
    let buf = parse(&bad_offset).expect("bad_offset parses");
    assert_eq!(
        plan_map(&buf, find_loop(&buf), HEADER_PC),
        Err(Reject::View)
    );

    // 3. Widened XLOAD_VALUE (#0x13)
    let xload_val = build_map_ir(1, false, false, ExprKind::Square)
        .replace("flt XLOAD 0015 #0x3", "> flt XLOAD 0015 #0x13");
    let buf = parse(&xload_val).expect("xload_val parses");
    assert!(plan_map(&buf, find_loop(&buf), HEADER_PC).is_err());

    // 4. Another PHI
    let extra_phi = build_map_ir(1, false, false, ExprKind::Affine)
        + "0023 flt PHI 0007 0017\n";
    let buf = parse(&extra_phi).expect("extra_phi parses");
    assert_eq!(
        plan_map(&buf, find_loop(&buf), HEADER_PC),
        Err(Reject::Shape)
    );

    // 5. Late guard (pre-test LT placed after XSTORE)
    let late_guard = format!(
        "\
trace 1 start {HEADER_PC}
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 i64 KI64 1
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc {HEADER_PC} top 4 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > obj SLOAD #0 #0x21
0003 > int SLOAD #1 #0x21
0004 i64 CONV 0003 int.i64
0005 > int SLOAD #2 #0x21
0006 + i64 CONV 0005 int.i64
0007 ptr FLOAD 0002 jsta.cell
0008 i64 FLOAD 0002 jsta.byte_offset
0009 ptr FLOAD 0007 backing.data
0010 ptr ADD 0009 0008
snap 1 ins 0011 pc {HEADER_PC} top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0006 ]
0011 > nil LOOP
0012 ptr AREF 0010 0006
0013 flt XLOAD 0012 #0x3
0014 flt MUL 0013 0013
0015 nil XSTORE 0012 0014
snap 2 ins 0016 pc {EXIT_PC} top 4 depth 0 flags 16 count 0 mcofs 0 [ 2:0006 ]
0016 > nil LT 0006 0004
0017 + i64 ADD 0006 K004
snap 3 ins 0018 pc {HEADER_PC} top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0017 ]
0018 > nil POLL
0019 i64 PHI 0006 0017
"
    );
    let buf = parse(&late_guard).expect("late_guard parses");
    assert_eq!(
        plan_map(&buf, find_loop(&buf), HEADER_PC),
        Err(Reject::Guard)
    );

    // 6. Wrong snapshot PC at POLL
    let base_post = build_map_ir(1, true, false, ExprKind::Square);
    let buf = parse(&base_post).expect("parses");
    assert_eq!(
        plan_map(&buf, find_loop(&buf), HEADER_PC + 99),
        Err(Reject::Snapshot)
    );

    // 7. Intermediate snapshot on final latch (holding old IV 0006 instead of advance 0018)
    let bad_latch_snap = base_post.replace(
        "snap 2 ins 0019 pc 16 top 4 depth 0 flags 16 count 0 mcofs 0 [ 2:0018 ]",
        "snap 2 ins 0019 pc 16 top 4 depth 0 flags 16 count 0 mcofs 0 [ 2:0006 ]",
    );
    let buf = parse(&bad_latch_snap).expect("bad_latch_snap parses");
    assert_eq!(
        plan_map(&buf, find_loop(&buf), HEADER_PC),
        Err(Reject::Snapshot)
    );

    // 8. Old IV at POLL
    let old_iv_poll = base_post.replace(
        "snap 3 ins 0020 pc 4 top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0018 ]",
        "snap 3 ins 0020 pc 4 top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0006 ]",
    );
    let buf = parse(&old_iv_poll).expect("old_iv_poll parses");
    assert_eq!(
        plan_map(&buf, find_loop(&buf), HEADER_PC),
        Err(Reject::Snapshot)
    );

    // 9. Hidden deferred store in snapshot
    let mut buf = parse(&base_post).expect("parses");
    buf.prepend_snap_entries(|n| {
        if n == 2 {
            vec![SnapEntry::store(
                IrRef(0x8002),
                crate::ir::snap::StoreTarget::Field(Field::JsTaFlags as u16),
                IrRef(0x8006),
            )]
        } else {
            Vec::new()
        }
    })
    .expect("prepend");
    assert_eq!(
        plan_map(&buf, find_loop(&buf), HEADER_PC),
        Err(Reject::Snapshot)
    );

    // 10. Flagged reference: NORESTORE on advance in POLL snapshot
    let mut buf = parse(&base_post).expect("parses");
    let poll_snap_id = buf.snaps().len() as u32 - 1;
    for entry in buf.snap_entries_mut(poll_snap_id) {
        *entry = entry.with_flags(SnapEntry::NORESTORE);
    }
    assert_eq!(
        plan_map(&buf, find_loop(&buf), HEADER_PC),
        Err(Reject::Snapshot)
    );

    // 11. Sunk tag marker in body when sink_tags is set
    let mut buf = parse(&base_post).expect("parses");
    buf.sink_tags = true;
    buf.ins_mut(IrRef(0x8010)).unwrap().set_regsp(RID_SINK, 0);
    assert_eq!(
        plan_map(&buf, find_loop(&buf), HEADER_PC),
        Err(Reject::Shape)
    );

    // 12. Shifted INT IV instead of I64
    let shifted_iv = format!(
        "\
trace 1 start {HEADER_PC}
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 int KINT 1
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc {HEADER_PC} top 4 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > obj SLOAD #0 #0x21
0003 > int SLOAD #1 #0x21
0004 + > int SLOAD #2 #0x21
0005 ptr FLOAD 0002 jsta.cell
0006 i64 FLOAD 0002 jsta.byte_offset
0007 ptr FLOAD 0005 backing.data
0008 ptr ADD 0007 0006
snap 1 ins 0009 pc {HEADER_PC} top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0004 ]
0009 > nil LOOP
snap 2 ins 0010 pc {EXIT_PC} top 4 depth 0 flags 16 count 0 mcofs 0 [ 2:0004 ]
0010 > nil LT 0004 0003
0011 i64 CONV 0004 int.i64
0012 ptr AREF 0008 0011
0013 flt XLOAD 0012 #0x3
0014 flt MUL 0013 0013
0015 nil XSTORE 0012 0014
0016 + int ADD 0004 K004
snap 3 ins 0017 pc {HEADER_PC} top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0016 ]
0017 > nil POLL
0018 int PHI 0004 0016
"
    );
    let buf = parse(&shifted_iv).expect("shifted_iv parses");
    assert_eq!(
        plan_map(&buf, find_loop(&buf), HEADER_PC),
        Err(Reject::Shape)
    );

    // 13. Extra helper call or write barrier in preheader or body
    let preheader_barrier = base_post.replace(
        "0013 > nil LOOP\n",
        "0013 nil OBAR 0002\n0014 > nil LOOP\n",
    );
    // Re-number clean explicit barrier test in preheader and body.
    let _ = preheader_barrier;
    let body_barrier = format!(
        "\
trace 1 start {HEADER_PC}
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 i64 KI64 1
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc {HEADER_PC} top 4 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > obj SLOAD #0 #0x21
0003 > int SLOAD #1 #0x21
0004 i64 CONV 0003 int.i64
0005 > int SLOAD #2 #0x21
0006 + i64 CONV 0005 int.i64
0007 ptr FLOAD 0002 jsta.cell
0008 i64 FLOAD 0002 jsta.byte_offset
0009 ptr FLOAD 0007 backing.data
0010 ptr ADD 0009 0008
snap 1 ins 0011 pc {HEADER_PC} top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0006 ]
0011 > nil LOOP
0012 ptr AREF 0010 0006
0013 flt XLOAD 0012 #0x3
0014 flt MUL 0013 0013
0015 nil XSTORE 0012 0014
0016 nil OBAR 0002
0017 + i64 ADD 0006 K004
snap 2 ins 0018 pc {EXIT_PC} top 4 depth 0 flags 16 count 0 mcofs 0 [ 2:0017 ]
0018 > nil LT 0017 0004
snap 3 ins 0019 pc {HEADER_PC} top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0017 ]
0019 > nil POLL
0020 i64 PHI 0006 0017
"
    );
    let buf = parse(&body_barrier).expect("body_barrier parses");
    assert_eq!(
        plan_map(&buf, find_loop(&buf), HEADER_PC),
        Err(Reject::Dependence)
    );

    let preheader_helper = format!(
        "\
trace 1 start {HEADER_PC}
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 i64 KI64 1
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc {HEADER_PC} top 4 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > obj SLOAD #0 #0x21
0003 > int SLOAD #1 #0x21
0004 i64 CONV 0003 int.i64
0005 > int SLOAD #2 #0x21
0006 + i64 CONV 0005 int.i64
0007 ptr FLOAD 0002 jsta.cell
0008 i64 FLOAD 0002 jsta.byte_offset
0009 ptr FLOAD 0007 backing.data
0010 ptr ADD 0009 0008
0011 nil CALLS 0002 #0
snap 1 ins 0012 pc {HEADER_PC} top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0006 ]
0012 > nil LOOP
0013 ptr AREF 0010 0006
0014 flt XLOAD 0013 #0x3
0015 flt MUL 0014 0014
0016 nil XSTORE 0013 0015
0017 + i64 ADD 0006 K004
snap 2 ins 0018 pc {EXIT_PC} top 4 depth 0 flags 16 count 0 mcofs 0 [ 2:0017 ]
0018 > nil LT 0017 0004
snap 3 ins 0019 pc {HEADER_PC} top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0017 ]
0019 > nil POLL
0020 i64 PHI 0006 0017
"
    );
    let buf = parse(&preheader_helper).expect("preheader_helper parses");
    assert_eq!(
        plan_map(&buf, find_loop(&buf), HEADER_PC),
        Err(Reject::Dependence)
    );
}

#[test]
fn cost_gate_rejects_unprofitable_or_oversized_cases() {
    // Zero scalar overhead with m=1: scalar_4 = 12 + 2 = 14, vec_4 = 13 -> < 20% saved.
    assert_eq!(price_map(4, 1, 0, 0, false), Err(Reject::Cost));
    // Oversized op_count (> MAX_EXTRA_BYTES).
    assert_eq!(price_map(4, 60, 4, 4, true), Err(Reject::Cost));
    // Standard S=4, m=1, 4 adds, 4 guards: scalar=26, vec=13 -> gain=13, threshold=8.
    assert_eq!(price_map(4, 1, 4, 4, false), Ok(8));
}

#[test]
fn plan_evaluation_matches_scalar_interpreter_across_edges_and_bypasses() {
    let values: Vec<f64> = (0..32)
        .map(|i| match i {
            0 => -0.0,
            1 => 0.0,
            2 => f64::from_bits(1), // subnormal
            3 => f64::INFINITY,
            4 => f64::NEG_INFINITY,
            5 => f64::from_bits(0x7ff8_0000_0000_0042), // quiet NaN with payload
            _ => (i as f64) * 0.75 - 5.25,
        })
        .collect();

    for (s, post_test, expr) in [
        (1, false, ExprKind::Square),
        (2, true, ExprKind::Affine),
        (4, true, ExprKind::KLeftSubChain),
        (4, false, ExprKind::Affine),
    ] {
        let text = build_map_ir(s, post_test, true, expr);
        let buf = parse(&text).expect("parses");
        let plan = plan_map(&buf, find_loop(&buf), HEADER_PC).expect("plans");

        // Normal private view across edge residues around S, threshold (8), and 4k±1.
        let normal = ViewFixture::default();
        for &(start, limit) in &[
            (0, 1),
            (0, 4),
            (0, 7),
            (0, 8),
            (0, 9),
            (0, 12),
            (0, 13),
            (0, 15),
            (0, 16),
            (0, 17),
            (0, 29),
            (0, 32),
            (3, 27),
        ] {
            compare_plan_against_interp(&buf, &plan, &normal, start, limit, 1.375, &values);
        }

        // Bypass cases: non-private state, nonzero exports, nonzero flags, shrunk backing,
        // n > view.length (exercises ABC exit at exact index!), pending poll.
        let bypasses = [
            ViewFixture {
                flags: 1,
                ..ViewFixture::default()
            },
            ViewFixture {
                state: BackingCell::DETACHED_STATE,
                ..ViewFixture::default()
            },
            ViewFixture {
                exports: 1,
                ..ViewFixture::default()
            },
            ViewFixture {
                backing_byte_len: 8 + 16 * 8,
                ..ViewFixture::default()
            },
            ViewFixture {
                poll: 1,
                ..ViewFixture::default()
            },
        ];
        for fixture in &bypasses {
            compare_plan_against_interp(&buf, &plan, fixture, 0, 20, 1.375, &values);
        }
        // Out-of-bounds limit n > view_len: vector loop bypasses and ABC exits at exact index.
        let oob = ViewFixture {
            view_len: 14,
            ..ViewFixture::default()
        };
        compare_plan_against_interp(&buf, &plan, &oob, 0, 25, 1.375, &values);
    }

    // Sanity check unused import avoidance.
    let _ = BTreeMap::<u64, u64>::new();
}

#[test]
fn accepts_disjoint_f64_axpy_and_w32_bitwise_shift_and_ramp_plans() {
    // 1. Two-read F64 AXPY (`y[i] = a * x[i] + y[i]`): 1 disjoint read + 1 in-place read.
    let axpy = format!(
        "\
trace 1 start {HEADER_PC}
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 i64 KI64 1
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc {HEADER_PC} top 5 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > obj SLOAD #0 #0x21
0003 > obj SLOAD #1 #0x21
0004 > int SLOAD #2 #0x21
0005 i64 CONV 0004 int.i64
0006 > int SLOAD #3 #0x21
0007 + i64 CONV 0006 int.i64
0008 > flt SLOAD #4 #0x21
0009 ptr FLOAD 0002 jsta.cell
0010 i64 FLOAD 0002 jsta.byte_offset
0011 ptr FLOAD 0009 backing.data
0012 ptr ADD 0011 0010
0013 ptr FLOAD 0003 jsta.cell
0014 i64 FLOAD 0003 jsta.byte_offset
0015 ptr FLOAD 0013 backing.data
0016 ptr ADD 0015 0014
snap 1 ins 0017 pc {HEADER_PC} top 5 depth 0 flags 0 count 0 mcofs 0 [ 3:0007 ]
0017 > nil LOOP
0018 ptr AREF 0012 0007
0019 flt XLOAD 0018 #0x3
0020 flt MUL 0008 0019
0021 ptr AREF 0016 0007
0022 flt XLOAD 0021 #0x3
0023 flt ADD 0020 0022
0024 nil XSTORE 0021 0023
0025 + i64 ADD 0007 K004
snap 2 ins 0026 pc {EXIT_PC} top 5 depth 0 flags 16 count 0 mcofs 0 [ 3:0025 ]
0026 > nil LT 0025 0005
snap 3 ins 0027 pc {HEADER_PC} top 5 depth 0 flags 0 count 0 mcofs 0 [ 3:0025 ]
0027 > nil POLL
0028 i64 PHI 0007 0025
"
    );
    let buf = parse(&axpy).expect("axpy parses");
    let plan = plan_map(&buf, find_loop(&buf), HEADER_PC).expect("axpy plans");
    assert_eq!(plan.mode, ElemMode::F64);
    assert_eq!(plan.read_count, 2);
    assert_eq!(plan.read_alias[0], Alias::NeedsSpanCheck);
    assert_eq!(plan.read_alias[1], Alias::IdenticalInPlace);
    assert_eq!(plan.distinct_views(), 2);
    assert_eq!(plan.span_check_count(), 1);
    assert_eq!(plan.alu_ops, 2);

    // 2. W32 DAG with BNOT, BSAR (i32), BSHR (u32), BSHL, ADD, BXOR.
    let w32_dag = format!(
        "\
trace 1 start {HEADER_PC}
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 i64 KI64 1
k K006 i64 KI64 2
k K008 i64 KI64 5
k K010 i64 KI64 31
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc {HEADER_PC} top 4 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > obj SLOAD #0 #0x21
0003 > int SLOAD #1 #0x21
0004 i64 CONV 0003 int.i64
0005 > int SLOAD #2 #0x21
0006 + i64 CONV 0005 int.i64
0007 > int SLOAD #3 #0x21
0008 i64 CONV 0007 int.i64
0009 ptr FLOAD 0002 jsta.cell
0010 i64 FLOAD 0002 jsta.byte_offset
0011 ptr FLOAD 0009 backing.data
0012 ptr ADD 0011 0010
snap 1 ins 0013 pc {HEADER_PC} top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0006 ]
0013 > nil LOOP
0014 i64 BSHL 0006 K006
0015 ptr ADD 0012 0014
0016 i32 XLOAD 0015 #0x2
0017 i64 CONV 0016 i32.i64
0018 i64 BNOT 0017
0019 i64 BSAR 0017 K010
0020 i64 ADD 0018 0019
0021 u32 CONV 0020 i64.u32
0022 i64 CONV 0021 u32.i64
0023 i64 BSHR 0022 K008
0024 i64 BXOR 0023 0008
0025 i32 CONV 0024 i64.i32
0026 nil XSTORE 0015 0025
0027 + i64 ADD 0006 K004
snap 2 ins 0028 pc {EXIT_PC} top 4 depth 0 flags 16 count 0 mcofs 0 [ 2:0027 ]
0028 > nil LT 0027 0004
snap 3 ins 0029 pc {HEADER_PC} top 4 depth 0 flags 0 count 0 mcofs 0 [ 2:0027 ]
0029 > nil POLL
0030 i64 PHI 0006 0027
"
    );
    let buf = parse(&w32_dag).expect("w32 parses");
    let plan = plan_map(&buf, find_loop(&buf), HEADER_PC).expect("w32 plans");
    assert_eq!(plan.mode, ElemMode::W32);
    assert_eq!(plan.read_count, 1);
    assert_eq!(plan.uniform_count, 1);
    assert_eq!(plan.alu_ops, 5);
    let nodes = &plan.nodes[..usize::from(plan.node_count)];
    assert!(nodes.contains(&Node::Un {
        op: VecUnOp::Bnot,
        a: 0
    }));
    assert!(nodes.contains(&Node::ShiftImm {
        op: VecShiftOp::Sshr,
        a: 0,
        amount: 31
    }));
    assert!(nodes.iter().any(|n| matches!(
        n,
        Node::ShiftImm {
            op: VecShiftOp::Ushr,
            amount: 5,
            ..
        }
    )));

    // A word multiply is the one map instruction outside baseline SSE2.
    let mul = parse(&w32_dag.replace("ADD 0018 0019", "MUL 0018 0019")).unwrap();
    let lp = find_loop(&mul);
    assert!(matches!(
        super::plan_map(&mul, lp, HEADER_PC, VectorTarget::Sse2),
        Err(Reject::Cost)
    ));
    let plan = super::plan_map(&mul, lp, HEADER_PC, VectorTarget::Sse41).unwrap();
    assert!(plan.nodes[..usize::from(plan.node_count)].iter()
        .any(|n| matches!(n, Node::Bin { op: VecBinOp::Mul, .. })));

    // 3. W32 materialized ramp (`r[i] = i`).
    let ramp = format!(
        "\
trace 1 start {HEADER_PC}
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 i64 KI64 1
k K006 i64 KI64 2
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc {HEADER_PC} top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > obj SLOAD #0 #0x21
0003 > int SLOAD #1 #0x21
0004 i64 CONV 0003 int.i64
0005 > int SLOAD #2 #0x21
0006 + i64 CONV 0005 int.i64
0007 ptr FLOAD 0002 jsta.cell
0008 i64 FLOAD 0002 jsta.byte_offset
0009 ptr FLOAD 0007 backing.data
0010 ptr ADD 0009 0008
snap 1 ins 0011 pc {HEADER_PC} top 3 depth 0 flags 0 count 0 mcofs 0 [ 2:0006 ]
0011 > nil LOOP
0012 i64 BSHL 0006 K006
0013 ptr ADD 0010 0012
0014 i32 CONV 0006 i64.i32
0015 nil XSTORE 0013 0014
0016 + i64 ADD 0006 K004
snap 2 ins 0017 pc {EXIT_PC} top 3 depth 0 flags 16 count 0 mcofs 0 [ 2:0016 ]
0017 > nil LT 0016 0004
snap 3 ins 0018 pc {HEADER_PC} top 3 depth 0 flags 0 count 0 mcofs 0 [ 2:0016 ]
0018 > nil POLL
0019 i64 PHI 0006 0016
"
    );
    let buf = parse(&ramp).expect("ramp parses");
    let plan = plan_map(&buf, find_loop(&buf), HEADER_PC).expect("ramp plans");
    assert_eq!(plan.mode, ElemMode::W32);
    assert_eq!(plan.read_count, 0);
    assert!(plan.uses_ramp);
    assert_eq!(&plan.nodes[..usize::from(plan.node_count)], &[Node::Ramp]);
}

#[test]
fn rejects_unsafe_w32_shifts_mixed_widths_and_dynamic_shifts() {
    // 1. BSAR directly on unsigned u32.i64 (bits 32..63 are 0, not sign-extended!) -> reject.
    let bad_bsar = format!(
        "\
trace 1 start {HEADER_PC}
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 i64 KI64 1
k K006 i64 KI64 2
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc {HEADER_PC} top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > obj SLOAD #0 #0x21
0003 > int SLOAD #1 #0x21
0004 i64 CONV 0003 int.i64
0005 > int SLOAD #2 #0x21
0006 + i64 CONV 0005 int.i64
0007 ptr FLOAD 0002 jsta.cell
0008 i64 FLOAD 0002 jsta.byte_offset
0009 ptr FLOAD 0007 backing.data
0010 ptr ADD 0009 0008
snap 1 ins 0011 pc {HEADER_PC} top 3 depth 0 flags 0 count 0 mcofs 0 [ 2:0006 ]
0011 > nil LOOP
0012 i64 BSHL 0006 K006
0013 ptr ADD 0010 0012
0014 u32 XLOAD 0013 #0x2
0015 i64 CONV 0014 u32.i64
0016 i64 BSAR 0015 K004
0017 u32 CONV 0016 i64.u32
0018 nil XSTORE 0013 0017
0019 + i64 ADD 0006 K004
snap 2 ins 0020 pc {EXIT_PC} top 3 depth 0 flags 16 count 0 mcofs 0 [ 2:0019 ]
0020 > nil LT 0019 0004
snap 3 ins 0021 pc {HEADER_PC} top 3 depth 0 flags 0 count 0 mcofs 0 [ 2:0019 ]
0021 > nil POLL
0022 i64 PHI 0006 0019
"
    );
    let buf = parse(&bad_bsar).expect("bad_bsar parses");
    assert_eq!(
        plan_map(&buf, find_loop(&buf), HEADER_PC),
        Err(Reject::Shape)
    );

    // 2. BSHR directly on signed i32.i64 (bits 32..63 may be 1s!) -> reject.
    let bad_bshr = bad_bsar
        .replace("0014 u32 XLOAD 0013 #0x2", "0014 i32 XLOAD 0013 #0x2")
        .replace("0015 i64 CONV 0014 u32.i64", "0015 i64 CONV 0014 i32.i64")
        .replace("0016 i64 BSAR 0015 K004", "0016 i64 BSHR 0015 K004");
    let buf = parse(&bad_bshr).expect("bad_bshr parses");
    assert_eq!(
        plan_map(&buf, find_loop(&buf), HEADER_PC),
        Err(Reject::Shape)
    );

    // 3. Shift count >= 32 -> reject.
    let shift_32 = bad_bsar
        .replace("0016 i64 BSAR 0015 K004", "0016 i64 BSHR 0015 K008")
        .replace("k K006 i64 KI64 2\n", "k K006 i64 KI64 2\nk K008 i64 KI64 32\n");
    let buf = parse(&shift_32).expect("shift_32 parses");
    assert_eq!(
        plan_map(&buf, find_loop(&buf), HEADER_PC),
        Err(Reject::Shape)
    );

    // 4. Dynamic shift -> reject.
    let dyn_shift = bad_bsar.replace("0016 i64 BSAR 0015 K004", "0016 i64 BSHR 0015 0004");
    let buf = parse(&dyn_shift).expect("dyn_shift parses");
    assert_eq!(
        plan_map(&buf, find_loop(&buf), HEADER_PC),
        Err(Reject::Shape)
    );

    // 5. Mixed widths (read u32 #2, write u16 #1 / flt) -> reject with Reject::View.
    let mixed = bad_bsar
        .replace("0016 i64 BSAR 0015 K004", "0016 i64 BNOT 0015")
        .replace("0017 u32 CONV 0016 i64.u32", "0017 u16 CONV 0016 i64.u16");
    let buf = parse(&mixed).expect("mixed parses");
    assert!(plan_map(&buf, find_loop(&buf), HEADER_PC).is_err());
}
