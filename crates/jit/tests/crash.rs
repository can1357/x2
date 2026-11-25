//! What a crash report reads of the engine (`jit::crash`): a real loop trace's region, the
//! lookup of pcs in it, the exit its code heads for, its disassembly, and the unwinding of
//! trace and baseline frames to the native code that entered them.
#![cfg(any(target_arch = "aarch64", target_arch = "x86_64"))]

use core::cell::Cell;

use abi::Value;
use jit::Engine;
use jit::crash::{Caller, RegionKind, Snapshot};
use jit::target::EXIT_STUB_BYTES;
use objects::dict::{self, Dict};
use objects::{
    Gc, MethodDef, Name, NativeFn, NativeSig, PyResult, Rt, SigArg, SigEffects, SigRet, intern,
};
use vm::state::Baseline;
use vm::{Driver, Interpreter, VmConfig, VmThread, call, function};

const SOURCE: &str = "\
def f(n):
    s = 0
    i = 0
    while i < n:
        s += i * 3
        i += 1
    return s
";

/// The pending exception, as text.
fn pending(vm: &mut VmThread) -> String {
    let exception = vm.rt.take_exception();
    format!("{exception:?}")
}

/// An interpreter with the JIT on that ran `f` until its loop has a trace.
fn traced() -> Box<Interpreter> {
    let config = VmConfig {
        driver: Driver::Threaded,
        jit: true,
        hot: true,
        jit_hotloop: 3,
        hash_seed: Some(0),
        native_stack_bytes: 1 << 20,
        stack_bytes: 1 << 20,
        ..VmConfig::default()
    };
    let mut interpreter =
        Interpreter::new(config).unwrap_or_else(|error| panic!("start-up: {error}"));
    let vm = interpreter.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("builtins: {}", pending(vm)));
    assert!(jit::install(vm), "an engine");
    let unit = vm::source::compile(vm, SOURCE.as_bytes(), "<crash>", &compiler::Options::default())
        .unwrap_or_else(|_| panic!("compile: {}", pending(vm)));
    let code = vm.load_code(&unit).expect("load");
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<Dict>::downcast(globals).expect("dict");
    let key = vm.rt.name(Name::DunderName);
    let name = intern::intern_static(&mut vm.rt, "__crash__").expect("name");
    dict::setitem(&mut vm.rt, namespace, key, name).expect("module name");
    let builtins = vm.builtins();
    let module = function::new(vm, code, globals, builtins).expect("module function");
    call::run_with_locals(vm, module, globals).unwrap_or_else(|_| panic!("run: {}", pending(vm)));
    let key = intern::intern_static(&mut vm.rt, "f").expect("key");
    let f = dict::lookup(&mut vm.rt, namespace, key)
        .expect("lookup")
        .expect("defined");
    for _ in 0..4 {
        let result = call::call_python(vm, f, &[Value::int(1000).expect("an int")], Value::NONE)
            .unwrap_or_else(|_| panic!("f: {}", pending(vm)));
        assert_eq!(result.as_int(), 1_498_500);
    }
    interpreter
}

