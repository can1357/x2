//! The assembler core and register allocator against the reference interpreter.
//!
//! A mock backend emits pseudo-instructions over a small register file (six GPRs, three of
//! them clobbered by calls, six FPRs); a simulator runs them on registers, spill slots and a
//! frame. Each test parses IR text (jit-ir.md §8), runs it through `ir::interp`, assembles it
//! with the mock, runs the result and checks that both leave through the same exit after the
//! same number of iterations with the same restored slots: register pressure (spills,
//! rematerialisation), PHI cycles, call clobbers, snapshot liveness and FP registers.

use std::collections::HashMap;
use std::fmt::Write as _;

use abi::{Thread, Value};
use jit::asm::{
    Asm, AsmError, Assembled, Backend, DownRecLink, Input, Reg, RegSet, UpRecLink, assemble,
};
use jit::exit::box_value;
use jit::ir::interp::{self, Config, Env, ExitKind, Outcome, Width};
use jit::ir::types::{canonical_f64, unbox_bits};
use jit::ir::{ArgKind, CallId, CallInfo, Effects, IrBuf, IrOp, IrRef, IrType, Operand};
use jit::trace::{ExitKind as TraceExitKind, Loc};

const START: usize = 1 << 20;

/// One pseudo-instruction.
#[derive(Clone, Debug)]
enum M {
    Mov(Reg, Reg),
    Const(Reg, u64),
    SpillLoad(Reg, u16),
    SpillStore(Reg, u16),
    SpillCopy(u16, u16),
    SpillZero(u16),
    Call(usize),
    Op {
        r: IrRef,
        dst: Option<Reg>,
        srcs: Vec<Src>,
        exit: Option<u32>,
    },
    Exit(u32),
    /// Writes the raw value of `r` into frame slot `slot` (a linked trace end).
    Store {
        slot: u32,
        r: IrRef,
        src: Src,
    },
    /// Branches to another trace.
    Link(u64),
    Jump(usize),
    Back(Option<usize>),
}

#[derive(Clone, Copy, Debug)]
enum Src {
    Reg(Reg),
    Const(u64),
}

/// The mock backend: pseudo-instructions in emission (reverse execution) order.
#[derive(Default)]
struct Mock {
    code: Vec<M>,
    back: Option<usize>,
}

const GPRS: u64 = 0b11_1111;
const FPRS: u64 = 0b11_1111 << 32;

impl Backend for Mock {
    const GPR: RegSet = RegSet(GPRS);
    const FPR: RegSet = RegSet(FPRS);
    const SCRATCH: RegSet = RegSet(0b111 | (0b111 << 32));
    const BASE: Reg = 19;
    const TH: Reg = 20;
    const RET: Reg = 0;
    const FPRET: Reg = 32;
    const ARG_GPR: &'static [Reg] = &[0, 1, 2];
    const ARG_FPR: &'static [Reg] = &[32, 33, 34];

    fn pos(&self) -> usize {
        START - self.code.len()
    }

    fn near_limit(&self) -> bool {
        self.code.len() > 100_000
    }

    fn setup(cx: &mut Asm<'_, Self>, _nexits: u32) -> Result<(), AsmError> {
        if cx.loopref.0 != 0 {
            cx.be.back = Some(cx.be.code.len());
            cx.be.code.push(M::Back(None));
        }
        Ok(())
    }

    fn ins(cx: &mut Asm<'_, Self>, r: IrRef) -> Result<(), AsmError> {
        let ins = cx.ir.ins(r);
        let op = ins.op();
        if op.is_call() {
            return cx.asm_call(r, |_| Ok(()));
        }
        let info = op.info();
        let dst = if ins.t.base() != IrType::NIL && cx.used(r) {
            let class = cx.class(r);
            Some(cx.dest(r, class)?)
        } else {
            None
        };
        let mut srcs = Vec::new();
        let mut taken = RegSet::EMPTY;
        for (mode, operand) in [(info.op1, ins.op1), (info.op2, ins.op2)] {
            if mode != Operand::Ref || operand == 0 {
                continue;
            }
            let src = IrRef(operand);
            if src.is_const() {
                srcs.push(Src::Const(cx.ir.const_raw(src).unwrap_or(0)));
            } else {
                let allow = cx.class(src).minus(taken);
                let reg = cx.alloc1(src, allow)?;
                taken = taken.with(reg);
                srcs.push(Src::Reg(reg));
            }
        }
        let exit = ins.t.is_guard().then_some(cx.snapno);
        cx.be.code.push(M::Op { r, dst, srcs, exit });
        Ok(())
    }

    fn mov(cx: &mut Asm<'_, Self>, dst: Reg, src: Reg) {
        cx.be.code.push(M::Mov(dst, src));
    }

    fn remat(cx: &mut Asm<'_, Self>, dst: Reg, k: IrRef) {
        let raw = cx.ir.const_raw(k).unwrap_or(0);
        cx.be.code.push(M::Const(dst, raw));
    }

    fn spill_load(cx: &mut Asm<'_, Self>, dst: Reg, slot: u16) {
        cx.be.code.push(M::SpillLoad(dst, slot));
    }

    fn spill_store(cx: &mut Asm<'_, Self>, src: Reg, slot: u16) {
        cx.be.code.push(M::SpillStore(src, slot));
    }

    fn spill_copy(cx: &mut Asm<'_, Self>, to: u16, from: u16) {
        cx.be.code.push(M::SpillCopy(to, from));
    }

    fn call(cx: &mut Asm<'_, Self>, addr: usize) -> Result<(), AsmError> {
        cx.be.code.push(M::Call(addr));
        Ok(())
    }

    fn box_to(cx: &mut Asm<'_, Self>, dst: Reg, r: IrRef) -> Result<(), AsmError> {
        // The tests pass no `Val` arguments; raw contents stand in for the boxed bits.
        if r.is_const() {
            Self::remat(cx, dst, r);
        } else {
            let src = cx.alloc1(r, cx.class(r))?;
            Self::mov(cx, dst, src);
        }
        Ok(())
    }

