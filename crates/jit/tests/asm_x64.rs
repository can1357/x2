//! The x86-64 backend against the reference interpreter (docs/contracts/jit-ir.md §7).
//!
//! Each test parses IR text (§8), runs it through `ir::interp`, assembles it with
//! `asm::x64` into a thread's machine-code area through `Engine::install_trace`, runs the code
//! through `x2_jit_enter` on a synthetic frame in the thread's value stack, and checks that
//! both leave through the same exit with the same restored slots (and memory). Covered: the
//! `count_loop` inner loop (study M1), every guard forced to exit, register pressure with
//! spills, PHI cycles, float kernels and compares with NaNs, integer division and shifts with
//! Python semantics, conversions, boxing, loads and stores, helper calls, and one real loop
//! compiled end to end with `--jit=on`.
#![cfg(target_arch = "x86_64")]

use std::collections::HashMap;
use std::fmt::Write as _;

use abi::Value;
use jit::Engine;
use jit::asm::x64;
use jit::asm::{AsmError, Input};
use jit::ir::interp::{self, Config, Env, Exit, Outcome, Width};
use jit::ir::types::canonical_f64;
use jit::ir::{ArgKind, CallId, CallInfo, Effects, IrBuf, IrOp, IrType};
use jit::trace::{Abort, Placed, TraceSpec};
use objects::dict::{self, Dict};
use objects::{Gc, Name, intern};
use vm::code::Code;
use vm::function::Function;
use vm::jit_api::{AnchorKind, EXIT_CONTINUE, JitEngine};
use vm::{Interpreter, VmConfig, VmThread, call, coro, function};

#[path = "common/vector.rs"]
mod vector;

/// A function with one loop (header at word 4); its code object anchors every test trace.
const SOURCE: &str = "\
def f(n):
    s = 0
    i = 0
    while i < n:
        s += i
        i += 1
    return s
";

/// The loop header of `f`.
const HEADER: u32 = 4;
/// Slots of the synthetic frame.
const SLOTS: usize = 48;
/// The frame's address for the interpreter.
const BASE_ADDR: u64 = 0x10_0000;
/// The thread's address for the interpreter (`th.poll` reads 0).
const TH_ADDR: u64 = 0x20_0000;

/// The fixed constants every trace starts with.
const PRELUDE: &str = "trace 1 start 4\nk K001 none KPRI\nk K002 false KPRI\nk K003 true KPRI\n";

/// `add(a, b)` on raw shifted ints.
const extern "C" fn add(a: i64, b: i64) -> i64 {
    a.wrapping_add(b)
}

/// `scale(x, k)` on floats.
extern "C" fn scale(a: f64, b: f64) -> f64 {
    f64::from_bits(canonical_f64((a * b).to_bits()))
}

/// The tests' call table.
fn calls() -> Vec<CallInfo> {
    vec![
        CallInfo {
            name: "add",
            addr: add as *const () as usize,
            args: &[ArgKind::I64, ArgKind::I64],
            ret: IrType::INT,
            effects: Effects::PURE,
            result: jit::ir::RetAbi::Exact,
        },
        CallInfo {
            name: "scale",
            addr: scale as *const () as usize,
            args: &[ArgKind::F64, ArgKind::F64],
            ret: IrType::FLT,
            effects: Effects::PURE,
            result: jit::ir::RetAbi::Exact,
        },
    ]
}

/// The interpreter's world: the frame at [`BASE_ADDR`] and real memory elsewhere (a copy).
struct Memory {
    words: HashMap<u64, u64>,
}

impl Env for Memory {
    fn load(&mut self, addr: u64, width: Width) -> u64 {
        let word = self.words.get(&(addr & !7)).copied().unwrap_or(0);
        let shift = (addr & 7) * 8;
        let bits = width.bytes() * 8;
        let mask = if bits == 64 {
            u64::MAX
        } else {
            (1 << bits) - 1
        };
        (word >> shift) & mask
    }

    fn store(&mut self, addr: u64, width: Width, bits: u64) {
        let key = addr & !7;
        let shift = (addr & 7) * 8;
        let size = width.bytes() * 8;
        let mask = if size == 64 {
            u64::MAX
        } else {
            ((1_u64 << size) - 1) << shift
        };
        let word = self.words.get(&key).copied().unwrap_or(0);
        self.words
            .insert(key, (word & !mask) | ((bits << shift) & mask));
    }

    fn alloc(&mut self, _op: IrOp, _type_addr: u64, _count: u16) -> u64 {
        panic!("the test traces do not allocate")
    }

    fn call(&mut self, id: CallId, args: &[u64]) -> u64 {
        match id.0 {
            0 => add(args[0] as i64, args[1] as i64) as u64,
            _ => scale(f64::from_bits(args[0]), f64::from_bits(args[1])).to_bits(),
        }
    }

    fn step(&mut self, _pc: u32) {
        panic!("the test traces do not step")
    }

    fn barrier(&mut self, _owner: u64) {}
}

/// An interpreter thread with a JIT engine and the code object of `f`.
struct Machine {
    interpreter: Box<Interpreter>,
    code: Gc<Code>,
}

impl Machine {
    /// A thread whose `f` has run once (its code is materialised).
    fn new() -> Self {
        let config = VmConfig {
            jit: true,
            hot: false,
            hash_seed: Some(0),
            native_stack_bytes: 1 << 20,
            stack_bytes: 1 << 20,
            ..VmConfig::default()
        };
        let mut interpreter = start(config);
        let vm = interpreter.main_context_mut();
        assert!(jit::install(vm));
        let globals = run_module(vm);
        let f = lookup(vm, globals, "f");
        let argument = Value::int(3).expect("int");
        call::call_python(vm, f, &[argument], Value::NONE).expect("f(3)");
        let code = Gc::<Function>::exact(f).expect("a function").code();
        Self { interpreter, code }
    }

