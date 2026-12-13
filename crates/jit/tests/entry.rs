//! The JIT runtime end to end (docs/contracts/jit.md §10): a hand-assembled trace for the
//! inner loop of a small function is installed at its loop header, entered from both drivers
//! through the `JLOOP` anchor, leaves through its exit stub with a synthetic snapshot, and is
//! unpatched by a flush; step re-entry, `--deopt-stress`, `--cache-stats`, `--jit-stress` and
//! `sys.settrace` keep every result.
#![cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]

use abi::{Op, Value};
use jit::Engine;
use jit::engine::MAX_RETIRES;
use jit::ir::sunk::SunkTarget;
use jit::trace::{
    BoxType, ExitKind, ExitSnapshot, Loc, Placed, RestoreEntry, SunkKind, SunkRecord, SunkWrite,
    TraceSpec,
};
use objects::dict::{self, Dict};
use objects::tuple::{self, Tuple};
use objects::{Gc, Name, descr, intern};
use vm::code::Code;
use vm::function::Function;
use vm::jit_api::{AnchorKind, JLOOP, JitEngine, patch_anchor, unpatch_anchor};
use vm::state::Baseline;
use vm::{Driver, Interpreter, Quicken, VmConfig, VmThread, call, coro, function};

/// `f`'s loop header is word 4 (`IADDVV r1, r1, r2`), entered by the back edge
/// `BR_CMP_VV r2, r0, LT -> 4` at word 6; `RETURN r1` is word 8. Slots: r0 `n`, r1 `s`,
/// r2 `i`.
const SOURCE: &str = "\
def f(n):
    s = 0
    i = 0
    while i < n:
        s += i
        i += 1
    return s

def tracer(frame, event, arg):
    return None
";

/// The loop header of `f`.
const HEADER: u32 = 4;
/// The instruction after `f`'s loop (`RETURN r1`).
const AFTER_LOOP: u32 = 8;

/// Offset of exit stub 0 in [`loop_trace`]'s code.
#[cfg(target_arch = "aarch64")]
const EXIT_STUBS: usize = 64;
/// Offset of exit stub 0 in [`loop_trace`]'s code.
#[cfg(target_arch = "x86_64")]
const EXIT_STUBS: usize = 0x26;

/// A small, deterministic configuration with the JIT on and hot counters that never trip, so
/// the recorder never starts and only the hand-installed trace runs.
fn config(driver: Driver) -> VmConfig {
    VmConfig {
        driver,
        jit: true,
        hot: false,
        hash_seed: Some(0),
        native_stack_bytes: 1 << 20,
        stack_bytes: 1 << 20,
        ..VmConfig::default()
    }
}

/// An interpreter with an engine, after running [`SOURCE`] as a module.
struct Fixture {
    /// The interpreter.
    interpreter: Box<Interpreter>,
    /// The module's globals.
    globals: Value,
}

impl Fixture {
    /// Starts an interpreter for `config`, registers its engine and runs [`SOURCE`].
    fn new(config: VmConfig) -> Self {
        Self::with_source(config, SOURCE)
    }

    /// Starts an interpreter for `config`, registers its engine and runs `source`.
    fn with_source(config: VmConfig, source: &str) -> Self {
        Self::build(config, source, false)
    }

    /// As [`Self::with_source`], with the builtins installed and visible to `source`.
    fn with_builtins(config: VmConfig, source: &str) -> Self {
        Self::build(config, source, true)
    }

    /// Starts an interpreter, optionally with builtins, registers its engine, runs `source`.
    fn build(config: VmConfig, source: &str, with_builtins: bool) -> Self {
        let mut interpreter =
            Interpreter::new(config).unwrap_or_else(|error| panic!("start-up: {error}"));
        let vm = interpreter.main_context_mut();
        vm::callables::install(vm).expect("callable attributes");
        coro::install(vm).expect("resumable protocols");
        vm::modules::install(vm).expect("module attributes");
        vm::class::install(vm).expect("class protocols");
        if with_builtins {
            builtins::install(vm).unwrap_or_else(|_| panic!("builtins: {}", pending(vm)));
        }
        assert!(jit::install(vm), "the configuration asks for an engine");
        let unit = vm::source::compile(
            vm,
            source.as_bytes(),
            "<jit>",
            &compiler::Options::default(),
        )
        .unwrap_or_else(|_| panic!("compile: {}", pending(vm)));
        let code = vm.load_code(&unit).expect("load");
        let globals = dict::new(&mut vm.rt).expect("globals");
        let namespace = Gc::<Dict>::downcast(globals).expect("dict");
        let key = vm.rt.name(Name::DunderName);
        let name = intern::intern_static(&mut vm.rt, "__jit_test__").expect("name");
        dict::setitem(&mut vm.rt, namespace, key, name).expect("module name");
        let builtins = if with_builtins {
            vm.builtins()
        } else {
            globals
        };
        let module = function::new(vm, code, globals, builtins).expect("module function");
        call::run_with_locals(vm, module, globals)
            .unwrap_or_else(|_| panic!("run: {}", pending(vm)));
        Self {
            interpreter,
            globals,
        }
    }

    /// The module global `name`.
    fn global(&mut self, name: &'static str) -> Value {
        let namespace = Gc::<Dict>::downcast(self.globals).expect("dict");
        let key =
            intern::intern_static(&mut self.interpreter.main_context_mut().rt, name).expect("key");
        dict::lookup(&mut self.interpreter.main_context_mut().rt, namespace, key)
            .expect("lookup")
            .expect("defined")
    }

    /// `f(n)`.
    fn f(&mut self, n: i64) -> i64 {
        self.call("f", n)
    }

    /// `name(n)` of a module function returning an int.
    fn call(&mut self, name: &'static str, n: i64) -> i64 {
        let result = self.call_value(name, n);
        assert!(result.is_int(), "{name} returns an int");
        result.as_int()
    }

    /// `name(n)` of a module function.
    fn call_value(&mut self, name: &'static str, n: i64) -> Value {
        let function = self.global(name);
        let argument = Value::int(n).expect("immediate");
        call::call_python(
            self.interpreter.main_context_mut(),
            function,
            &[argument],
            Value::NONE,
        )
        .unwrap_or_else(|_| {
            panic!(
                "{name}({n}): {}",
                pending(self.interpreter.main_context_mut())
            )
        })
    }

    /// `f`'s code object.
    fn code(&mut self) -> Gc<Code> {
        Gc::<Function>::exact(self.global("f"))
            .expect("a function")
            .code()
    }

    /// The thread's engine.
    fn engine(&mut self) -> &'static Engine {
        // SAFETY: every test keeps the interpreter (and so its engine) alive while it uses the
        // engine, and never registers another one.
        unsafe { Engine::of(self.interpreter.main_context_mut()) }.expect("an engine is registered")
    }

    /// The opcode byte at `f`'s loop header in the execution copy.
    fn header_byte(&mut self) -> u8 {
        // SAFETY: the header is an instruction of the live code object.
        unsafe { self.code().at(HEADER).read() }.op_byte()
    }

    /// Installs the hand-assembled trace of `f`'s loop and returns its id.
    fn install_loop_trace(&mut self) -> u32 {
        let code = self.code();
        assert_eq!(code.loops(), &[HEADER], "f's single loop header");
        let spec = TraceSpec {
            code,
            anchor: HEADER,
            kind: AnchorKind::Loop,
        };
        let snapshots = vec![ExitSnapshot {
            pc: AFTER_LOOP,
            kind: ExitKind::Guard,
            dict_get_miss: false,
            speculated: false,
            declined: false,
            branch: false,
            preroll: false,
            top: 3,
            frames: Vec::new(),
            entries: vec![
                RestoreEntry {
                    slot: 1,
                    ty: BoxType::Int,
                    loc: Loc::Gpr(0),
                },
                RestoreEntry {
                    slot: 2,
                    ty: BoxType::Int,
                    loc: Loc::Gpr(1),
                },
            ],
            sunk: Vec::new(),
            generators: Vec::new(),
            stores: Vec::new(),
            spill_top: 0,
            typed: Default::default(),
        }];
        let handler = jit::entry::exit_handler_address() as u64;
        self.engine()
            .install_trace(spec, &mut |reservation, id| {
                let bytes = loop_trace(id, handler);
                let buffer = reservation.buffer();
                let start = buffer.len() - bytes.len();
                buffer[start..].copy_from_slice(&bytes);
                Ok(Placed {
                    fast_exits: Default::default(),
                    start,
                    entry: start,
                    exit_stubs: EXIT_STUBS,
                    snapshots: snapshots.clone(),
                    roots: Vec::new(),
                    samples: Box::default(),
                    fused: Box::default(),
                })
            })
            .unwrap_or_else(|abort| panic!("install: {}", abort.0))
    }
}

impl Fixture {
    /// Installs a trace whose entry exits at once, resuming at its own anchor.
    fn install_exit_at_once_trace(&mut self, anchor: u32, kind: AnchorKind) -> u32 {
        let code = self.code();
        // A `Sync` exit (the state at the header is already in memory) cannot start a side
        // trace, so the engine's answer to it is retirement, not a side trace from the anchor.
        self.install_exiting_trace_at(TraceSpec { code, anchor, kind }, ExitSnapshot {
            pc: anchor,
            kind: ExitKind::Sync,
            dict_get_miss: false,
            speculated: false,
            declined: false,
            branch: false,
            preroll: false,
            top: code.framesize() as u32,
            frames: Vec::new(),
            entries: Vec::new(),
            sunk: Vec::new(),
            generators: Vec::new(),
            stores: Vec::new(),
            spill_top: 0,
            typed: Default::default(),
        })
    }

    /// Installs a trace at `f`'s loop header whose entry exits at once through `snapshot`.
    fn install_exiting_trace(&mut self, snapshot: ExitSnapshot) -> u32 {
        let spec = TraceSpec {
            code: self.code(),
            anchor: HEADER,
            kind: AnchorKind::Loop,
        };
        self.install_exiting_trace_at(spec, snapshot)
    }