    fn f32_arg(cx: &mut Asm<'_, Self>, dst: Reg, src: Reg) {
        // The mock models registers as raw words: the rounding is a move.
        Self::mov(cx, dst, src);
    }

    fn c_result(_cx: &mut Asm<'_, Self>, _abi: jit::ir::RetAbi) -> Result<(), AsmError> {
        Err(AsmError::BadIr("the mock's calls return their IR type"))
    }

    fn jump(cx: &mut Asm<'_, Self>, target: usize) -> Result<(), AsmError> {
        cx.be.code.push(M::Jump(target));
        Ok(())
    }

    fn loop_fixup(cx: &mut Asm<'_, Self>) -> Result<(), AsmError> {
        let pos = cx.be.pos();
        if let Some(index) = cx.be.back {
            cx.be.code[index] = M::Back(Some(pos));
        }
        Ok(())
    }

    fn tail_exit(cx: &mut Asm<'_, Self>, exitno: u32) -> Result<(), AsmError> {
        cx.be.code.push(M::Exit(exitno));
        Ok(())
    }

    fn tail_job_end(cx: &mut Asm<'_, Self>, _next: IrRef) -> Result<(), AsmError> {
        cx.be.code.push(M::Link(vm::jit_api::EXIT_JOB_ENDED));
        Ok(())
    }

    fn tail_link(cx: &mut Asm<'_, Self>, snapno: u32, target: u64) -> Result<(), AsmError> {
        cx.be.code.push(M::Link(target));
        let stores = cx.snapshot_stores(snapno)?;
        write_back(cx, &stores)
    }

    fn clear_roots(cx: &mut Asm<'_, Self>, regs: RegSet, slots: &[u16]) {
        for reg in regs.iter() {
            cx.be.code.push(M::Const(reg, 0));
        }
        for &slot in slots {
            cx.be.code.push(M::SpillZero(slot));
        }
    }

    fn tail_downrec(
        cx: &mut Asm<'_, Self>,
        snapno: u32,
        link: DownRecLink,
    ) -> Result<(), AsmError> {
        // The mock models the exit or the write-back and branch (the frame pop is the backends').
        if link.exit {
            return Self::tail_exit(cx, snapno);
        }
        cx.be.code.push(M::Link(link.target));
        let stores = cx.snapshot_stores(snapno)?;
        write_back(cx, &stores)
    }

    fn tail_uprec(cx: &mut Asm<'_, Self>, snapno: u32, link: UpRecLink) -> Result<(), AsmError> {
        // The mock models the write-back and the branch; the room guards and the header
        // words are the backends' (asm_arm64 runs them).
        let _ = link;
        cx.be.code.push(M::Link(UPREC_TARGET));
        let (values, frames) = cx.snapshot_frames(snapno)?;
        if frames.is_empty() {
            return Err(AsmError::BadIr("up-recursion link without a frame"));
        }
        write_back(cx, &values)
    }

    fn head(_cx: &mut Asm<'_, Self>) -> Result<(), AsmError> {
        Ok(())
    }
}

/// The mock's branch target of an up-recursion link.
const UPREC_TARGET: u64 = 0xfee0;

/// Writes the raw values `stores` (`(slot, ref)`) into the frame (emitted backwards).
fn write_back(cx: &mut Asm<'_, Mock>, stores: &[(u32, IrRef)]) -> Result<(), AsmError> {
    for &(slot, r) in stores {
        let src = match cx.ir.const_raw(r) {
            Some(bits) if r.is_const() => Src::Const(bits),
            _ => {
                let class = cx.class(r);
                Src::Reg(cx.alloc1(r, class)?)
            }
        };
        cx.be.code.push(M::Store { slot, r, src });
    }
    Ok(())
}

// ── helpers ──────────────────────────────────────────────────────────────────────────

const ADD_ADDR: usize = 0x100;
const SCALE_ADDR: usize = 0x200;
const MAKE_ADDR: usize = 0x300;

/// `add(a, b)` on raw shifted ints; `scale(x, k)` on floats; `make(a, b)`, `add` as a helper
/// that may collect.
static CALLS: [CallInfo; 3] = [
    CallInfo {
        name: "add",
        addr: ADD_ADDR,
        args: &[ArgKind::I64, ArgKind::I64],
        ret: IrType::INT,
        effects: Effects::PURE,
        result: jit::ir::RetAbi::Exact,
    },
    CallInfo {
        name: "scale",
        addr: SCALE_ADDR,
        args: &[ArgKind::F64, ArgKind::F64],
        ret: IrType::FLT,
        effects: Effects::PURE,
        result: jit::ir::RetAbi::Exact,
    },
    CallInfo {
        name: "make",
        addr: MAKE_ADDR,
        args: &[ArgKind::I64, ArgKind::I64],
        ret: IrType::INT,
        effects: Effects::ALLOC,
        result: jit::ir::RetAbi::Exact,
    },
];

fn helper(addr: usize, args: &[u64]) -> u64 {
    match addr {
        ADD_ADDR | MAKE_ADDR => args[0].wrapping_add(args[1]),
        _ => canonical_f64((f64::from_bits(args[0]) * f64::from_bits(args[1])).to_bits()),
    }
}

const BASE_ADDR: u64 = 0x1000;
const TH_ADDR: u64 = 0x9000;

/// The interpreter's world: a frame of `Value` bits.
struct Frame {
    mem: HashMap<u64, u64>,
}

impl Env for Frame {
    fn load(&mut self, addr: u64, _width: Width) -> u64 {
        self.mem.get(&addr).copied().unwrap_or(0)
    }
    fn store(&mut self, addr: u64, _width: Width, bits: u64) {
        self.mem.insert(addr, bits);
    }
    fn alloc(&mut self, _op: IrOp, _type_addr: u64, _count: u16) -> u64 {
        0
    }
    fn call(&mut self, id: CallId, args: &[u64]) -> u64 {
        helper(CALLS[usize::from(id.0)].addr, args)
    }
    fn step(&mut self, _pc: u32) {}
    fn barrier(&mut self, _owner: u64) {}
}

