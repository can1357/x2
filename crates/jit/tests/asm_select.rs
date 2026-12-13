//! `SELECT`, `FPMATH f32` and fused binary32 loads on the host's backend against the reference
//! interpreter (docs/contracts/jit-ir.md §7).
//!
//! Each test parses IR text, runs it through `ir::interp`, assembles it with the host backend
//! into a thread's machine-code area, runs it on a synthetic frame, and checks that both leave
//! through the same exit with the same restored slots. The assembled IR shows which operands
//! were fused (no register and no spill slot of their own).
#![cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use abi::Value;
use jit::Engine;
#[cfg(target_arch = "aarch64")]
use jit::asm::arm64 as backend;
#[cfg(target_arch = "x86_64")]
use jit::asm::x64 as backend;
use jit::asm::{AsmError, Input, has_reg};
use jit::ir::interp::{self, Config, Env, Exit, Outcome, Width};
use jit::ir::{CallId, IrBuf, IrOp, IrRef, REF_BIAS};
use jit::trace::{Abort, Placed, TraceSpec};
use objects::dict::{self, Dict};
use objects::{Gc, Name, intern};
use vm::code::Code;
use vm::function::Function;
use vm::jit_api::{AnchorKind, EXIT_CONTINUE, JitEngine};
use vm::{Interpreter, VmConfig, VmThread, call, coro, function};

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
/// The thread's address for the interpreter.
const TH_ADDR: u64 = 0x20_0000;

/// The fixed constants every trace starts with.
const PRELUDE: &str = "trace 1 start 4\nk K001 none KPRI\nk K002 false KPRI\nk K003 true KPRI\n";

/// The interpreter's world: the frame at [`BASE_ADDR`] and real memory elsewhere.
struct Memory {
    words: HashMap<u64, u64>,
}

impl Env for Memory {
    fn load(&mut self, addr: u64, width: Width) -> u64 {
        if let Some(word) = self.words.get(&(addr & !7)) {
            let shift = (addr & 7) * 8;
            let bits = width.bytes() * 8;
            let mask = if bits == 64 { u64::MAX } else { (1 << bits) - 1 };
            return (word >> shift) & mask;
        }
        // SAFETY: the tests point raw loads only at live buffers they own.
        unsafe {
            match width.bytes() {
                4 => u64::from((addr as *const u32).read_unaligned()),
                _ => (addr as *const u64).read_unaligned(),
            }
        }
    }

    fn store(&mut self, addr: u64, width: Width, bits: u64) {
        let word = self.words.get_mut(&(addr & !7)).expect("interpreter-owned storage");
        let shift = (addr & 7) * 8;
        let mask = u64::MAX >> (64 - width.bytes() * 8);
        *word = (*word & !(mask << shift)) | ((bits & mask) << shift);
    }

    fn alloc(&mut self, _op: IrOp, _type_addr: u64, _count: u16) -> u64 {
        panic!("the test traces do not allocate")
    }

    fn call(&mut self, _id: CallId, _args: &[u64]) -> u64 {
        panic!("the test traces do not call")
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
    /// Exercise the exclusive-loop lowering even on AArch64 machines with LSE.
    #[cfg(target_arch = "aarch64")]
    exclusive_atomics: bool,
    /// The IR of the last installed trace, with its registers and spill slots.
    assembled: Option<IrBuf>,
    /// The instruction words of the last installed trace, up to its exit stubs.
    words: Vec<u32>,
}

impl Machine {
    fn new() -> Self {
        let config = VmConfig {
            jit: true,
            hot: false,
            hash_seed: Some(0),
            native_stack_bytes: 1 << 20,
            stack_bytes: 1 << 20,
            ..VmConfig::default()
        };
        let mut interpreter =
            Interpreter::new(config).unwrap_or_else(|error| panic!("start-up: {error}"));
        let vm = interpreter.main_context_mut();
        vm::callables::install(vm).expect("callable attributes");
        coro::install(vm).expect("resumable protocols");
        vm::modules::install(vm).expect("module attributes");
        vm::class::install(vm).expect("class protocols");
        assert!(jit::install(vm));
        let globals = run_source(vm, SOURCE);
        let namespace = Gc::<Dict>::downcast(globals).expect("dict");
        let key = intern::intern_static(&mut vm.rt, "f").expect("key");
        let f = dict::lookup(&mut vm.rt, namespace, key).expect("lookup").expect("defined");
        call::call_python(vm, f, &[Value::int(3).expect("int")], Value::NONE).expect("f(3)");
        let code = Gc::<Function>::exact(f).expect("a function").code();
        Self {
            interpreter,
            code,
            #[cfg(target_arch = "aarch64")]
            exclusive_atomics: false,
            assembled: None,
            words: Vec::new(),
        }
    }

    fn engine(&mut self) -> &'static Engine {
        // SAFETY: the machine keeps its interpreter (and engine) for the whole test.
        unsafe { Engine::of(self.interpreter.main_context_mut()) }.expect("an engine")
    }

    fn install(&mut self, ir: &IrBuf) -> Result<u32, Abort> {
        let engine = self.engine();
        engine.flush(self.interpreter.main_context_mut());
        let spec = TraceSpec { code: self.code, anchor: HEADER, kind: AnchorKind::Loop };
        let code_addr = self.code.at(0).addr() as u64;
        let mut assembled_ir = None;
        let mut words = Vec::new();
        let alloc = ir.inst_refs().any(|r| matches!(ir.op(r), jit::ir::IrOp::NEWTYPED | jit::ir::IrOp::NEWSTRJOIN)).then(|| jit::asm::AllocFast {
            heap: core::ptr::from_ref(self.interpreter.main_context_mut().rt.heap()),
            tuple_type: 0,
            list_type: 0,
            dict_type: 0,
            function_type: 0,
            dunder_name: 0,
            function_version: 0,
            function_watch: 0,
        });
        #[cfg(target_arch = "aarch64")]
        let exclusive = self.exclusive_atomics;
        let id = engine.install_trace(spec, &mut |reservation, trace_id| {
            let origin = reservation.lo().addr() as u64;
            let mut ir = ir.clone();
            let input = Input {
                calls: if alloc.is_some() { jit::helpers::table() } else { &[] },
                code_addr,
                parent: None,
                link: None,
                rebase: false,
                job_end: false,
                uprec: None,
                downrec: None,
                alloc,
                room_check: None,
                marks: false,
                samples: 0,
                vector_header: None,
            };
            #[cfg(target_arch = "aarch64")]
            let (assembled, exit_stubs) = if exclusive {
                let features = isa::arm64::CpuFeatures { lse: false, ..isa::arm64::CpuFeatures::detect() };
                let handler = jit::entry::exit_handler_address() as u64;
                let backend = backend::Arm64::new(reservation.buffer(), origin, trace_id, handler, features);
                let (assembled, backend) =
                    jit::asm::assemble(&mut ir, backend, input).map_err(|error| Abort(error.reason()))?;
                let stubs = backend.stubs();
                let start = backend.e.finish().map_err(|_| Abort("code did not fit"))?;
                (assembled, stubs - start)
            } else {
                backend::assemble_into(&mut ir, reservation.buffer(), origin, trace_id, input)
                    .map_err(|error: AsmError| Abort(error.reason()))?
            };
            #[cfg(target_arch = "x86_64")]
            let (assembled, exit_stubs) =
                backend::assemble_into(&mut ir, reservation.buffer(), origin, trace_id, input)
                    .map_err(|error: AsmError| Abort(error.reason()))?;
            let code = &reservation.buffer()[assembled.code_start..assembled.code_start + exit_stubs];
            words = code.as_chunks::<4>().0.iter().map(|&word| u32::from_le_bytes(word)).collect();
            assembled_ir = Some(ir);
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
        })?;
        self.assembled = assembled_ir;
        self.words = words;
        Ok(id)
    }