    /// Installs a trace at `spec` whose entry exits at once through `snapshot`.
    fn install_exiting_trace_at(&mut self, spec: TraceSpec, snapshot: ExitSnapshot) -> u32 {
        let snapshots = vec![snapshot];
        let handler = jit::entry::exit_handler_address() as u64;
        self.engine()
            .install_trace(spec, &mut |reservation, id| {
                let (bytes, entry) = exit_at_once(id, handler);
                let buffer = reservation.buffer();
                let start = buffer.len() - bytes.len();
                buffer[start..].copy_from_slice(&bytes);
                Ok(Placed {
                    fast_exits: Default::default(),
                    start,
                    entry: start + entry,
                    exit_stubs: entry,
                    snapshots: snapshots.clone(),
                    roots: Vec::new(),
                    samples: Box::default(),
                    fused: Box::default(),
                })
            })
            .unwrap_or_else(|abort| panic!("install: {}", abort.0))
    }
}

/// The machine code of a trace that leaves through exit 0 at once (arm64): the stub block
/// alone, entered at stub 0; and the entry's offset.
#[cfg(target_arch = "aarch64")]
fn exit_at_once(id: u32, handler: u64) -> (Vec<u8>, usize) {
    let words: [u32; 6] = [
        0xf900_03fe, // common: str x30, [sp]
        0x5800_00b1, // ldr x17, literal
        0xd63f_0220, // blr x17
        id,          // trace id
        1,           // exits
        0x97ff_fffb, // stub0 (entry): bl common
    ];
    let mut bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
    bytes.extend_from_slice(&handler.to_le_bytes());
    (bytes, 20)
}

/// The machine code of a trace that leaves through exit 0 at once (x86-64): stub 0 (the
/// entry) and the common part; and the entry's offset.
#[cfg(target_arch = "x86_64")]
fn exit_at_once(id: u32, handler: u64) -> (Vec<u8>, usize) {
    let mut bytes = vec![
        0x6a, 0x00, // stub0 (entry): push 0
        0xe9, 0x00, 0x00, 0x00, 0x00, // jmp common
        0x68, // common: push trace id
    ];
    bytes.extend_from_slice(&id.to_le_bytes());
    bytes.extend_from_slice(&[0xff, 0x25, 0x00, 0x00, 0x00, 0x00]); // jmp [rip + 0]
    bytes.extend_from_slice(&handler.to_le_bytes());
    (bytes, 0)
}

/// Stack of the thread the tests with real recordings run on: debug builds of the match
/// driver, the recorder, the optimiser and the assembler nest far deeper than a test thread's
/// default 2 MiB (the `x2` command runs the interpreter on a large stack too).
const DEEP_STACK: usize = 64 << 20;

/// Runs `test` on a thread with [`DEEP_STACK`], propagating its panic.
fn deep(test: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(DEEP_STACK)
        .spawn(test)
        .expect("test thread")
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
}

/// [`config`] with hot counters on, a loop threshold of 3 and the native stack budget of
/// [`DEEP_STACK`]: real recordings, run under [`deep`].
fn recording_config(driver: Driver) -> VmConfig {
    VmConfig {
        hot: true,
        jit_hotloop: 3,
        native_stack_bytes: DEEP_STACK / 4,
        ..config(driver)
    }
}

#[test]
fn product_guard_restores_the_loop_counter_after_the_phi_shuffle() {
    deep(|| {
        // The conversion keeps i live across a call; the product's overflow
        // guards are hoisted before LOOP. Return from a body guard after
        // several back edges, where i is no longer in its preheader register.
        let source = "\
def f(n):
    i = 0
    while i < n:
        product = i * 7
        x = str(product)
        if product == 497:
            return i
        i += 1
    return -1
";
        let mut fixture = Fixture::with_builtins(recording_config(Driver::Threaded), source);
        assert_eq!(fixture.f(200), 71);
        assert!(fixture.engine().stats().entries > 0, "the loop trace ran");
    });
}

/// The pending exception as `Debug` text.
fn pending(vm: &mut VmThread) -> String {
    format!("{:?}", vm.rt.take_exception())
}

/// The machine code of `f`'s loop for trace `id` with the exit handler at `handler` (arm64):
/// unbox `s`, `i`, `n` (payload << 17), loop `s += i; i += 1` while `i < n`, then exit 0
/// with `s` in x0 and `i` in x1. 80 bytes; the literal is 8-aligned when the code starts
/// 16-aligned.
#[cfg(target_arch = "aarch64")]
fn loop_trace(id: u32, handler: u64) -> Vec<u8> {
    let words: [u32; 18] = [
        0xf940_0660, // ldr x0, [x19, #8]
        0xf940_0a61, // ldr x1, [x19, #16]
        0xf940_0262, // ldr x2, [x19]
        0xd36f_b800, // lsl x0, x0, #17
        0xd36f_b821, // lsl x1, x1, #17
        0xd36f_b842, // lsl x2, x2, #17
        0x8b01_0000, // loop: add x0, x0, x1
        0x9140_8021, // add x1, x1, #0x20, lsl #12
        0xeb02_003f, // cmp x1, x2
        0x54ff_ffab, // b.lt loop
        0x1400_0006, // b stub0
        0xf900_03fe, // common: str x30, [sp]
        0x5800_00d1, // ldr x17, literal
        0xd63f_0220, // blr x17
        id,          // trace id
        1,           // exits
        0x97ff_fffb, // stub0: bl common
        0xd503_201f, // nop (literal alignment)
    ];
    let mut bytes: Vec<u8> = words.iter().flat_map(|word| word.to_le_bytes()).collect();
    bytes.extend_from_slice(&handler.to_le_bytes());
    bytes
}

/// The machine code of `f`'s loop for trace `id` with the exit handler at `handler`
/// (x86-64): as the arm64 version with `s` in rax and `i` in rcx. 64 bytes.
#[cfg(target_arch = "x86_64")]
fn loop_trace(id: u32, handler: u64) -> Vec<u8> {
    let mut bytes = vec![
        0x48, 0x8b, 0x43, 0x08, // mov rax, [rbx + 8]
        0x48, 0x8b, 0x4b, 0x10, // mov rcx, [rbx + 16]
        0x48, 0x8b, 0x13, // mov rdx, [rbx]
        0x48, 0xc1, 0xe0, 0x11, // shl rax, 17
        0x48, 0xc1, 0xe1, 0x11, // shl rcx, 17
        0x48, 0xc1, 0xe2, 0x11, // shl rdx, 17
        0x48, 0x01, 0xc8, // loop: add rax, rcx
        0x48, 0x81, 0xc1, 0x00, 0x00, 0x02, 0x00, // add rcx, 0x20000
        0x48, 0x39, 0xd1, // cmp rcx, rdx
        0x7c, 0xf1, // jl loop
        0x6a, 0x00, // stub0: push 0
        0xe9, 0x00, 0x00, 0x00, 0x00, // jmp common
        0x68, // common: push trace id
    ];
    bytes.extend_from_slice(&id.to_le_bytes());
    bytes.extend_from_slice(&[0xff, 0x25, 0x00, 0x00, 0x00, 0x00]); // jmp [rip + 0]
    bytes.extend_from_slice(&handler.to_le_bytes());
    bytes
}

/// `sum(range(n))`.
const fn expected(n: i64) -> i64 {
    if n <= 0 { 0 } else { n * (n - 1) / 2 }
}

#[test]
fn jit_is_off_by_default() {
    let mut interpreter = Interpreter::new(VmConfig::default()).expect("start-up");
    let vm = interpreter.main_context_mut();
    assert!(!jit::install(vm));
    assert!(vm.jit_engine_ptr().is_none());
}

/// A baseline activation still has the interpreter link after returning from a generic run.
#[test]
fn baseline_reads_latin1_after_a_generic_run() {
    for driver in [Driver::Threaded, Driver::Match] {
        let mut fixture = Fixture::with_source(
            VmConfig {
                jit: false,
                hot: true,
                baseline: Baseline::Always,
                ..config(driver)
            },
            "\
def f(text):
    global marker
    marker = 7
    return text[1]
",
        );
        let f = fixture.global("f");
        let code = Gc::<Function>::exact(f).expect("function").code();
        {
            let vm = fixture.interpreter.main_context_mut();
            let argument = intern::intern_static(&mut vm.rt, "abc").expect("string");
            for _ in 0..2 {
                let result = call::call_python(vm, f, &[argument], Value::NONE)
                    .unwrap_or_else(|_| panic!("f('abc'): {}", pending(vm)));
                let text = Gc::<objects::string::Str>::exact(result).expect("character");
                assert_eq!(text.to_string(), "b");
            }
        }
        let tier = fixture.engine().baseline().expect("baseline engine");
        assert!(tier.is_compiled(code));
    }
}

#[test]
fn a_loop_trace_runs_and_exits_on_both_drivers() {
    for driver in [Driver::Threaded, Driver::Match] {
        let mut fixture = Fixture::new(config(driver));
        // The first call materialises the code's execution state.
        assert_eq!(fixture.f(10), 45);
        let id = fixture.install_loop_trace();
        assert_eq!(fixture.header_byte(), JLOOP);
        assert_eq!(fixture.engine().trace_at(fixture.code(), HEADER), Some(id));
        for n in [10, 100, 0, 1, 2, 1000] {
            assert_eq!(fixture.f(n), expected(n), "f({n}) on {driver:?}");
        }
        // `f(0)` never reaches the loop; every other call enters once and exits once.
        let stats = fixture.engine().stats();
        assert_eq!((stats.installed, stats.entries, stats.exits), (1, 5, 5));
        let trace = fixture.engine().trace(id).expect("installed");
        assert_eq!((trace.exits(0), trace.entries.get()), (5, 5));
        drop(trace);

        let engine = fixture.engine();
        engine.flush(fixture.interpreter.main_context_mut());
        assert_ne!(
            fixture.header_byte(),
            JLOOP,
            "the flush unpatched the anchor"
        );
        assert!(engine.trace(id).is_none());
        assert_eq!(engine.trace_at(fixture.code(), HEADER), None);
        assert_eq!(engine.mcode_used(), 0);
        assert_eq!(fixture.f(100), 4950);
        assert_eq!(engine.stats().entries, 5, "no entry after the flush");
        let next_id = fixture.install_loop_trace();
        assert_eq!(next_id, id + 1);
        assert!(engine.trace(id).is_none(), "old id cannot resolve in the new generation");
        assert_eq!(engine.trace(next_id).unwrap().id, next_id);
    }
}