const fn int(n: i64) -> u64 {
    Value::int(n).expect("int").to_bits()
}

const fn flt(x: f64) -> u64 {
    Value::from_f64(x).to_bits()
}

/// The fixed part of every test trace.
const PRELUDE: &str = "trace 1 start 0\nk K001 none KPRI\nk K002 false KPRI\nk K003 true KPRI\n";

/// One exit of the simulated machine code.
struct SimExit {
    exitno: u32,
    iterations: u64,
    regs: [u64; 64],
    spill: [u64; 256],
    /// A linked end: the target and the writes before it.
    link: Option<(u64, Writes)>,
}

/// The `(slot, ref, raw)` frame writes of a linked end.
type Writes = Vec<(u32, IrRef, u64)>;

/// Evaluates IR instruction `r` on source register contents; `None` when its guard fails.
fn eval(ir: &IrBuf, r: IrRef, srcs: &[u64], frame: &mut [u64], poll: u32) -> Option<u64> {
    let ins = ir.ins(r);
    let t = ins.t;
    let op = ins.op();
    let fp = ir.ty(ins.ref1()).base() == IrType::FLT;
    let (a, b) = (
        srcs.first().copied().unwrap_or(0),
        srcs.get(1).copied().unwrap_or(0),
    );
    let fa = f64::from_bits(a);
    let fb = f64::from_bits(b);
    let compare = |holds: bool| holds.then_some(0);
    match op {
        IrOp::SLOAD => {
            let bits = frame[usize::from(ins.op1)];
            if t.base() == IrType::VAL {
                Some(bits)
            } else {
                unbox_bits(t, bits, ins.op2 & 0x10 != 0)
            }
        }
        IrOp::ADD if t.is_fp() => Some(canonical_f64((fa + fb).to_bits())),
        IrOp::SUB if t.is_fp() => Some(canonical_f64((fa - fb).to_bits())),
        IrOp::MUL if t.is_fp() => Some(canonical_f64((fa * fb).to_bits())),
        IrOp::ADD => Some(a.wrapping_add(b)),
        IrOp::SUB => Some(a.wrapping_sub(b)),
        IrOp::LREV => {
            let lo = frame_slot(a);
            let hi = frame_slot(b);
            if hi > lo {
                frame[lo..hi].reverse();
            }
            Some(0)
        }
        IrOp::XLOAD if ins.op2 == 0x13 => Some(frame[frame_slot(a)]),
        IrOp::ADDOV => (a as i64).checked_add(b as i64).map(|v| v as u64),
        IrOp::SUBOV => (a as i64).checked_sub(b as i64).map(|v| v as u64),
        IrOp::MULOV => (a as i64).checked_mul((b as i64) >> 17).map(|v| v as u64),
        IrOp::LT if fp => compare(fa < fb),
        IrOp::GE if fp => compare(fa >= fb),
        IrOp::LT => compare((a as i64) < (b as i64)),
        IrOp::GE => compare((a as i64) >= (b as i64)),
        IrOp::LE => compare((a as i64) <= (b as i64)),
        IrOp::GT => compare((a as i64) > (b as i64)),
        IrOp::EQ => compare(a == b),
        IrOp::NE => compare(a != b),
        IrOp::POLL => compare(poll & Thread::TRACE_POLL_BITS == 0),
        _ => panic!("the simulator does not model {}", op.name()),
    }
}

/// The frame slot addressed by the mock's byte-aligned word access.
fn frame_slot(address: u64) -> usize {
    assert!(address.is_multiple_of(8));
    usize::try_from((address - BASE_ADDR) / 8).expect("frame slot")
}

/// Runs the mock's code (reversed into execution order) until an exit.
fn simulate(ir: &IrBuf, code: &[M], frame: &[u64], poll: u32, limit: u64) -> Option<SimExit> {
    let program: Vec<M> = code.iter().rev().cloned().collect();
    let n = program.len();
    let index_of = |pos: usize| n - (START - pos);
    let mut regs = [0xdead_beef_u64; 64];
    regs[usize::from(Mock::BASE)] = BASE_ADDR;
    regs[usize::from(Mock::TH)] = TH_ADDR;
    let mut spill = [0_u64; 256];
    let mut stores = Vec::new();
    let mut frame = frame.to_vec();
    let mut pc = 0;
    let mut iterations = 0;
    while pc < n {
        let read = |regs: &[u64; 64], src: Src| match src {
            Src::Reg(reg) => regs[usize::from(reg)],
            Src::Const(bits) => bits,
        };
        match &program[pc] {
            M::Mov(dst, src) => regs[usize::from(*dst)] = regs[usize::from(*src)],
            M::Const(dst, bits) => regs[usize::from(*dst)] = *bits,
            M::SpillLoad(dst, slot) => regs[usize::from(*dst)] = spill[usize::from(*slot)],
            M::SpillStore(src, slot) => spill[usize::from(*slot)] = regs[usize::from(*src)],
            M::SpillCopy(to, from) => spill[usize::from(*to)] = spill[usize::from(*from)],
            M::SpillZero(slot) => spill[usize::from(*slot)] = 0,
            M::Call(addr) => {
                let fp = *addr == SCALE_ADDR;
                let args: Vec<u64> = if fp {
                    vec![regs[32], regs[33]]
                } else {
                    vec![regs[0], regs[1]]
                };
                let result = helper(*addr, &args);
                for reg in Mock::SCRATCH.iter() {
                    regs[usize::from(reg)] = 0x5ca7_7e7e_d000_0000 | u64::from(reg);
                }
                regs[if fp { 32 } else { 0 }] = result;
            }
            M::Op { r, dst, srcs, exit } => {
                let values: Vec<u64> = srcs.iter().map(|src| read(&regs, *src)).collect();
                let Some(value) = eval(ir, *r, &values, &mut frame, poll) else {
                    let exitno = exit.expect("a failing instruction is a guard");
                    return Some(SimExit {
                        exitno,
                        iterations,
                        regs,
                        spill,
                        link: None,
                    });
                };
                if let Some(dst) = dst {
                    regs[usize::from(*dst)] = value;
                }
            }
            M::Exit(exitno) => {
                return Some(SimExit {
                    exitno: *exitno,
                    iterations,
                    regs,
                    spill,
                    link: None,
                });
            }
            M::Store { slot, r, src } => stores.push((*slot, *r, read(&regs, *src))),
            M::Link(target) => {
                return Some(SimExit {
                    exitno: u32::MAX,
                    iterations,
                    regs,
                    spill,
                    link: Some((*target, stores)),
                });
            }
            M::Jump(target) => {
                pc = index_of(*target);
                continue;
            }
            M::Back(target) => {
                iterations += 1;
                if iterations >= limit {
                    return None;
                }
                pc = index_of(target.expect("the back branch is fixed up"));
                continue;
            }
        }
        pc += 1;
    }
    panic!("ran off the end of the code");
}