    /// The thread's engine.
    fn engine(&mut self) -> &'static Engine {
        // SAFETY: the machine keeps its interpreter (and engine) for the whole test.
        unsafe { Engine::of(self.interpreter.main_context_mut()) }.expect("an engine")
    }

    /// Assembles `ir` and installs it at `f`'s loop header (after flushing the last one).
    fn install(&mut self, ir: &IrBuf) -> Result<u32, Abort> {
        let engine = self.engine();
        engine.flush(self.interpreter.main_context_mut());
        let spec = TraceSpec {
            code: self.code,
            anchor: HEADER,
            kind: AnchorKind::Loop,
        };
        let calls = calls();
        let code_addr = self.code.at(0).addr() as u64;
        engine.install_trace(spec, &mut |reservation, trace_id| {
            let origin = reservation.lo().addr() as u64;
            let mut ir = ir.clone();
            let input = Input {
                calls: &calls,
                code_addr,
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
            let (assembled, exit_stubs) =
                x64::assemble_into(&mut ir, reservation.buffer(), origin, trace_id, input)
                    .map_err(|error: AsmError| Abort(error.reason()))?;
            Ok(Placed {
                fast_exits: Default::default(),
                start: assembled.code_start,
                entry: assembled.start,
                exit_stubs,
                snapshots: assembled.snapshots,
                roots: assembled.roots,
                samples: Box::default(),
                fused: Box::default(),
            })
        })
    }

    /// Runs trace `ir` on `frame`; the exit taken and the frame afterwards.
    fn run(&mut self, ir: &IrBuf, frame: &[u64]) -> (u32, Vec<u64>) {
        let id = self
            .install(ir)
            .unwrap_or_else(|abort| panic!("assembly failed: {}", abort.0));
        let trace = self.engine().trace(id).expect("installed");
        let th = self.interpreter.main_context_mut().thread_ptr();
        // SAFETY: the value stack is unused while no Python runs; the frame lies inside it,
        // the trace reads and writes only its slots, and holds only immediates.
        let words = unsafe {
            let base = (*th).stack_start.add(8);
            for slot in 0..SLOTS {
                let bits = frame.get(slot).copied().unwrap_or(Value::NONE.to_bits());
                base.add(slot).write(Value::from_bits(bits));
            }
            let word = jit::entry::x2_jit_enter(th, base, trace.entry, core::ptr::null());
            assert_eq!(word, EXIT_CONTINUE, "a guard exit");
            (0..SLOTS)
                .map(|slot| base.add(slot).read().to_bits())
                .collect()
        };
        let exits: Vec<usize> = (0..trace.snapshots.len())
            .filter(|&k| trace.exits(k) > 0)
            .collect();
        assert_eq!(exits.len(), 1, "exactly one exit taken: {exits:?}");
        (exits[0] as u32, words)
    }
}

/// A started thread with the protocols source programs use.
fn start(config: VmConfig) -> Box<Interpreter> {
    let mut interpreter =
        Interpreter::new(config).unwrap_or_else(|error| panic!("start-up: {error}"));
    let vm = interpreter.main_context_mut();
    vm::callables::install(vm).expect("callable attributes");
    coro::install(vm).expect("resumable protocols");
    vm::modules::install(vm).expect("module attributes");
    vm::class::install(vm).expect("class protocols");
    interpreter
}

/// Runs [`SOURCE`] as a module; its globals.
fn run_module(vm: &mut VmThread) -> Value {
    run_source(vm, SOURCE)
}

/// Runs `source` as a module; its globals.
fn run_source(vm: &mut VmThread, source: &str) -> Value {
    let unit = vm::source::compile(
        vm,
        source.as_bytes(),
        "<jit>",
        &compiler::Options::default(),
    )
    .unwrap_or_else(|_| panic!("compile: {:?}", vm.rt.take_exception()));
    let code = vm.load_code(&unit).expect("load");
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<Dict>::downcast(globals).expect("dict");
    let key = vm.rt.name(Name::DunderName);
    let name = intern::intern_static(&mut vm.rt, "__jit_test__").expect("name");
    dict::setitem(&mut vm.rt, namespace, key, name).expect("module name");
    let module = function::new(vm, code, globals, globals).expect("module function");
    call::run_with_locals(vm, module, globals)
        .unwrap_or_else(|_| panic!("run: {:?}", vm.rt.take_exception()));
    globals
}

/// The module global `name`.
fn lookup(vm: &mut VmThread, globals: Value, name: &'static str) -> Value {
    let namespace = Gc::<Dict>::downcast(globals).expect("dict");
    let key = intern::intern_static(&mut vm.rt, name).expect("key");
    dict::lookup(&mut vm.rt, namespace, key)
        .expect("lookup")
        .expect("defined")
}

const fn int(n: i64) -> u64 {
    Value::int(n).expect("int").to_bits()
}

const fn flt(x: f64) -> u64 {
    Value::from_f64(x).to_bits()
}

/// The interpreter's exit for `ir` on `frame`, with `memory` (address, word) preloaded.
fn interpret(ir: &IrBuf, frame: &[u64], memory: &[(u64, u64)]) -> (Exit, Memory) {
    let mut env = Memory {
        words: frame
            .iter()
            .enumerate()
            .map(|(slot, bits)| (BASE_ADDR + 8 * slot as u64, *bits))
            .chain(memory.iter().copied())
            .collect(),
    };
    let config = Config {
        base: BASE_ADDR,
        th: TH_ADDR,
        max_iterations: 1_000_000,
    };
    match interp::run(ir, &mut env, &config).unwrap_or_else(|error| panic!("{error}")) {
        Outcome::Exit(exit) => (exit, env),
        Outcome::Limit { .. } => panic!("the test trace must exit"),
    }
}

/// Assembles and runs `text` on `frame`, and checks exit and slots against the interpreter.
fn check(machine: &mut Machine, text: &str, frame: &[u64]) -> u32 {
    let ir = jit::ir::parse::parse(text).unwrap_or_else(|error| panic!("{error}\n{text}"));
    let (expected, _) = interpret(&ir, frame, &[]);
    let (exitno, words) = machine.run(&ir, frame);
    assert_eq!(exitno, expected.snapno, "exit for frame {frame:x?}\n{text}");
    for slot in &expected.slots {
        assert_eq!(
            words[slot.slot as usize], slot.bits,
            "slot {} for frame {frame:x?}\n{text}",
            slot.slot
        );
    }
    exitno
}

// ── traces ───────────────────────────────────────────────────────────────────────────

/// `bench/count_loop.py`'s inner loop (jit-study M1) after loop optimisation: `n` in r0,
/// `s` in r1, `i` in r2; the loop body ends in a guard (inverted at the back edge).
const COUNT_LOOP: &str = "k K004 int KINT 1
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #1 #0x1
0003 > + int ADDOV 0002 K004
snap 1 ins 0004 pc 5 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0003 ]
0004 > int SLOAD #2 #0x1
0005 > + int ADDOV 0004 K004
snap 2 ins 0006 pc 6 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0003 2:0005 ]
0006 > int SLOAD #0 #0x1
0007 > nil LT 0005 0006
snap 3 ins 0008 pc 4 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0003 2:0005 ]
0008 > nil LOOP
0009 > int ADDOV 0003 K004
snap 4 ins 0010 pc 5 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0009 2:0005 ]
0010 > int ADDOV 0005 K004
snap 5 ins 0011 pc 6 top 3 depth 0 flags 0 count 0 mcofs 0 [ 1:0009 2:0010 ]
0011 > nil LT 0010 0006
0012 int PHI 0003 0009
0013 int PHI 0005 0010
";