#[test]
fn cached_saved_byte_tracks_rewrites_and_flushes() {
    let mut fixture = Fixture::new(config(Driver::Threaded));
    assert_eq!(fixture.f(3), 3);
    let at = fixture.code().at(HEADER);
    let original = fixture.header_byte();
    fixture.install_loop_trace();
    let engine = fixture.engine();
    assert_eq!(engine.saved_byte(at), Some(original));
    // Change the saved byte without executing it, exactly as a quickening rewrite does.
    let new = Op::RETURN as u8;
    assert!(engine.set_saved_byte(at, new));
    assert_eq!(engine.saved_byte(at), Some(new));
    assert_eq!(fixture.header_byte(), JLOOP);
    engine.flush(fixture.interpreter.main_context_mut());
    assert_eq!(fixture.header_byte(), new);
    assert_eq!(engine.saved_byte(at), None);
}

#[test]
fn step_reentry_runs_the_saved_instruction() {
    for driver in [Driver::Threaded, Driver::Match] {
        let mut fixture = Fixture::new(VmConfig {
            step_reenter: true,
            ..config(driver)
        });
        assert_eq!(fixture.f(3), 3);
        fixture.install_loop_trace();
        for n in [10, 57] {
            assert_eq!(fixture.f(n), expected(n));
        }
        assert_eq!(fixture.engine().stats().entries, 0);
    }
}

#[test]
fn deopt_stress_and_cache_stats_keep_results() {
    for driver in [Driver::Threaded, Driver::Match] {
        let mut fixture = Fixture::new(VmConfig {
            quicken: Quicken::DeoptStress,
            ..config(driver)
        });
        assert_eq!(fixture.f(3), 3);
        fixture.install_loop_trace();
        for n in 1..=24 {
            assert_eq!(fixture.f(n), expected(n), "f({n}) under --deopt-stress");
        }
        let stats = fixture.engine().stats();
        assert!(stats.entries <= 24 && stats.entries == stats.exits);

        let mut fixture = Fixture::new(VmConfig {
            cache_stats: true,
            ..config(driver)
        });
        assert_eq!(fixture.f(3), 3);
        fixture.install_loop_trace();
        for n in 1..=8 {
            assert_eq!(fixture.f(n), expected(n), "f({n}) under --cache-stats");
        }
        assert_eq!(fixture.engine().stats().entries, 8);
    }
}

#[test]
fn jit_stress_declines_entries_at_random() {
    let mut fixture = Fixture::new(VmConfig {
        jit_stress: true,
        ..config(Driver::Threaded)
    });
    assert_eq!(fixture.f(3), 3);
    fixture.install_loop_trace();
    for n in 1..=40 {
        assert_eq!(fixture.f(n), expected(n));
    }
    // Every arrival at the header asks the engine again: a declined arrival runs one
    // iteration in the interpreter and the next back edge comes back to the anchor. Each call
    // enters at most once (the trace runs the loop to its end).
    let stats = fixture.engine().stats();
    assert!(
        stats.entries <= 40 && stats.entries + stats.declined >= 40,
        "{stats:?}"
    );
    assert!(stats.entries > 0 && stats.declined > 0, "{stats:?}");
    assert_eq!(stats.entries, stats.exits);
    // Every exit of a stressed engine is hot at once; each side-trace start that aborts (the
    // exit resumes at `RETURN`, which leaves the frame) counts the exit from zero again.
    assert!(stats.hot_exits >= 1, "{stats:?}");
}

#[test]
fn tracing_inhibits_entries_until_it_stops() {
    let mut fixture = Fixture::new(config(Driver::Threaded));
    assert_eq!(fixture.f(3), 3);
    fixture.install_loop_trace();
    assert_eq!(fixture.f(10), 45);
    assert_eq!(fixture.engine().stats().entries, 1);

    let def = vm::trace::SYS_METHODS
        .iter()
        .find(|def| def.name == "settrace")
        .expect("sys.settrace");
    let settrace = descr::new_native_function(
        &mut fixture.interpreter.main_context_mut().rt,
        def,
        Value::NONE,
    )
    .expect("settrace function");
    let tracer = fixture.global("tracer");
    call::call_value(
        fixture.interpreter.main_context_mut(),
        settrace,
        &[tracer],
        Value::NONE,
    )
    .unwrap_or_else(|_| {
        panic!(
            "settrace: {}",
            pending(fixture.interpreter.main_context_mut())
        )
    });
    assert!(
        fixture
            .interpreter
            .main_context_mut()
            .jit_local
            .inhibited
            .get()
    );
    assert_eq!(fixture.f(20), expected(20));
    assert_eq!(
        fixture.engine().stats().entries,
        1,
        "no entry while tracing"
    );

    let settrace = descr::new_native_function(
        &mut fixture.interpreter.main_context_mut().rt,
        def,
        Value::NONE,
    )
    .expect("settrace function");
    call::call_value(
        fixture.interpreter.main_context_mut(),
        settrace,
        &[Value::NONE],
        Value::NONE,
    )
    .unwrap_or_else(|_| {
        panic!(
            "settrace(None): {}",
            pending(fixture.interpreter.main_context_mut())
        )
    });
    assert!(
        !fixture
            .interpreter
            .main_context_mut()
            .jit_local
            .inhibited
            .get()
    );
    assert_eq!(fixture.f(20), expected(20));
    assert_eq!(fixture.engine().stats().entries, 2);
}

#[test]
fn a_second_install_at_the_same_anchor_is_refused() {
    let mut fixture = Fixture::new(config(Driver::Threaded));
    assert_eq!(fixture.f(3), 3);
    fixture.install_loop_trace();
    let code = fixture.code();
    let spec = TraceSpec {
        code,
        anchor: HEADER,
        kind: AnchorKind::Loop,
    };
    let refused = fixture
        .engine()
        .install_trace(spec, &mut |_, _| panic!("never assembled"));
    assert!(refused.is_err());
    // A start whose assembler gives up leaves the anchor unpatched.
    fixture
        .engine()
        .flush(fixture.interpreter.main_context_mut());
    let spec = TraceSpec {
        code,
        anchor: HEADER,
        kind: AnchorKind::Loop,
    };
    let aborted = fixture
        .engine()
        .install_trace(spec, &mut |_, _| Err(jit::trace::Abort("test abort")));
    assert_eq!(aborted, Err(jit::trace::Abort("test abort")));
    assert_ne!(fixture.header_byte(), JLOOP);
    assert_eq!(fixture.f(10), 45);
}

#[test]
fn an_exit_back_to_the_anchor_makes_progress_and_retires_the_trace() {
    for driver in [Driver::Threaded, Driver::Match] {
        let mut fixture = Fixture::new(config(driver));
        assert_eq!(fixture.f(3), 3);
        let id = fixture.install_exit_at_once_trace(HEADER, AnchorKind::Loop);
        // Every entry exits back to the header; the interpreter runs the header instruction
        // before the trace may be entered again, so the loop finishes.
        assert_eq!(fixture.f(30), expected(30), "on {driver:?}");
        let engine = fixture.engine();
        let limit = engine.options().hotexit();
        let trace = engine.trace(id).expect("kept until a flush");
        // Retired once the exit back to the anchor was hot: unpatched, never entered again.
        assert_eq!(trace.exits(0), limit, "on {driver:?}");
        assert_eq!(trace.entries.get(), u64::from(limit));
        let stats = engine.stats();
        assert_eq!(stats.retired, 1);
        // Each exit but the last (which retired the trace) declined the next entry.
        assert_eq!(stats.declined, u64::from(limit) - 1);
        assert_ne!(
            fixture.header_byte(),
            JLOOP,
            "the retired trace was unpatched"
        );
        assert_eq!(engine.trace_at(fixture.code(), HEADER), None);
        assert_eq!(fixture.f(100), expected(100));
        assert_eq!(engine.stats().entries, u64::from(limit));
    }
}