/// Assembles `text` with the mock and checks it against the interpreter on `frame`.
fn check(text: &str, frame: &[u64]) -> (IrBuf, Vec<M>) {
    let (ir, code, _) = check_with(text, frame, None, None, None);
    (ir, code)
}

/// [`check`] for a trace assembled with [`Input::link`] `link`: a run to the end must write
/// the interpreter's exit slots before branching there.
fn check_with(
    text: &str,
    frame: &[u64],
    link: Option<u64>,
    uprec: Option<UpRecLink>,
    downrec: Option<DownRecLink>,
) -> (IrBuf, Vec<M>, Assembled) {
    let ir = jit::ir::parse::parse(text).unwrap_or_else(|error| panic!("{error}"));
    let mut env = Frame {
        mem: frame
            .iter()
            .enumerate()
            .map(|(slot, bits)| (BASE_ADDR + 8 * slot as u64, *bits))
            .collect(),
    };
    let config = Config {
        base: BASE_ADDR,
        th: TH_ADDR,
        max_iterations: 10_000,
    };
    let expected = match interp::run(&ir, &mut env, &config).expect("interprets") {
        Outcome::Exit(exit) => exit,
        Outcome::Limit { .. } => panic!("the test trace must exit"),
    };
    let mut assembled_ir = ir.clone();
    let input = Input {
        calls: &CALLS,
        code_addr: 0,
        parent: None,
        link,
        rebase: false,
        job_end: false,
        uprec,
        downrec,
        alloc: None,
        room_check: None,
        marks: false,
        samples: 0,
        vector_header: None,
    };
    let (result, mock) = assemble(&mut assembled_ir, Mock::default(), input)
        .unwrap_or_else(|error| panic!("assembly failed: {error}"));
    let listing = format!("{:#?}", mock.code.iter().rev().collect::<Vec<_>>());
    let dump = jit::ir::dump::dump(&assembled_ir);
    let exit = simulate(&assembled_ir, &mock.code, frame, 0, 10_000)
        .unwrap_or_else(|| panic!("no exit\n{dump}\n{listing}"));
    if let Some((target, stores)) = &exit.link {
        // The trace ran to its end and wrote the last snapshot's values into the frame.
        assert_eq!(Some(*target), uprec.map_or(link, |_| Some(UPREC_TARGET)));
        assert_eq!(
            expected.snapno as usize,
            ir.snaps().len() - 1,
            "{dump}\n{listing}"
        );
        for slot in expected.slots.iter().filter(|slot| !slot.norestore) {
            let (_, r, raw) = stores
                .iter()
                .find(|(written, _, _)| *written == slot.slot)
                .unwrap_or_else(|| panic!("slot {} not written\n{dump}", slot.slot));
            let bits = jit::ir::types::box_bits(assembled_ir.ty(*r), *raw).expect("boxable");
            assert_eq!(bits, slot.bits, "slot {}\n{dump}\n{listing}", slot.slot);
        }
        return (assembled_ir, mock.code, result);
    }
    assert_eq!(exit.exitno, expected.snapno, "exit\n{dump}\n{listing}");
    assert_eq!(
        exit.iterations, expected.iterations,
        "iterations\n{dump}\n{listing}"
    );
    assert_eq!(result.snapshots.len(), ir.snaps().len());
    let snapshot = &result.snapshots[exit.exitno as usize];
    for slot in expected.slots.iter().filter(|slot| !slot.norestore) {
        let entry = snapshot
            .entries
            .iter()
            .find(|entry| entry.slot == slot.slot)
            .unwrap_or_else(|| panic!("slot {} not restored\n{dump}", slot.slot));
        let raw = match entry.loc {
            Loc::Gpr(reg) => exit.regs[usize::from(reg)],
            Loc::Fpr(reg) => exit.regs[32 + usize::from(reg)],
            Loc::Spill(slot) => exit.spill[usize::from(slot)],
            Loc::Const(bits) => bits,
            Loc::Sunk(_) => panic!("the mock traces sink nothing\n{dump}"),
        };
        assert_eq!(
            box_value(raw, entry.ty).to_bits(),
            slot.bits,
            "slot {} at {:?}\n{dump}\n{listing}",
            slot.slot,
            entry.loc
        );
    }
    assert_ne!(expected.kind, ExitKind::Raise);
    (assembled_ir, mock.code, result)
}

fn count(code: &[M], pred: impl Fn(&M) -> bool) -> usize {
    code.iter().filter(|ins| pred(ins)).count()
}

// ── tests ────────────────────────────────────────────────────────────────────────────