#[test]
fn a_loop_trace_is_found_decoded_and_listed() {
    let mut interpreter = traced();
    // SAFETY: the interpreter outlives the engine reference.
    let engine = unsafe { Engine::of(interpreter.main_context_mut()) }.expect("an engine");
    let snapshot = Snapshot::take(engine);
    assert!(!snapshot.busy);
    assert!(snapshot.stats.is_some_and(|stats| stats.installed >= 1));
    assert!(
        snapshot
            .regions
            .windows(2)
            .all(|pair| pair[0].start + pair[0].len <= pair[1].start),
        "regions are sorted and disjoint"
    );
    let region = snapshot
        .regions
        .iter()
        .find(|region| matches!(&region.kind, RegionKind::Trace(trace) if trace.parent.is_none()))
        .expect("a root trace's region");
    let RegionKind::Trace(trace) = &region.kind else {
        unreachable!()
    };
    assert!(snapshot.traces.iter().any(|known| known.id == trace.id));
    assert!(
        region.title.starts_with(&format!("trace {} loop at f (<crash>:1) pc ", trace.id)),
        "{}",
        region.title
    );

    // The entry lies in the region and heads for one of the trace's exits.
    let entry = trace.entry.addr() as u64;
    let place = snapshot.find(entry).expect("the entry is in a region");
    assert!(core::ptr::eq(place.region, region));
    assert_eq!(place.offset, entry - region.start);
    let exit = place.next_exit().expect("the body branches to an exit stub");
    assert!((exit as usize) <= trace.snapshots.len());
    assert_eq!(place.word(), None);
    // A pc in an exit stub is that stub's exit.
    let stubs = region.start + trace.exit_stubs as u64;
    for stub in 0..=trace.snapshots.len() {
        let place = snapshot
            .find(stubs + (stub * EXIT_STUB_BYTES) as u64)
            .expect("a stub is in the region");
        assert_eq!(place.next_exit(), Some(stub as u32));
    }
    assert!(snapshot.find(region.start.wrapping_sub(1)).is_none_or(|place| !core::ptr::eq(place.region, region)));
    assert!(snapshot.find(region.start + region.len).is_none_or(|place| !core::ptr::eq(place.region, region)));

    // Without a listing, the disassembly names the regions and the branches to exit stubs.
    let lines = region.lines();
    assert_eq!(
        lines[0].text,
        format!("=== {}: {} bytes at {:#x}", region.title, region.len, region.start)
    );
    assert_eq!(lines[0].address, None);
    assert!(lines.iter().any(|line| line.text == "-- body" && line.address.is_none()));
    assert!(lines.iter().any(|line| line.text == "-- exit stubs"));
    assert!(lines.iter().any(|line| line.text.ends_with(&format!("; exit {exit}"))));
    let addresses: Vec<u64> = lines.iter().filter_map(|line| line.address).collect();
    assert_eq!(addresses.first(), Some(&region.start));
    assert!(addresses.windows(2).all(|pair| pair[0] < pair[1]));
    assert!(addresses.iter().all(|&address| address < region.start + region.len));
}

const PROBED: &str = "\
def f(n):
    s = 0
    i = 0
    while i < n:
        s += probe(i)
        i += 1
    return s
";

/// What the probe's typed entry saw on its first call from machine code.
#[derive(Clone, Copy, Debug)]
struct Seen {
    /// Its return address, into the JIT code that called it.
    ret: u64,
    /// The caller's sp after the return.
    sp: u64,
    /// The region the call lies in: 1 trace, 2 fast exit, 3 baseline, 4 runtime.
    kind: u8,
    /// The frame unwound from the return address.
    outer: Option<Caller>,
    /// The frame unwound as if interrupted at the return address.
    inner: Option<Caller>,
    /// The unwound caller's pc lies in no JIT region.
    escaped: bool,
}

thread_local! {
    /// The engine the probe snapshots.
    static ENGINE: Cell<Option<&'static Engine>> = const { Cell::new(None) };
    /// The highest stack address the probe's reads may touch (a local of the test).
    static STACK_TOP: Cell<u64> = const { Cell::new(0) };
    /// The probe's first sighting.
    static SEEN: Cell<Option<Seen>> = const { Cell::new(None) };
}

/// The typed entry of `probe(x) -> x`: passes its caller's sp, frame pointer and return
/// address to [`record`].
#[cfg(target_arch = "aarch64")]
#[unsafe(naked)]
unsafe extern "C" fn probe_entry(_x: i64) -> i64 {
    core::arch::naked_asm!(
        "mov x1, sp",
        "mov x2, x29",
        "mov x3, x30",
        "b {record}",
        record = sym record,
    )
}