#[test]
fn link_polls_resume_the_destination_in_its_own_frame_without_claiming_its_slot() {
    for (source_untimed, framed) in [(0, false), (1, false), (0, true), (1, true)] {
        let program = format!(
            "{SOURCE}\ndef inner(n):\n    saved = n\n    while n < 0:\n        n += 1\n    return saved\n"
        );
        let mut fixture = Fixture::with_source(config(Driver::Threaded), &program);
        assert_eq!(fixture.f(3), 3);
        assert_eq!(fixture.call("inner", -1), -1);
        let code = fixture.code();
        let inner = fixture.global("inner");
        let inner_code = Gc::<Function>::exact(inner).expect("function").code();
        let (destination, target_pc, return_pc, kind) = if framed {
            let ret = inner_code.canon().iter()
                .rposition(|ins| ins.op() == Some(Op::RETURN)).expect("return");
            (inner_code, inner_code.loops()[0], ret as u32, AnchorKind::Loop)
        } else {
            (code, AFTER_LOOP, AFTER_LOOP, AnchorKind::Stitch)
        };
        let target_snapshot = ExitSnapshot {
            pc: return_pc,
            // Guard restore uses the BASE actually seen by the target trace.
            kind: if framed { ExitKind::Guard } else { ExitKind::Sync },
            dict_get_miss: false,
            speculated: false,
            declined: false,
            branch: false,
            preroll: false,
            top: 3,
            frames: Vec::new(),
            entries: Vec::new(),
            sunk: Vec::new(),
            generators: Vec::new(),
            stores: Vec::new(),
            spill_top: 0,
            typed: Default::default(),
        };
        let target_id = fixture.install_exiting_trace_at(
            TraceSpec {
                code: destination,
                anchor: target_pc,
                kind,
            },
            target_snapshot.clone(),
        );
        let base_slot = if framed { (code.framesize() + abi::FRAME_HEADER_SLOTS) as u32 } else { 0 };
        let frames = if framed {
            vec![jit::trace::FrameRecord {
                base_slot,
                function: jit::trace::FrameCallee::Constant(inner),
                ret_pc: AFTER_LOOP,
                ret_dst: 1,
                flags: 0,
                nargs: 1,
            }]
        } else {
            Vec::new()
        };
        let mut entries = vec![RestoreEntry {
            slot: base_slot + 1,
            ty: BoxType::Value,
            loc: Loc::Const(Value::int(41).expect("immediate").to_bits()),
        }];
        if framed {
            // The restored inner parameter is live at its loop header too.
            entries.insert(0, RestoreEntry {
                slot: base_slot,
                ty: BoxType::Value,
                loc: Loc::Const(Value::int(-1).expect("immediate").to_bits()),
            });
        }
        let source_id = fixture.install_exiting_trace(ExitSnapshot {
            pc: target_pc,
            top: base_slot + 3,
            frames,
            kind: ExitKind::LinkPoll,
            entries,
            ..target_snapshot
        });
        let engine = fixture.engine();
        let source = engine.trace(source_id).expect("source trace");
        let target = engine.trace(target_id).expect("destination trace");
        source.tail.set(Some(0));
        source.link_poll_target.set(Some(target_id));
        let source_slot = source.slot.as_ref().expect("source slot");
        let target_slot = target.slot.as_ref().expect("destination slot");
        source_slot.untimed.set(source_untimed);
        target_slot.untimed.set(1);
        let function = Gc::<Function>::exact(fixture.global("f")).expect("function");
        let vm = fixture.interpreter.main_context_mut();
        vm.set_signal_hook(Some(|vm| {
            // SAFETY: the signal runs at the restored destination in its live frame.
            unsafe {
                assert!(matches!(vm.rt.th.pc.read().op_byte(), vm::jit_api::JSTITCH | JLOOP));
                let sum = vm.rt.th.base.add(1);
                assert_eq!(
                    sum.read(),
                    Value::int(41).expect("restored before the poll")
                );
                sum.write(Value::int(42).expect("immediate"));
            }
            Ok(())
        }));
        let base = vm::frame::push_entry(vm, function, &[Value::int(3).expect("immediate")])
            .expect("frame");
        vm.rt.th.request_poll(abi::Thread::POLL_SIGNAL);
        // SAFETY: ENTER's two local slots are initialized, and the frame's header and
        // argument were set by push_entry. The starting pc is the loop header of `f`.
        let word = unsafe {
            base.add(1).write(Value::UNBOUND);
            base.add(2).write(Value::UNBOUND);
            vm::frame::run_nested(vm, vm::frame::Start::At(code.at(HEADER)), base)
        };
        assert_eq!(Value::from_bits(word), Value::int(42).expect("poll ran"));
        assert_eq!(source.all_entries(), 1);
        assert_eq!(source_slot.untimed.get(), 0);
        assert_eq!(source.exits(0), 0);
        assert_eq!(target.exits(0), 1, "native continuation ran");
        assert_eq!(target.all_entries(), 0, "the link is not a new entry");
        assert_eq!(
            target_slot.untimed.get(),
            1,
            "the link did not claim a slot"
        );
    }
}

#[test]
fn a_stalled_stitch_waits_for_fresh_continuation_heat() {
    let mut fixture = Fixture::with_source(
        config(Driver::Threaded),
        "def g(n): return n\ndef f(n): return g(n) + 1\n",
    );
    assert_eq!(fixture.f(5), 6); // Materialize f's bytecode before patching its continuation.
    let code = fixture.code();
    let (call, cont) = (3, 5);
    assert_eq!(code.canon()[call as usize].op(), Some(Op::CALL));
    assert_eq!(code.canon()[cont as usize].op(), Some(Op::ADDVK));
    fixture.install_exit_at_once_trace(cont, AnchorKind::Stitch);
    let engine = fixture.engine();
    for _ in 0..engine.options().hotexit() {
        assert_eq!(fixture.f(5), 6);
    }
    assert_eq!(engine.stats().retired, 1);
    engine.move_stitch(code, call, cont);
    let starts = engine.stats().starts;
    for _ in 1..jit::engine::STITCH_RETRY_ARRIVALS {
        assert_eq!(fixture.f(5), 6);
    }
    assert_eq!(engine.stats().starts, starts);
    assert_eq!(fixture.f(5), 6);
    assert_eq!(engine.stats().starts, starts + 1);
}

#[test]
fn an_anchor_that_keeps_retiring_traces_is_blacklisted() {
    let mut fixture = Fixture::new(config(Driver::Threaded));
    assert_eq!(fixture.f(3), 3);
    let code = fixture.code();
    let pc = code.at(HEADER);
    let mut rounds = 0;
    while !fixture.engine().is_blacklisted(pc) {
        rounds += 1;
        assert!(
            rounds <= 20,
            "blacklisted after the penalty passed its maximum"
        );
        fixture.install_exit_at_once_trace(HEADER, AnchorKind::Loop);
        assert_eq!(fixture.f(40), expected(40));
    }
    assert_eq!(rounds, u32::from(MAX_RETIRES));
    assert_eq!(fixture.engine().stats().blacklisted, 1);
}

/// Loops whose values leave the trace's types: `s` overflows the immediate int range into a
/// big int, `x` turns from int into float half way.
const TYPE_CHANGES: &str = "\
def overflow(n):
    s = 2 ** 46 - 50
    i = 0
    while i < n:
        s += 1
        i += 1
    return s - 2 ** 46

def flips(n):
    x = 0
    i = 0
    while i < n:
        if i == 100:
            x = 0.5
        x += 1
        i += 1
    return x
";

#[test]
fn real_traces_whose_types_change_finish_with_the_right_values() {
    deep(real_traces_whose_types_change);
}

/// The body of [`real_traces_whose_types_change_finish_with_the_right_values`].
fn real_traces_whose_types_change() {
    for driver in [Driver::Threaded, Driver::Match] {
        let mut fixture = Fixture::with_source(recording_config(driver), TYPE_CHANGES);
        assert_eq!(fixture.call("overflow", 1000), 950, "on {driver:?}");
        assert_eq!(fixture.call("overflow", 10), -40, "on {driver:?}");
        assert_eq!(
            fixture.call_value("flips", 1000),
            Value::from_f64(900.5),
            "on {driver:?}"
        );
        assert_eq!(fixture.call("flips", 50), 50, "on {driver:?}");
        assert_eq!(fixture.call("overflow", 2000), 1950, "on {driver:?}");
    }
}

#[test]
fn exits_materialise_sunk_objects() {
    for driver in [Driver::Threaded, Driver::Match] {
        let mut fixture = Fixture::new(config(driver));
        assert_eq!(fixture.f(3), 3);
        // The exit returns from `f` (`RETURN r1`) with slot 1 = a tuple the trace "sank":
        // `(5, 2.5)`, and slot 2 = a list `[True]`.
        fixture.install_exiting_trace(ExitSnapshot {
            pc: AFTER_LOOP,
            kind: ExitKind::Guard,
            dict_get_miss: false,
            speculated: false,
            declined: false,
            branch: false,
            preroll: false,
            top: 3,
            frames: Vec::new(),
            entries: vec![
                RestoreEntry {
                    slot: 1,
                    ty: BoxType::Value,
                    loc: Loc::Sunk(0),
                },
                RestoreEntry {
                    slot: 2,
                    ty: BoxType::Value,
                    loc: Loc::Sunk(1),
                },
            ],
            sunk: vec![
                SunkRecord {
                    kind: SunkKind::Tuple(2),
                    stores: vec![
                        SunkWrite {
                            target: SunkTarget::Item(1),
                            ty: Some(BoxType::Float),
                            loc: Loc::Const(2.5_f64.to_bits()),
                        },
                        SunkWrite {
                            target: SunkTarget::Item(0),
                            ty: Some(BoxType::Int),
                            loc: Loc::Const(5 << 17),
                        },
                    ],
                },
                SunkRecord {
                    kind: SunkKind::List(1),
                    stores: vec![SunkWrite {
                        target: SunkTarget::Item(0),
                        ty: Some(BoxType::Bool),
                        loc: Loc::Const(1),
                    }],
                },
            ],
            generators: Vec::new(),
            stores: Vec::new(),
            spill_top: 0,
            typed: Default::default(),
        });
        let result = fixture.call_value("f", 10);
        let tuple = Gc::<Tuple>::exact(result).expect("f returned the sunk tuple");
        assert_eq!(tuple::len(tuple), 2);
        assert_eq!(tuple::item(tuple, 0), Value::int(5).expect("int"));
        assert_eq!(tuple::item(tuple, 1), Value::from_f64(2.5));
        assert_eq!(fixture.engine().stats().exits, 1);
    }
}

/// Recordings meeting code that has never run (its first instruction is still the lazy byte)
/// and native code calling back into Python (a nested activation, which aborts the
/// recording).
const NESTED: &str = "\
def l0(x):
    return x + 1
def l1(x):
    return x + 1
def l2(x):
    return x + 1
def l3(x):
    return x + 1
def l4(x):
    return x + 1
def l5(x):
    return x + 1
def l6(x):
    return x + 1
def l7(x):
    return x + 1
def l8(x):
    return x + 1
def l9(x):
    return x + 1
LATE = [l0, l1, l2, l3, l4, l5, l6, l7, l8, l9]

def first_calls(n):
    s = 0
    i = 0
    while i < n:
        s += LATE[i % 10](i)
        i += 1
    return s

def key(x):
    return -x

def callbacks(n):
    s = 0
    i = 0
    while i < n:
        s += sorted([3, 1, 2], key=key)[0]
        i += 1
    return s
";

#[test]
fn recordings_survive_first_executions_and_nested_activations() {
    deep(recordings_survive);
}

/// The body of [`recordings_survive_first_executions_and_nested_activations`].
fn recordings_survive() {
    for driver in [Driver::Threaded, Driver::Match] {
        let mut fixture = Fixture::with_builtins(recording_config(driver), NESTED);
        assert_eq!(
            fixture.call("first_calls", 50),
            50 * 51 / 2,
            "on {driver:?}"
        );
        assert_eq!(fixture.call("first_calls", 7), 28, "on {driver:?}");
        assert_eq!(fixture.call("callbacks", 40), 120, "on {driver:?}");
        assert_eq!(fixture.call("callbacks", 3), 9, "on {driver:?}");
        // The engine started loop recordings (function entries only count their trips).
        let stats = fixture.engine().stats();
        assert!(stats.starts >= 2, "{stats:?}");
    }
}