const COUNT_LOOP: &str = "
k K004 int KINT 1
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 > int SLOAD #1 #0x1
0004 > int SLOAD #2 #0x1
snap 1 ins 0005 pc 1 top 3 depth 0 flags 0 count 0 mcofs 0 [ 0:0002! 1:0003! 2:0004! ]
0005 > nil LT 0003 0004
0006 > + int ADDOV 0002 K004
0007 > + int ADDOV 0003 K004
snap 2 ins 0008 pc 1 top 3 depth 0 flags 0 count 0 mcofs 0 [ 0:0006 1:0007 2:0004! ]
0008 > nil LOOP
0009 > nil LT 0007 0004
0010 > + int ADDOV 0006 K004
0011 > + int ADDOV 0007 K004
0012 int PHI 0006 0010
0013 int PHI 0007 0011
";

#[test]
fn count_loop_exits_with_the_interpreters_slots() {
    let text = format!("{PRELUDE}{COUNT_LOOP}");
    check(&text, &[int(0), int(0), int(100)]);
    check(&text, &[int(5), int(7), int(7)]);
    // Overflow of the 47-bit payload exits through the loop snapshot.
    check(&text, &[int(Value::INT_MAX), int(0), int(100)]);
    // A slot of another type fails the first SLOAD guard.
    check(&text, &[flt(1.5), int(0), int(100)]);
}

#[test]
fn count_loop_needs_no_spills() {
    let text = format!("{PRELUDE}{COUNT_LOOP}");
    let (ir, code) = check(&text, &[int(0), int(0), int(100)]);
    assert_eq!(
        count(&code, |ins| matches!(
            ins,
            M::SpillLoad(..) | M::SpillStore(..)
        )),
        0
    );
    // Every PHI got a register.
    for phi in ir.inst_refs().filter(|r| ir.op(*r) == IrOp::PHI) {
        assert!(ir.ins(phi).r() < 64, "PHI {:04}", phi.ins_number());
    }
}

/// Twelve values and their partial sums all live in one snapshot: far more than six GPRs.
fn pressure_trace() -> String {
    let mut text = String::from(PRELUDE);
    text.push_str("0000 ptr BASE #0 #0\n0001 ptr TH\n");
    text.push_str("snap 0 ins 0002 pc 0 top 24 depth 0 flags 0 count 0 mcofs 0 [ ]\n");
    for slot in 0..12 {
        let _ = writeln!(text, "{:04} > int SLOAD #{slot} #0x1", 2 + slot);
    }
    // Partial sums 0014..0024.
    text.push_str("0014 int ADD 0002 0003\n");
    for k in 0..10 {
        let _ = writeln!(text, "{:04} int ADD {:04} {:04}", 15 + k, 14 + k, 4 + k);
    }
    let mut entries = String::new();
    for k in 0..11 {
        let _ = write!(entries, "{}:{:04} ", 12 + k, 14 + k);
    }
    let _ = writeln!(
        text,
        "snap 1 ins 0025 pc 3 top 24 depth 0 flags 0 count 0 mcofs 0 [ {entries}]"
    );
    text.push_str("0025 > nil GT 0024 0002\n");
    let _ = writeln!(
        text,
        "snap 2 ins 0026 pc 4 top 24 depth 0 flags 0 count 0 mcofs 0 [ {entries}0:0024 ]"
    );
    text
}

#[test]
fn register_pressure_spills_and_the_exit_reads_the_slots() {
    let text = pressure_trace();
    let frame: Vec<u64> = (1..=12).map(int).collect();
    // The guard passes (sum > slot 0): the trace leaves through its last snapshot.
    let (ir, code) = check(&text, &frame);
    assert!(
        count(&code, |ins| matches!(ins, M::SpillStore(..))) > 0,
        "values were spilled"
    );
    assert!(ir.inst_refs().any(|r| ir.ins(r).s() != 0));
    // The guard fails (a negative slot): the exit reads the same spilled sums.
    let mut frame = frame;
    frame[1] = int(-1000);
    check(&text, &frame);
}

const FIBONACCI: &str = "
k K004 int KINT 1
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 4 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 > + int SLOAD #1 #0x1
0004 > int SLOAD #2 #0x1
0005 > int SLOAD #3 #0x1
snap 1 ins 0006 pc 1 top 4 depth 0 flags 0 count 0 mcofs 0 [ 0:0002! 1:0003! 2:0004! 3:0005! ]
0006 > nil LT 0004 0005
0007 > + int ADDOV 0002 0003
0008 > + int ADDOV 0004 K004
snap 2 ins 0009 pc 1 top 4 depth 0 flags 0 count 0 mcofs 0 [ 0:0003 1:0007 2:0008 3:0005! ]
0009 > nil LOOP
0010 > nil LT 0008 0005
0011 > + int ADDOV 0003 0007
0012 > + int ADDOV 0008 K004
0013 int PHI 0003 0007
0014 int PHI 0007 0011
0015 int PHI 0008 0012
";

#[test]
fn linked_ends_write_the_last_snapshot_back() {
    let text = pressure_trace();
    let frame: Vec<u64> = (1..=12).map(int).collect();
    let (ir, code, result) = check_with(&text, &frame, Some(0x7000), None, None);
    assert_eq!(count(&code, |ins| matches!(ins, M::Link(0x7000))), 1);
    assert_eq!(
        count(&code, |ins| matches!(ins, M::Exit(..))),
        0,
        "no tail exit"
    );
    let exit = simulate(&ir, &code, &frame, Thread::POLL_SIGNAL, 10_000).expect("poll exits");
    assert!(
        exit.link.is_none(),
        "a pending poll must not branch to the root"
    );
    assert_eq!(exit.exitno as usize, result.snapshots.len() - 1);
    assert_eq!(
        result.snapshots[exit.exitno as usize].kind,
        TraceExitKind::LinkPoll
    );

    // A failing guard still leaves through its exit.
    let mut frame = frame;
    frame[1] = int(-1000);
    check_with(&text, &frame, Some(0x7000), None, None);
}