    fn run(&mut self, ir: &IrBuf, frame: &[u64]) -> (u32, Vec<u64>) {
        let id = self.install(ir).unwrap_or_else(|abort| panic!("assembly failed: {}", abort.0));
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
            (0..SLOTS).map(|slot| base.add(slot).read().to_bits()).collect()
        };
        let exits: Vec<usize> = (0..trace.snapshots.len()).filter(|&k| trace.exits(k) > 0).collect();
        assert_eq!(exits.len(), 1, "exactly one exit taken: {exits:?}");
        (exits[0] as u32, words)
    }

    /// Whether instruction `r` (as numbered in the IR text) of the last assembled trace was folded into its user.
    fn fused(&self, r: u16) -> bool {
        let ins = self.assembled.as_ref().expect("assembled").ins(IrRef(REF_BIAS + r));
        !has_reg(ins.r()) && ins.s() == 0
    }
}

/// Runs `source` as a module; its globals.
fn run_source(vm: &mut VmThread, source: &str) -> Value {
    let unit = vm::source::compile(vm, source.as_bytes(), "<jit>", &compiler::Options::default())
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

#[test]
fn inline_typed_allocations_publish_fresh_bytes_on_both_allocation_paths() {
    use vm::js_runtime::buffers::{self, ElemKind};

    let mut machine = Machine::new();
    let vm = machine.interpreter.main_context_mut();
    builtins::install(vm).expect("native standard library");
    vm::js_runtime::ensure_installed(vm).expect("JS runtime");
    let globals = Gc::<Dict>::exact(vm.state(&vm::js_runtime::JS_BUILTINS_KEY)).expect("JS globals");
    let key = intern::intern_static(&mut vm.rt, "Uint16Array").expect("constructor key");
    let ctor = dict::lookup(&mut vm.rt, globals, key).expect("lookup").expect("Uint16Array");
    let class = Gc::<objects::Type>::downcast(ctor).expect("native class");
    let spec = buffers::inline_typed_array_spec(ElemKind::U16, 3).expect("inline length");
    let text = format!("trace 1 start 0
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 obj KOBJ {:#x}
k K006 int KINT 0
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc {HEADER} top 2 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > obj NEWTYPED K004 #{spec}
0003 > int SLOAD #1 #0x1
snap 1 ins 0004 pc {HEADER} top 2 depth 0 flags 0 count 0 mcofs 0 [ 0:0002 ]
0004 > nil EQ 0003 K006
", class.as_ptr().addr());
    let ir = jit::ir::parse::parse(&text).expect("typed-array trace");

    let (_, first) = machine.run(&ir, &[Value::NONE.to_bits(), int(1)]);
    let a = Value::from_bits(first[0]);
    let (_, second) = machine.run(&ir, &[Value::NONE.to_bits(), int(1)]);
    let b = Value::from_bits(second[0]);
    let (first, second) = (buffers::typed_array(&a).expect("first view"), buffers::typed_array(&b).expect("second view"));
    assert_ne!(a, b, "the second allocation cannot reuse a reachable first view");
    assert_eq!((first.length(), second.length()), (3, 3));
    assert_eq!(second.number_at(2), Value::int(0).expect("zero"));
    let rt = &mut machine.interpreter.main_context_mut().rt;
    first.set(rt, 1, Value::int(619).expect("element")).expect("write backing");
    let buffer = first.buffer(rt, a).expect("publish backing");
    assert_eq!(first.buffer(rt, a).expect("same buffer"), buffer);
    assert_eq!(buffers::array_buffer(&buffer).expect("ArrayBuffer").byte_len(), 6);
    assert_eq!(first.number_at(1), Value::int(619).expect("element"));
    assert_eq!(second.number_at(1), Value::int(0).expect("zero"));
}

#[test]
fn inline_str_join_publishes_all_bytes_and_metadata() {
    use objects::string::{self, Str};

    let mut machine = Machine::new();
    let rt = &machine.interpreter.main_context_mut().rt;
    let class = rt.ty(objects::BuiltinType::Str);
    let bytes = b"ab\0cdef\xffz";
    let spec = string::inline_join_spec(bytes.len(), false).expect("short join");
    let low = i64::from_le_bytes(*bytes.first_chunk::<8>().expect("first word"));
    let high = bytes[8];
    let text = format!("trace 1 start 0
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 obj KOBJ {:#x}
k K006 i64 KI64 {low}
k K008 i64 KI64 {high}
k K010 int KINT 0
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc {HEADER} top 2 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > str NEWSTRJOIN K004 #{spec}
0003 ptr FREF 0002 str.join_word0
0004 nil FSTORE 0003 K006
0005 ptr FREF 0002 str.join_word1
0006 nil FSTORE 0005 K008
0007 > int SLOAD #1 #0x1
snap 1 ins 0008 pc {HEADER} top 2 depth 0 flags 0 count 0 mcofs 0 [ 0:0002 ]
0008 > nil EQ 0007 K010
", class.as_ptr().addr());
    let ir = jit::ir::parse::parse(&text).expect("short string trace");
    let (_, frame) = machine.run(&ir, &[Value::NONE.to_bits(), int(1)]);
    let joined = Gc::<Str>::exact(Value::from_bits(frame[0])).expect("joined string");
    assert_eq!(string::narrow_units(&joined), Some(&bytes[..]));
    assert_eq!(string::utf16_len(joined), bytes.len());
    assert!(!string::is_ascii(joined));
    assert!(string::cached_hash(joined).is_none());

    let class = class.as_ptr().addr();
    let bytes = b"A\0caf\xe9-0123456789abcdef";
    for (length, capacity) in [(7, 7), (8, 23), (23, 23)] {
        let spec = string::inline_join_variable_spec(length).expect("variable short join");
        let mut payload = [0; 24];
        payload[..length].copy_from_slice(&bytes[..length]);
        let [lo, mid, hi] = core::array::from_fn(|i| {
            i64::from_le_bytes(payload[i * 8..][..8].try_into().expect("eight bytes"))
        });
        let extra = if capacity == 7 {
            ""
        } else {
            "0012 ptr FREF 0005 str.join_word1\n0013 nil FSTORE 0012 K008\n\
             0014 ptr FREF 0005 str.join_word2\n0015 nil FSTORE 0014 K010\n"
        };
        let end = if capacity == 7 { 12 } else { 16 };
        let text = format!("trace 1 start 0
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 obj KOBJ {class:#x}
k K006 i64 KI64 {lo}
k K008 i64 KI64 {mid}
k K010 i64 KI64 {hi}
k K012 i64 KI64 {capacity}
k K014 u32 K32 1
k K015 int KINT 0
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc {HEADER} top 2 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #1 #0x1
0003 i64 CONV 0002 int.i64
0004 > nil ULE 0003 K012
0005 > str NEWSTRJOIN K004 #{spec}
0006 ptr FREF 0005 str.length
0007 nil FSTORE 0006 0003
0008 ptr FREF 0005 str.state
0009 nil FSTORE 0008 K014
0010 ptr FREF 0005 str.join_word0
0011 nil FSTORE 0010 K006
{extra}snap 1 ins {end:04} pc {HEADER} top 2 depth 0 flags 0 count 0 mcofs 0 [ 0:0005 ]
{end:04} > nil EQ 0002 K015
");
        let ir = jit::ir::parse::parse(&text).expect("variable short join trace");
        let (exit, frame) = machine.run(&ir, &[Value::NONE.to_bits(), int(length as i64)]);
        assert_eq!(exit, 1);
        let joined = Gc::<Str>::exact(Value::from_bits(frame[0])).expect("joined string");
        assert_eq!(string::narrow_units(&joined), Some(&bytes[..length]));
        assert_eq!(string::utf16_len(joined), length);
        assert!(!string::is_ascii(joined));

        let (exit, frame) = machine.run(&ir, &[Value::NONE.to_bits(), int(capacity + 1)]);
        assert_eq!(exit, 0, "the next size class needs the exit");
        assert_eq!(frame[0], Value::NONE.to_bits());
    }
}

fn int(n: i64) -> u64 {
    Value::int(n).expect("int").to_bits()
}

fn flt(x: f64) -> u64 {
    Value::from_f64(x).to_bits()
}

/// The interpreter's exit for `ir` on `frame`.
fn interpret(ir: &IrBuf, frame: &[u64]) -> Exit {
    let mut env = Memory {
        words: frame
            .iter()
            .enumerate()
            .map(|(slot, bits)| (BASE_ADDR + 8 * slot as u64, *bits))
            .collect(),
    };
    let config = Config { base: BASE_ADDR, th: TH_ADDR, max_iterations: 1_000_000 };
    match interp::run(ir, &mut env, &config).unwrap_or_else(|error| panic!("{error}")) {
        Outcome::Exit(exit) => exit,
        Outcome::Limit { .. } => panic!("the test trace must exit"),
    }
}

/// Assembles and runs `text` on `frame`; checks exit and slots against the interpreter.
fn check(machine: &mut Machine, text: &str, frame: &[u64]) {
    let ir = jit::ir::parse::parse(text).unwrap_or_else(|error| panic!("{error}\n{text}"));
    let expected = interpret(&ir, frame);
    let (exitno, words) = machine.run(&ir, frame);
    assert_eq!(exitno, expected.snapno, "exit for frame {frame:x?}\n{text}");
    for slot in &expected.slots {
        assert_eq!(
            words[slot.slot as usize], slot.bits,
            "slot {} for frame {frame:x?}: got {:#x}, want {:#x}\n{text}",
            slot.slot, words[slot.slot as usize], slot.bits
        );
    }
}

#[test]
fn list_presence_guards_match_the_reference_interpreter() {
    use objects::list;
    let mut machine = Machine::new();
    let rt = &mut machine.interpreter.main_context_mut().rt;
    let list = list::with_capacity(rt, 130).expect("list");
    list::resize_js(rt, list, 130).expect("holey length");
    // SAFETY: this is an in-range initialized slot of the new list.
    unsafe { list::set_item_unchecked(rt, list, 65, Value::TRUE) };
    let list_bits = list.value(rt).to_bits();

    let text = format!("{PRELUDE}k K004 int KINT 0
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc {HEADER} top 32 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > list SLOAD #0 #0x1
0003 > int SLOAD #1 #0x1
0004 i64 CONV 0003 int.i64
0005 > nil LPRESENT 0002 0004
snap 1 ins 0006 pc {HEADER} top 32 depth 0 flags 0 count 0 mcofs 0 [ ]
0006 > nil EQ 0003 K004
");
    let ir = jit::ir::parse::parse(&text).expect("a store presence guard");
    let frame = |index| [list_bits, int(index)];
    let assert_guard = |machine: &mut Machine, index, exit| {
        let args = frame(index);
        assert_eq!(interpret(&ir, &args).snapno, exit);
        assert_eq!(machine.run(&ir, &args).0, exit);
    };
    assert_guard(&mut machine, 65, 1);
    assert_guard(&mut machine, 1, 0);
    assert_guard(&mut machine, 129, 0);

    let rt = &mut machine.interpreter.main_context_mut().rt;
    for i in 0..130 {
        // SAFETY: each index is in range; there is no intervening allocation.
        unsafe { list::set_item_unchecked(rt, list, i, Value::TRUE) };
    }
    assert_guard(&mut machine, 129, 1);
    list::set_js_locked(list, true);
    assert_guard(&mut machine, 65, 0);
}

/// Execute identical atomic IR in both engines, including unsigned overflow, failed and
/// successful CAS, preservation of adjacent bytes, and an unused but effectful RMW.
#[test]
fn atomic_buffer_ops_match_the_reference_interpreter() {
    let mut machine = Machine::new();
    #[cfg(target_arch = "aarch64")]
    for exclusive in [false, true] {
        machine.exclusive_atomics = exclusive;
        if !exclusive && !isa::arm64::CpuFeatures::detect().lse {
            continue;
        }
        check_atomics(&mut machine);
    }
    #[cfg(target_arch = "x86_64")]
    check_atomics(&mut machine);
}

fn check_atomics(machine: &mut Machine) {
    for ty in ["u8", "u16", "u32", "i32"] {
        let mut storage = 0xcafe_beef_dead_f00du64;
        let addr = (&raw mut storage).addr() as u64;
        let text = format!("{PRELUDE}k K004 ptr KPTR {addr:#x}
k K006 int KINT 1
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 32 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 > int SLOAD #1 #0x1
0004 i64 CONV 0002 int.i64
0005 i64 CONV 0003 int.i64
0006 {ty} CONV 0004 i64.{ty}
0007 {ty} CONV 0005 i64.{ty}
0008 nil ATSTORE K004 0007
0009 {ty} ATLOAD K004
0010 {ty} ATADD K004 0006
0011 {ty} ATSUB K004 0006
0012 {ty} ATAND K004 0006
0013 {ty} ATOR K004 0006
0014 {ty} ATXOR K004 0006
0015 {ty} ATXCHG K004 0007
0016 nil CARG 0006 0006
0017 {ty} ATCAS K004 0016
0018 nil CARG 0007 0006
0019 {ty} ATCAS K004 0018
0020 {ty} ATADD K004 0006
0021 {ty} ATLOAD K004
0022 int CONV 0009 {ty}.int
0023 int CONV 0010 {ty}.int
0024 int CONV 0011 {ty}.int
0025 int CONV 0012 {ty}.int
0026 int CONV 0013 {ty}.int
0027 int CONV 0014 {ty}.int
0028 int CONV 0015 {ty}.int
0029 int CONV 0017 {ty}.int
0030 int CONV 0019 {ty}.int
0031 int CONV 0021 {ty}.int
snap 1 ins 0032 pc 1 top 32 depth 0 flags 0 count 0 mcofs 0 [ 8:0022 9:0023 10:0024 11:0025 12:0026 13:0027 14:0028 15:0029 16:0030 17:0031 ]
0032 > nil NE 0002 K006
");
        let ir = jit::ir::parse::parse(&text).unwrap_or_else(|error| panic!("{error}\n{text}"));
        let ir = jit::ir::parse::parse(&jit::ir::dump::dump(&ir)).expect("atomics round-trip");
        jit::ir::verify::verify(&ir, None).expect("well-typed atomic IR");
        let frame = [int(1), int(-1)];
        let mut env = Memory {
            words: HashMap::from([(addr, storage), (BASE_ADDR, frame[0]), (BASE_ADDR + 8, frame[1])]),
        };
        let config = Config { base: BASE_ADDR, th: TH_ADDR, max_iterations: 1 };
        let Outcome::Exit(expected) = interp::run(&ir, &mut env, &config).expect("interprets") else {
            panic!("must exit");
        };
        let (exit, words) = machine.run(&ir, &frame);
        assert_eq!(exit, expected.snapno, "{ty}");
        for slot in expected.slots {
            assert_eq!(words[slot.slot as usize], slot.bits, "{ty}, slot {}", slot.slot);
        }
        assert_eq!(storage, env.words[&addr], "{ty} touched a neighboring byte");
    }
}

/// Selects of every register class on fused int and float compares, on a materialized
/// `bool` and on a `bool` slot, with raw zero and constant operands; results in slots 8 and
/// up. Every compare but `0015` (also kept by the snapshot) is fused into its select.
const SELECTS: &str = "k K004 i64 KI64 0
k K006 flt KFLT 0x8000000000000000
k K008 int KINT 5
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 32 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 > int SLOAD #1 #0x1
0004 > flt SLOAD #2 #0x1
0005 > flt SLOAD #3 #0x1
0006 > bool SLOAD #4 #0x1
0007 val SLOAD #5 #0
0008 val SLOAD #6 #0
0009 bool CMPLT 0002 0003
0010 nil CARG 0004 0005
0011 flt SELECT 0009 0010
0012 bool CMPLE 0004 0005
0013 nil CARG 0002 0003
0014 int SELECT 0012 0013
0015 bool CMPEQ 0004 0005
0016 nil CARG 0007 0008
0017 val SELECT 0015 0016
0018 nil CARG 0006 0015
0019 bool SELECT 0006 0018
0020 i64 CONV 0002 int.i64
0021 bool CMPNE 0004 0005
0022 nil CARG 0020 K004
0023 i64 SELECT 0021 0022
0024 bool CMPLT 0004 K006
0025 nil CARG K006 0004
0026 flt SELECT 0024 0025
0027 bool CMPLE 0002 K008
0028 nil CARG K004 0020
0029 i64 SELECT 0027 0028
0030 bool CMPEQ 0002 0003
0031 nil CARG 0005 0004
0032 flt SELECT 0030 0031
snap 1 ins 0033 pc 1 top 32 depth 0 flags 0 count 0 mcofs 0 [ 8:0011 9:0014 10:0017 11:0019 12:0023 13:0026 14:0029 15:0015 16:0032 ]
0033 > nil NE 0002 K008
snap 2 ins 0034 pc 2 top 32 depth 0 flags 0 count 0 mcofs 0 [ 8:0011 9:0014 10:0017 11:0019 12:0023 13:0026 14:0029 15:0015 16:0032 ]
";

#[test]
fn selects_match_the_interpreter_for_every_type_and_condition() {
    let mut machine = Machine::new();
    let text = format!("{PRELUDE}{SELECTS}");
    let floats = [
        (1.0, 2.0),
        (2.0, 1.0),
        (3.5, 3.5),
        (0.0, -0.0),
        (-0.0, 0.0),
        (f64::NAN, 1.0),
        (1.0, -f64::NAN),
        (f64::NAN, f64::NAN),
        (f64::NEG_INFINITY, f64::INFINITY),
    ];
    let ints = [(1, 2), (2, 1), (-3, -3), (5, 6), (6, 5), (i64::from(i32::MIN), 7)];
    let mut fused_checked = false;
    for &(a, b) in &ints {
        for &(x, y) in &floats {
            for p in [Value::TRUE, Value::FALSE] {
                let frame = [int(a), int(b), flt(x), flt(y), p.to_bits(), int(a * 3), flt(y)];
                check(&mut machine, &text, &frame);
                if !fused_checked {
                    for r in [9, 12, 21, 24, 27, 30] {
                        assert!(machine.fused(r), "compare {r:04} fused into its select");
                    }
                    assert!(!machine.fused(15), "the snapshot keeps compare 0015");
                    fused_checked = true;
                }
            }
        }
    }
}

/// Selects with more live values than registers: the operands of each select and its
/// compare stay in their registers while the others are allocated.
fn pressure_selects(count: usize) -> String {
    let mut text = String::from(
        "0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 48 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > flt SLOAD #0 #0x1
0003 > flt SLOAD #1 #0x1
0004 > int SLOAD #2 #0x1
0005 > int SLOAD #3 #0x1
",
    );
    let mut r = 6;
    let mut slots = String::new();
    let mut prev_f = 2;
    let mut prev_i = 4;
    for k in 0..count {
        // A fresh float and int per step; every select result is live to the end.
        text += &format!("{r:04} flt ADD {prev_f:04} 0003\n{:04} int ADD {prev_i:04} 0005\n", r + 1);
        let (f, i) = (r, r + 1);
        text += &format!(
            "{:04} bool CMPLT {f:04} {prev_f:04}\n{:04} nil CARG {f:04} {prev_f:04}\n{:04} flt SELECT {:04} {:04}\n",
            r + 2,
            r + 3,
            r + 4,
            r + 2,
            r + 3
        );
        text += &format!(
            "{:04} bool CMPLE {i:04} 0005\n{:04} nil CARG {i:04} {prev_i:04}\n{:04} int SELECT {:04} {:04}\n",
            r + 5,
            r + 6,
            r + 7,
            r + 5,
            r + 6
        );
        slots += &format!(" {}:{:04} {}:{:04}", 4 + 2 * k, r + 4, 5 + 2 * k, r + 7);
        prev_f = r + 4;
        prev_i = r + 7;
        r += 8;
    }
    text += &format!("snap 1 ins {r:04} pc 1 top 48 depth 0 flags 0 count 0 mcofs 0 [{slots} ]\n");
    text += &format!("{r:04} > nil NE 0004 0005\n");
    text += &format!(
        "snap 2 ins {:04} pc 2 top 48 depth 0 flags 0 count 0 mcofs 0 [{slots} ]\n",
        r + 1
    );
    text
}

#[test]
fn selects_keep_their_operands_under_register_pressure() {
    let mut machine = Machine::new();
    let text = format!("{PRELUDE}{}", pressure_selects(20));
    for (x, y, a, b) in [(1.0, -0.5, 3, -1), (-2.0, 0.25, -7, 2), (f64::NAN, 1.0, 0, 0), (0.0, -0.0, 4, 4)] {
        check(&mut machine, &text, &[flt(x), flt(y), int(a), int(b)]);
    }
}

/// Compares of one operand pair in a row read the flags the first one set, either way
/// round (`0012` the same condition, `0015`/`0016`/`0019` swapped, `0016` materialized),
/// with a float zero on the left moved right (`0027`..`0031`); a select on a `bool` slot
/// (`0021`) writes the flags, so `0024` compares again. An unused select (`0034`) emits no
/// compare: `0037` compares (the way round of `0034`'s run) and `0040` reads its flags. The
/// int run `0041`..`0050` reads one `cmp`.
const FLAG_RUNS: &str = "k K004 flt KFLT 0x0
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 32 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > flt SLOAD #0 #0x1
0003 > flt SLOAD #1 #0x1
0004 > int SLOAD #2 #0x1
0005 > int SLOAD #3 #0x1
0006 > bool SLOAD #4 #0x1
0007 bool CMPLT 0002 0003
0008 nil CARG 0002 0003
0009 flt SELECT 0007 0008
0010 flt ADD 0009 0003
0011 nil CARG 0010 0002
0012 flt SELECT 0007 0011
0013 bool CMPLE 0003 0002
0014 nil CARG 0012 0009
0015 flt SELECT 0013 0014
0016 bool CMPEQ 0003 0002
0017 bool CMPNE 0002 0003
0018 nil CARG 0015 0012
0019 flt SELECT 0017 0018
0020 nil CARG 0019 0009
0021 flt SELECT 0006 0020
0022 bool CMPLT 0003 0002
0023 nil CARG 0021 0019
0024 flt SELECT 0022 0023
0025 bool CMPLE K004 0002
0026 nil CARG 0024 0021
0027 flt SELECT 0025 0026
0028 bool CMPLE 0002 K004
0029 bool CMPLT K004 0002
0030 nil CARG 0027 0024
0031 flt SELECT 0029 0030
0032 bool CMPLT 0002 0003
0033 nil CARG 0002 0003
0034 flt SELECT 0032 0033
0035 bool CMPLE 0003 0002
0036 nil CARG 0031 0027
0037 flt SELECT 0035 0036
0038 bool CMPEQ 0002 0003
0039 nil CARG 0037 0031
0040 flt SELECT 0038 0039
0041 bool CMPLT 0004 0005
0042 nil CARG 0004 0005
0043 int SELECT 0041 0042
0044 bool CMPLE 0005 0004
0045 nil CARG 0043 0005
0046 int SELECT 0044 0045
0047 bool CMPEQ 0004 0005
0048 bool CMPNE 0005 0004
0049 nil CARG 0046 0004
0050 int SELECT 0048 0049
snap 1 ins 0051 pc 1 top 32 depth 0 flags 0 count 0 mcofs 0 [ 8:0009 9:0012 10:0015 11:0016 12:0019 13:0024 14:0027 15:0028 16:0031 17:0037 18:0040 19:0043 20:0046 21:0047 22:0050 ]
0051 > nil NE 0004 0005
snap 2 ins 0052 pc 2 top 32 depth 0 flags 0 count 0 mcofs 0 [ 8:0009 9:0012 10:0015 11:0016 12:0019 13:0024 14:0027 15:0028 16:0031 17:0037 18:0040 19:0043 20:0046 21:0047 22:0050 ]
";

#[test]
fn compares_of_one_pair_share_the_flags() {
    let mut machine = Machine::new();
    let text = format!("{PRELUDE}{FLAG_RUNS}");
    let floats = [
        (1.0, 2.0),
        (2.0, 1.0),
        (3.5, 3.5),
        (0.0, -0.0),
        (-0.0, 0.0),
        (-1.0, 0.0),
        (f64::NAN, 1.0),
        (1.0, -f64::NAN),
        (f64::NAN, f64::NAN),
        (f64::NEG_INFINITY, f64::INFINITY),
    ];
    for &(x, y) in &floats {
        for (a, b) in [(1, 2), (2, 1), (-3, -3)] {
            for p in [Value::TRUE, Value::FALSE] {
                check(&mut machine, &text, &[flt(x), flt(y), int(a), int(b), p.to_bits()]);
            }
        }
    }
    // `fcmp` (register or `#0.0`, double): the heads `0009`, `0024`, `0027` and `0037`.
    #[cfg(target_arch = "aarch64")]
    {
        let fcmps = machine.words.iter().filter(|&&w| w & 0xffe0_fc17 == 0x1e60_2000).count();
        assert_eq!(fcmps, 4, "one fcmp per run");
    }
}

#[test]
fn float_to_uint32_and_swaps_match_the_interpreter() {
    let mut machine = Machine::new();
    let text = format!("{PRELUDE}\
k K004 i64 KI64 81985529216486895
k K006 i64 KI64 32
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 16 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > flt SLOAD #0 #0x1
0003 u32 FTOI32 0002
0004 u32 BSWAP 0003
0005 i64 CONV 0003 u32.i64
0006 u16 CONV 0005 i64.u16
0007 u16 BSWAP 0006
0008 int CONV 0004 u32.int
0009 int CONV 0007 u16.int
0010 flt BSWAP 0002
0011 i32 CONV 0005 i64.i32
0012 i32 BSWAP 0011
0013 int CONV 0012 i32.int
0014 int CONV 0003 u32.int
0015 i64 BSWAP K004
0016 i64 BSHR 0015 K006
0017 u32 CONV 0015 i64.u32
0018 u32 CONV 0016 i64.u32
0019 int CONV 0017 u32.int
0020 int CONV 0018 u32.int
snap 1 ins 0021 pc 1 top 16 depth 0 flags 0 count 0 mcofs 0 [ 4:0008 5:0009 6:0010 7:0013 8:0014 9:0019 10:0020 ]
");
    for x in [
        0.0,
        -0.0,
        f64::from(0x1020_3080) + 0.5,
        -(f64::from(0x1020_3080) + 0.5),
        f64::from(u32::MAX) + 2.5,
        -(f64::from(u32::MAX) + 2.5),
        2.0_f64.powi(63) - 1024.0,
        -2.0_f64.powi(63),
        2.0_f64.powi(64) + 4096.0,
        -(2.0_f64.powi(64) + 4096.0),
        2.0_f64.powi(83) + 2.0_f64.powi(31),
        -(2.0_f64.powi(83) + 2.0_f64.powi(31)),
        2.0_f64.powi(84),
        f64::MAX,
        -f64::MAX,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NAN,
        // A finite Number reversing to a NaN in the VM's tagged range.
        f64::from_bits(0x0001_0203_0405_fdff),
    ] {
        check(&mut machine, &text, &[flt(x)]);
    }
}

#[test]
fn relaxed_store_and_random_sequence_match_the_interpreter() {
    use vm::js_runtime::{RANDOM_BITS, RANDOM_SHIFTS};

    let mut machine = Machine::new();
    let seed = [0x1234_5678_9abc_def1, 0x0fed_cba9_8765_4321];
    let storage = seed.map(AtomicU64::new);
    let [low, high] = storage.each_ref().map(|word| word.as_ptr().addr() as u64);
    let [a, b, c] = RANDOM_SHIFTS;
    let mask = (1_u64 << RANDOM_BITS) - 1;
    let scale = (1.0 / (1_u64 << RANDOM_BITS) as f64).to_bits();
    let text = format!("{PRELUDE}\
k K004 ptr KPTR {low:#x}
k K006 ptr KPTR {high:#x}
k K008 i64 KI64 {a}
k K010 i64 KI64 {b}
k K012 i64 KI64 {c}
k K014 i64 KI64 {mask}
k K016 flt KFLT {scale:#x}
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 16 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 i64 XLOAD K004 #0x27
0003 i64 XLOAD K006 #0x27
0004 i64 BSHL 0002 K008
0005 i64 BXOR 0002 0004
0006 i64 BSHR 0005 K010
0007 i64 BXOR 0005 0006
0008 i64 BSHR 0003 K012
0009 i64 BXOR 0003 0008
0010 i64 BXOR 0007 0009
0011 nil XASTORE K004 0003
0012 nil XASTORE K006 0010
0013 i64 ADD 0003 0010
0014 i64 BAND 0013 K014
0015 flt CONV 0014 i64.flt
0016 flt MUL 0015 K016
snap 1 ins 0017 pc 1 top 16 depth 0 flags 0 count 0 mcofs 0 [ 4:0016 ]
");
    let ir = jit::ir::parse::parse(&text).unwrap_or_else(|error| panic!("{error}\n{text}"));
    jit::ir::verify::verify(&ir, None).expect("well-typed random draw");
    let mut env = Memory { words: HashMap::from([(low, seed[0]), (high, seed[1])]) };
    let config = Config { base: BASE_ADDR, th: TH_ADDR, max_iterations: 1 };
    for _ in 0..16 {
        let Outcome::Exit(expected) = interp::run(&ir, &mut env, &config).expect("interprets") else {
            panic!("must exit");
        };
        let (exit, words) = machine.run(&ir, &[]);
        assert_eq!(exit, expected.snapno);
        assert_eq!(words[4], expected.slots[0].bits);
        assert_eq!(storage[0].load(Ordering::Relaxed), env.words[&low]);
        assert_eq!(storage[1].load(Ordering::Relaxed), env.words[&high]);
    }
}


/// `FPMATH f32` and the unfused round trip of the same value through raw binary32 bits.
const ROUNDS: &str = "0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 16 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > flt SLOAD #0 #0x1
0003 flt FPMATH 0002 f32
0004 u32 F32PACK 0002
0005 flt F32UNPACK 0004
0006 i64 CONV 0004 u32.i64
snap 1 ins 0007 pc 1 top 16 depth 0 flags 0 count 0 mcofs 0 [ 4:0003 5:0005 6:0006 ]
0007 > nil EQ 0002 0002
snap 2 ins 0008 pc 2 top 16 depth 0 flags 0 count 0 mcofs 0 [ 4:0003 5:0005 6:0006 ]
";

#[test]
fn f32_rounding_matches_the_interpreter() {
    let mut machine = Machine::new();
    let text = format!("{PRELUDE}{ROUNDS}");
    let one = 1.0_f64;
    let cases = [
        f64::NAN,
        -f64::NAN,
        0.0,
        -0.0,
        // Ties: halfway between two binary32 values round to the even one.
        one + f64::powi(2.0, -24),
        one + 3.0 * f64::powi(2.0, -24),
        -(one + f64::powi(2.0, -24)),
        // Just above a tie rounds up.
        one + f64::powi(2.0, -24) + f64::powi(2.0, -50),
        // Overflow to infinity, the largest finite value, and the tie above it.
        3.5e38,
        -1e39,
        f64::from(f32::MAX),
        f64::from(f32::MAX) + f64::powi(2.0, 103),
        f64::INFINITY,
        // Subnormals and underflow to a signed zero.
        1e-40,
        -1e-46,
        f64::from(f32::from_bits(1)) / 2.0,
        f64::from(f32::from_bits(1)) * 1.5,
        0.1,
    ];
    for x in cases {
        check(&mut machine, &text, &[flt(x)]);
    }
}

/// Binary32 element loads straight into an FP register (`0003`, `0005`), next to a load
/// whose bits are also needed (`0007`, not fused).
fn f32_loads(addr: u64) -> String {
    format!(
        "k K004 ptr KPTR {addr:#x}
k K006 ptr KPTR {:#x}
k K008 ptr KPTR {:#x}
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 16 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 u32 XLOAD K004 #2
0004 flt F32UNPACK 0003
0005 u32 XLOAD K006 #2
0006 flt F32UNPACK 0005
0007 u32 XLOAD K008 #2
0008 flt F32UNPACK 0007
0009 i64 CONV 0007 u32.i64
snap 1 ins 0010 pc 1 top 16 depth 0 flags 0 count 0 mcofs 0 [ 4:0004 5:0006 6:0008 7:0009 ]
0010 > nil NE 0002 0002
snap 2 ins 0011 pc 2 top 16 depth 0 flags 0 count 0 mcofs 0 [ 4:0004 5:0006 6:0008 7:0009 ]
",
        addr + 4,
        addr + 8
    )
}

#[test]
fn fused_f32_loads_canonicalize_nans() {
    let mut machine = Machine::new();
    let patterns: [[u32; 3]; 5] = [
        // Signalling NaNs, a quiet NaN with payload, both signs.
        [0x7f80_0001, 0xffc0_1234, 0x7fbf_ffff],
        [0xff80_0001, 0x7fc0_0001, 0xffff_ffff],
        // -0, a subnormal, an infinity.
        [0x8000_0000, 0x0000_0001, 0xff80_0000],
        [0x3f80_0000, 0x4049_0fdb, 0x7f7f_ffff],
        [0x7fc0_0000, 0x8000_0001, 0x7f80_0000],
    ];
    for words in patterns {
        let buffer: Box<[u32; 4]> = Box::new([words[0], words[1], words[2], 0]);
        let addr = buffer.as_ptr().addr() as u64;
        let text = format!("{PRELUDE}{}", f32_loads(addr));
        check(&mut machine, &text, &[int(1)]);
        assert!(machine.fused(3) && machine.fused(5), "binary32 loads fused into F32UNPACK");
        assert!(!machine.fused(7), "a load with another use keeps its register");
    }
}

/// Float loads between two compares of one pair keep their flags: a binary32 load fused into
/// `F32UNPACK` (`0008`), one read through a GPR (`0010`, its bits also used) and a raw
/// binary64 load (`0011`) sit between `0006` and `0014`, which reads `0006`'s flags. Packing
/// `0003`, a load that may carry a NaN payload, canonicalizes it with `fcmp` (`0015`), so
/// `0018` compares again.
fn loads_between_compares(addr: u64) -> String {
    format!(
        "k K004 ptr KPTR {addr:#x}
k K006 ptr KPTR {:#x}
k K008 ptr KPTR {:#x}
k K010 ptr KPTR {:#x}
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 16 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > flt SLOAD #0 #0x1
0003 flt XLOAD K004 #3
0004 bool CMPLT 0003 0002
0005 nil CARG 0003 0002
0006 flt SELECT 0004 0005
0007 u32 XLOAD K006 #2
0008 flt F32UNPACK 0007
0009 u32 XLOAD K008 #2
0010 flt F32UNPACK 0009
0011 flt XLOAD K010 #3
0012 bool CMPLE 0002 0003
0013 nil CARG 0008 0010
0014 flt SELECT 0012 0013
0015 u32 F32PACK 0003
0016 bool CMPEQ 0003 0002
0017 nil CARG 0011 0006
0018 flt SELECT 0016 0017
0019 i64 CONV 0009 u32.i64
0020 i64 CONV 0015 u32.i64
snap 1 ins 0021 pc 1 top 16 depth 0 flags 0 count 0 mcofs 0 [ 4:0006 5:0014 6:0018 7:0019 8:0020 ]
0021 > nil NE 0002 0002
snap 2 ins 0022 pc 2 top 16 depth 0 flags 0 count 0 mcofs 0 [ 4:0006 5:0014 6:0018 7:0019 8:0020 ]
",
        addr + 8,
        addr + 12,
        addr + 16
    )
}

#[test]
fn float_loads_keep_the_flags_and_canonicalizing_packs_do_not() {
    let mut machine = Machine::new();
    let payload = 0x7ff0_0000_0000_0001_u64;
    let xs = [1.0_f64.to_bits(), 3.0_f64.to_bits(), (-0.0_f64).to_bits(), payload, f64::NAN.to_bits()];
    let ys = [2.0, 1.0, 0.0, f64::NAN];
    for x in xs {
        for y in ys {
            let words: Box<[u64; 3]> = Box::new([x, 0x7fc0_1234_4049_0fdb, payload | 0x8000_0000_0000_0000]);
            let addr = words.as_ptr().addr() as u64;
            let text = format!("{PRELUDE}{}", loads_between_compares(addr));
            check(&mut machine, &text, &[flt(y)]);
            assert!(machine.fused(7) && !machine.fused(9), "one binary32 load fused, one through a GPR");
            // `fcmp`: `0006`, the canonicalization in `0015`, `0018` and the guard `0021`.
            #[cfg(target_arch = "aarch64")]
            {
                let fcmps = machine.words.iter().filter(|&&w| w & 0xffe0_fc17 == 0x1e60_2000).count();
                assert_eq!(fcmps, 4, "loads keep the flags, a canonicalizing pack does not");
            }
        }
    }
}

/// Single-precision arithmetic on two binary32 values read from the frame (slots 1 and 2,
/// low halves) as `f32` (`0005`, `0006`), next to the same operations in double precision
/// rounded to binary32 (`FPMATH f32`) on the widened bits: slots 4 up hold pairs that FOLD's
/// narrowing (`f32_narrow`) takes to be equal. `0031` narrows a `flt` (`CONV flt.f32`).
const NARROWED: &str = "k K004 i64 KI64 8
k K006 i64 KI64 16
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 0 top 32 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 ptr ADD 0000 K004
0004 ptr ADD 0000 K006
0005 f32 XLOAD 0003 #0x2
0006 f32 XLOAD 0004 #0x2
0007 u32 XLOAD 0003 #0x2
0008 flt F32UNPACK 0007
0009 u32 XLOAD 0004 #0x2
0010 flt F32UNPACK 0009
0011 f32 ADD 0005 0006
0012 flt CONV 0011 f32.flt
0013 flt ADD 0008 0010
0014 flt FPMATH 0013 f32
0015 f32 SUB 0005 0006
0016 flt CONV 0015 f32.flt
0017 flt SUB 0008 0010
0018 flt FPMATH 0017 f32
0019 f32 MUL 0005 0006
0020 flt CONV 0019 f32.flt
0021 flt MUL 0008 0010
0022 flt FPMATH 0021 f32
0023 f32 DIV 0005 0006
0024 flt CONV 0023 f32.flt
0025 flt DIV 0008 0010
0026 flt FPMATH 0025 f32
0027 f32 FPMATH 0005 sqrt
0028 flt CONV 0027 f32.flt
0029 flt FPMATH 0008 sqrt
0030 flt FPMATH 0029 f32
0031 f32 CONV 0010 flt.f32
0032 f32 SUB 0031 0005
0033 flt CONV 0032 f32.flt
0034 flt SUB 0010 0008
0035 flt FPMATH 0034 f32
snap 1 ins 0036 pc 1 top 32 depth 0 flags 0 count 0 mcofs 0 [ 4:0012 5:0014 6:0016 7:0018 8:0020 9:0022 10:0024 11:0026 12:0028 13:0030 14:0033 15:0035 ]
0036 > nil NE 0002 0002
snap 2 ins 0037 pc 2 top 32 depth 0 flags 0 count 0 mcofs 0 [ 4:0012 5:0014 6:0016 7:0018 8:0020 9:0022 10:0024 11:0026 12:0028 13:0030 14:0033 15:0035 ]
";

#[test]
fn binary32_arithmetic_matches_rounded_double_arithmetic() {
    let mut machine = Machine::new();
    let text = format!("{PRELUDE}{NARROWED}");
    let ir = jit::ir::parse::parse(&text).unwrap_or_else(|error| panic!("{error}\n{text}"));
    let edges: [u32; 20] = [
        0x0000_0000, 0x8000_0000, // ±0
        0x0000_0001, 0x807f_ffff, 0x0080_0000, // subnormals, the least normal
        0x3f80_0000, 0xbf80_0000, 0x3f80_0001, // ±1, 1 + ulp
        0x7f7f_ffff, 0xff7f_ffff, 0x5f80_0000, 0x1f80_0000, // overflow and underflow
        0x4b80_0000, 0x3380_0000, // 2^24, 2^-24
        0x7f80_0000, 0xff80_0000, // ±inf
        0x7fc0_0000, 0xffc0_1234, 0x7f80_0001, 0xffbf_ffff, // quiet and signaling NaNs
    ];
    let mut pairs: Vec<(u32, u32)> = edges.iter().flat_map(|&a| edges.iter().map(move |&b| (a, b))).collect();
    // Random operands, most of them a few binades apart (sums and differences round).
    let mut state = 0x9e37_79b9_7f4a_7c15_u64;
    let mut next = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    for _ in 0..600 {
        let (x, y) = (next(), next());
        let a = x as u32;
        let b = if y & 3 == 0 {
            y as u32
        } else {
            let exponent = ((a >> 23) & 0xff) as i32 + ((y >> 8) % 24) as i32 - 12;
            (y as u32 & 0x807f_ffff) | ((exponent.clamp(0, 254) as u32) << 23)
        };
        pairs.push((a, b));
    }
    for (a, b) in pairs {
        let frame = [int(1), u64::from(a), u64::from(b)];
        let exit = interpret(&ir, &frame);
        let (exitno, words) = machine.run(&ir, &frame);
        assert_eq!(exitno, exit.snapno, "exit for {a:#010x}, {b:#010x}");
        let slot = |n: u32| exit.slots.iter().find(|s| s.slot == n).expect("restored").bits;
        for n in (4..16).step_by(2) {
            // The operands of the `f32` operation, in order (`0032` swaps them, its left one
            // widened and so quieted).
            let (left, right) = match n {
                12 => (a, a),
                14 => (b | if nan32(b) { 0x0040_0000 } else { 0 }, a),
                _ => (a, b),
            };
            // Of two NaN operands of different signs, which one's sign propagates is the
            // host's choice (jit-ir.md §2): a signaling one wins on arm64, where widening
            // quieted it in the double operation; x86-64 takes the first source, of operands
            // the backend may have swapped; the interpreter's compiled arithmetic may commute
            // too. Only the NaN is certain.
            if nan32(left) && nan32(right) && (left ^ right) >> 31 != 0 {
                let nan = |bits: u64| f64::from_bits(bits).is_nan();
                for bits in [slot(n), slot(n + 1), words[n as usize], words[n as usize + 1]] {
                    assert!(nan(bits), "slot {n} for {a:#010x}, {b:#010x}");
                }
            } else {
                for m in [n, n + 1] {
                    assert_eq!(words[m as usize], slot(m), "machine slot {m} for {a:#010x}, {b:#010x}");
                }
                assert_eq!(slot(n), slot(n + 1), "slot {n} for {a:#010x}, {b:#010x}");
            }
        }
    }
}

/// Whether the binary32 bits `x` are a NaN.
const fn nan32(x: u32) -> bool {
    x & 0x7fff_ffff > 0x7f80_0000
}