/// `enum._simple_enum`'s member loop: a `for name, obj in cls.__dict__.items()` row loop whose
/// body calls small predicates, so continuation (stitch) traces close at the loop header.
const SORT_MEMBERS: &str = "\
def is_dunder(name):
    return len(name) > 4 and name[:2] == name[-2:] == '__'

def is_sunder(name):
    return len(name) > 2 and name[0] == name[-1] == '_' and name[1] != '_'

def is_descriptor(obj):
    return hasattr(obj, '__get__') or hasattr(obj, '__set__')

class Flags:
    NOFLAG = 0
    ASCII = A = 256
    IGNORECASE = I = 2
    LOCALE = L = 4
    UNICODE = U = 32
    MULTILINE = M = 8
    DOTALL = S = 16
    VERBOSE = X = 64
    DEBUG = 128

def sort_members(n):
    total = 0
    for _ in range(n):
        members = {}
        other = {}
        for name, obj in Flags.__dict__.items():
            if name in ('__dict__', '__weakref__'):
                continue
            if is_dunder(name) or is_sunder(name) or is_descriptor(obj):
                other[name] = obj
            else:
                members[name] = obj
        total += 1000 * len(members) + len(other)
    return total
";

#[test]
fn row_loops_over_dict_items_keep_their_unpacked_rows() {
    deep(row_loops_over_dict_items);
}

/// The body of [`row_loops_over_dict_items_keep_their_unpacked_rows`]: on the 16:59 build a
/// stitch trace ended the `ITER_NEXT` of the item iterator with a bare `container_next` call
/// (the row's `UNPACK` lost), so the loop reran its previous name; the results drifted.
fn row_loops_over_dict_items() {
    for driver in [Driver::Threaded, Driver::Match] {
        let mut fixture = Fixture::with_builtins(recording_config(driver), SORT_MEMBERS);
        // 16 members and 4 other names (`__module__`, `__firstlineno__`,
        // `__static_attributes__`, `__doc__`; CPython 3.14 agrees) per pass.
        assert_eq!(fixture.call("sort_members", 1), 16_004, "on {driver:?}");
        assert_eq!(
            fixture.call("sort_members", 300),
            300 * 16_004,
            "on {driver:?}"
        );
        assert!(
            fixture.engine().stats().installed >= 2,
            "the loop was traced"
        );
    }
}

/// A scheduler loop over three task classes in a ring (richards' `Scheduler.run`): the
/// header's first guard checks the class of `current`, so the root trace's guard and its side
/// trace's guard at the same start each reject the other classes.
const TASK_RING: &str = "\
class Task:
    def __init__(self):
        self.held = False
        self.next = None
        self.runs = 0

class A(Task):
    def run(self):
        self.runs += 1
        return self.next

class B(Task):
    def run(self):
        self.runs += 2
        return self.next

class C(Task):
    def run(self):
        self.runs += 3
        return self.next

def schedule(n):
    a = A()
    b = B()
    c = C()
    a.next = b
    b.next = c
    c.next = a
    current = a
    steps = 0
    while current is not None:
        if current.held:
            current = None
            continue
        current = current.run()
        steps += 1
        if steps >= n:
            current.held = True
    return a.runs + b.runs + c.runs
";

#[test]
fn polymorphic_headers_make_progress_without_clocks() {
    deep(polymorphic_headers);
}

/// The body of [`polymorphic_headers_make_progress_without_clocks`]: on the 19:12 debug
/// build richards spun for good without the clock. The side trace for one class exited
/// at its own start (the root's anchor) through a fast exit block, the interpreter entered
/// the root again at once, whose guard sent it back to the side trace: no instruction ran.
/// Exits at the root's anchor now always make the interpreter run it first.
fn polymorphic_headers() {
    for driver in [Driver::Threaded, Driver::Match] {
        let mut fixture = Fixture::with_builtins(recording_config(driver), TASK_RING);
        for n in [7, 3000, 301] {
            let expected: i64 = (0..n).map(|step| step % 3 + 1).sum();
            assert_eq!(
                fixture.call("schedule", n),
                expected,
                "schedule({n}) on {driver:?}"
            );
        }
        assert!(
            fixture.engine().stats().installed >= 1,
            "the scheduler loop was traced"
        );
    }
}

/// A call whose result register is assigned inside a `try` whose handler catches what the
/// (inlined) callee raises: the register must keep its value from before the call.
const RESULT_UNDER_HANDLER: &str = "\
class Stop(Exception):
    pass

def item(i):
    if i % 5 == 4:
        raise Stop
    return i

def run(n):
    total = 0
    for i in range(n):
        x = None
        try:
            x = item(i)
        except Stop:
            pass
        if x is None:
            total += 1000
        else:
            total += x
    return total
";

#[test]
fn call_results_keep_their_old_value_when_the_callee_raises() {
    deep(result_under_handler);
}

/// The body of [`call_results_keep_their_old_value_when_the_callee_raises`]: on x2-w3/w4
/// an exit inside an inlined callee left the caller's result register out of its snapshot
/// (the return writes it), so when the callee raised into the caller's handler the register
/// held a stale value instead of the `None` assigned before the call (tarfile's `next()`
/// appended a `NotImplemented` member).
fn result_under_handler() {
    for driver in [Driver::Threaded, Driver::Match] {
        let mut fixture = Fixture::with_builtins(recording_config(driver), RESULT_UNDER_HANDLER);
        for n in [3, 400, 57] {
            let expected: i64 = (0..n).map(|i| if i % 5 == 4 { 1000 } else { i }).sum();
            assert_eq!(fixture.call("run", n), expected, "run({n}) on {driver:?}");
        }
    }
}

/// A loop whose trace makes no helper call before an exit that materialises a sunk tuple,
/// entered right after a call (`deep`) whose frame published itself and returned: the exit
/// allocates under `--gc-stress`, so the collector walks the frames from `th.base`.
const STALE_FRAME: &str = "\
def deep(a, b, c, d):
    t = (a, b, c, d)
    return t[0] + t[3]

def walk(n):
    s = deep(1, 2, 3, 4)
    i = 0
    while i < n:
        t = (i, i + 1)
        if i % 9 == 4:
            s += t[0] + t[1]
        i += 1
    return s
";

#[test]
fn exits_publish_their_frame_before_they_allocate() {
    deep(stale_frame);
}

/// The body of [`exits_publish_their_frame_before_they_allocate`]: on x2-w10 an exit or a
/// side trace's head materialised sunk objects with `th.base` still naming a frame that had
/// returned (the trace had published nothing since its entry), and a collection during the
/// allocation walked its stale header words (deltablue: SIGSEGV in `report_stack`).
fn stale_frame() {
    for driver in [Driver::Threaded, Driver::Match] {
        let mut fixture = Fixture::with_source(
            VmConfig {
                gc_stress: true,
                ..recording_config(driver)
            },
            STALE_FRAME,
        );
        for n in [300, 13, 300] {
            let expected = 5
                + (0..n)
                    .filter(|i| i % 9 == 4)
                    .map(|i| 2 * i + 1)
                    .sum::<i64>();
            assert_eq!(fixture.call("walk", n), expected, "walk({n}) on {driver:?}");
        }
    }
}

/// Record an ASCII iterator's inline data loads, then call the same loop with a shared
/// prefix. Its storage guard must exit before reading the prefix descriptor as units.
#[test]
fn ascii_iteration_switches_from_inline_units_to_accumulated_prefixes() {
    deep(|| {
        let source = r"
def checksum(s):
    total = 0
    for c in s:
        total += ord(c)
    return total

def exercise(n):
    if not n:
        return checksum('x' * 128)
    pieces = ('ab', 'CD')
    s = ''
    for i in range(n):
        s += pieces[i & 1]
        if i == 65:
            old = s
    return checksum(s) + checksum(old)
";
        let mut fixture = Fixture::with_builtins(recording_config(Driver::Threaded), source);
        assert_eq!(fixture.call("exercise", 0), 120 * 128);
        assert_eq!(fixture.call("exercise", 128), 330 * (64 + 33));
    });
}

/// A `for a, b in pairs` loop: its header is the `UNPACK` that `ITER_NEXT` fuses.
const FUSED: &str = "\
def g(pairs):
    s = 0
    for a, b in pairs:
        s += a
    return s

def h(n):
    pairs = []
    i = 0
    while i < n:
        pairs.append((i, i))
        i += 1
    return g(pairs)
";

#[test]
fn fused_unpack_loops_anchor_after_their_header() {
    let mut fixture = Fixture::with_source(config(Driver::Threaded), FUSED);
    assert_eq!(fixture.call("h", 10), 45);
    let code = Gc::<Function>::exact(fixture.global("g"))
        .expect("g")
        .code();
    let header = code.loops()[0];
    assert_eq!(code.canon()[header as usize].op(), Some(Op::UNPACK));
    // The fused `ITER_NEXT` jumps past the header: the restart point carries the anchor.
    let saved = patch_anchor(code, header + 1, AnchorKind::Loop).expect("an anchor");
    assert!(patch_anchor(code, header + 2, AnchorKind::Loop).is_err());
    unpatch_anchor(code, header + 1, saved);
    assert_eq!(fixture.call("h", 10), 45);
}

/// Nested loops: the inner loop's root trace exits hot at its end; a side trace records the
/// outer loop's body and links back to the inner loop's anchor.
const NESTED_LOOPS: &str = "\
def nested(n):
    s = 0
    i = 0
    while i < n:
        j = 0
        while j < 10:
            s += j
            j += 1
        s += i
        i += 1
    return s
";

#[test]
fn hot_exits_grow_side_traces_that_link_back() {
    deep(hot_exits_grow_side_traces);
}