/// A trace that ends inside an inlined self-call at its callee's first word: `n + 1` and
/// `2 * n` are the callee's arguments at slots 8 and 9 (frame marker at base slot 8, naming
/// the identity-guarded callee `function` as a `func` constant).
fn uprec_trace(function: Value) -> String {
    format!(
        "
k K004 int KINT 1
k K006 func KOBJ {:#x}
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 1 top 4 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 > int ADDOV 0002 K004
0004 > int ADDOV 0002 0002
snap 1 ins 0005 pc 1 top 14 depth 1 flags 0 count 0 mcofs 0 [ F8:K006/0/5/0/2 8:0003 9:0004 ]
",
        function.to_bits() & Value::PAYLOAD_MASK
    )
}

/// An interpreter that defined the Python function `r(n)` (a self-call), and the function:
/// a constant frame's exit record reads its code's frame size, so the marker names a real one.
fn python_function() -> (Box<vm::Interpreter>, Value) {
    use objects::dict::{self, Dict};
    use objects::{Gc, Name, intern};
    let config = vm::VmConfig {
        native_stack_bytes: 1 << 20,
        stack_bytes: 1 << 20,
        ..vm::VmConfig::default()
    };
    let mut interpreter =
        vm::Interpreter::new(config).unwrap_or_else(|error| panic!("start-up: {error}"));
    let vm = interpreter.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("builtins"));
    let source = "def r(n):\n    return r(n + 1)\n";
    let unit =
        vm::source::compile(vm, source.as_bytes(), "<uprec>", &compiler::Options::default())
            .unwrap_or_else(|_| panic!("compile"));
    let code = vm.load_code(&unit).expect("load");
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<Dict>::downcast(globals).expect("dict");
    let key = vm.rt.name(Name::DunderName);
    let name = intern::intern_static(&mut vm.rt, "__uprec__").expect("name");
    dict::setitem(&mut vm.rt, namespace, key, name).expect("module name");
    let builtins = vm.builtins();
    let module = vm::function::new(vm, code, globals, builtins).expect("module function");
    vm::call::run_with_locals(vm, module, globals).unwrap_or_else(|_| panic!("run"));
    let key = intern::intern_static(&mut vm.rt, "r").expect("key");
    let function = dict::lookup(&mut vm.rt, namespace, key)
        .expect("lookup")
        .expect("defined");
    (interpreter, function)
}

#[test]
fn uprec_ends_write_the_callee_frame_and_branch() {
    let (_interpreter, function) = python_function();
    let text = format!("{PRELUDE}{}", uprec_trace(function));
    let link = UpRecLink {
        extent: 14,
        frames: 1,
        check: true,
        poll: false,
        target: None,
    };
    let (_, code, _) = check_with(&text, &[int(20)], None, Some(link), None);
    assert_eq!(count(&code, |ins| matches!(ins, M::Link(UPREC_TARGET))), 1);
    assert_eq!(count(&code, |ins| matches!(ins, M::Store { .. })), 2);
    // The first guard still exits through its snapshot.
    check_with(&text, &[flt(1.5)], None, Some(link), None);

    // At a callee loop the same frame materialisation must wait until the poll
    // passes. Its failure restores the original values and frame from the tail.
    let link = UpRecLink { poll: true, target: Some(UPREC_TARGET), ..link };
    let (ir, code, result) = check_with(&text, &[int(20)], None, Some(link), None);
    let exit = simulate(&ir, &code, &[int(20)], Thread::POLL_SIGNAL, 10_000).expect("poll exits");
    assert!(exit.link.is_none());
    let snap = &result.snapshots[exit.exitno as usize];
    assert_eq!(snap.kind, TraceExitKind::LinkPoll);
    assert_eq!(snap.frames.len(), 1);
}

#[test]
fn downexit_restores_the_return_value_through_its_tail_snapshot() {
    let text = format!(
        "{PRELUDE}\
         0000 ptr BASE #0 #0\n\
         0001 ptr TH\n\
         snap 0 ins 0002 pc 4 top 2 depth 0 flags 0 count 0 mcofs 0 [ ]\n\
         0002 > int SLOAD #0 #0x1\n\
         0003 int ADD 0002 0002\n\
         snap 1 ins 0004 pc 7 top 3 depth 0 flags 0 count 0 mcofs 0 [ 2:0003 ]\n"
    );
    let link = DownRecLink {
        k: 8,
        extent: 0,
        checked_top: 2,
        target: 0,
        exit: true,
    };
    let (_, code, result) = check_with(&text, &[int(21)], None, None, Some(link));
    assert_eq!(count(&code, |ins| matches!(ins, M::Exit(1))), 1);
    assert_eq!(count(&code, |ins| matches!(ins, M::Link(_))), 0);
    assert_eq!(result.snapshots[1].pc, 7);
    // The callee's own guard still resumes before the frame pop.
    check_with(&text, &[flt(1.5)], None, None, Some(link));
}

#[test]
fn reversing_raw_words_swaps_only_the_requested_interval() {
    let text = format!(
        "{PRELUDE}\
         k K004 i64 KI64 8\n\
         k K006 i64 KI64 32\n\
         k K008 i64 KI64 40\n\
         0000 ptr BASE #0 #0\n\
         0001 ptr TH\n\
         snap 0 ins 0002 pc 1 top 6 depth 0 flags 0 count 0 mcofs 0 [ ]\n\
         0002 ptr ADD 0000 K004\n\
         0003 ptr ADD 0000 K006\n\
         0004 ptr ADD 0000 K008\n\
         0005 nil LREV 0003 0002\n\
         0006 nil LREV 0002 0004\n\
         0007 val XLOAD 0002 #0x13\n\
         0008 val XLOAD 0003 #0x13\n\
         0009 val XLOAD 0004 #0x13\n\
         snap 1 ins 0010 pc 2 top 6 depth 0 flags 0 count 0 mcofs 0 [ 1:0007 4:0008 5:0009 ]\n"
    );
    check(&text, &[int(0), int(1), int(2), int(3), int(4), int(5)]);
}