/// The typed entry of `probe(x) -> x`: passes its caller's sp, frame pointer and return
/// address to [`record`].
#[cfg(target_arch = "x86_64")]
#[unsafe(naked)]
unsafe extern "C" fn probe_entry(_x: i64) -> i64 {
    core::arch::naked_asm!(
        "lea rsi, [rsp + 8]",
        "mov rdx, rbp",
        "mov rcx, [rsp]",
        "jmp {record}",
        record = sym record,
    )
}

/// Unwinds the JIT frame that called the probe, once; returns `x`. Never panics: it runs
/// below machine code.
extern "C" fn record(x: i64, sp: u64, fp: u64, ret: u64) -> i64 {
    if SEEN.get().is_some() {
        return x;
    }
    let Some(engine) = ENGINE.get() else {
        return x;
    };
    let top = STACK_TOP.get();
    let read = |address: u64| {
        // SAFETY: an aligned address between the probe's caller's sp and a local of the test
        // lies in this thread's live stack.
        (address >= sp && address < top && address.is_multiple_of(8))
            .then(|| unsafe { core::ptr::with_exposed_provenance::<u64>(address as usize).read() })
    };
    let snapshot = Snapshot::take(engine);
    let Some(place) = snapshot.find(ret - 1) else {
        return x;
    };
    let kind = match place.region.kind {
        RegionKind::Trace(_) => 1,
        RegionKind::FastExit { .. } => 2,
        RegionKind::Baseline { .. } => 3,
        RegionKind::Runtime { .. } => 4,
    };
    let inner = snapshot
        .find(ret)
        .and_then(|place| place.caller(sp, fp, ret, true, &read));
    let outer = place.caller(sp, fp, 0, false, &read);
    SEEN.set(Some(Seen {
        ret,
        sp,
        kind,
        outer,
        inner,
        escaped: outer.is_some_and(|caller| snapshot.find(caller.pc).is_none()),
    }));
    x
}

static PROBE_SIG: NativeSig = NativeSig {
    entry: probe_entry as *const (),
    thread: false,
    args: &[SigArg::I64],
    ret: SigRet::I64,
    effects: SigEffects::WRITES,
};

#[expect(
    clippy::unnecessary_wraps,
    clippy::missing_const_for_fn,
    reason = "a boxed native body's signature"
)]
fn probe(_: &mut Rt, _: Value, x: Value) -> PyResult<Value> {
    Ok(x)
}

static PROBE: MethodDef = MethodDef::method("probe", NativeFn::OneArg(probe)).with_sig(&PROBE_SIG);

/// An interpreter with the JIT on that ran [`PROBED`]'s module under `config`, and its `f`.
fn probe_module(config: VmConfig) -> (Box<Interpreter>, Value) {
    let mut interpreter =
        Interpreter::new(config).unwrap_or_else(|error| panic!("start-up: {error}"));
    let vm = interpreter.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("builtins: {}", pending(vm)));
    assert!(jit::install(vm), "an engine");
    let unit = vm::source::compile(
        vm,
        PROBED.as_bytes(),
        "<probe>",
        &compiler::Options::default(),
    )
    .unwrap_or_else(|_| panic!("compile: {}", pending(vm)));
    let code = vm.load_code(&unit).expect("load");
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<Dict>::downcast(globals).expect("dict");
    let key = vm.rt.name(Name::DunderName);
    let name = intern::intern_static(&mut vm.rt, "__probe__").expect("name");
    dict::setitem(&mut vm.rt, namespace, key, name).expect("module name");
    let key = intern::intern_static(&mut vm.rt, "probe").expect("native name");
    let native = objects::descr::new_native_function(&mut vm.rt, &PROBE, Value::NONE)
        .expect("native function");
    dict::setitem(&mut vm.rt, namespace, key, native).expect("native binding");
    let builtins = vm.builtins();
    let module = function::new(vm, code, globals, builtins).expect("module function");
    call::run_with_locals(vm, module, globals).unwrap_or_else(|_| panic!("run: {}", pending(vm)));
    let key = intern::intern_static(&mut vm.rt, "f").expect("key");
    let f = dict::lookup(&mut vm.rt, namespace, key)
        .expect("lookup")
        .expect("defined");
    (interpreter, f)
}