/// The body of [`hot_exits_grow_side_traces_that_link_back`].
fn hot_exits_grow_side_traces() {
    for driver in [Driver::Threaded, Driver::Match] {
        let mut fixture = Fixture::with_source(recording_config(driver), NESTED_LOOPS);
        for n in [200, 3, 500] {
            assert_eq!(
                fixture.call("nested", n),
                n * 45 + n * (n - 1) / 2,
                "nested({n}) on {driver:?}"
            );
        }
        let stats = fixture.engine().stats();
        assert!(stats.side_starts >= 1, "{stats:?}");
        assert!(stats.installed >= 2, "a root and a side trace: {stats:?}");
    }
}

#[test]
fn a_hot_exit_in_an_unrolled_range_hands_the_rows_to_the_inner_loop() {
    deep(|| {
        let mut fixture = Fixture::with_builtins(
            VmConfig { hot_func: u16::MAX, baseline: Baseline::Off, ..recording_config(Driver::Threaded) },
            "\
def f(n):
    acc = 0
    for i in range(25):
        for j in range(6 + ((i & 3) * n)):
            acc += i + j
    return acc
",
        );
        let expected = |n: i64| (0..25).flat_map(|i| {
            (0..6 + (i & 3) * n).map(move |j| i + j)
        }).sum::<i64>();
        for _ in 0..5 {
            assert_eq!(fixture.f(0), expected(0));
        }
        let engine = fixture.engine();
        let code = fixture.code();
        let headers = code.loops();
        let outer = *headers.iter().min().expect("outer header");
        let inner = *headers.iter().max().expect("inner header");
        let original = engine.trace_at(code, outer).expect("stable nest root");
        assert_eq!(engine.trace(original).unwrap().link_poll_target.get(), None);
        for _ in 0..70 {
            assert_eq!(fixture.f(1), expected(1));
        }
        // Every outer iteration runs the inner loop: no replacement root at the outer header
        // would do more than hand each iteration on to the standalone inner loop's trace, so
        // the header is given up and that trace's exits record the outer body back to it.
        assert_eq!(engine.trace_at(code, outer), None);
        engine.trace_at(code, inner).expect("standalone inner loop");
        assert!(engine.stats().side_starts >= 1, "{:?}", engine.stats());
    });
}

#[test]
fn an_inlined_callee_links_at_its_compiled_scan_header() {
    deep(|| {
        let mut fixture = Fixture::with_source(
            VmConfig { hot_func: u16::MAX, baseline: Baseline::Off, ..recording_config(Driver::Threaded) },
            "\
def scan(stop):
    bias = stop * 3
    text = 'xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx!'
    i = 0
    while i < stop:
        if text[i] == '!':
            return bias - i
        i += 1
    return bias + i

def run(n):
    total = 0
    i = 0
    while i < n:
        total += scan(95 + (i & 3))
        i += 1
    return total
",
        );
        // Train the mismatch loop. Even the first recorded caller iteration has
        // a long scan (not a short-trip unroll) and a traceable argument prefix.
        assert_eq!(fixture.call("scan", 96), 384);
        let scan = fixture.global("scan");
        let scan_code = Gc::<Function>::exact(scan).expect("function").code();
        let engine = fixture.engine();
        let target = engine.trace_at(scan_code, scan_code.loops()[0]).expect("callee loop");
        assert_eq!(fixture.call("run", 8), 2314);
        let outer = Gc::<Function>::exact(fixture.global("run")).expect("function").code();
        let link = engine.trace_at(outer, outer.loops()[0])
            .and_then(|id| engine.trace(id)).expect("caller root");
        assert_eq!(link.link_poll_target.get(), Some(target));
        let tail = link.snapshots.last().expect("link snapshot");
        assert_eq!(tail.kind, ExitKind::LinkPoll);
        assert_eq!(tail.frames.last().and_then(|f| f.function.code()), Some(scan_code));

        // Both exits consume the index, callee locals, and the caller's live total.
        let expected = (0..128).map(|i| {
            let n = 95 + (i & 3);
            if n > 96 { 3 * n - 96 } else { 4 * n }
        }).sum::<i64>();
        assert_eq!(fixture.call("run", 128), expected);
    });
}

/// Tuples that escape into a list: the trace allocates them (an unsunk `NEWTUPLE`), and under
/// `--gc-stress` every allocation collects with the trace's values live in registers and
/// spill slots.
const ESCAPING_TUPLES: &str = "\
def build(n):
    out = []
    i = 0
    while i < n:
        out.append((i, i + 1))
        i += 1
    s = 0
    for a, b in out:
        s += a + b
    return s
";

#[test]
fn allocations_in_traces_survive_collections() {
    deep(allocations_survive_collections);
}

/// The body of [`allocations_in_traces_survive_collections`].
fn allocations_survive_collections() {
    for driver in [Driver::Threaded, Driver::Match] {
        let mut fixture = Fixture::with_source(
            VmConfig {
                gc_stress: true,
                ..recording_config(driver)
            },
            ESCAPING_TUPLES,
        );
        for n in [300, 7, 300] {
            assert_eq!(fixture.call("build", n), n * n, "build({n}) on {driver:?}");
        }
    }
}

/// Instances built by an inlined `__init__`: `v` escapes into a list (an unsunk `NEWOBJ`,
/// allocated inline), `w` only feeds arithmetic (sunk) and is restored by the exit of the
/// `i % 7 == 3` branch, which materialises it with its appended inline values; `[i, i]` is a
/// small list.
const INSTANCES: &str = "\
class V:
    def __init__(self, x, y):
        self.x = x
        self.y = y

def objs(n):
    out = []
    s = 0
    i = 0
    while i < n:
        v = V(i, i + 1)
        w = V(v.y, i)
        if i % 7 == 3:
            s += w.x * 2
        out.append(v)
        s += w.x + w.y + len([i, i])
        i += 1
    for v in out:
        s += v.x - v.y
    return s
";

/// What `objs(n)` returns.
fn objs(n: i64) -> i64 {
    let mut s = 0;
    for i in 0..n {
        if i % 7 == 3 {
            s += 2 * (i + 1);
        }
        s += (i + 1) + i + 2;
    }
    s - n
}

#[test]
fn instances_and_lists_in_traces_survive_collections() {
    deep(instances_survive_collections);
}

/// The body of [`instances_and_lists_in_traces_survive_collections`].
fn instances_survive_collections() {
    for driver in [Driver::Threaded, Driver::Match] {
        for (stress, verify) in [(false, false), (true, false), (false, true)] {
            let mut fixture = Fixture::with_builtins(
                VmConfig {
                    gc_stress: stress,
                    gc_verify: verify,
                    ..recording_config(driver)
                },
                INSTANCES,
            );
            for n in [300, 7, 300] {
                assert_eq!(
                    fixture.call("objs", n),
                    objs(n),
                    "objs({n}) on {driver:?}, stress {stress}, verify {verify}"
                );
            }
            let stats = fixture.engine().stats();
            assert!(stats.installed >= 1, "{stats:?}");
        }
    }
}

/// An inner loop entered from an interpreted outer loop whose body cannot be recorded (an
/// exception handler): the inner trace's loop exit stays an exit, taken through its fast exit
/// block in machine code; only the counted-hot ones reach the engine.
const FAST_EXITS: &str = "\
def fast(n):
    t = 0
    k = 0
    while k < n:
        i = 0
        while i < 20:
            t += i
            i += 1
        try:
            t += 1
        except ValueError:
            pass
        k += 1
    return t
";

#[test]
fn loop_exits_restore_in_machine_code() {
    deep(loop_exits_restore);
}

/// The body of [`loop_exits_restore_in_machine_code`].
fn loop_exits_restore() {
    for driver in [Driver::Threaded, Driver::Match] {
        let mut fixture = Fixture::with_builtins(recording_config(driver), FAST_EXITS);
        let n = 600;
        assert_eq!(fixture.call("fast", n), n * 191, "on {driver:?}");
        // Either the inner trace's loop exit stays an exit, taken in machine code (only the
        // counted-hot ones reach the engine), or a side trace runs the outer body and links
        // back: either way few exits go through the engine.
        let stats = fixture.engine().stats();
        assert!(stats.installed >= 1, "{stats:?}");
        assert!(
            stats.exits * 4 < n as u64,
            "most exits are fast or linked: {stats:?}"
        );
    }
}

/// Function-entry traces (docs/contracts/jit.md §14): a self-recursive function, one that
/// recurses without end, and a function called with ints and then floats.
const ENTRY_FUNCTIONS: &str = "\
def fib(n):
    return n if n < 2 else fib(n - 1) + fib(n - 2)

def down(n):
    return down(n + 1)

def overflow(k):
    try:
        down(0)
    except RecursionError:
        return k
    return -1

def g(x):
    return x * 2 + 1

def drive(n):
    s = 0
    for i in range(n):
        s += g(i)
    s2 = 0.0
    for i in range(n):
        s2 += g(i + 0.5)
    return s + int(s2)
";

#[test]
fn entry_traces_run_recursive_functions() {
    deep(entry_traces_recursive);
}

/// The body of [`entry_traces_run_recursive_functions`].
fn entry_traces_recursive() {
    for driver in [Driver::Threaded, Driver::Match] {
        let mut fixture = Fixture::with_builtins(
            VmConfig {
                hot_func: 4,
                ..recording_config(driver)
            },
            ENTRY_FUNCTIONS,
        );
        for (n, expected) in [(15, 610), (20, 6765), (3, 2), (18, 2584)] {
            assert_eq!(fixture.call("fib", n), expected, "fib({n}) on {driver:?}");
        }
        let stats = fixture.engine().stats();
        assert!(stats.entry_trips >= 1, "{stats:?}");
        assert!(stats.installed >= 1, "an entry trace: {stats:?}");
        assert!(stats.entries >= 1, "{stats:?}");
        // Tail exits (the `RETURN`) never grow side traces, and a side trace whose start
        // keeps exiting is unlinked: the tree stays small.
        assert!(stats.installed < 20, "no runaway side traces: {stats:?}");
        // Arguments of another type fail the entry guards; the results stay Python's.
        assert_eq!(
            fixture.call("drive", 100),
            20100,
            "drive(100) on {driver:?}"
        );
        assert_eq!(fixture.call("drive", 7), 105, "drive(7) on {driver:?}");
    }
}

#[test]
fn entry_traces_raise_recursion_error_at_the_limit() {
    deep(entry_traces_recursion_limit);
}