#[test]
fn phi_swap_cycles_are_shuffled() {
    let text = format!("{PRELUDE}{FIBONACCI}");
    // a, b = b, a + b for n rounds; the exit restores a and b.
    check(&text, &[int(0), int(1), int(0), int(30)]);
    check(&text, &[int(3), int(4), int(1), int(2)]);
    // Overflow inside the loop.
    check(&text, &[int(1), int(1), int(0), int(1000)]);
}

/// `rounds` rounds over four loaded values: each makes nine partial sums (one through the
/// `add` helper, so the round's values live across a call), all of them in the snapshot of
/// the round's guard `sum < slot 0`, and dead after it but for the last, which the next round
/// starts from. Far more spilled values than registers, a few alive at a time.
fn rounds_trace(rounds: usize) -> String {
    let mut text = String::from(PRELUDE);
    text.push_str("0000 ptr BASE #0 #0\n0001 ptr TH\n");
    text.push_str("snap 0 ins 0002 pc 0 top 16 depth 0 flags 0 count 0 mcofs 0 [ ]\n");
    for slot in 0..4 {
        let _ = writeln!(text, "{:04} > int SLOAD #{slot} #0x1", 2 + slot);
    }
    let mut next = 6;
    let mut carried = 3; // slot 1's load
    for round in 0..rounds {
        let first = next;
        let _ = writeln!(text, "{next:04} int ADD {carried:04} 0004");
        let _ = writeln!(text, "{:04} nil CARG {:04} 0005", next + 1, next);
        let _ = writeln!(text, "{:04} int CALLN {:04} call:0", next + 2, next + 1);
        for k in 0..7 {
            let _ = writeln!(
                text,
                "{:04} int ADD {:04} {:04}",
                next + 3 + k,
                next + 2 + k,
                3 + k % 3
            );
        }
        let last = next + 9;
        let mut entries = String::new();
        let _ = write!(entries, "4:{first:04} ");
        for k in 0..8 {
            let _ = write!(entries, "{}:{:04} ", 5 + k, first + 2 + k);
        }
        let _ = writeln!(
            text,
            "snap {} ins {:04} pc {} top 16 depth 0 flags 0 count 0 mcofs 0 [ {entries}]",
            round + 1,
            last + 1,
            round + 1
        );
        let _ = writeln!(text, "{:04} > nil LT {last:04} 0002", last + 1);
        carried = last;
        next = last + 2;
    }
    let _ = writeln!(
        text,
        "snap {} ins {next:04} pc {} top 16 depth 0 flags 0 count 0 mcofs 0 [ 4:{carried:04} ]",
        rounds + 1,
        rounds + 1
    );
    text
}

#[test]
fn spill_slots_are_recycled_once_their_values_are_dead() {
    let rounds = 44;
    let text = rounds_trace(rounds);
    // Every guard passes: the trace leaves through its last snapshot.
    let pass = [int(1 << 40), int(1), int(2), int(3)];
    let (ir, code) = check(&text, &pass);
    let spilled = ir.inst_refs().filter(|r| ir.ins(*r).s() != 0).count();
    let slots = ir.inst_refs().map(|r| ir.ins(r).s()).max().unwrap_or(0);
    assert!(
        spilled > 255,
        "{spilled} spilled values would not fit without recycling"
    );
    assert!(slots < 40, "{slots} slots for {spilled} spilled values");
    assert_eq!(count(&code, |ins| matches!(ins, M::Call(ADD_ADDR))), rounds);
    // A guard fails in the first round, in a middle one and in the last: each exit reads
    // its round's sums from slots other rounds used before and after.
    for limit in [0, 20, 300, 900] {
        check(&text, &[int(limit), int(1), int(2), int(3)]);
    }
}

const CALL_TRACE: &str = "
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 > int SLOAD #1 #0x1
0004 nil CARG 0002 0003
0005 int CALLN 0004 call:0
0006 int ADD 0005 0002
0007 int ADD 0006 0003
snap 1 ins 0008 pc 2 top 3 depth 0 flags 0 count 0 mcofs 0 [ 0:0007 1:0005 2:0002 ]
";

#[test]
fn values_live_across_calls_survive_the_clobber() {
    let text = format!("{PRELUDE}{CALL_TRACE}");
    let (_, code) = check(&text, &[int(20), int(22), int(0)]);
    assert_eq!(count(&code, |ins| matches!(ins, M::Call(ADD_ADDR))), 1);
}

/// `calls` collecting calls in a row, each result alive to the end (more of them than
/// registers): a result's spill slot is dead before its own call and every earlier one.
fn collecting_calls(calls: usize) -> String {
    let mut text = String::from(PRELUDE);
    text.push_str("0000 ptr BASE #0 #0\n0001 ptr TH\n");
    text.push_str("snap 0 ins 0002 pc 0 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]\n");
    text.push_str("0002 > int SLOAD #0 #0x1\n0003 > int SLOAD #1 #0x1\n");
    let mut results = vec![2];
    for k in 0..calls {
        let carg = 4 + 2 * k;
        let _ = writeln!(text, "{carg:04} nil CARG {:04} 0003", results[k]);
        let _ = writeln!(text, "{:04} int CALLA {carg:04} call:2", carg + 1);
        results.push(carg + 1);
    }
    let mut sum = results[1];
    let mut next = 4 + 2 * calls;
    for result in &results[2..] {
        let _ = writeln!(text, "{next:04} int ADD {sum:04} {result:04}");
        sum = next;
        next += 1;
    }
    let _ = writeln!(
        text,
        "snap 1 ins {next:04} pc 2 top 3 depth 0 flags 0 count 0 mcofs 0 [ 0:{sum:04} 1:0002 ]"
    );
    text
}

