//! Shared helpers for the vm foundation tests: interpreter threads, hand-built code units
//! and readable exceptions.

#![allow(
    dead_code,
    reason = "each test crate uses a different subset of the helpers"
)]

use abi::{Ins, Value, rooted};
use compiler::{CodeFlags, CodeUnit, Location, NameIdx, PositionEntry, Sites};
use objects::dict;
use objects::string::Str;
use objects::tuple;
use objects::{Gc, intern, repr};
use vm::function::{self, Function, FunctionField};
use vm::{Driver, VmConfig, VmThread, call};

/// A small, deterministic interpreter configuration.
pub fn config(driver: Driver, step_reenter: bool, gc_stress: bool) -> VmConfig {
    VmConfig {
        driver,
        step_reenter,
        gc_stress,
        hash_seed: Some(0),
        native_stack_bytes: 1 << 20,
        stack_bytes: 1 << 20,
        ..VmConfig::default()
    }
}

/// Stack of the thread [`deep`] runs a test on.
const DEEP_STACK: usize = 64 << 20;

/// [`config`] on the match driver with the release default's native stack budget, for programs
/// whose nested imports (`asyncio`, `unittest`) outgrow a debug build's 1 MiB; run under [`deep`].
pub fn deep_config() -> VmConfig {
    VmConfig {
        native_stack_bytes: DEEP_STACK / 4,
        ..config(Driver::Match, false, false)
    }
}

/// Runs `test` on a thread whose stack fits [`deep_config`]'s budget, propagating its panic.
pub fn deep(test: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(DEEP_STACK)
        .spawn(test)
        .expect("test thread")
        .join()
        .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
}

/// Every driver and re-entry mode.
pub const MODES: [(Driver, bool); 4] = [
    (Driver::Threaded, false),
    (Driver::Threaded, true),
    (Driver::Match, false),
    (Driver::Match, true),
];

/// A started interpreter thread.
pub fn start(config: VmConfig) -> Box<vm::Interpreter> {
    vm::Interpreter::new(config).unwrap_or_else(|error| panic!("start-up failed: {error}"))
}

/// A test assumes it owns and uses only its interpreter's main thread.
pub struct TestVm(Box<vm::Interpreter>);

impl core::ops::Deref for TestVm {
    type Target = VmThread;

    fn deref(&self) -> &VmThread {
        let main = self.0.threads().main();
        // SAFETY: the fixture owns this interpreter and its main block under its GIL.
        unsafe { &*vm::threads::ThreadState::context(main) }
    }
}

impl core::ops::DerefMut for TestVm {
    fn deref_mut(&mut self) -> &mut VmThread {
        self.0.main_context_mut()
    }
}

/// Creates a fixture whose main context is also its access to the test interpreter.
pub fn start_vm(config: VmConfig) -> TestVm {
    TestVm(start(config))
}

/// An immediate int.
pub const fn int(value: i64) -> Value {
    Value::int(value).expect("test ints are immediate")
}

/// A function code unit named `name` whose fixed slots are the parameters `params` (all
/// positional by default; tests adjust the counts and flags).
pub fn function_unit(name: &str, params: &[&str], code: Vec<Ins>) -> CodeUnit {
    let count = u32::try_from(params.len()).expect("few parameters");
    CodeUnit {
        name: name.into(),
        qualname: name.into(),
        filename: "<test>".into(),
        first_line: 1,
        flags: CodeFlags::OPTIMIZED | CodeFlags::NEWLOCALS,
        argcount: count,
        posonly: 0,
        kwonly: 0,
        nlocals: count,
        framesize: count + 8,
        code,
        consts: Vec::new(),
        children: Vec::new(),
        names: params.iter().map(|&param| param.into()).collect(),
        slot_names: (0..count).map(NameIdx::new).collect(),
        virtual_tuples: Vec::new(),
        membership: Vec::new(),
        cells: Vec::new(),
        sites: Sites::default(),
        exceptions: Vec::new(),
        positions: vec![PositionEntry {
            pc: 0,
            location: Location::line(1),
        }],
        loops: Vec::new(),
        live_tops: Vec::new(),
        docstring: None,
    }
}

/// Loads `unit` and makes a function of it with a fresh globals dict.
pub fn make_function(vm: &mut VmThread, unit: &CodeUnit) -> Gc<Function> {
    let code = vm
        .load_code(unit)
        .unwrap_or_else(|_| panic!("load failed: {}", describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("dict");
    function::new(vm, code, globals, globals)
        .unwrap_or_else(|_| panic!("function failed: {}", describe_pending(vm)))
}

/// Sets a value member of a function.
pub fn set(vm: &mut VmThread, function: Gc<Function>, field: FunctionField, value: Value) {
    function::set_field(vm, function, field, value).expect("set a function member");
}

/// Calls `function` with `args` (positionals, then the values of `kwnames`).
pub fn invoke(
    vm: &mut VmThread,
    function: Gc<Function>,
    args: &[Value],
    kwnames: &[&'static str],
) -> Result<Value, String> {
    let callable = function.value(&vm.rt);
    let names = kw(vm, kwnames);
    call::call_python(vm, callable, args, names).map_err(|_| describe_pending(vm))
}

/// A tuple of interned names, or `None` when empty.
pub fn kw(vm: &mut VmThread, names: &[&'static str]) -> Value {
    if names.is_empty() {
        return Value::NONE;
    }
    rooted(vm, names.len(), |vm, values| {
        for (slot, name) in values.cells().iter().zip(names) {
            slot.set(intern::intern_static(&mut vm.rt, name).expect("intern"));
        }
        tuple::from_slice(&mut vm.rt, values).expect("tuple")
    })
}

/// The text of a str.
pub fn text(value: Value) -> String {
    Gc::<Str>::downcast(value).map_or_else(
        || format!("<not a str: {value:?}>"),
        |text| text.to_string(),
    )
}

/// `repr(value)`.
pub fn repr_of(vm: &mut VmThread, value: Value) -> String {
    let text_value = repr::repr(&mut vm.rt, value)
        .unwrap_or_else(|_| panic!("repr failed: {}", describe_pending(vm)));
    text(text_value)
}

/// Takes the pending exception and renders it as `Type: message`.
pub fn describe_pending(vm: &mut VmThread) -> String {
    let exception = vm.rt.take_exception();
    describe(vm, exception)
}

/// `Type: message` for an exception instance.
pub fn describe(vm: &mut VmThread, exception: Value) -> String {
    let name = vm.rt.type_name(exception).to_string();
    let message =
        repr::to_str(&mut vm.rt, exception).map_or_else(|_| "<str failed>".to_owned(), text);
    format!("{name}: {message}")
}