#[test]
fn count_loop_runs_to_its_loop_exit() {
    let mut machine = Machine::new();
    let text = format!("{PRELUDE}{COUNT_LOOP}");
    assert_eq!(check(&mut machine, &text, &[int(1000), int(0), int(0)]), 5);
    check(&mut machine, &text, &[int(1), int(0), int(0)]);
    // Overflow of the payload exits through the snapshot of the failing ADDOV.
    check(
        &mut machine,
        &text,
        &[int(100), int(Value::INT_MAX - 3), int(0)],
    );
    // A slot of another type fails the first SLOAD guard.
    assert_eq!(check(&mut machine, &text, &[int(10), flt(1.5), int(0)]), 0);
    check(
        &mut machine,
        &text,
        &[Value::TRUE.to_bits(), int(0), int(0)],
    );
}

/// `a, b = b, a + b` for `n` rounds: a PHI swap cycle.
const FIBONACCI: &str = "k K004 int KINT 1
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
fn phi_cycles_and_overflow_exits() {
    let mut machine = Machine::new();
    let text = format!("{PRELUDE}{FIBONACCI}");
    check(&mut machine, &text, &[int(0), int(1), int(0), int(30)]);
    check(&mut machine, &text, &[int(3), int(4), int(1), int(2)]);
    check(&mut machine, &text, &[int(1), int(1), int(0), int(1000)]);
}

/// `count` int slots all live in two snapshots with their partial sums: far more values than
/// the twelve allocatable GPRs.
fn pressure_trace(count: usize) -> String {
    let mut text = String::from(PRELUDE);
    text.push_str("0000 ptr BASE #0 #0\n0001 ptr TH\n");
    text.push_str("snap 0 ins 0002 pc 0 top 48 depth 0 flags 0 count 0 mcofs 0 [ ]\n");
    for slot in 0..count {
        writeln!(text, "{:04} > int SLOAD #{slot} #0x1", 2 + slot).unwrap();
    }
    let first_sum = 2 + count;
    writeln!(text, "{first_sum:04} int ADD 0002 0003").unwrap();
    for k in 1..count - 1 {
        writeln!(
            text,
            "{:04} int ADD {:04} {:04}",
            first_sum + k,
            first_sum + k - 1,
            3 + k
        )
        .unwrap();
    }
    let last = first_sum + count - 2;
    let mut entries = String::new();
    for k in 0..count - 1 {
        write!(entries, "{}:{:04} ", count + k, first_sum + k).unwrap();
    }
    writeln!(
        text,
        "snap 1 ins {:04} pc 1 top 48 depth 0 flags 0 count 0 mcofs 0 [ {entries}]",
        last + 1
    )
    .unwrap();
    writeln!(text, "{:04} > nil GT {last:04} 0002", last + 1).unwrap();
    writeln!(
        text,
        "snap 2 ins {:04} pc 2 top 48 depth 0 flags 0 count 0 mcofs 0 [ {entries}0:{last:04} ]",
        last + 2
    )
    .unwrap();
    text
}