#[test]
fn dead_spill_slots_are_cleared_once_before_the_first_collecting_call() {
    let text = collecting_calls(40);
    let (_, code) = check(&text, &[int(20), int(22), int(0)]);
    let program: Vec<&M> = code.iter().rev().collect();
    let first_call = program
        .iter()
        .position(|ins| matches!(ins, M::Call(MAKE_ADDR)))
        .expect("the calls are assembled");
    let clears: Vec<(usize, u16)> = program
        .iter()
        .enumerate()
        .filter_map(|(at, ins)| match ins {
            M::SpillZero(slot) => Some((at, *slot)),
            _ => None,
        })
        .collect();
    assert!(clears.len() >= 2, "the later results' slots are dead before the first call: {clears:?}");
    assert!(clears.iter().all(|&(at, _)| at < first_call), "a later call cleared again: {clears:?}");
    let mut slots: Vec<u16> = clears.iter().map(|&(_, slot)| slot).collect();
    slots.dedup();
    assert_eq!(slots.len(), clears.len(), "a slot was cleared twice: {clears:?}");
}

const CALL_LOOP: &str = "
k K004 int KINT 1
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 > int SLOAD #1 #0x1
0004 > int SLOAD #2 #0x1
snap 1 ins 0005 pc 1 top 3 depth 0 flags 0 count 0 mcofs 0 [ 0:0002! 1:0003! 2:0004! ]
0005 > nil LT 0003 0004
0006 nil CARG 0002 0003
0007 + int CALLN 0006 call:0
0008 > + int ADDOV 0003 K004
snap 2 ins 0009 pc 1 top 3 depth 0 flags 0 count 0 mcofs 0 [ 0:0007 1:0008 2:0004! ]
0009 > nil LOOP
0010 > nil LT 0008 0004
0011 nil CARG 0007 0008
0012 + int CALLN 0011 call:0
0013 > + int ADDOV 0008 K004
0014 int PHI 0007 0012
0015 int PHI 0008 0013
";

#[test]
fn calls_inside_loops_keep_loop_carried_values() {
    let text = format!("{PRELUDE}{CALL_LOOP}");
    check(&text, &[int(0), int(0), int(50)]);
    check(&text, &[int(-7), int(3), int(4)]);
}

const FLOAT_LOOP: &str = "
k K004 flt KFLT 0x3ff0000000000000
k K006 flt KFLT 0x4000000000000000
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > flt SLOAD #0 #0x1
0003 > flt SLOAD #1 #0x1
0004 > flt SLOAD #2 #0x1
snap 1 ins 0005 pc 1 top 3 depth 0 flags 0 count 0 mcofs 0 [ 0:0002! 1:0003! 2:0004! ]
0005 > nil LT 0002 0004
0006 + flt ADD 0002 0003
0007 + flt ADD 0003 K004
0008 nil CARG 0006 K006
0009 flt CALLN 0008 call:1
snap 2 ins 0010 pc 1 top 4 depth 0 flags 0 count 0 mcofs 0 [ 0:0006 1:0007 2:0004! 3:0009 ]
0010 > nil LOOP
0011 > nil LT 0006 0004
0012 + flt ADD 0006 0007
0013 + flt ADD 0007 K004
0014 flt PHI 0006 0012
0015 flt PHI 0007 0013
";

#[test]
fn float_loops_use_fp_registers_and_constants() {
    let text = format!("{PRELUDE}{FLOAT_LOOP}");
    let (ir, code) = check(&text, &[flt(0.0), flt(1.0), flt(1000.0)]);
    check(&text, &[flt(10.0), flt(1.0), flt(2.0)]);
    for r in ir.inst_refs() {
        let ins = ir.ins(r);
        if ins.t.is_fp() && ins.r() < 64 {
            assert!(ins.r() >= 32, "flt value in a GPR at {:04}", r.ins_number());
        }
    }
    assert!(count(&code, |ins| matches!(ins, M::Const(reg, _) if *reg >= 32)) > 0);
}

#[test]
fn snapshot_values_without_registers_are_exits_only_spills() {
    // A value only the exit needs, under pressure: its register is weak and evicted without
    // a reload; the exit reads its spill slot.
    let mut text = String::from(PRELUDE);
    text.push_str(
        "0000 ptr BASE #0 #0\n0001 ptr TH\n\
         snap 0 ins 0002 pc 0 top 9 depth 0 flags 0 count 0 mcofs 0 [ ]\n",
    );
    for slot in 0..8 {
        let _ = writeln!(text, "{:04} > int SLOAD #{slot} #0x1", 2 + slot);
    }
    text.push_str("0010 int ADD 0002 0003\n");
    text.push_str(
        "snap 1 ins 0011 pc 2 top 9 depth 0 flags 0 count 0 mcofs 0 \
         [ 0:0010 1:0004 2:0005 3:0006 4:0007 5:0008 6:0009 ]\n",
    );
    text.push_str("0011 > nil GT 0010 0003\n");
    text.push_str("snap 2 ins 0012 pc 3 top 9 depth 0 flags 0 count 0 mcofs 0 [ 0:0010 8:0002 ]\n");
    let frame: Vec<u64> = (0..9).map(int).collect();
    check(&text, &frame);
    let mut frame = frame;
    frame[0] = int(100);
    check(&text, &frame);
}

#[test]
fn errors_are_reported_not_panicked() {
    // A trace without LOOP and without snapshots has no way out.
    let text = format!("{PRELUDE}0000 ptr BASE #0 #0\n0001 ptr TH\n");
    let mut ir = jit::ir::parse::parse(&text).expect("parses");
    let input = Input {
        calls: &CALLS,
        code_addr: 0,
        parent: None,
        link: None,
        rebase: false,
        job_end: false,
        uprec: None,
        downrec: None,
        alloc: None,
        room_check: None,
        marks: false,
        samples: 0,
        vector_header: None,
    };
    let error = assemble(&mut ir, Mock::default(), input)
        .map(|_| ())
        .expect_err("no exit");
    assert!(matches!(error, AsmError::BadIr(_)));
}