/// `f(50)`.
fn call_f(interpreter: &mut Interpreter, f: Value) {
    let vm = interpreter.main_context_mut();
    let result = call::call_python(vm, f, &[Value::int(50).expect("an int")], Value::NONE)
        .unwrap_or_else(|_| panic!("f: {}", pending(vm)));
    assert_eq!(result.as_int(), 1225);
}

/// Runs [`PROBED`]'s `f` under `config` until the probe saw a call from machine code that
/// `accept`s; returns that sighting.
fn probed(config: VmConfig, accept: fn(&Seen) -> bool) -> Seen {
    let top = 0u64;
    STACK_TOP.set((&raw const top).addr() as u64);
    SEEN.set(None);
    let (mut interpreter, f) = probe_module(config);
    // SAFETY: the interpreter outlives every use of the engine (`ENGINE` is cleared below).
    let engine = unsafe { Engine::of(interpreter.main_context_mut()) }.expect("an engine");
    ENGINE.set(Some(engine));
    let mut last = None;
    for _ in 0..64 {
        call_f(&mut interpreter, f);
        if let Some(seen) = SEEN.get() {
            if accept(&seen) {
                break;
            }
            last = Some(seen);
            SEEN.set(None);
        }
    }
    ENGINE.set(None);
    let seen = SEEN
        .get()
        .unwrap_or_else(|| panic!("no call from machine code accepted: {last:x?}"));
    drop(interpreter);
    seen
}

/// The word of code at `address`.
fn code_bytes<const N: usize>(address: u64) -> [u8; N] {
    // SAFETY: the callers read the instructions right before a return address into Rust code.
    unsafe { core::ptr::with_exposed_provenance::<[u8; N]>(address as usize).read_unaligned() }
}

/// A call instruction.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Call {
    /// To this address.
    Direct(u64),
    /// Through a register or memory.
    Indirect,
}

/// The call instruction that returns to `ret`, if one ends there.
fn call_before(ret: u64) -> Option<Call> {
    #[cfg(target_arch = "aarch64")]
    {
        let word = u32::from_le_bytes(code_bytes(ret - 4));
        if word & 0xffff_fc1f == 0xd63f_0000 {
            return Some(Call::Indirect);
        }
        let offset = i64::from((word << 6).cast_signed() >> 4);
        (word >> 26 == 0b10_0101).then(|| Call::Direct((ret - 4).wrapping_add_signed(offset)))
    }
    #[cfg(target_arch = "x86_64")]
    {
        let [op, rel @ ..] = code_bytes::<5>(ret - 5);
        if op == 0xe8 {
            let offset = i64::from(i32::from_le_bytes(rel));
            return Some(Call::Direct(ret.wrapping_add_signed(offset)));
        }
        // `call [rip + disp]`: through the GOT, whose slot holds the target.
        if let [0xff, 0x15, disp @ ..] = code_bytes::<6>(ret - 6) {
            let slot = ret.wrapping_add_signed(i64::from(i32::from_le_bytes(disp)));
            return Some(Call::Direct(u64::from_le_bytes(code_bytes(slot))));
        }
        // Any other `ff /2` ending at `ret`.
        (2..=7).find_map(|len| {
            let bytes = code_bytes::<8>(ret - len);
            let bytes = &bytes[..len as usize];
            let insn = isa::x64::instruction(bytes)?;
            let at = bytes.iter().position(|&byte| byte == 0xff)?;
            let call = bytes.get(at + 1).is_some_and(|modrm| (modrm >> 3) & 7 == 2);
            (u64::from(insn.length) == len && call).then_some(Call::Indirect)
        })
    }
}