#[test]
fn register_pressure_spills_and_exits_read_the_slots() {
    let mut machine = Machine::new();
    let text = pressure_trace(20);
    let frame: Vec<u64> = (1..=20).map(int).collect();
    assert_eq!(check(&mut machine, &text, &frame), 2);
    let mut frame = frame;
    frame[1] = int(-10_000);
    assert_eq!(check(&mut machine, &text, &frame), 1);
    // The assembled IR has spill slots.
    let mut ir = jit::ir::parse::parse(&text).expect("parses");
    let mut buffer = vec![0_u8; 1 << 16];
    let calls = calls();
    let input = Input {
        calls: &calls,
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
    x64::assemble_into(&mut ir, &mut buffer, 0x1000_0000, 1, input).expect("assembles");
    assert!(
        ir.inst_refs().any(|r| ir.ins(r).s() != 0),
        "values were spilled"
    );
}

/// A loop calling `add` (int) and `scale` (float) with values live across the calls.
const CALL_LOOP: &str = "k K004 int KINT 1
k K006 flt KFLT 0x3ff8000000000000
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 4 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 > int SLOAD #1 #0x1
0004 > int SLOAD #2 #0x1
0005 > flt SLOAD #3 #0x1
snap 1 ins 0006 pc 1 top 4 depth 0 flags 0 count 0 mcofs 0 [ 0:0002! 1:0003! 2:0004! 3:0005! ]
0006 > nil LT 0003 0004
0007 nil CARG 0002 0003
0008 + int CALLN 0007 call:0
0009 > + int ADDOV 0003 K004
0010 nil CARG 0005 K006
0011 + flt CALLN 0010 call:1
snap 2 ins 0012 pc 1 top 4 depth 0 flags 0 count 0 mcofs 0 [ 0:0008 1:0009 2:0004! 3:0011 ]
0012 > nil LOOP
0013 > nil LT 0009 0004
0014 nil CARG 0008 0009
0015 + int CALLN 0014 call:0
0016 > + int ADDOV 0009 K004
0017 nil CARG 0011 K006
0018 + flt CALLN 0017 call:1
0019 int PHI 0008 0015
0020 int PHI 0009 0016
0021 flt PHI 0011 0018
";

#[test]
fn helper_calls_keep_values_across_the_clobber() {
    let mut machine = Machine::new();
    let text = format!("{PRELUDE}{CALL_LOOP}");
    check(&mut machine, &text, &[int(0), int(0), int(40), flt(1.0)]);
    check(&mut machine, &text, &[int(-7), int(3), int(4), flt(-2.0)]);
    check(&mut machine, &text, &[int(5), int(9), int(4), flt(0.5)]);
}

/// Every float operation, a guarded `CONV flt→int`, then the results in slots 4 and up.
const FLOAT_OPS: &str = "k K004 flt KFLT 0x4000000000000000
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 24 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > flt SLOAD #0 #0x1
0003 > flt SLOAD #1 #0x1
0004 > int SLOAD #2 #0x1
0005 flt ADD 0002 0003
0006 flt SUB 0002 0003
0007 flt MUL 0002 0003
0008 flt DIV 0002 0003
0009 flt MIN 0002 0003
0010 flt MAX 0002 0003
0011 flt NEG 0002
0012 flt ABS 0002
0013 flt FPMATH 0012 sqrt
0014 flt FPMATH 0002 floor
0015 flt FPMATH 0002 ceil
0016 flt FPMATH 0002 trunc
0017 flt CONV 0004 int.flt
0018 flt MUL 0017 K004
0019 flt SUB K004 0002
snap 1 ins 0020 pc 1 top 24 depth 0 flags 0 count 0 mcofs 0 [ 4:0005 5:0006 6:0007 7:0008 8:0009 9:0010 10:0011 11:0012 12:0013 13:0014 14:0015 15:0016 16:0017 17:0018 18:0019 ]
0020 > int CONV 0002 flt.int
snap 2 ins 0021 pc 2 top 24 depth 0 flags 0 count 0 mcofs 0 [ 4:0005 5:0006 6:0007 7:0008 8:0009 9:0010 10:0011 11:0012 12:0013 13:0014 14:0015 15:0016 16:0017 17:0018 18:0019 19:0020 ]
";

#[test]
fn float_operations_match_the_interpreter() {
    let mut machine = Machine::new();
    let text = format!("{PRELUDE}{FLOAT_OPS}");
    let cases = [
        (3.0, 2.0, 5),
        (-7.5, 0.25, -3),
        (0.0, -0.0, 0),
        (-0.0, 0.0, 1),
        (f64::NAN, 1.0, 7),
        (1.0, f64::NAN, 7),
        (f64::INFINITY, 2.0, 1),
        (1e300, 1e-300, 1),
        (2.5, 0.0, 0),
        (-4.0, 3.0, -1),
    ];
    for (x, y, k) in cases {
        check(&mut machine, &text, &[flt(x), flt(y), int(k)]);
    }
}

/// The rounding error of a product (`MULERR`), of two values and of a square, with both
/// operands live after it.
const PRODUCT_ERRORS: &str = "0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 8 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > flt SLOAD #0 #0x1
0003 > flt SLOAD #1 #0x1
0004 flt MULERR 0002 0003
0005 flt MULERR 0002 0002
0006 flt MUL 0002 0003
0007 flt MULERR 0006 0004
0008 flt ADD 0002 0003
snap 1 ins 0009 pc 1 top 8 depth 0 flags 0 count 0 mcofs 0 [ 2:0004 3:0005 4:0006 5:0007 6:0008 ]
0009 > nil NE 0002 0003
snap 2 ins 0010 pc 2 top 8 depth 0 flags 0 count 0 mcofs 0 [ 2:0004 3:0005 4:0006 5:0007 6:0008 ]
";

#[test]
fn product_errors_match_the_interpreter() {
    if !jit::target::fused_multiply() {
        // No FMA3 on this host: the recorder never emits the instruction.
        return;
    }
    let mut machine = Machine::new();
    let text = format!("{PRELUDE}{PRODUCT_ERRORS}");
    let tiny = f64::EPSILON;
    let cases = [
        (1.0 + tiny, 1.0 + tiny),
        (1.0 + tiny, 1.0 - tiny),
        (3.0, 2.0),
        (0.1, 0.3),
        (-1e155 / 3.0, 1e150 / 7.0),
        (1.25e-150, 3.0e-150),
        (0.0, -5.0),
        (f64::NAN, 1.0),
        (f64::INFINITY, 2.0),
    ];
    for (x, y) in cases {
        check(&mut machine, &text, &[flt(x), flt(y)]);
    }
}

/// The paired operations (`FSQRT2`, `FDIV2`) and their `FHI`: of two values, of one value
/// twice, with constant and repeated dividends and divisors, the operands live after them.
const PAIRED: &str = "k K004 flt KFLT 0x3ff8000000000000
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 12 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > flt SLOAD #0 #0x1
0003 > flt SLOAD #1 #0x1
0004 flt FSQRT2 0002 0003
0005 flt FHI 0004
0006 flt FSQRT2 0003 0003
0007 flt FHI 0006
0008 nil CARG 0002 K004
0009 nil CARG 0003 0002
0010 flt FDIV2 0008 0009
0011 flt FHI 0010
0012 nil CARG K004 K004
0013 nil CARG 0004 0004
0014 flt FDIV2 0012 0013
0015 flt FHI 0014
0016 flt ADD 0002 0003
snap 1 ins 0017 pc 1 top 12 depth 0 flags 0 count 0 mcofs 0 [ 2:0004 3:0005 4:0006 5:0007 6:0010 7:0011 8:0014 9:0015 10:0016 ]
0017 > nil NE 0002 0003
snap 2 ins 0018 pc 2 top 12 depth 0 flags 0 count 0 mcofs 0 [ 2:0004 3:0005 4:0006 5:0007 6:0010 7:0011 8:0014 9:0015 10:0016 ]
";

#[test]
fn paired_roots_and_quotients_match_the_interpreter() {
    let mut machine = Machine::new();
    let text = format!("{PRELUDE}{PAIRED}");
    let values = [
        0.0,
        -0.0,
        1.0,
        2.25,
        -3.0,
        5e-324,
        1e-310,
        2.225_073_858_507_201_4e-308,
        1e-160,
        1e155,
        f64::MAX,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NAN,
    ];
    for x in values {
        for y in values {
            check(&mut machine, &text, &[flt(x), flt(y)]);
        }
    }
}

#[test]
fn paired_operations_keep_their_operands_under_register_pressure() {
    // Eighteen sums stay live across the pairs (every exit restores them), so each operand
    // of a pair is reloaded or evicts another value; the dividends are two constants.
    let mut text = format!(
        "{PRELUDE}k K004 flt KFLT 0xc004000000000000
k K006 flt KFLT 0x3ff0000000000000
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 30 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > flt SLOAD #0 #0x1
0003 > flt SLOAD #1 #0x1
"
    );
    let mut entries = String::new();
    for k in 0..18 {
        let r = 4 + k;
        let _ = writeln!(text, "{r:04} flt ADD {:04} 0003", r - 1);
        let _ = write!(entries, "{}:{r:04} ", 2 + k);
    }
    // 0022, 0023: the dividends and divisors; 0024 the pair, 0025 its high result; then a
    // pair of roots of two of the sums.
    text += "0022 nil CARG K004 K006
0023 nil CARG 0004 0021
0024 flt FDIV2 0022 0023
0025 flt FHI 0024
0026 flt FSQRT2 0012 0005
0027 flt FHI 0026
";
    let _ = write!(entries, "20:0024 21:0025 22:0026 23:0027 ");
    let _ = writeln!(
        text,
        "snap 1 ins 0028 pc 1 top 30 depth 0 flags 0 count 0 mcofs 0 [ {entries}]
0028 > nil NE 0002 0003
snap 2 ins 0029 pc 2 top 30 depth 0 flags 0 count 0 mcofs 0 [ {entries}]"
    );
    let mut machine = Machine::new();
    for (x, y) in [
        (1.5, 0.25),
        (3.0, 3.0),
        (-8.0, 0.5),
        (0.0, 0.0),
        (1e300, -1e299),
        (2.0, f64::NAN),
    ] {
        check(&mut machine, &text, &[flt(x), flt(y)]);
    }
}

/// One compare guard of `op` on two `ty` slots: exit 1 when it fails, 2 when it holds.
fn compare_trace(op: &str, ty: &str) -> String {
    format!(
        "{PRELUDE}0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 2 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > {ty} SLOAD #0 #0x1
0003 > {ty} SLOAD #1 #0x1
snap 1 ins 0004 pc 1 top 2 depth 0 flags 0 count 0 mcofs 0 [ ]
0004 > nil {op} 0002 0003
snap 2 ins 0005 pc 2 top 2 depth 0 flags 0 count 0 mcofs 0 [ ]
"
    )
}

/// One compare guard of `op` of slot 0 against the constant `k` (on the left when `swap`).
fn compare_const_trace(op: &str, k: i64, swap: bool) -> String {
    let operands = if swap { "K004 0002" } else { "0002 K004" };
    format!(
        "{PRELUDE}k K004 int KINT {k}
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 1 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
snap 1 ins 0003 pc 1 top 1 depth 0 flags 0 count 0 mcofs 0 [ ]
0003 > nil {op} {operands}
snap 2 ins 0004 pc 2 top 1 depth 0 flags 0 count 0 mcofs 0 [ ]
"
    )
}

const COMPARES: [&str; 10] = [
    "LT", "GE", "LE", "GT", "ULT", "UGE", "ULE", "UGT", "EQ", "NE",
];

#[test]
fn float_compares_respect_nan_in_both_directions() {
    let mut machine = Machine::new();
    let pairs = [
        (1.0, 2.0),
        (2.0, 1.0),
        (1.0, 1.0),
        (-0.0, 0.0),
        (f64::NAN, 1.0),
        (1.0, f64::NAN),
        (f64::NAN, f64::NAN),
        (f64::NEG_INFINITY, f64::INFINITY),
    ];
    for op in COMPARES {
        let text = compare_trace(op, "flt");
        for (a, b) in pairs {
            check(&mut machine, &text, &[flt(a), flt(b)]);
        }
    }
}

#[test]
fn int_compares_with_registers_and_constants() {
    let mut machine = Machine::new();
    let pairs = [(1, 2), (2, 1), (5, 5), (-3, 4), (4, -3), (0, 0)];
    for op in COMPARES {
        let text = compare_trace(op, "int");
        for (a, b) in pairs {
            check(&mut machine, &text, &[int(a), int(b)]);
        }
        for (k, swap) in [(0, false), (7, false), (-2, true), (100_000, true)] {
            let text = compare_const_trace(op, k, swap);
            for a in [-5, 0, 7, 100_000] {
                check(&mut machine, &text, &[int(a)]);
            }
        }
    }
}

/// Every int operation with Python semantics; the results in slots 4 and up.
const INT_OPS: &str = "k K004 int KINT 3
k K006 i64 KI64 2
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 32 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 > int SLOAD #1 #0x1
0004 int BAND 0002 0003
0005 int BOR 0002 0003
0006 int BXOR 0002 0003
0007 int BNOT 0002
0008 int MIN 0002 0003
0009 int MAX 0002 0003
0010 i64 CONV 0003 int.i64
0011 i64 CONV 0002 int.i64
0012 i64 BSHL 0011 K006
0013 i64 BSAR 0011 0010
0014 i64 MUL 0011 0010
snap 1 ins 0015 pc 1 top 32 depth 0 flags 0 count 0 mcofs 0 [ 4:0004 5:0005 6:0006 7:0007 8:0008 9:0009 ]
0015 > int MULOV 0002 K004
snap 2 ins 0016 pc 2 top 32 depth 0 flags 0 count 0 mcofs 0 [ 4:0004 5:0005 6:0006 7:0007 8:0008 9:0009 10:0015 ]
0016 > int NEG 0002
0017 > int ABS 0002
0018 > int CONV 0012 i64.int
0019 > int CONV 0014 i64.int
snap 3 ins 0020 pc 3 top 32 depth 0 flags 0 count 0 mcofs 0 [ 4:0004 5:0005 6:0006 7:0007 8:0008 9:0009 10:0015 11:0016 12:0017 13:0018 14:0019 ]
0020 > int PSAR 0002 0010
0021 > int PSAR 0002 K006
snap 4 ins 0022 pc 4 top 32 depth 0 flags 0 count 0 mcofs 0 [ 4:0004 5:0005 6:0006 7:0007 8:0008 9:0009 10:0015 11:0016 12:0017 13:0018 14:0019 15:0020 16:0021 ]
0022 > int PSHL 0002 0010
0023 > int PSHL 0002 K006
snap 5 ins 0024 pc 5 top 32 depth 0 flags 0 count 0 mcofs 0 [ 4:0004 5:0005 6:0006 7:0007 8:0008 9:0009 10:0015 11:0016 12:0017 13:0018 14:0019 15:0020 16:0021 17:0022 18:0023 ]
0024 > int MULOV 0002 0003
snap 6 ins 0025 pc 6 top 32 depth 0 flags 0 count 0 mcofs 0 [ 4:0004 5:0005 6:0006 7:0007 8:0008 9:0009 10:0015 11:0016 12:0017 13:0018 14:0019 15:0020 16:0021 17:0022 18:0023 19:0024 ]
0025 > int FLOORDIV 0002 0003
0026 > int MOD 0002 0003
snap 7 ins 0027 pc 7 top 32 depth 0 flags 0 count 0 mcofs 0 [ 4:0004 5:0005 6:0006 7:0007 8:0008 9:0009 10:0015 11:0016 12:0017 13:0018 14:0019 15:0020 16:0021 17:0022 18:0023 19:0024 20:0025 21:0026 ]
";

#[test]
fn int_operations_follow_python() {
    let mut machine = Machine::new();
    let text = format!("{PRELUDE}{INT_OPS}");
    let pairs = [
        (7, 2),
        (-7, 2),
        (7, -2),
        (-7, -2),
        (6, 3),
        (0, 5),
        (5, 0),
        (13, 70),
        (0, 70),
        (-13, 70),
        (3, -1),
        (Value::INT_MIN, -1),
        (Value::INT_MAX, 2),
        (1 << 40, 1 << 10),
        (-(1 << 45), 1),
    ];
    for (a, b) in pairs {
        check(&mut machine, &text, &[int(a), int(b)]);
    }
}

#[test]
fn raw_variable_shifts_mask_counts_modulo_64() {
    let mut machine = Machine::new();
    for op in ["BSHL", "BSHR", "BSAR"] {
        // Retain the low bits so even a logical right shift of a negative input can
        // always be observed as a small int in the exit snapshot.
        let text = format!(
            "{PRELUDE}k K004 i64 KI64 65535
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 3 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 > int SLOAD #1 #0x1
0004 i64 CONV 0002 int.i64
0005 i64 CONV 0003 int.i64
0006 i64 {op} 0004 0005
0007 i64 BAND 0006 K004
0008 > int CONV 0007 i64.int
snap 1 ins 0009 pc 1 top 3 depth 0 flags 0 count 0 mcofs 0 [ 2:0008 ]
"
        );
        for count in [-1, 0, 1, 63, 64, 65] {
            assert_eq!(check(&mut machine, &text, &[int(-37), int(count)]), 1);
        }
    }
}

/// Wide (`i64`) arithmetic (jit-ir.md §2.1): products, floor division, modulo and Python
/// shifts on raw 64-bit values, each guarded, narrowed back to ints for the final snapshot.
const WIDE_OPS: &str = "k K004 i64 KI64 3
k K006 i64 KI64 -1
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 16 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 > int SLOAD #1 #0x1
0004 i64 CONV 0002 int.i64
0005 i64 CONV 0003 int.i64
0006 > i64 MULOV 0004 0005
snap 1 ins 0007 pc 1 top 16 depth 0 flags 0 count 0 mcofs 0 [ ]
0007 > i64 MULOV 0006 0006
snap 2 ins 0008 pc 2 top 16 depth 0 flags 0 count 0 mcofs 0 [ ]
0008 > i64 FLOORDIV 0007 0005
0009 > i64 MOD 0007 0005
snap 3 ins 0010 pc 3 top 16 depth 0 flags 0 count 0 mcofs 0 [ ]
0010 > i64 PSAR 0007 0005
snap 4 ins 0011 pc 4 top 16 depth 0 flags 0 count 0 mcofs 0 [ ]
0011 > i64 PSHL 0004 0005
snap 5 ins 0012 pc 5 top 16 depth 0 flags 0 count 0 mcofs 0 [ ]
0012 > i64 MULOV 0004 K004
0013 > i64 FLOORDIV 0004 K006
0014 > i64 MOD 0004 K006
snap 6 ins 0015 pc 6 top 16 depth 0 flags 0 count 0 mcofs 0 [ ]
0015 > int CONV 0008 i64.int
0016 > int CONV 0009 i64.int
0017 > int CONV 0010 i64.int
0018 > int CONV 0011 i64.int
0019 > int CONV 0012 i64.int
0020 > int CONV 0013 i64.int
0021 > int CONV 0014 i64.int
snap 7 ins 0022 pc 7 top 16 depth 0 flags 0 count 0 mcofs 0 [ 4:0015 5:0016 6:0017 7:0018 8:0019 9:0020 10:0021 ]
";

/// Floor division and modulo by constant divisors: no zero check, and a positive divisor fixes
/// the quotient and the remainder of a negative dividend without branches; ints and wide ints.
const CONST_DIV: &str = "k K004 int KINT 97
k K006 int KINT -7
k K008 i64 KI64 3
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 16 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 > int FLOORDIV 0002 K004
0004 > int MOD 0002 K004
0005 > int FLOORDIV 0002 K006
0006 > int MOD 0002 K006
0007 i64 CONV 0002 int.i64
0008 > i64 FLOORDIV 0007 K008
0009 > i64 MOD 0007 K008
0010 > int CONV 0008 i64.int
0011 > int CONV 0009 i64.int
snap 1 ins 0012 pc 1 top 16 depth 0 flags 0 count 0 mcofs 0 [ 4:0003 5:0004 6:0005 7:0006 8:0010 9:0011 ]
";

#[test]
fn constant_divisors_follow_python() {
    let mut machine = Machine::new();
    let text = format!("{PRELUDE}{CONST_DIV}");
    for a in [
        0,
        1,
        96,
        97,
        98,
        -1,
        -96,
        -97,
        -98,
        -1000,
        Value::INT_MAX,
        Value::INT_MIN,
    ] {
        assert_eq!(check(&mut machine, &text, &[int(a)]), 1, "{a}");
    }
}

/// `i64::MIN` (`-1 << 63`) divided by the int in slot 0: exits for `-1` before the division.
const WIDE_MIN: &str = "k K004 i64 KI64 -1
k K006 i64 KI64 63
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 16 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 i64 CONV 0002 int.i64
0004 > i64 PSHL K004 K006
snap 1 ins 0005 pc 1 top 16 depth 0 flags 0 count 0 mcofs 0 [ ]
0005 > i64 FLOORDIV 0004 0003
0006 > i64 MOD 0004 0003
snap 2 ins 0007 pc 2 top 16 depth 0 flags 0 count 0 mcofs 0 [ ]
0007 > i64 PSAR 0005 K006
0008 > int CONV 0006 i64.int
0009 > int CONV 0007 i64.int
snap 3 ins 0010 pc 3 top 16 depth 0 flags 0 count 0 mcofs 0 [ 4:0008 5:0009 ]
";

#[test]
fn wide_int_operations_follow_python() {
    let mut machine = Machine::new();
    let text = format!("{PRELUDE}{WIDE_OPS}");
    let pairs = [
        (7, 2),
        (-7, 2),
        (7, -2),
        (-7, -3),
        (5, 0),
        (1 << 20, 1 << 10),
        (-(1 << 20), 5),
        (3, 40),
        (3, 70),
        (-3, 62),
        (-1, 63),
        (-1, 64),
        (0, 64),
        (0, 1000),
        (1, 63),
        (1 << 30, 3),
        (Value::INT_MAX, 2),
        (Value::INT_MIN, -1),
    ];
    for (a, b) in pairs {
        check(&mut machine, &text, &[int(a), int(b)]);
    }
    let text = format!("{PRELUDE}{WIDE_MIN}");
    for b in [-1, 1, 2, -2, 3, -7, 1 << 40] {
        check(&mut machine, &text, &[int(b)]);
    }
}

/// `UNBOX` of each kind (int with and without bools, float, bool) and `BOX` back.
const BOXING: &str = "0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 16 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 val SLOAD #0 #0
0003 val SLOAD #1 #0
0004 val SLOAD #2 #0
0005 val SLOAD #3 #0
0006 > int UNBOX 0002 #0
0007 > int UNBOX 0003 #1
0008 > flt UNBOX 0004 #0
0009 > bool UNBOX 0005 #0
0010 > bool SLOAD #3 #0x1
0011 > int SLOAD #3 #0x11
0012 val BOX 0006
0013 val BOX 0007
0014 val BOX 0008
0015 val BOX 0009
snap 1 ins 0016 pc 1 top 16 depth 0 flags 0 count 0 mcofs 0 [ 8:0012 9:0013 10:0014 11:0015 12:0006 13:0008 14:0010 15:0011 ]
";

#[test]
fn boxing_and_tag_checks() {
    let mut machine = Machine::new();
    let text = format!("{PRELUDE}{BOXING}");
    let (t, f) = (Value::TRUE.to_bits(), Value::FALSE.to_bits());
    let frames = [
        [int(5), int(-6), flt(2.5), t],
        [int(Value::INT_MIN), t, flt(-0.0), f],
        [int(Value::INT_MAX), f, flt(f64::NAN), t],
        // Each guard failing in turn.
        [flt(1.0), int(1), flt(1.0), t],
        [int(1), flt(1.0), flt(1.0), t],
        [int(1), int(1), int(1), t],
        [int(1), int(1), flt(1.0), int(1)],
        [int(1), int(1), flt(1.0), Value::NONE.to_bits()],
    ];
    for frame in frames {
        check(&mut machine, &text, &frame);
    }
}

#[test]
fn loads_and_stores_through_raw_memory() {
    let mut machine = Machine::new();
    // A word array standing in for an object: [0] raw counter, [1] a Value, [2] list.len.
    let mut words: Box<[u64; 4]> = Box::new([5, int(9), 3, 0]);
    let addr = words.as_mut_ptr().addr() as u64;
    let text = format!(
        "{PRELUDE}k K004 ptr KPTR {addr:#x}
k K006 i64 KI64 1
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 8 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 i64 XLOAD K004 #3
0004 > int CONV 0003 i64.int
0005 > int ADDOV 0004 0002
0006 i64 CONV 0005 int.i64
0007 nil XSTORE K004 0006
0008 ptr AREF K004 K006
0009 > int ALOAD 0008
0010 > int ADDOV 0009 0002
0011 nil ASTORE 0008 0010
0012 val ALOAD 0008
0013 i64 FLOAD K004 list.len
0014 > int CONV 0013 i64.int
snap 1 ins 0015 pc 1 top 8 depth 0 flags 0 count 0 mcofs 0 [ 1:0005 2:0012 3:0014 4:0009 ]
"
    );
    let ir = jit::ir::parse::parse(&text).unwrap_or_else(|error| panic!("{error}"));
    for slot0 in [int(4), int(-100), flt(1.0)] {
        let initial = [5, int(9), 3, 0];
        let memory: Vec<(u64, u64)> = initial
            .iter()
            .enumerate()
            .map(|(i, word)| (addr + 8 * i as u64, *word))
            .collect();
        let (expected, env) = interpret(&ir, &[slot0], &memory);
        *words = initial;
        let (exitno, slots) = machine.run(&ir, &[slot0]);
        assert_eq!(exitno, expected.snapno);
        for slot in &expected.slots {
            assert_eq!(slots[slot.slot as usize], slot.bits, "slot {}", slot.slot);
        }
        for (i, word) in words.iter().enumerate() {
            let want = env.words.get(&(addr + 8 * i as u64)).copied().unwrap_or(0);
            assert_eq!(*word, want, "word {i}");
        }
    }
}

/// Frame-slot loads and stores through `ADD BASE, k` (inlined frames' header words and heap
/// frames' slots): the address fuses into the memory operand of the load, the store and a
/// compare, and the values match the interpreter's.
#[test]
fn loads_through_base_offsets_fuse_the_offset() {
    let mut machine = Machine::new();
    let seven = int(7);
    let seven_bits = seven.cast_signed();
    let text = format!(
        "{PRELUDE}k K004 i64 KI64 8
k K006 i64 KI64 16
k K008 i64 KI64 {seven_bits}
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 4 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 ptr ADD 0000 K004
0003 i64 XLOAD 0002 #3
0004 ptr ADD 0000 K006
0005 nil XSTORE 0004 0003
0006 i64 XLOAD 0002 #3
0007 > nil EQ 0006 K008
0008 val XLOAD 0004 #0x13
snap 1 ins 0009 pc 1 top 4 depth 0 flags 0 count 0 mcofs 0 [ 3:0008 ]
"
    );
    assert_eq!(check(&mut machine, &text, &[int(5), seven, 0, 0]), 1);
    assert_eq!(check(&mut machine, &text, &[int(5), int(8), 0, 0]), 0);
}

/// `a[i] += x` with fourteen other values live across it: the store's value register must
/// not evict the address's base (chaos's `pixels[...] += 1` under register pressure).
#[test]
fn a_store_under_pressure_keeps_its_address() {
    let mut machine = Machine::new();
    let mut words: Box<[u64; 3]> = Box::new([int(1), int(2), int(3)]);
    let addr = words.as_mut_ptr().addr() as u64;
    let cell: Box<u64> = Box::new(addr);
    let cell_addr = core::ptr::from_ref::<u64>(&cell).addr() as u64;
    let mut text = format!(
        "{PRELUDE}k K004 ptr KPTR {cell_addr:#x}
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 32 depth 0 flags 0 count 0 mcofs 0 [ ]
"
    );
    let mut live = String::new();
    for slot in 0..14 {
        writeln!(text, "{:04} > int SLOAD #{slot} #0x1", 2 + slot).unwrap();
        write!(live, "{}:{:04} ", 16 + slot, 2 + slot).unwrap();
    }
    writeln!(
        text,
        "0016 > int SLOAD #14 #0x1
0017 i64 CONV 0016 int.i64
0018 ptr XLOAD K004 #3
0019 ptr AREF 0018 0017
0020 val ALOAD 0019
snap 1 ins 0021 pc 1 top 32 depth 0 flags 0 count 0 mcofs 0 [ ]
0021 > int UNBOX 0020 #0
0022 > int ADDOV 0021 0002
0023 nil ASTORE 0019 0022
snap 2 ins 0024 pc 2 top 32 depth 0 flags 0 count 0 mcofs 0 [ {live}30:0022 ]"
    )
    .unwrap();
    let ir = jit::ir::parse::parse(&text).unwrap_or_else(|error| panic!("{error}\n{text}"));
    for index in 0..3 {
        let initial = [int(1), int(2), int(3)];
        let mut frame: Vec<u64> = (0..14).map(|k| int(100 + k)).collect();
        frame.push(int(index));
        let memory: Vec<(u64, u64)> = initial
            .iter()
            .enumerate()
            .map(|(i, word)| (addr + 8 * i as u64, *word))
            .chain([(cell_addr, addr)])
            .collect();
        let (expected, env) = interpret(&ir, &frame, &memory);
        *words = initial;
        let (exitno, slots) = machine.run(&ir, &frame);
        assert_eq!(exitno, expected.snapno, "index {index}");
        for slot in &expected.slots {
            assert_eq!(slots[slot.slot as usize], slot.bits, "slot {}", slot.slot);
        }
        for (i, word) in words.iter().enumerate() {
            let want = env.words.get(&(addr + 8 * i as u64)).copied().unwrap_or(0);
            assert_eq!(*word, want, "word {i} for index {index}");
        }
    }
}

#[test]
fn jit_on_runs_a_real_loop_end_to_end() {
    // Debug builds of the recorder and assembler need more than a test thread's stack.
    std::thread::Builder::new()
        .stack_size(64 << 20)
        .spawn(real_loop_end_to_end)
        .expect("test thread")
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
}

/// The body of [`jit_on_runs_a_real_loop_end_to_end`].
fn real_loop_end_to_end() {
    let config = VmConfig {
        jit: true,
        jit_hotloop: 7,
        hash_seed: Some(0),
        native_stack_bytes: 16 << 20,
        stack_bytes: 1 << 20,
        ..VmConfig::default()
    };
    let mut interpreter = start(config);
    let vm = interpreter.main_context_mut();
    assert!(jit::install(vm));
    let globals = run_source(
        vm,
        "\
def total(n):
    s = 0
    i = 0
    while i < n:
        s += i * 3
        i += 1
    return s
",
    );
    let total = lookup(vm, globals, "total");
    for n in [10, 100, 10_000, 0, 5] {
        let argument = Value::int(n).expect("int");
        let result = call::call_python(vm, total, &[argument], Value::NONE)
            .unwrap_or_else(|_| panic!("total({n}): {:?}", vm.rt.take_exception()));
        assert_eq!(result.as_int(), 3 * n * (n - 1) / 2, "total({n})");
    }
    // SAFETY: the interpreter outlives this use.
    let stats = unsafe { Engine::of(vm) }.expect("an engine").stats();
    assert!(stats.installed >= 1, "{stats:?}");
    assert!(stats.entries >= 1, "{stats:?}");
}

#[test]
fn wide_loops_grow_side_traces_from_wide_exits() {
    // Debug builds of the recorder and assembler need more than a test thread's stack.
    std::thread::Builder::new()
        .stack_size(64 << 20)
        .spawn(wide_side_traces)
        .expect("test thread")
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
}

/// The body of [`wide_loops_grow_side_traces_from_wide_exits`]: `s` starts as a big int, so it
/// is a wide int (`i64` PHI) in every exit snapshot of the loop; the `i % 3` guard's exit grows
/// a side trace whose head boxes it (the unsink call), and fast exit blocks box it while it
/// fits the immediates (past `2**46` they leave it to the handler's big int).
fn wide_side_traces() {
    let config = VmConfig {
        jit: true,
        jit_hotloop: 7,
        hash_seed: Some(0),
        native_stack_bytes: 16 << 20,
        stack_bytes: 1 << 20,
        ..VmConfig::default()
    };
    let mut interpreter = start(config);
    let vm = interpreter.main_context_mut();
    assert!(jit::install(vm));
    let globals = run_source(
        vm,
        "\
def wsum(n, big):
    start = 2**50 if big else 2**46 - 10**6
    s = start
    i = 0
    while i < n:
        if i % 3 == 0:
            s += i * 5
        else:
            s += 1
        i += 1
    return s - start
",
    );
    let wsum = lookup(vm, globals, "wsum");
    for (n, big) in [
        (10, true),
        (3000, true),
        (3000, false),
        (0, true),
        (200_000, false),
    ] {
        let arguments = [Value::int(n).expect("int"), Value::from_bool(big)];
        let result = call::call_python(vm, wsum, &arguments, Value::NONE)
            .unwrap_or_else(|_| panic!("wsum({n}): {:?}", vm.rt.take_exception()));
        let expected: i64 = (0..n).map(|i| if i % 3 == 0 { i * 5 } else { 1 }).sum();
        assert_eq!(result.as_int(), expected, "wsum({n}, {big})");
    }
    // SAFETY: the interpreter outlives this use.
    let stats = unsafe { Engine::of(vm) }.expect("an engine").stats();
    assert!(
        stats.installed >= 2,
        "a side trace of a wide exit: {stats:?}"
    );
}

/// A fast exit block's five-byte `jmp rel32` is retargeted to the side trace, relative to
/// the end of the jump, in both directions.
#[test]
fn fast_tail_patch_jumps_to_the_side_trace() {
    let forward = x64::patch_fast_tail(0x1000, 0x2000).expect("in range");
    assert_eq!(forward[0], 0xe9);
    assert_eq!(
        i32::from_le_bytes(forward[1..].try_into().expect("4 bytes")),
        0xffb
    );
    let backward = x64::patch_fast_tail(0x2000, 0x1000).expect("in range");
    assert_eq!(
        i32::from_le_bytes(backward[1..].try_into().expect("4 bytes")),
        -0x1005
    );
    assert!(matches!(
        x64::patch_fast_tail(0, 1 << 40),
        Err(AsmError::BranchRange)
    ));
}