/// The body of [`entry_traces_raise_recursion_error_at_the_limit`]: up-recursion links
/// guard the depth; the interpreter makes the call that exceeds the limit and raises.
fn entry_traces_recursion_limit() {
    for driver in [Driver::Threaded, Driver::Match] {
        let mut fixture = Fixture::with_builtins(
            VmConfig {
                hot_func: 4,
                ..recording_config(driver)
            },
            ENTRY_FUNCTIONS,
        );
        // SAFETY: the fixture's thread is alive and nothing runs on it.
        let before = unsafe { (*fixture.interpreter.main_context_mut().thread_ptr()).depth };
        for k in 1..=3 {
            assert_eq!(
                fixture.call("overflow", k),
                k,
                "overflow({k}) on {driver:?}"
            );
        }
        // SAFETY: as above.
        let after = unsafe { (*fixture.interpreter.main_context_mut().thread_ptr()).depth };
        assert_eq!(after, before, "every frame popped on {driver:?}");
        assert_eq!(
            fixture.call("fib", 10),
            55,
            "fib(10) after the overflow on {driver:?}"
        );
    }
}

/// Calls and returns between traced functions (docs/contracts/jit.md §14.1): mutual
/// recursion, deep non-tail recursion and tree recursion. Expected values from CPython 3.14.
const LINKED_CALLS: &str = "\
def is_even(n):
    return True if n == 0 else is_odd(n - 1)

def is_odd(n):
    return False if n == 0 else is_even(n - 1)

def mutual(n):
    t = 0
    for i in range(n):
        if is_even(i % 300):
            t += 1
    return t

def depth(n):
    return 0 if n == 0 else 1 + depth(n - 1)

def deep(n):
    t = 0
    for i in range(n):
        t += depth(400 + i % 7)
    return t

def tree(n):
    return 1 if n < 2 else tree(n - 1) + tree(n - 2) + 1
";

#[test]
fn linked_calls_and_returns_keep_python_results() {
    deep(linked_calls);
}

/// The body of [`linked_calls_and_returns_keep_python_results`]: both drivers, with and
/// without `--jit-stress`, and a flush in the middle (callers linked to flushed traces).
fn linked_calls() {
    for driver in [Driver::Threaded, Driver::Match] {
        for stress in [false, true] {
            let mut fixture = Fixture::with_builtins(
                VmConfig {
                    hot_func: 4,
                    jit_stress: stress,
                    ..recording_config(driver)
                },
                LINKED_CALLS,
            );
            let at = format!("{driver:?}, stress {stress}");
            assert_eq!(fixture.call("mutual", 2000), 1000, "mutual on {at}");
            assert_eq!(fixture.call("deep", 300), 120_897, "deep on {at}");
            assert_eq!(fixture.call("tree", 18), 8361, "tree(18) on {at}");
            fixture
                .engine()
                .flush(fixture.interpreter.main_context_mut());
            assert_eq!(fixture.call("tree", 5), 15, "tree(5) after a flush on {at}");
            assert_eq!(
                fixture.call("tree", 18),
                8361,
                "tree(18) after a flush on {at}"
            );
            assert_eq!(
                fixture.call("mutual", 2000),
                1000,
                "mutual after a flush on {at}"
            );
        }
    }
}

/// `pick` is inlined into `exiting`'s loop trace, and its guard on `o % 50` exits inside it:
/// the exit writes `pick`'s frame, where the interpreter then builds the list in registers
/// above the slots live at the exit.
const FRAME_TOPS: &str = "\
def pick(o):
    if o % 50 == 49:
        return len([o, o, o, o])
    return 1

def exiting(n):
    total = 0
    for i in range(n):
        total += pick(i)
    return total
";

#[test]
fn exits_that_write_inlined_frames_raise_the_mark_to_their_tops() {
    deep(frame_tops);
}

/// The body of [`exits_that_write_inlined_frames_raise_the_mark_to_their_tops`]: an exit
/// raises the high-water mark to its snapshot's `top`, which must cover every frame it writes
/// up to the frame's top, as a frame push does, since the code running in it writes any of
/// its slots without raising the mark. Covering only the slots live at the exit pc let the
/// callee leave heap values above the mark, which no collection clears and a later frame
/// reports as stale temporaries (deltablue under `--gc-verify`, Nov 18).
fn frame_tops() {
    for driver in [Driver::Threaded, Driver::Match] {
        let mut fixture = Fixture::with_builtins(recording_config(driver), FRAME_TOPS);
        assert_eq!(
            fixture.call("exiting", 300),
            300 + 6 * 3,
            "exiting on {driver:?}"
        );
        let engine = fixture.engine();
        let mut frames = 0;
        for id in 1..=256 {
            let Some(trace) = engine.trace(id) else {
                continue;
            };
            for (exit, snapshot) in trace.snapshots.iter().enumerate() {
                for frame in &snapshot.frames {
                    frames += 1;
                    assert!(
                        snapshot.top >= frame.top(),
                        "trace {id} exit {exit}: top {} below the top {} of the frame at slot {} \
                         on {driver:?}",
                        snapshot.top,
                        frame.top(),
                        frame.base_slot
                    );
                }
            }
        }
        assert!(frames > 0, "no exit writes an inlined frame on {driver:?}");
    }
}

/// Loops reading a global and an instance attribute through dicts whose keys change between
/// iterations (a key added then removed, the read key deleted and re-added at a new entry
/// position): the keys-version guards must fail, so every iteration reads the live value.
const KEYS_VERSIONS: &str = "\
G = 1

class O:
    pass

def globals_loop(n):
    global G
    G = 1
    g = globals()
    total = 0
    i = 0
    while i < n:
        total += G
        g['tmp'] = i
        del g['tmp']
        del g['G']
        g['G'] = i + 1
        i += 1
    return total

def attribute_loop(n):
    o = O()
    o.x = 1
    d = o.__dict__
    total = 0
    i = 0
    while i < n:
        total += o.x
        d['tmp'] = i
        del d['tmp']
        del d['x']
        d['x'] = i + 1
        i += 1
    return total

def stable_loop(n):
    global G
    G = 1
    g = globals()
    total = 0
    i = 0
    while i < n:
        total += G
        g['tmp'] = i
        del g['tmp']
        i += 1
    return total
";

#[test]
fn keys_version_guards_fail_after_key_changes() {
    deep(keys_version_guards);
}

/// The body of [`keys_version_guards_fail_after_key_changes`]: dict keys versions are
/// assigned only when a cache asks (a key change leaves 0), so a guard recorded from the
/// field instead of `dict::keys_version` would pass on a changed dict.
fn keys_version_guards() {
    for driver in [Driver::Threaded, Driver::Match] {
        let mut fixture = Fixture::with_builtins(recording_config(driver), KEYS_VERSIONS);
        // 1 + (1 + 2 + … + (n - 1)): iteration i reads the value the previous one stored.
        let expected = |n: i64| 1 + n * (n - 1) / 2;
        for n in [10, 300] {
            assert_eq!(
                fixture.call("globals_loop", n),
                expected(n),
                "globals on {driver:?}"
            );
            assert_eq!(
                fixture.call("attribute_loop", n),
                expected(n),
                "attribute on {driver:?}"
            );
            assert_eq!(fixture.call("stable_loop", n), n, "stable on {driver:?}");
        }
    }
}

/// An entry trace whose tail stops at its loop's header, linked straight into that loop's
/// trace (`link_fast_tail`), whose inlined callee needs more value-stack room than the entry
/// trace itself. `probe` recurses until the value stack is full and calls `inner` from the
/// deepest handlers: an entry there must check the loop trace's room too (the root's extent
/// is widened when the tail is linked), or the loop writes the callee's frame past the stack
/// end.
const TAIL_LINK_ROOM: &str = "\
def callee(a, b):
    c = a + b
    d = c * 2
    e = d - a
    f = e + b
    g = f * 3
    h = g - c
    i = h + d
    j = i - e
    return j

def inner(n):
    t = 0
    for i in range(n):
        t += callee(i, n)
    return t

def probe(d, n):
    try:
        return probe(d + 1, n)
    except RecursionError:
        try:
            return inner(n)
        except RecursionError:
            return -1

def main(n):
    for _ in range(40):
        inner(n)
    return probe(0, n)
";

#[test]
fn tail_links_into_loop_traces_check_the_loops_room() {
    deep(tail_link_room);
}

/// The body of [`tail_links_into_loop_traces_check_the_loops_room`].
fn tail_link_room() {
    // `callee(i, n)`, and `inner(n)` summing it.
    let callee = |a: i64, b: i64| {
        let (c, d) = (a + b, (a + b) * 2);
        let (e, f) = (d - a, d - a + b);
        let (g, h) = (f * 3, f * 3 - c);
        let (i, j) = (h + d, h + d - e);
        let _ = (g, i);
        j
    };
    for driver in [Driver::Threaded, Driver::Match] {
        let mut fixture = Fixture::with_builtins(
            VmConfig {
                hot_func: 4,
                gc_verify: true,
                // A small value stack the recursion fills long before the depth limit.
                stack_bytes: 64 << 10,
                recursion_limit: 1 << 20,
                ..recording_config(driver)
            },
            TAIL_LINK_ROOM,
        );
        let n = 30;
        let expected: i64 = (0..n).map(|i| callee(i, n)).sum();
        let result = fixture.call("main", n);
        assert!(
            result == expected || result == -1,
            "main({n}) on {driver:?}: {result}, not {expected} or -1"
        );
        assert_eq!(
            fixture.call("inner", n),
            expected,
            "inner({n}) on {driver:?}"
        );
    }
}

/// A loop trace linked into by `inner`'s entry trace (its tail stops at the loop header:
/// `Link::Stop`), which bakes the loop trace's room, and only then grows a side trace (the
/// `flag` branch) that inlines `callee`, needing more room than that. `probe` recurses until
/// the value stack is full and calls `inner` from the deepest handlers: the side trace's head
/// must check its own room (jit.md §14 "Room"), or it writes `callee`'s frame past the stack
/// end.
const LINKED_SIDE_ROOM: &str = "\
def callee(a, b):
    c = a + b
    d = c * 2
    e = d - a
    f = e + b
    g = f * 3
    h = g - c
    i = h + d
    j = i - e
    return j