/// The checks every sighting passes: the frame unwinds to a caller above it, outside the
/// JIT's code, right after a call, and the same from the return address as an interrupted pc.
fn check_common(seen: &Seen, kind: u8) -> Caller {
    assert_eq!(seen.kind, kind, "{seen:x?}");
    let caller = seen
        .outer
        .unwrap_or_else(|| panic!("an unwound caller: {seen:x?}"));
    assert_eq!(seen.inner, Some(caller), "{seen:x?}");
    assert!(caller.sp > seen.sp, "{seen:x?}");
    assert_ne!(caller.pc, seen.ret, "{seen:x?}");
    assert!(seen.escaped, "{seen:x?}");
    assert!(
        call_before(caller.pc).is_some(),
        "a call returns to {:#x}: {seen:x?}",
        caller.pc
    );
    caller
}

/// The name of the symbol `pc` lies in, when the loader knows it (macOS knows the test's
/// own functions; Linux only exported ones).
fn symbol(pc: u64) -> Option<String> {
    // SAFETY: all-zero is a valid `Dl_info` (null pointers).
    let mut info: libc::Dl_info = unsafe { core::mem::zeroed() };
    // SAFETY: `dladdr` only reads the loader's tables.
    if unsafe {
        libc::dladdr(
            core::ptr::with_exposed_provenance(pc as usize),
            &raw mut info,
        )
    } == 0
        || info.dli_sname.is_null()
    {
        return None;
    }
    // SAFETY: a non-null name is a NUL-terminated string of the loaded image.
    let name = unsafe { core::ffi::CStr::from_ptr(info.dli_sname) };
    Some(name.to_string_lossy().into_owned())
}

/// The configuration of the probe's tests.
fn probe_config(driver: Driver) -> VmConfig {
    VmConfig {
        driver,
        jit: true,
        hot: true,
        jit_hotloop: 3,
        hash_seed: Some(0),
        native_stack_bytes: 1 << 20,
        stack_bytes: 1 << 20,
        ..VmConfig::default()
    }
}

#[test]
fn a_trace_frame_unwinds_to_the_rust_code_that_entered_it() {
    let seen = probed(probe_config(Driver::Match), |_| true);
    let caller = check_common(&seen, 1);
    let enter = jit::entry::x2_jit_enter as *const () as u64;
    assert_eq!(
        call_before(caller.pc),
        Some(Call::Direct(enter)),
        "{:?}: {seen:x?}",
        symbol(caller.pc)
    );
}

#[test]
fn a_directly_entered_trace_frame_unwinds_to_the_driver() {
    // The first entries go through the engine to be timed (a call of `x2_jit_enter`), the
    // later ones through `x2_jit_enter_direct`, which the unwound frame skips.
    let seen = probed(probe_config(Driver::Threaded), |seen| {
        let enter = jit::entry::x2_jit_enter as *const () as u64;
        seen.outer
            .is_some_and(|caller| call_before(caller.pc) != Some(Call::Direct(enter)))
    });
    let caller = check_common(&seen, 1);
    let direct = jit::entry::x2_jit_enter_direct as *const () as u64;
    assert!(!(direct..direct + 256).contains(&caller.pc), "{seen:x?}");
    // The driver's call of the anchor handler, which tail-called the direct stub.
    let name = symbol(caller.pc);
    assert!(
        name.as_ref()
            .is_none_or(|name| name.contains("run_activation")),
        "{name:?}: {seen:x?}"
    );
}

#[test]
fn a_baseline_frame_unwinds_to_the_rust_code_that_entered_it() {
    let config = VmConfig {
        jit: false,
        baseline: Baseline::Always,
        baseline_hotfunc: Some(3),
        ..probe_config(Driver::Match)
    };
    let seen = probed(config, |_| true);
    let caller = check_common(&seen, 3);
    // The trampoline is called through the entry slot's pointer by the driver's fast entry
    // (`run_claimed`, jit.md §10.7): a baseline slot is published untimed, so `Tier::enter`
    // never runs here. In the match driver the anchor byte's body, `anchor_enter`,
    // `fast_enter` and `run_claimed` are all inlined into `dispatch::reserved`, the body of
    // a byte without an opcode, so that is the symbol the loader names.
    assert_eq!(call_before(caller.pc), Some(Call::Indirect), "{seen:x?}");
    let name = symbol(caller.pc);
    assert!(
        name.as_ref().is_none_or(|name| name.contains("8dispatch8reserved")),
        "{name:?}: {seen:x?}"
    );
}