def inner(n, flag):
    t = 0
    for i in range(n):
        if i % 2 == 0 or not flag:
            t += i
        else:
            t += callee(i, n)
    return t

def probe(d, n):
    try:
        return probe(d + 1, n)
    except RecursionError:
        try:
            return inner(n, True)
        except RecursionError:
            return -1

def main(n):
    for _ in range(40):
        inner(n, False)
    for _ in range(40):
        inner(n, True)
    return probe(0, n)
";

#[test]
fn side_traces_of_linked_targets_check_their_room() {
    deep(linked_side_room);
}

/// The body of [`side_traces_of_linked_targets_check_their_room`].
fn linked_side_room() {
    // `callee(i, n)`, and `inner(n, True)` with it on odd `i`.
    let callee = |a: i64, b: i64| {
        let (c, d) = (a + b, (a + b) * 2);
        let (e, f) = (d - a, d - a + b);
        let (g, h) = (f * 3, f * 3 - c);
        let (i, j) = (h + d, h + d - e);
        let _ = (g, i);
        j
    };
    for driver in [Driver::Threaded, Driver::Match] {
        let mut fixture = Fixture::with_builtins(
            VmConfig {
                hot_func: 4,
                gc_verify: true,
                // A small value stack the recursion fills long before the depth limit.
                stack_bytes: 64 << 10,
                recursion_limit: 1 << 20,
                ..recording_config(driver)
            },
            LINKED_SIDE_ROOM,
        );
        let n = 30;
        let expected: i64 = (0..n)
            .map(|i| if i % 2 == 0 { i } else { callee(i, n) })
            .sum();
        let result = fixture.call("main", n);
        assert!(
            result == expected || result == -1,
            "main({n}) on {driver:?}: {result}, not {expected} or -1"
        );
    }
}

/// A tree walk whose method steps two truth tests through the interpreter (`...` is no kind
/// the recorder tests inline): its first entry trace ends at the recursive call with a stitch,
/// callers' call links jump into it, and it is retired once that call has a trace to link to.
const RETIRED_LINKS: &str = "\
class Node:
    def __init__(self, value, left, right):
        self.value = value
        self.left = left
        self.right = right
        self.hash = None
        self.a = ...
        self.b = ...

    def cal_hash(self):
        if self.hash == None:
            if self.value != None:
                self.hash = self.value
            elif self.a and self.b:
                self.left.cal_hash()
                self.right.cal_hash()
                self.hash = self.left.get_hash() + self.right.get_hash()

    def get_hash(self):
        if self.hash == None:
            return -1
        else:
            return self.hash


def make(d):
    if d > 0:
        d -= 1
        return Node(None, make(d), make(d))
    return Node(1, None, None)


def run(n):
    total = 0
    for d in range(4, n + 1, 2):
        for _ in range(2 ** (n + 4 - d)):
            tree = make(d)
            tree.cal_hash()
            total += tree.get_hash()
    return total
";

#[test]
fn links_into_a_retired_root_move_to_its_successor() {
    deep(retired_links);
}

/// The body of [`links_into_a_retired_root_move_to_its_successor`]: the traces that linked
/// into the retired entry trace continue in the root recorded at its anchor afterwards
/// instead of leaving to the interpreter at its stitch for every call (CPython 3.15 results).
fn retired_links() {
    for driver in [Driver::Threaded, Driver::Match] {
        let mut fixture = Fixture::with_builtins(
            VmConfig {
                hot_func: 4,
                ..recording_config(driver)
            },
            RETIRED_LINKS,
        );
        assert_eq!(fixture.call("run", 8), 12_288, "run(8) on {driver:?}");
        assert_eq!(fixture.call("run", 10), 65_536, "run(10) on {driver:?}");
        // (The entry trace of `cal_hash` is retired once its recursive call has a trace to
        // link to; since its `self.a and self.b` test is recorded inside the inlined frames
        // that comes in the larger run.)
        let stats = fixture.engine().stats();
        assert!(
            stats.retired > 0 && stats.links_moved > 0,
            "a retired root's links moved on {driver:?}: {stats:?}"
        );
        fixture
            .engine()
            .flush(fixture.interpreter.main_context_mut());
        assert_eq!(
            fixture.call("run", 8),
            12_288,
            "run(8) after a flush on {driver:?}"
        );
    }
}

/// A prime sieve of chained async generators, driven without an event loop: a stitch trace of
/// `sift` links into the loop trace of `sift`, which is retired while that link exists.
const SIEVE_LINKS: &str = "\
async def generate():
    i = 2
    while True:
        yield i
        i += 1


async def sift(ch, prime):
    async for i in ch:
        if i % prime != 0:
            yield i


async def primes(n):
    ch = generate()
    total = 0
    for _ in range(n):
        prime = await ch.__anext__()
        total += prime
        ch = sift(ch, prime)
    return total


def run(n):
    try:
        primes(n).send(None)
    except StopIteration as stop:
        return stop.value
";

#[test]
fn links_into_a_retired_loop_root_are_moved_or_cut() {
    deep(retired_loop_links);
}

/// The body of [`links_into_a_retired_loop_root_are_moved_or_cut`]: once the loop trace is
/// retired, the stitch trace that links into it continues in the loop's next root (the retired
/// entry becomes a jump to it) or, for a root retired for dead-end exits, leaves at the cut
/// entry, instead of running the retired tree at every pass. Which retirement rule fires
/// depends on what the recorder inlines of the generator bodies, so the test asks for either
/// outcome; the sums are CPython 3.15's.
fn retired_loop_links() {
    for driver in [Driver::Threaded, Driver::Match] {
        let mut fixture = Fixture::with_builtins(
            VmConfig {
                hot_func: 16,
                jit_hotloop: 16,
                ..recording_config(driver)
            },
            SIEVE_LINKS,
        );
        assert_eq!(fixture.call("run", 200), 111_587, "run(200) on {driver:?}");
        let stats = fixture.engine().stats();
        assert!(
            stats.retired > 0 && stats.links_moved + stats.links_cut > 0,
            "a retired loop root's links were moved or cut on {driver:?}: {stats:?}"
        );
        assert_eq!(fixture.call("run", 100), 24_133, "run(100) on {driver:?}");
        fixture
            .engine()
            .flush(fixture.interpreter.main_context_mut());
        assert_eq!(
            fixture.call("run", 200),
            111_587,
            "run(200) after a flush on {driver:?}"
        );
    }
}

/// A walk over binary trees whose method calls itself for both children and then two small
/// methods: recursion that side and continuation traces unroll, with continuation anchors in
/// the method's straight-line code. `CAL` names the method for the test.
const RECURSION_SHAPES: &str = "\
class Node:
    def __init__(self, value, left, right):
        self.value = value
        self.left = left
        self.right = right
        self.hash = None

    def cal_hash(self):
        if self.hash == None:
            if self.value != None:
                self.hash = self.value
            elif self.left and self.right:
                self.left.cal_hash()
                self.right.cal_hash()
                self.hash = self.left.get_hash() + self.right.get_hash()

    def get_hash(self):
        if self.hash == None:
            return -1
        else:
            return self.hash


CAL = Node.cal_hash


def make(d):
    if d > 0:
        d -= 1
        return Node(None, make(d), make(d))
    return Node(1, None, None)


def run(n):
    total = 0
    for d in range(4, n + 1, 2):
        for _ in range(2 ** (n + 4 - d)):
            tree = make(d)
            tree.cal_hash()
            total += tree.get_hash()
    return total
";

#[test]
fn recursion_unrolls_in_side_traces_and_through_continuations() {
    deep(recursion_shapes);
}

/// The body of [`recursion_unrolls_in_side_traces_and_through_continuations`] (ADR 0162): a
/// continuation trace of the method inlines a recursive call of it (a root stitch trace, which
/// starts without frames, has a guard inside a frame of the method), and a trace recorded
/// after a stitch trace was anchored in the method's straight-line code runs through that
/// anchor (snapshots of its root frame on both sides of it); the sums are CPython 3.15's.
fn recursion_shapes() {
    let mut fixture = Fixture::with_builtins(
        VmConfig {
            hot_func: 4,
            ..recording_config(Driver::Threaded)
        },
        RECURSION_SHAPES,
    );
    assert_eq!(fixture.call("run", 8), 12_288);
    assert_eq!(fixture.call("run", 10), 65_536);
    let method = fixture.global("CAL");
    let code = Gc::<Function>::exact(method).expect("a function").code();
    let engine = fixture.engine();
    let installed = u32::try_from(engine.stats().installed).expect("trace count");
    // Trace ids count installs from 1 (aborted installs may skip a few).
    let traces: Vec<_> = (1..=installed + 64)
        .filter_map(|id| engine.trace(id))
        .filter(|trace| trace.code == code)
        .collect();
    let stitches: Vec<_> = traces
        .iter()
        .filter(|trace| trace.parent.is_none() && trace.kind == AnchorKind::Stitch)
        .collect();
    // (A call link's tail snapshot holds the callee's frame too: only guards inside count.)
    let unrolled = stitches.iter().any(|trace| {
        trace.snapshots.iter().enumerate().any(|(exit, snapshot)| {
            trace.tail.get() != u32::try_from(exit).ok()
                && snapshot.frames.iter().any(|frame| frame.function.constant() == Some(method))
        })
    });
    assert!(unrolled, "a continuation trace inlines the recursion");
    // A stitch trace still anchored was anchored when every later trace was recorded.
    let through = stitches
        .iter()
        .filter(|stitch| engine.trace_at(code, stitch.anchor) == Some(stitch.id))
        .any(|stitch| {
            traces.iter().any(|trace| {
                let root = |pc: &dyn Fn(u32) -> bool| {
                    trace
                        .snapshots
                        .iter()
                        .any(|snapshot| snapshot.frames.is_empty() && pc(snapshot.pc))
                };
                trace.id > stitch.id
                    && trace.tail_code.get().is_none()
                    && root(&|pc| pc < stitch.anchor)
                    && root(&|pc| pc > stitch.anchor)
            })
        });
    assert!(through, "a trace runs through a continuation anchor");
}