#[test]
fn a_threaded_baseline_frame_unwinds_to_the_driver() {
    let config = VmConfig {
        jit: false,
        baseline: Baseline::Always,
        baseline_hotfunc: Some(3),
        ..probe_config(Driver::Threaded)
    };
    let seen = probed(config, |_| true);
    let caller = check_common(&seen, 3);
    // The driver's call of the anchor handler, which entered the direct stub.
    assert_eq!(call_before(caller.pc), Some(Call::Indirect), "{seen:x?}");
    let name = symbol(caller.pc);
    assert!(
        name.as_ref()
            .is_none_or(|name| name.contains("run_activation")),
        "{name:?}: {seen:x?}"
    );
}

#[test]
fn every_instruction_of_jit_code_unwinds_up_the_stack() {
    let config = VmConfig {
        baseline: Baseline::Always,
        baseline_hotfunc: Some(3),
        ..probe_config(Driver::Threaded)
    };
    let (mut interpreter, f) = probe_module(config);
    for _ in 0..8 {
        call_f(&mut interpreter, f);
    }
    // SAFETY: the interpreter outlives the engine reference.
    let engine = unsafe { Engine::of(interpreter.main_context_mut()) }.expect("an engine");
    let snapshot = Snapshot::take(engine);
    let mut kinds = [0; 4];
    // Any stack word reads as a word of its own address; a frame lies above sp.
    let read = |address: u64| Some(address ^ 0x5a5a);
    let (sp, fp, lr) = (0x7000_0000, 0x7000_0400, 0x1234_5678);
    // The runtime stubs' constant pool follows their code: the first word a literal or
    // rip-relative load reads.
    let pool = snapshot
        .regions
        .iter()
        .filter(|region| matches!(region.kind, RegionKind::Runtime { .. }))
        .flat_map(|region| {
            region
                .lines()
                .into_iter()
                .map(move |line| (region.start, line))
        })
        .filter(|(_, line)| {
            line.text.contains("[rip") || (line.text.contains("ldr") && !line.text.contains('['))
        })
        .filter_map(|(start, line)| {
            let (_, target) = line.text.split_once("; -> ")?;
            match target.trim().strip_prefix("0x") {
                Some(address) => u64::from_str_radix(address, 16).ok(),
                None => u64::from_str_radix(target.trim(), 16)
                    .ok()
                    .map(|offset| start + offset),
            }
        })
        .min()
        .unwrap_or(u64::MAX);
    for region in &snapshot.regions {
        let kind = match &region.kind {
            RegionKind::Trace(_) => 0,
            RegionKind::FastExit { .. } => 1,
            RegionKind::Baseline { .. } => 2,
            RegionKind::Runtime { .. } => 3,
        };
        kinds[kind] += 1;
        for line in region.lines() {
            let Some(pc) = line.address.filter(|&pc| kind != 3 || pc < pool) else {
                continue;
            };
            let data = [".quad", ".word", ".byte", "int3", "udf", "brk"];
            if data.iter().any(|data| line.text.contains(data)) {
                continue;
            }
            let place = snapshot.find(pc).expect("a listed pc lies in its region");
            let caller = place.caller(sp, fp, lr, true, &read);
            assert!(
                caller.is_some_and(|caller| caller.sp >= sp),
                "{}: {caller:x?} at {}",
                region.title,
                line.text
            );
        }
    }
    assert!(
        kinds[0] > 0 && kinds[2] > 0 && kinds[3] > 0,
        "regions of every kind: {kinds:?}"
    );
}
