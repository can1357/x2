//! The arm64 backend end to end (jit-study §5.5 M1): loop traces written as IR text for real
//! Python functions are assembled by `jit::asm::arm64`, installed at the functions' loop
//! headers and entered through `x2_jit_enter`; every result must be Python's, including
//! the calls whose guards exit (overflow into big ints, a slot of another type, the loop
//! condition, register pressure beyond the allocatable registers).
#![cfg(target_arch = "aarch64")]

use std::collections::BTreeMap;
use std::fmt::Write as _;

use abi::Value;
use jit::Engine;
use jit::asm::{AllocFast, AsmError, Input, UpRecLink, arm64};
use jit::trace::Abort;
use jit::trace::{Placed, TraceSpec};
use objects::dict::{self, Dict};
use objects::string::Str;
use objects::{BuiltinType, Gc, Name, intern, repr};
use vm::code::Code;
use vm::function::Function;
use vm::jit_api::{AnchorKind, JENTER, JLOOP};
use vm::{Driver, Interpreter, VmConfig, VmThread, call, function};

const MODULUS: i128 = 1_000_003;

fn source() -> String {
    let params: Vec<String> = (0..28).map(|k| format!("a{k}")).collect();
    let mut body = String::from("        a0 += 1\n");
    for k in 1..28 {
        let _ = writeln!(body, "        a{k} += a{}", k - 1);
    }
    let zeros = vec!["0"; 27].join(", ");
    format!(
        "\
def g(s, i, n):
    while i < n:
        s += i
        i += 1
    return s

def gw(s, i, n):
    return g(s, i, n) % 1000003

def h(x, y, lim):
    while x < lim:
        x = x + y
    return x

def m(a, b, n):
    i = 0
    while i < n:
        a, b = b, a + b
        i += 1
    return a

def mw(a, b, n):
    return m(a, b, n) % 1000003

def p(n, {params}):
    i = 0
    while i < n:
{body}        i += 1
    return a27

def pw(n):
    return p(n, 1, {zeros}) % 1000003

def r(n, acc):
    if n <= 0:
        return acc
    return r(n - 1, acc + n)

def rw(n):
    return r(n, 0)

def t(n):
    i = 0
    x = None
    while i < n:
        x = (i, i)
        i += 1
    return x

def wl(x, n):
    i = 0
    while i < n:
        x = (x * 3 + 1) % 1152921504606846976
        i += 1
    return x

def wlw(x, n):
    return wl(x, n) % 1000003

def dbl(a, i, n):
    while i < n:
        a = a + a
        i += 1
    return a

def dblw(a, n):
    return dbl(a, 0, n) % 1000003

def tw(n):
    x = t(n)
    return x[0] + x[1]

class P:
    pass

def lt(n):
    i = 0
    x = None
    while i < n:
        x = [i, i]
        i += 1
    return x

def ltw(n):
    x = lt(n)
    return x[0] + x[1] + len(x)

def ot(n):
    i = 0
    x = None
    while i < n:
        x = P()
        i += 1
    return x

def rs(it, n):
    i = 0
    while i < n:
        i += 1
    return next(it)

def rsw(n):
    return rs(iter(range(1000)), n)

def otw(n):
    x = ot(n)
    x.a = n
    x.b = 1
    return x.a + x.b + len(x.__dict__) + (type(x) is P)
",
        params = params.join(", ")
    )
}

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

struct Fixture {
    interpreter: Box<Interpreter>,
    globals: Value,
    /// The runtime's allocation fast path for assembled traces (`None`: helpers only).
    alloc: Option<AllocFast>,
}

/// Takes the pending exception and renders it as `Type: message`.
fn pending(vm: &mut VmThread) -> String {
    let exception = vm.rt.take_exception();
    let name = vm.rt.type_name(exception).to_string();
    let message = repr::to_str(&mut vm.rt, exception).map_or_else(
        |_| "<str failed>".to_owned(),
        |text| Gc::<Str>::downcast(text).map_or_else(|| format!("{text:?}"), |s| s.to_string()),
    );
    format!("{name}: {message}")
}

impl Fixture {
    fn new(config: VmConfig) -> Self {
        let mut interpreter =
            Interpreter::new(config).unwrap_or_else(|error| panic!("start-up: {error}"));
        let vm = interpreter.main_context_mut();
        // The programs use builtins (`class` statements, `len`, `type`): the builtins
        // module, which also installs the callable, class, module and coroutine protocols.
        builtins::install(vm).unwrap_or_else(|_| panic!("builtins: {}", pending(vm)));
        assert!(jit::install(vm), "the configuration asks for an engine");
        let text = source();
        let options = compiler::Options::default();
        let unit = vm::source::compile(vm, text.as_bytes(), "<asm>", &options)
            .unwrap_or_else(|_| panic!("compile: {}", pending(vm)));
        let code = vm.load_code(&unit).expect("load");
        let globals = dict::new(&mut vm.rt).expect("globals");
        let namespace = Gc::<Dict>::downcast(globals).expect("dict");
        let key = vm.rt.name(Name::DunderName);
        let name = intern::intern_static(&mut vm.rt, "__asm_test__").expect("name");
        dict::setitem(&mut vm.rt, namespace, key, name).expect("module name");
        let builtins = vm.builtins();
        let module = function::new(vm, code, globals, builtins).expect("module function");
        call::run_with_locals(vm, module, globals)
            .unwrap_or_else(|_| panic!("run: {}", pending(vm)));
        Self {
            interpreter,
            globals,
            alloc: None,
        }
    }

    fn global(&mut self, name: &'static str) -> Value {
        let namespace = Gc::<Dict>::downcast(self.globals).expect("dict");
        let key =
            intern::intern_static(&mut self.interpreter.main_context_mut().rt, name).expect("key");
        dict::lookup(&mut self.interpreter.main_context_mut().rt, namespace, key)
            .expect("lookup")
            .expect("defined")
    }

    fn call(&mut self, name: &'static str, args: &[Value]) -> Value {
        let function = self.global(name);
        call::call_python(
            self.interpreter.main_context_mut(),
            function,
            args,
            Value::NONE,
        )
        .unwrap_or_else(|_| {
            panic!(
                "{name}{args:?}: {}",
                pending(self.interpreter.main_context_mut())
            )
        })
    }

    fn int(&mut self, name: &'static str, args: &[i64]) -> i64 {
        let args: Vec<Value> = args
            .iter()
            .map(|n| Value::int(*n).expect("immediate"))
            .collect();
        let result = self.call(name, &args);
        assert!(result.is_int(), "{name} returns an int");
        result.as_int()
    }

    fn code(&mut self, name: &'static str) -> Gc<Code> {
        let code = Gc::<Function>::exact(self.global(name))
            .expect("a function")
            .code();
        // Hand-installed traces can precede the first Python call that prepares the child body
        // and materialises its execution copy. That first activation rewrites words of the copy
        // (the entry, constant-one steps such as a header's `IADDVK r, r, 1`), so it runs before
        // an anchor is patched in.
        let vm = self.interpreter.main_context_mut();
        vm::code::prepare(vm, code).expect("prepare loop metadata");
        vm::code::materialise(vm, code).expect("materialise the execution copy");
        code
    }

    fn engine(&mut self) -> &'static Engine {
        // SAFETY: the interpreter (and so its engine) outlives every use in a test.
        unsafe { Engine::of(self.interpreter.main_context_mut()) }.expect("an engine is registered")
    }

    /// Assembles the loop trace `text` of function `name` and installs it at its header.
    fn install(&mut self, name: &'static str, text: &str) -> u32 {
        self.install_with(name, text, &[], None)
    }

    /// [`Fixture::install`] with the exits `fast` eligible for promotion. With `uprec` the trace is
    /// a function-entry trace (anchored at word 0, starting at word 1) ending in an
    /// up-recursion link.
    fn install_with(
        &mut self,
        name: &'static str,
        text: &str,
        fast: &[u32],
        uprec: Option<UpRecLink>,
    ) -> u32 {
        let code = self.code(name);
        let (header, kind, anchor_op) = if uprec.is_some() {
            (0, AnchorKind::Entry, JENTER)
        } else {
            (code.loops()[0], AnchorKind::Loop, JLOOP)
        };
        let ir = jit::ir::parse::parse(text).unwrap_or_else(|error| panic!("{error}\n{text}"));
        let code_addr = code.at(0).addr() as u64;
        let fast_alloc = self.alloc;
        let engine = self.engine();
        let id = engine
            .install_trace(
                TraceSpec {
                    code,
                    anchor: header,
                    kind,
                },
                &mut |reservation, id| {
                    let mut ir = ir.clone();
                    let origin = reservation.lo() as u64;
                    let input = Input {
                        calls: jit::helpers::table(),
                        code_addr,
                        parent: None,
                        link: None,
                        rebase: false,
                        job_end: false,
                        uprec,
                        downrec: None,
                        alloc: fast_alloc,
                        room_check: None,
                        marks: false,
                        samples: 0,
                        vector_header: None,
                    };
                    let (assembled, stubs) =
                        arm64::assemble_into(&mut ir, reservation.buffer(), origin, id, input)
                            .map_err(|error: AsmError| Abort(error.reason()))?;
                    Ok(Placed {
                        start: assembled.code_start,
                        entry: assembled.start,
                        exit_stubs: stubs,
                        fast_exits: fast.iter().copied().collect(),
                        snapshots: assembled.snapshots,
                        roots: assembled.roots,
                        samples: Box::default(),
                        fused: Box::default(),
                    })
                },
            )
            .unwrap_or_else(|abort| panic!("install: {}", abort.0));
        // SAFETY: the header is an instruction of the live code object.
        assert_eq!(unsafe { code.at(header).read() }.op_byte(), anchor_op);
        id
    }

    /// The runtime's allocation fast-path constants.
    fn alloc_fast(&mut self) -> AllocFast {
        AllocFast {
            heap: core::ptr::from_ref(self.interpreter.main_context_mut().rt.heap()),
            tuple_type: self
                .interpreter
                .main_context_mut()
                .rt
                .ty(BuiltinType::Tuple)
                .as_ptr()
                .addr() as u64,
            dict_type: self.interpreter.main_context_mut().rt.ty(BuiltinType::Dict).as_ptr().addr() as u64,
            list_type: self
                .interpreter
                .main_context_mut()
                .rt
                .ty(BuiltinType::List)
                .as_ptr()
                .addr() as u64,
            // No inline `NEWFUNC`: these traces have none.
            function_type: 0,
            dunder_name: 0,
            function_version: 0,
            function_watch: 0,
        }
    }

    fn entries(&mut self, id: u32) -> u64 {
        self.engine().trace(id).expect("installed").entries.get()
    }
}

/// IR text for one loop trace.
#[derive(Default)]
struct Builder {
    consts: Vec<String>,
    next_k: u16,
    lines: Vec<(String, String)>,
    next_ins: u16,
    snaps: u32,
    phi_refs: Vec<String>,
}

impl Builder {
    fn new() -> Self {
        Self {
            consts: vec![
                "k K001 none KPRI".to_owned(),
                "k K002 false KPRI".to_owned(),
                "k K003 true KPRI".to_owned(),
            ],
            next_k: 4,
            lines: vec![
                ("0000".to_owned(), "ptr BASE #0 #0".to_owned()),
                ("0001".to_owned(), "ptr TH".to_owned()),
            ],
            next_ins: 2,
            ..Self::default()
        }
    }

    fn kint(&mut self, value: i64) -> String {
        let name = format!("K{:03}", self.next_k);
        self.consts.push(format!("k {name} int KINT {value}"));
        self.next_k += 2;
        name
    }

    fn ki64(&mut self, value: i64) -> String {
        let name = format!("K{:03}", self.next_k);
        self.consts.push(format!("k {name} i64 KI64 {value}"));
        self.next_k += 2;
        name
    }

    fn kobj(&mut self, addr: u64) -> String {
        let name = format!("K{:03}", self.next_k);
        self.consts.push(format!("k {name} obj KOBJ {addr:#x}"));
        self.next_k += 2;
        name
    }

    /// The IR type written for instruction `r`.
    fn ty_of(&self, r: &str) -> String {
        self.lines
            .iter()
            .find(|(name, _)| name == r)
            .and_then(|(_, rest)| rest.trim_start_matches("> ").split_whitespace().next())
            .unwrap_or("int")
            .to_owned()
    }

    fn next_ref(&self) -> String {
        format!("{:04}", self.next_ins)
    }

    /// Appends `rest` (`[>] type OP operands`) and returns its ref.
    fn ins(&mut self, rest: &str) -> String {
        let r = self.next_ref();
        self.next_ins += 1;
        self.lines.push((r.clone(), rest.to_owned()));
        r
    }

    fn snap(&mut self, pc: u32, top: usize, entries: &[(u32, String)]) {
        let mut list = String::new();
        for (slot, r) in entries {
            let _ = write!(list, "{slot}:{r} ");
        }
        let line = format!(
            "snap {} ins {} pc {pc} top {top} depth 0 flags 0 count 0 mcofs 0 [ {list}]",
            self.snaps,
            self.next_ref()
        );
        self.snaps += 1;
        self.lines.push((String::new(), line));
    }

    fn text(&self, header: u32) -> String {
        let mut out = format!("trace 1 start {header}\n");
        for k in &self.consts {
            let _ = writeln!(out, "{k}");
        }
        for (r, rest) in &self.lines {
            if r.is_empty() {
                let _ = writeln!(out, "{rest}");
            } else if self.phi_refs.contains(r) {
                let rest = rest.replacen("> ", "> + ", 1);
                let rest = if rest.starts_with("> ") {
                    rest
                } else {
                    format!("+ {rest}")
                };
                let _ = writeln!(out, "{r} {rest}");
            } else {
                let _ = writeln!(out, "{r} {rest}");
            }
        }
        out
    }
}

/// The slot map of a trace being written: slot to IR ref.
type Slots = BTreeMap<u32, String>;

/// One iteration of a loop trace: the changed slots from the slots at its start.
type Step<'a> = dyn Fn(&mut Builder, &Slots) -> Slots + 'a;

/// A loop trace: typed `SLOAD`s of `slots`, one iteration of `step` before `LOOP` and one
/// after, a `POLL`, and a PHI for every slot `step` changes. Every guard resumes at the loop
/// header with the iteration's starting values.
fn loop_text(header: u32, top: usize, slots: &[(u32, &str)], step: &Step<'_>) -> String {
    let mut b = Builder::new();
    b.snap(header, top, &[]);
    let mut state = BTreeMap::new();
    for (slot, ty) in slots {
        let r = b.ins(&format!("> {ty} SLOAD #{slot} #0x1"));
        state.insert(*slot, r);
    }
    let first = step(&mut b, &state);
    let mut entries: Vec<(u32, String)> = Vec::new();
    for (slot, r) in &first {
        state.insert(*slot, r.clone());
        entries.push((*slot, r.clone()));
    }
    b.snap(header, top, &entries);
    b.ins("> nil LOOP");
    let second = step(&mut b, &state);
    b.ins("> nil POLL");
    for (slot, right) in &second {
        let left = state[slot].clone();
        b.phi_refs.push(left.clone());
        b.phi_refs.push(right.clone());
        let ty = b.ty_of(right);
        b.ins(&format!("{ty} PHI {left} {right}"));
    }
    b.text(header)
}

fn g_trace(header: u32) -> String {
    loop_text(
        header,
        3,
        &[(0, "int"), (1, "int"), (2, "int")],
        &|b, cur| {
            let one = b.kint(1);
            let s = b.ins(&format!("> int ADDOV {} {}", cur[&0], cur[&1]));
            let i = b.ins(&format!("> int ADDOV {} {one}", cur[&1]));
            b.ins(&format!("> nil LT {i} {}", cur[&2]));
            BTreeMap::from([(0, s), (1, i)])
        },
    )
}

fn h_trace(header: u32) -> String {
    loop_text(
        header,
        3,
        &[(0, "flt"), (1, "flt"), (2, "flt")],
        &|b, cur| {
            let x = b.ins(&format!("flt ADD {} {}", cur[&0], cur[&1]));
            b.ins(&format!("> nil LT {x} {}", cur[&2]));
            BTreeMap::from([(0, x)])
        },
    )
}

fn m_trace(header: u32) -> String {
    loop_text(
        header,
        5,
        &[(0, "int"), (1, "int"), (2, "int"), (3, "int")],
        &|b, cur| {
            let one = b.kint(1);
            let sum = b.ins(&format!("> int ADDOV {} {}", cur[&0], cur[&1]));
            let i = b.ins(&format!("> int ADDOV {} {one}", cur[&3]));
            b.ins(&format!("> nil LT {i} {}", cur[&2]));
            BTreeMap::from([(0, cur[&1].clone()), (1, sum), (3, i)])
        },
    )
}

fn p_trace(header: u32) -> String {
    let mut slots: Vec<(u32, &str)> = (0..30).map(|slot| (slot, "int")).collect();
    slots.sort_unstable();
    loop_text(header, 30, &slots, &|b, cur| {
        let one = b.kint(1);
        let mut out = BTreeMap::new();
        let mut previous = b.ins(&format!("> int ADDOV {} {one}", cur[&1]));
        out.insert(1, previous.clone());
        for slot in 2..=28 {
            let next = b.ins(&format!("> int ADDOV {} {previous}", cur[&slot]));
            out.insert(slot, next.clone());
            previous = next;
        }
        let i = b.ins(&format!("> int ADDOV {} {one}", cur[&29]));
        b.ins(&format!("> nil LT {i} {}", cur[&0]));
        out.insert(29, i);
        out
    })
}

fn g_expected(s: i64, i: i64, n: i64) -> i64 {
    let mut total = i128::from(s);
    for k in i..n {
        total += i128::from(k);
    }
    (total.rem_euclid(MODULUS)) as i64
}

fn m_expected(a: i64, b: i64, n: i64) -> i64 {
    let (mut a, mut b) = (i128::from(a), i128::from(b));
    for _ in 0..n {
        (a, b) = (b, a + b);
    }
    a.rem_euclid(MODULUS) as i64
}

/// `t`: every iteration allocates a tuple `(i, i)` that escapes into slot 2 (no sinking): a
/// guarded `NEWTUPLE` calling `alloc_tuple`, and two item stores.
fn t_trace(header: u32) -> String {
    loop_text(header, 5, &[(0, "int"), (1, "int")], &|b, cur| {
        let one = b.kint(1);
        let tuple = b.ins("> tuple NEWTUPLE #2");
        let items = b.ins(&format!("ptr FREF {tuple} tuple.item0"));
        for k in 0..2 {
            let index = b.ki64(k);
            let at = b.ins(&format!("ptr AREF {items} {index}"));
            b.ins(&format!("nil ASTORE {at} {}", cur[&1]));
        }
        let i = b.ins(&format!("> int ADDOV {} {one}", cur[&1]));
        b.ins(&format!("> nil LT {i} {}", cur[&0]));
        BTreeMap::from([(1, i), (2, tuple)])
    })
}

/// `t` with 100 values live at once after its allocation (`i + k`, summed into a guard that
/// always holds): far more than 64 spill slots, every one dead at the allocating call, which
/// clears them (`stp xzr, xzr` reaches only the first 64).
fn t_spill_trace(header: u32) -> String {
    loop_text(header, 5, &[(0, "int"), (1, "int")], &|b, cur| {
        let one = b.kint(1);
        let tuple = b.ins("> tuple NEWTUPLE #2");
        let items = b.ins(&format!("ptr FREF {tuple} tuple.item0"));
        for k in 0..2 {
            let index = b.ki64(k);
            let at = b.ins(&format!("ptr AREF {items} {index}"));
            b.ins(&format!("nil ASTORE {at} {}", cur[&1]));
        }
        let values: Vec<String> = (0..100)
            .map(|k| {
                let k = b.kint(k);
                b.ins(&format!("int ADD {} {k}", cur[&1]))
            })
            .collect();
        let mut sum = values[0].clone();
        for value in &values[1..] {
            sum = b.ins(&format!("int ADD {sum} {value}"));
        }
        let zero = b.kint(0);
        b.ins(&format!("> nil GE {sum} {zero}"));
        let i = b.ins(&format!("> int ADDOV {} {one}", cur[&1]));
        b.ins(&format!("> nil LT {i} {}", cur[&0]));
        BTreeMap::from([(1, i), (2, tuple)])
    })
}

/// `lt`: every iteration allocates a list `[i, i]` that escapes into slot 2: a guarded
/// `NEWLIST` (inline storage) and two item stores through `list.items`.
fn lt_trace(header: u32) -> String {
    loop_text(header, 5, &[(0, "int"), (1, "int")], &|b, cur| {
        let one = b.kint(1);
        let list = b.ins("> list NEWLIST #2");
        let items = b.ins(&format!("ptr FLOAD {list} list.items"));
        for k in 0..2 {
            let index = b.ki64(k);
            let at = b.ins(&format!("ptr AREF {items} {index}"));
            b.ins(&format!("nil ASTORE {at} {}", cur[&1]));
        }
        let i = b.ins(&format!("> int ADDOV {} {one}", cur[&1]));
        b.ins(&format!("> nil LT {i} {}", cur[&0]));
        BTreeMap::from([(1, i), (2, list)])
    })
}

/// `ot`: every iteration allocates an instance of the class at `class` that escapes into
/// slot 2: a guarded `NEWOBJ` with no bound slot.
fn ot_trace(header: u32, class: u64) -> String {
    loop_text(header, 5, &[(0, "int"), (1, "int")], &|b, cur| {
        let one = b.kint(1);
        let class = b.kobj(class);
        let object = b.ins(&format!("> obj NEWOBJ {class} #0"));
        let i = b.ins(&format!("> int ADDOV {} {one}", cur[&1]));
        b.ins(&format!("> nil LT {i} {}", cur[&0]));
        BTreeMap::from([(1, i), (2, object)])
    })
}

/// `g` with its loop-condition exits resuming after the loop (at `RETURN r0`, header + 4)
/// with the final `s` and `i`: exits 1 (pre-roll) and 3 (loop body) can be fast exits.
fn g_exit_trace(header: u32) -> String {
    let after = header + 4;
    let mut b = Builder::new();
    let one = b.kint(1);
    b.snap(header, 3, &[]);
    let s0 = b.ins("> int SLOAD #0 #0x1");
    let i0 = b.ins("> int SLOAD #1 #0x1");
    let n = b.ins("> int SLOAD #2 #0x1");
    let s1 = b.ins(&format!("> int ADDOV {s0} {i0}"));
    let i1 = b.ins(&format!("> int ADDOV {i0} {one}"));
    b.snap(after, 3, &[(0, s1.clone()), (1, i1.clone())]);
    b.ins(&format!("> nil LT {i1} {n}"));
    b.snap(header, 3, &[(0, s1.clone()), (1, i1.clone())]);
    b.ins("> nil LOOP");
    let s2 = b.ins(&format!("> int ADDOV {s1} {i1}"));
    let i2 = b.ins(&format!("> int ADDOV {i1} {one}"));
    b.snap(after, 3, &[(0, s2.clone()), (1, i2.clone())]);
    b.ins(&format!("> nil LT {i2} {n}"));
    b.snap(header, 3, &[(0, s2.clone()), (1, i2.clone())]);
    b.ins("> nil POLL");
    b.phi_refs
        .extend([s1.clone(), s2.clone(), i1.clone(), i2.clone()]);
    b.ins(&format!("int PHI {s1} {s2}"));
    b.ins(&format!("int PHI {i1} {i2}"));
    b.text(header)
}

/// `wl`: `x = (x * 3 + 1) % 2**60` on wide ints (jit-ir.md §2.1): the int `x` widens with
/// `CONV`, the product, sum and remainder are guarded `i64` operations, and the loop-carried `x`
/// is an `i64` PHI that exits restore as an immediate or a big int (`BoxType::Wide`).
fn wl_trace(header: u32) -> String {
    loop_text(
        header,
        4,
        &[(0, "int"), (1, "int"), (2, "int")],
        &|b, cur| {
            let x = if b.ty_of(&cur[&0]) == "int" {
                b.ins(&format!("i64 CONV {} int.i64", cur[&0]))
            } else {
                cur[&0].clone()
            };
            let three = b.ki64(3);
            let one = b.ki64(1);
            let modulus = b.ki64(1 << 60);
            let product = b.ins(&format!("> i64 MULOV {x} {three}"));
            let sum = b.ins(&format!("> i64 ADDOV {product} {one}"));
            let rest = b.ins(&format!("> i64 MOD {sum} {modulus}"));
            let step = b.kint(1);
            let i = b.ins(&format!("> int ADDOV {} {step}", cur[&2]));
            b.ins(&format!("> nil LT {i} {}", cur[&1]));
            BTreeMap::from([(0, rest), (2, i)])
        },
    )
}

/// `wlw(x, n)` computed exactly.
fn wl_expected(x: i64, n: i64) -> i64 {
    let mut x = i128::from(x);
    for _ in 0..n {
        x = (x * 3 + 1).rem_euclid(1 << 60);
    }
    (x % 1_000_003) as i64
}

/// `dbl`: `a = a + a`, an `ADDOV` whose two operands are one value: overflowing it must
/// restore the iteration's `a` (no undo island can recompute it from the result).
/// `rs` whose loop keeps a store `it.current = i` in a register (jit-ir.md §5.10): no store
/// instruction, only deferred-store entries in the snapshots after the first iteration, so
/// an exit through them writes the iteration's `i` into the range iterator (which the
/// interpreter's own loop never touches: `next(it)` tells whether the exit stored it).
/// Exit 0 (the pre-roll) has no entry; exits 1 and 2 have one.
fn rs_trace(header: u32) -> String {
    let mut b = Builder::new();
    let one = b.kint(1);
    b.snap(header, 3, &[]);
    let it = b.ins("val SLOAD #0 #0");
    let n = b.ins("> int SLOAD #1 #0x1");
    let i0 = b.ins("> int SLOAD #2 #0x1");
    let i1 = b.ins(&format!("> int ADDOV {i0} {one}"));
    b.ins(&format!("> nil LT {i1} {n}"));
    let snap = |b: &mut Builder, value: &str| {
        let line = format!(
            "snap {} ins {} pc {header} top 3 depth 0 flags 0 count 0 mcofs 0 \
             [ S{it}.rangeit.current={value} 2:{value} ]",
            b.snaps,
            b.next_ref()
        );
        b.snaps += 1;
        b.lines.push((String::new(), line));
    };
    snap(&mut b, &i1);
    b.ins("> nil LOOP");
    let i2 = b.ins(&format!("> int ADDOV {i1} {one}"));
    snap(&mut b, &i2);
    b.ins(&format!("> nil LT {i2} {n}"));
    b.ins("> nil POLL");
    b.phi_refs.extend([i1.clone(), i2.clone()]);
    b.ins(&format!("int PHI {i1} {i2}"));
    b.text(header)
}

/// `rsw(n)` under [`rs_trace`]: the loop's last `i` when the loop body exits (`n >= 2`), else
/// the untouched iterator's first item.
const fn rs_expected(n: i64) -> i64 {
    if n >= 2 { n } else { 0 }
}

fn dbl_trace(header: u32) -> String {
    loop_text(
        header,
        3,
        &[(0, "int"), (1, "int"), (2, "int")],
        &|b, cur| {
            let one = b.kint(1);
            let a = b.ins(&format!("> int ADDOV {} {}", cur[&0], cur[&0]));
            let i = b.ins(&format!("> int ADDOV {} {one}", cur[&1]));
            b.ins(&format!("> nil LT {i} {}", cur[&2]));
            BTreeMap::from([(0, a), (1, i)])
        },
    )
}

fn p_expected(n: i64) -> i64 {
    let mut a = [0_i128; 28];
    a[0] = 1;
    for _ in 0..n {
        a[0] += 1;
        for k in 1..28 {
            a[k] += a[k - 1];
        }
    }
    a[27].rem_euclid(MODULUS) as i64
}

#[expect(
    clippy::while_float,
    reason = "the Python loop it mirrors compares floats"
)]
fn h_expected(x: f64, y: f64, lim: f64) -> f64 {
    let mut x = x;
    while x < lim {
        x += y;
    }
    x
}

#[test]
fn int_loop_with_overflow_exits() {
    for driver in [Driver::Threaded, Driver::Match] {
        let mut fixture = Fixture::new(config(driver));
        assert_eq!(fixture.int("gw", &[0, 0, 10]), 45);
        let header = fixture.code("g").loops()[0];
        let id = fixture.install("g", &g_trace(header));
        for (s, i, n) in [
            (0, 0, 10),
            (0, 0, 1000),
            (5, 3, 4),
            (0, 0, 0),
            (-7, -100, 100),
        ] {
            assert_eq!(
                fixture.int("gw", &[s, i, n]),
                g_expected(s, i, n),
                "g{:?}",
                (s, i, n)
            );
        }
        // The payload overflows after a few iterations: the guard exits, the interpreter
        // finishes with big ints.
        let big = Value::INT_MAX - 20;
        assert_eq!(fixture.int("gw", &[big, 0, 30]), g_expected(big, 0, 30));
        assert!(fixture.entries(id) >= 5, "the trace ran");
    }
}

#[test]
fn float_loop_and_a_type_guard() {
    for driver in [Driver::Threaded, Driver::Match] {
        let mut fixture = Fixture::new(config(driver));
        let args = [
            Value::from_f64(0.0),
            Value::from_f64(1.0),
            Value::from_f64(3.0),
        ];
        assert!(fixture.call("h", &args).is_float());
        let header = fixture.code("h").loops()[0];
        let id = fixture.install("h", &h_trace(header));
        for (x, y, lim) in [(0.0, 0.5, 100.0), (1.5, 0.1, 2.0), (-3.0, 0.25, 7.125)] {
            let args = [Value::from_f64(x), Value::from_f64(y), Value::from_f64(lim)];
            let result = fixture.call("h", &args);
            assert!(result.is_float());
            assert_eq!(result.as_f64().to_bits(), h_expected(x, y, lim).to_bits());
        }
        // Ints fail the float SLOAD guards: the interpreter runs the loop.
        assert_eq!(fixture.int("h", &[0, 3, 10]), 12);
        assert!(fixture.entries(id) >= 3, "the trace ran");
    }
}

#[test]
fn loop_carried_swap_shuffles_registers() {
    for driver in [Driver::Threaded, Driver::Match] {
        let mut fixture = Fixture::new(config(driver));
        assert_eq!(fixture.int("mw", &[0, 1, 10]), 55);
        let header = fixture.code("m").loops()[0];
        let id = fixture.install("m", &m_trace(header));
        for (a, b, n) in [(0, 1, 30), (3, 4, 2), (0, 1, 1), (0, 1, 100), (5, -8, 40)] {
            assert_eq!(
                fixture.int("mw", &[a, b, n]),
                m_expected(a, b, n),
                "m{:?}",
                (a, b, n)
            );
        }
        assert!(fixture.entries(id) >= 5, "the trace ran");
    }
}

#[test]
fn register_pressure_spills_and_exits_restore_spilled_values() {
    for driver in [Driver::Threaded, Driver::Match] {
        let mut fixture = Fixture::new(config(driver));
        assert_eq!(fixture.int("pw", &[1]), p_expected(1));
        let header = fixture.code("p").loops()[0];
        let id = fixture.install("p", &p_trace(header));
        for n in [0, 1, 2, 5, 10, 40] {
            assert_eq!(fixture.int("pw", &[n]), p_expected(n), "p({n})");
        }
        assert!(fixture.entries(id) >= 5, "the trace ran");
    }
}

#[test]
fn the_assembled_ir_records_registers_and_spill_slots() {
    let text = p_trace(3);
    let mut ir = jit::ir::parse::parse(&text).expect("parses");
    let mut buffer = vec![0_u8; 1 << 16];
    let input = Input {
        calls: &[],
        code_addr: 0x1000,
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
    let origin = buffer.as_ptr() as u64;
    let (assembled, stubs) =
        arm64::assemble_into(&mut ir, &mut buffer, origin, 7, input).expect("assembles");
    assert!(ir.assembled);
    assert!(stubs > 0 && assembled.start < buffer.len());
    assert!(assembled.loop_start.is_some());
    assert_eq!(assembled.snapshots.len(), ir.snaps().len());
    // 29 loop-carried values plus n do not fit 24 registers: some live in spill slots.
    assert!(
        ir.inst_refs().any(|r| ir.ins(r).s() != 0),
        "{}",
        jit::ir::dump::dump(&ir)
    );
    // The stub block: stub 0 is `bl common`, two words after the trace id.
    let at = assembled.code_start + stubs;
    let word = u32::from_le_bytes(buffer[at..at + 4].try_into().expect("word"));
    assert_eq!(word >> 26, 0b10_0101, "bl");
    let trace_id = u32::from_le_bytes(buffer[at - 8..at - 4].try_into().expect("word"));
    assert_eq!(trace_id, 7);
}

#[test]
fn escaping_tuples_are_allocated_by_the_trace_under_gc_stress() {
    // Helper calls only, then the inline size-class bump (jit-ir.md §3.6), which under
    // `--gc-stress` falls to the helper whenever the one-slot cursor is used up.
    for (driver, inline) in [
        (Driver::Threaded, false),
        (Driver::Match, false),
        (Driver::Threaded, true),
        (Driver::Match, true),
    ] {
        let mut fixture = Fixture::new(VmConfig {
            gc_stress: true,
            ..config(driver)
        });
        if inline {
            fixture.alloc = Some(fixture.alloc_fast());
        }
        let header = fixture.code("t").loops()[0];
        let id = fixture.install("t", &t_trace(header));
        for n in [1, 2, 5, 40] {
            // Every allocation collects: the tuples held in registers and spill slots, and
            // the one in the frame at the exit, must survive.
            assert_eq!(fixture.int("tw", &[n]), 2 * (n - 1), "t({n})");
        }
        assert!(fixture.entries(id) >= 4, "the trace ran");
    }
}

#[test]
fn fast_exits_restore_in_machine_code_count_down_and_fall_back() {
    for driver in [Driver::Threaded, Driver::Match] {
        let mut fixture = Fixture::new(config(driver));
        let header = fixture.code("g").loops()[0];
        let id = fixture.install_with("g", &g_exit_trace(header), &[1, 3], None);
        let engine = fixture.engine();
        let used = engine.mcode_used();
        let before = engine.stats().exits;
        let hot = engine.options().hotexit();
        assert!(hot > 4);
        for hit in 1..=3 {
            assert_eq!(fixture.int("gw", &[0, 0, 10]), 45);
            assert_eq!(engine.stats().exits, before + hit);
            assert_eq!(engine.mcode_used() == used, hit < 3, "promotion on the third exit");
        }
        let grown = engine.mcode_used();
        // The other eligible exit is independent and remains cold on its first hit.
        assert_eq!(fixture.int("gw", &[7, 0, 1]), 7);
        assert_eq!(engine.mcode_used(), grown);
        assert_eq!(engine.stats().exits, before + 4);
        // The three slow hits count toward the same hot-exit budget. Intermediate native
        // restores bypass the handler; the hit reaching zero returns to it.
        for _ in 4..hot {
            assert_eq!(fixture.int("gw", &[0, 0, 10]), 45);
            assert_eq!(engine.stats().exits, before + 4);
        }
        assert_eq!(fixture.int("gw", &[0, 0, 10]), 45);
        assert_eq!(engine.stats().exits, before + 5);
        assert!(fixture.entries(id) > 10, "the trace ran");
    }
}

/// The entry trace of `r(n, acc)` (word 1 on, ENTER done by the engine): `n > 0`, then the
/// self-call `r(n - 1, acc + n)` inlined up to the callee's word 1 and linked up-recursively:
/// `CALL r2, r6, #2` (callee base 6, result into r2, resume at word 9, frame size 8).
fn r_trace(function: Value) -> String {
    format!(
        "trace 1 start 1
k K001 none KPRI
k K002 false KPRI
k K003 true KPRI
k K004 int KINT 0
k K006 int KINT 1
k K008 func KOBJ {:#x}
0000 ptr BASE #0 #0
0001 ptr TH
snap 0 ins 0002 pc 1 top 8 depth 0 flags 0 count 0 mcofs 0 [ ]
0002 > int SLOAD #0 #0x1
0003 > int SLOAD #1 #0x1
0004 > nil GT 0002 K004
0005 > int SUBOV 0002 K006
0006 > int ADDOV 0003 0002
snap 1 ins 0007 pc 1 top 14 depth 1 flags 0 count 0 mcofs 0 [ F6:K008/2/9/0/2 6:0005 7:0006 ]
",
        function.to_bits() & Value::PAYLOAD_MASK
    )
}

#[test]
fn up_recursion_links_enter_the_trace_again_one_frame_up() {
    for driver in [Driver::Threaded, Driver::Match] {
        let mut fixture = Fixture::new(config(driver));
        // The entry anchor can be patched once the code has run.
        assert_eq!(fixture.int("rw", &[3]), 6);
        let function = fixture.global("r");
        let link = UpRecLink {
            extent: 14,
            frames: 1,
            check: true,
            poll: false,
            target: None,
        };
        let id = fixture.install_with("r", &r_trace(function), &[], Some(link));
        for n in [0_i64, 1, 2, 10, 100, 500] {
            // Every level runs the trace: the link writes the callee frame and recurses in
            // machine code; `n <= 0` exits and the interpreter returns through the frames.
            assert_eq!(fixture.int("rw", &[n]), n * (n + 1) / 2, "r({n})");
        }
        assert!(fixture.entries(id) >= 6, "the trace ran");
        // Past the recursion limit the depth guard exits and the interpreter raises.
        let function = fixture.global("rw");
        let deep = Value::int(100_000).expect("immediate");
        let raised = call::call_python(
            fixture.interpreter.main_context_mut(),
            function,
            &[deep],
            Value::NONE,
        )
        .is_err();
        assert!(raised, "RecursionError");
        let _ = fixture.interpreter.main_context_mut().rt.take_exception();
    }
}

#[test]
fn wide_int_loops_run_in_i64_and_exits_restore_big_ints() {
    for driver in [Driver::Threaded, Driver::Match] {
        let mut fixture = Fixture::new(config(driver));
        let header = fixture.code("wl").loops()[0];
        let id = fixture.install("wl", &wl_trace(header));
        // Past 40 iterations `x` leaves the immediate range: the exit allocates a big int.
        for (x, n) in [(1, 1), (5, 2), (7, 10), (123, 45), (2, 200)] {
            assert_eq!(
                fixture.int("wlw", &[x, n]),
                wl_expected(x, n),
                "wl({x}, {n})"
            );
        }
        assert!(fixture.entries(id) >= 4, "the trace ran");
    }
}

#[test]
fn fast_exits_box_immediate_wide_ints_and_leave_big_ones_to_the_handler() {
    for driver in [Driver::Threaded, Driver::Match] {
        let mut fixture = Fixture::new(config(driver));
        let header = fixture.code("wl").loops()[0];
        // Exit 1 (the loop body's guards) restores the wide `x` and the int `i`. It resumes at
        // the loop header, where the anchor enters the trace again and leaves at once through
        // the pre-roll's exit 0 (the handler): only exit 1's handler count tells the paths
        // apart.
        let id = fixture.install_with("wl", &wl_trace(header), &[1], None);
        let handled =
            |fixture: &mut Fixture| fixture.engine().trace(id).expect("installed").exits(1);
        // `x` stays an immediate int: the fast block boxes it.
        for (x, n) in [(5, 2), (7, 10), (3, 20), (5, 3), (1, 6)] {
            assert_eq!(
                fixture.int("wlw", &[x, n]),
                wl_expected(x, n),
                "wl({x}, {n})"
            );
        }
        assert_eq!(
            handled(&mut fixture),
            3,
            "after promotion immediate wide ints leave through the fast block"
        );
        // Past the immediate range the block falls back to the handler's big int.
        for (x, n) in [(123, 45), (2, 200)] {
            assert_eq!(
                fixture.int("wlw", &[x, n]),
                wl_expected(x, n),
                "wl({x}, {n})"
            );
        }
        assert!(handled(&mut fixture) > 3, "big ints take the handler");
        assert!(fixture.entries(id) >= 4, "the trace ran");
    }
}

#[test]
fn inline_list_and_instance_allocation_run_without_the_helper() {
    for driver in [Driver::Threaded, Driver::Match] {
        // `--gc-verify` checks every inline object's header, bitmap bits and payload at each
        // collection; `--gc-stress` makes most allocations take the helper after a refill.
        for stress in [false, true] {
            let mut fixture = Fixture::new(VmConfig {
                gc_verify: true,
                gc_stress: stress,
                ..config(driver)
            });
            fixture.alloc = Some(fixture.alloc_fast());
            let header = fixture.code("lt").loops()[0];
            let list = fixture.install("lt", &lt_trace(header));
            let class = fixture.global("P").addr() as u64;
            let header = fixture.code("ot").loops()[0];
            let object = fixture.install("ot", &ot_trace(header, class));
            for n in [1, 2, 5, 40, 1000] {
                assert_eq!(fixture.int("ltw", &[n]), 2 * (n - 1) + 2, "lt({n})");
                assert_eq!(fixture.int("otw", &[n]), n + 4, "ot({n})");
            }
            assert!(fixture.entries(list) >= 5, "the list trace ran");
            assert!(fixture.entries(object) >= 5, "the instance trace ran");
        }
    }
}

#[test]
fn inline_tuple_allocation_runs_without_the_helper() {
    for driver in [Driver::Threaded, Driver::Match] {
        // `--gc-verify` checks every inline tuple's header, bitmap bits and payload at each
        // collection.
        let mut fixture = Fixture::new(VmConfig {
            gc_verify: true,
            ..config(driver)
        });
        fixture.alloc = Some(fixture.alloc_fast());
        let header = fixture.code("t").loops()[0];
        let id = fixture.install("t", &t_trace(header));
        for n in [1, 2, 5, 40, 1000] {
            assert_eq!(fixture.int("tw", &[n]), 2 * (n - 1), "t({n})");
        }
        assert!(fixture.entries(id) >= 5, "the trace ran");
        fixture
            .interpreter
            .main_context_mut()
            .rt
            .heap()
            .verify()
            .expect("the last unflushed allocation run is visible to the verifier");
    }
}

#[test]
fn dead_spill_slots_beyond_the_pair_range_are_cleared_before_a_call() {
    for driver in [Driver::Threaded, Driver::Match] {
        let mut fixture = Fixture::new(VmConfig {
            gc_stress: true,
            ..config(driver)
        });
        let header = fixture.code("t").loops()[0];
        let id = fixture.install("t", &t_spill_trace(header));
        for n in [1, 2, 5, 40] {
            assert_eq!(fixture.int("tw", &[n]), 2 * (n - 1), "t({n})");
        }
        assert!(fixture.entries(id) >= 4, "the trace ran");
    }
}

#[test]
fn deferred_stores_are_written_by_the_exit_handler_and_fast_exits() {
    for (driver, fast) in [
        (Driver::Threaded, false),
        (Driver::Match, false),
        (Driver::Threaded, true),
        (Driver::Match, true),
    ] {
        let mut fixture = Fixture::new(VmConfig {
            gc_verify: true,
            ..config(driver)
        });
        let header = fixture.code("rs").loops()[0];
        let exits: &[u32] = if fast { &[2] } else { &[] };
        let id = fixture.install_with("rs", &rs_trace(header), exits, None);
        for n in [2, 3, 10, 500] {
            assert_eq!(
                fixture.int("rsw", &[n]),
                rs_expected(n),
                "rs({n}), fast {fast}"
            );
        }
        // Exit 2 resumes at the loop header, where the anchor enters the trace again and
        // leaves at once through the pre-roll's exit 0: exit 2's own handler count tells
        // whether its fast block did the stores.
        let handled = fixture.engine().trace(id).expect("installed").exits(2);
        if fast {
            assert_eq!(handled, 3, "the promoted exit stores in machine code");
        } else {
            assert_eq!(handled, 4, "the handler writes the stores");
        }
        for n in [0, 1] {
            assert_eq!(
                fixture.int("rsw", &[n]),
                rs_expected(n),
                "rs({n}), fast {fast}"
            );
        }
        assert!(fixture.entries(id) >= 4, "the trace ran");
    }
}

#[test]
fn doubling_overflow_exits_restore_the_operand() {
    for driver in [Driver::Threaded, Driver::Match] {
        let mut fixture = Fixture::new(config(driver));
        let header = fixture.code("dbl").loops()[0];
        let id = fixture.install("dbl", &dbl_trace(header));
        for (a, n) in [(1_i64, 10_i64), (1, 46), (1, 50), (3, 60), (1 << 45, 3)] {
            let expected = (i128::from(a) << n).rem_euclid(MODULUS) as i64;
            assert_eq!(fixture.int("dblw", &[a, n]), expected, "dbl({a}, {n})");
        }
        assert!(fixture.entries(id) >= 5, "the trace ran");
    }
}

/// Builds a canonical `S=1` post-test `a[i] = a[i] + k` IR trace with `extra_gprs` live `i64`
/// invariants and `extra_fprs` live `flt` invariants held in `POLL`'s snapshot to test register
/// pressure boundaries and controlled poll resumption.
fn vector_add_trace(header: u32, exit_pc: u32, extra_gprs: usize, extra_fprs: usize) -> String {
    let total_slots = 4 + extra_gprs + extra_fprs;
    let mut out = String::new();
    let _ = writeln!(out, "trace 1 start {header}");
    out.push_str("k K001 none KPRI\n");
    out.push_str("k K002 false KPRI\n");
    out.push_str("k K003 true KPRI\n");
    out.push_str("k K004 i64 KI64 1\n");
    out.push_str("0000 ptr BASE #0 #0\n");
    out.push_str("0001 ptr TH\n");
    let _ = writeln!(
        out,
        "snap 0 ins 0002 pc {header} top {total_slots} depth 0 flags 0 count 0 mcofs 0 [ ]"
    );
    out.push_str("0002 > obj SLOAD #0 #0x21\n");
    out.push_str("0003 > int SLOAD #1 #0x21\n");
    out.push_str("0004 i64 CONV 0003 int.i64\n");
    out.push_str("0005 > int SLOAD #2 #0x21\n");
    out.push_str("0006 + i64 CONV 0005 int.i64\n");
    out.push_str("0007 > flt SLOAD #3 #0x21\n");
    out.push_str("0008 ptr FLOAD 0002 jsta.cell\n");
    out.push_str("0009 i64 FLOAD 0002 jsta.byte_offset\n");
    out.push_str("0010 ptr FLOAD 0008 backing.data\n");
    out.push_str("0011 ptr ADD 0010 0009\n");

    let mut next = 12_u32;
    let mut poll_extras = String::new();
    for g in 0..extra_gprs {
        let slot = 4 + g;
        let _ = writeln!(out, "{next:04} > int SLOAD #{slot} #0x21");
        let _ = write!(poll_extras, " {slot}:{next:04}");
        next += 1;
    }
    for f in 0..extra_fprs {
        let slot = 4 + extra_gprs + f;
        let _ = writeln!(out, "{next:04} > flt SLOAD #{slot} #0x21");
        let _ = write!(poll_extras, " {slot}:{next:04}");
        next += 1;
    }

    let lp = next;
    let _ = writeln!(
        out,
        "snap 1 ins {lp:04} pc {header} top {total_slots} depth 0 flags 0 count 0 mcofs 0 [ 2:0006 ]"
    );
    let _ = writeln!(out, "{lp:04} > nil LOOP");
    next += 1;
    let aref = next;
    let _ = writeln!(out, "{aref:04} ptr AREF 0011 0006");
    next += 1;
    let xload = next;
    let _ = writeln!(out, "{xload:04} flt XLOAD {aref:04} #0x3");
    next += 1;
    let fadd = next;
    let _ = writeln!(out, "{fadd:04} flt ADD {xload:04} 0007");
    next += 1;
    let _ = writeln!(out, "{next:04} nil XSTORE {aref:04} {fadd:04}");
    next += 1;
    let adv = next;
    let _ = writeln!(out, "{adv:04} + i64 ADD 0006 K004");
    next += 1;
    let _ = writeln!(
        out,
        "snap 2 ins {next:04} pc {exit_pc} top {total_slots} depth 0 flags 16 count 0 mcofs 0 [ 2:{adv:04} ]"
    );
    let _ = writeln!(out, "{next:04} > nil LT {adv:04} 0004");
    next += 1;
    let _ = writeln!(
        out,
        "snap 3 ins {next:04} pc {header} top {total_slots} depth 0 flags 0 count 0 mcofs 0 [ 2:{adv:04}{poll_extras} ]"
    );
    let _ = writeln!(out, "{next:04} > nil POLL");
    next += 1;
    let _ = writeln!(out, "{next:04} i64 PHI 0006 {adv:04}");
    out
}

/// Stand-in memory matching the exact `Field::JsTa*` and `BackingCell` byte offsets for
/// direct native AArch64 execution tests.
#[repr(C, align(8))]
struct FakeBackingCell {
    bytes: [u8; 64],
}

#[repr(C, align(8))]
struct FakeTypedArray {
    bytes: [u8; 96],
}

impl FakeTypedArray {
    fn new(
        cell: &mut FakeBackingCell,
        data: *mut f64,
        byte_offset: usize,
        len: usize,
        total_bytes: usize,
    ) -> Self {
        use jit::ir::Field;
        use vm::js_runtime::buffers::BackingCell;
        let write_u64 = |buf: &mut [u8], off: usize, v: u64| {
            buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
        };
        cell.bytes.fill(0);
        write_u64(
            &mut cell.bytes,
            Field::BackingData.offset() as usize,
            data as u64,
        );
        write_u64(
            &mut cell.bytes,
            Field::BackingByteLen.offset() as usize,
            total_bytes as u64,
        );
        cell.bytes[BackingCell::STATE_OFFSET] = BackingCell::PRIVATE_STATE;
        write_u64(&mut cell.bytes, BackingCell::EXPORT_COUNT_OFFSET, 0);

        let mut view = Self { bytes: [0; 96] };
        write_u64(
            &mut view.bytes,
            Field::JsTaCell.offset() as usize,
            (cell as *mut FakeBackingCell) as u64,
        );
        write_u64(
            &mut view.bytes,
            Field::JsTaByteOffset.offset() as usize,
            byte_offset as u64,
        );
        write_u64(
            &mut view.bytes,
            Field::JsTaLength.offset() as usize,
            len as u64,
        );
        write_u64(
            &mut view.bytes,
            Field::JsTaByteEnd.offset() as usize,
            (byte_offset + len * 8) as u64,
        );
        view.bytes[Field::JsTaFlags.offset() as usize] = 0;
        view
    }
}

#[test]
fn vector_map_respects_register_pressure_and_falls_back_cleanly() {
    use jit::asm::{VectorReject, VectorStatus};

    for (extra_gprs, extra_fprs, expect_vec) in [
        (0, 0, true),
        (17, 0, true),   // 24 - 1 (PHI) - 1 (limit) - 17 = 5 free GPRs -> fits
        (18, 0, false),  // 4 free GPRs < 5 -> Pressure fallback
        (0, 28, true),   // 32 - 28 = 4 free FPRs -> fits
        (0, 29, false),  // 3 free FPRs < 4 -> Pressure fallback
    ] {
        let text = vector_add_trace(4, 16, extra_gprs, extra_fprs);
        let mut ir = jit::ir::parse::parse(&text).expect("parses");
        let mut buffer = vec![0_u8; 1 << 15];
        let origin = buffer.as_ptr() as u64;
        let input = Input {
            calls: &[],
            code_addr: 0x1000,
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
            vector_header: Some(4),
        };
        let (assembled, exit_stubs) = arm64::assemble_into(&mut ir, &mut buffer, origin, 1, input)
            .expect("assembles without error under pressure");
        let marks = assembled.marks.expect("marks");
        let (_, status) = marks.vector.expect("vector status recorded");
        let code = &buffer[assembled.code_start..assembled.code_start + exit_stubs];
        let mut has_vec_insn = false;
        for (i, chunk) in code.chunks_exact(4).enumerate() {
            let word = u32::from_le_bytes(chunk.try_into().unwrap());
            let dec = isa::arm64::decode(word, origin + (assembled.code_start + i * 4) as u64);
            if dec.text.starts_with("ldr q")
                || dec.text.starts_with("str q")
                || dec.text.contains(".2d")
            {
                has_vec_insn = true;
            }
        }
        if expect_vec {
            assert!(
                matches!(status, VectorStatus::Emitted { .. }),
                "expected Emitted for ({extra_gprs}, {extra_fprs}), got {status:?}"
            );
            assert!(
                has_vec_insn,
                "expected NEON instructions for ({extra_gprs}, {extra_fprs})"
            );
        } else {
            assert_eq!(
                status,
                VectorStatus::Rejected(VectorReject::Pressure),
                "expected Pressure for ({extra_gprs}, {extra_fprs})"
            );
            assert!(
                !has_vec_insn,
                "unexpected NEON instructions after Pressure decline for ({extra_gprs}, {extra_fprs})"
            );
        }
    }
}

#[test]
fn vector_map_pending_poll_and_controlled_mid_chunk_poll_resume_precisely() {
    use isa::arm64::{self as enc, AddSub, Addr, Cond, Gpr, IntMem, Width};
    use jit::asm::VectorStatus;
    use jit::ir::Field;

    const EXIT_PC: u32 = 16;
    const N: usize = 24;

    let mut fixture = Fixture::new(config(Driver::Threaded));
    let code = fixture.code("g");
    let header = code.loops()[0];
    let code_addr = code.at(0).addr() as u64;
    let text = vector_add_trace(header, EXIT_PC, 0, 0);
    let ir = jit::ir::parse::parse(&text).expect("parses");

    let poll_countdown = core::sync::atomic::AtomicI64::new(1000);
    let counter_addr = poll_countdown.as_ptr() as u64;

    let spec = TraceSpec {
        code,
        anchor: header,
        kind: AnchorKind::Loop,
    };
    let trace_id = fixture
        .engine()
        .install_trace(spec, &mut |reservation, id| {
            let mut ir = ir.clone();
            let origin = reservation.lo() as u64;
            let input = Input {
                calls: jit::helpers::table(),
                code_addr,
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
                vector_header: Some(header),
            };
            let (assembled, stubs) =
                arm64::assemble_into(&mut ir, reservation.buffer(), origin, id, input)
                    .map_err(|error: AsmError| Abort(error.reason()))?;
            let marks = assembled.marks.expect("marks");
            let (adv_ref, status) = marks.vector.expect("vector status");
            assert!(matches!(
                status,
                VectorStatus::Emitted {
                    scalar_strip: 1,
                    op_count: 1,
                    ..
                }
            ));

            // Locate the single backward `b.hs again` inside `advance`'s code region.
            let idx = marks.ins.iter().position(|&(r, _)| r == adv_ref).unwrap();
            let adv_start = marks.ins[idx].1;
            let adv_end = if idx == 0 {
                marks.tail
            } else {
                marks.ins[idx - 1].1
            };
            let mut back_pos = None;
            let mut again_pos = None;
            let buf = reservation.buffer();
            let mut pos = adv_start;
            while pos < adv_end {
                let word = u32::from_le_bytes(buf[pos..pos + 4].try_into().unwrap());
                let dec = isa::arm64::decode(word, origin + pos as u64);
                if let Some(target_addr) = dec.target
                    && target_addr < origin + pos as u64
                {
                    back_pos = Some(pos);
                    again_pos = Some((target_addr - origin) as usize);
                }
                pos += 4;
            }
            let back_pos = back_pos.expect("vector backedge b.hs");
            let again_pos = again_pos.expect("vector again label");

            // Emit a test-only controlled poll trampoline immediately below `assembled.code_start`:
            // decrements `poll_countdown`; on 0 sets `th.poll = 1` before branching to `again:`.
            let mut tramp: Vec<u32> = Vec::new();
            let seq = enc::imm_sequence(Gpr::X16, counter_addr).unwrap();
            tramp.extend_from_slice(seq.words());
            tramp.push(enc::ldst(IntMem::LdrX, Gpr::X17, Addr::Scaled(Gpr::X16, 0)).unwrap());
            tramp.push(
                enc::add_imm(AddSub::Subs, Width::X, Gpr::X17, Gpr::X17, 1, false).unwrap(),
            );
            tramp.push(enc::ldst(IntMem::StrX, Gpr::X17, Addr::Scaled(Gpr::X16, 0)).unwrap());
            tramp.push(enc::b_cond(Cond::Ne, 12).unwrap());
            // Set `Thread::POLL_ASYNC_EXC` (4) so `service_poll` raises the armed test
            // exception when present, or clears cleanly when none is armed.
            tramp.push(
                enc::move_wide(
                    enc::MoveWide::Movz,
                    Width::W,
                    Gpr::X17,
                    abi::Thread::POLL_ASYNC_EXC as u16,
                    0,
                )
                .unwrap(),
            );
            tramp.push(
                enc::ldst(
                    IntMem::Strh,
                    Gpr::X17,
                    Addr::Scaled(Gpr::X20, Field::ThPoll.offset() as i64),
                )
                .unwrap(),
            );
            let tramp_bytes = (tramp.len() + 1) * 4;
            let tramp_start = assembled.code_start - tramp_bytes;
            let b_again_pos = tramp_start + tramp.len() * 4;
            tramp.push(enc::b(again_pos as i64 - b_again_pos as i64).unwrap());
            for (i, word) in tramp.iter().enumerate() {
                let at = tramp_start + i * 4;
                buf[at..at + 4].copy_from_slice(&word.to_le_bytes());
            }
            let old_word = u32::from_le_bytes(buf[back_pos..back_pos + 4].try_into().unwrap());
            let new_word = enc::with_branch_offset(old_word, tramp_start as i64 - back_pos as i64)
                .expect("trampoline in b.cond range");
            buf[back_pos..back_pos + 4].copy_from_slice(&new_word.to_le_bytes());

            Ok(Placed {
                start: tramp_start,
                entry: assembled.start,
                exit_stubs: assembled.code_start + stubs - tramp_start,
                fast_exits: Default::default(),
                snapshots: assembled.snapshots,
                roots: assembled.roots,
                samples: Box::default(),
                fused: Box::default(),
            })
        })
        .expect("installs vector poll trace");

    let trace = fixture.engine().trace(trace_id).expect("installed");
    let th = fixture.interpreter.main_context_mut().thread_ptr();

    let mut backing = vec![0.0_f64; N + 2];
    let canary_lo = f64::from_bits(0xdead_beef_1234_5678);
    let canary_hi = f64::from_bits(0xfeed_face_8765_4321);
    let orig: Vec<f64> = (0..N).map(|i| (i as f64) * 1.5 - 3.25).collect();
    let reset = |backing: &mut [f64]| {
        backing[0] = canary_lo;
        backing[1..1 + N].copy_from_slice(&orig);
        backing[1 + N] = canary_hi;
    };

    let mut cell = FakeBackingCell { bytes: [0; 64] };
    let view = FakeTypedArray::new(&mut cell, backing.as_mut_ptr(), 8, N, (N + 2) * 8);
    let view_val = Value::from_bits(
        jit::ir::types::box_bits(
            jit::ir::IrType::OBJ,
            (&view as *const FakeTypedArray) as u64,
        )
        .unwrap(),
    );

    let run_once = |start_i: i64| -> (u64, i64) {
        unsafe {
            let base = (*th).stack_start.add(8);
            base.add(0).write(view_val);
            base.add(1).write(Value::int(N as i64).unwrap());
            base.add(2).write(Value::int(start_i).unwrap());
            base.add(3).write(Value::from_f64(1.0));
            let word = jit::entry::x2_jit_enter(th, base, trace.entry, core::ptr::null());
            (word, base.add(2).read().as_int())
        }
    };

    let exc = {
        let rt = &mut fixture.interpreter.main_context_mut().rt;
        let _ = rt.raise(objects::error::Exc::RuntimeError, "poll stop");
        rt.take_exception()
    };

    // Case 1: pending poll already set before entering vector loop (armed async exc stops
    // right at the POLL exit so we can inspect the exact interrupted state before resuming).
    reset(&mut backing);
    poll_countdown.store(1000, core::sync::atomic::Ordering::Relaxed);
    fixture
        .interpreter
        .main_context_mut()
        .request_async_exception(exc);
    let (word, resumed) = run_once(0);
    assert_eq!(word, vm::jit_api::EXIT_RAISE, "poll exit stops via async exception");
    assert_eq!(
        unsafe { (*th).pc },
        code.at(header),
        "poll exit resumes at loop header PC"
    );
    assert_eq!(
        resumed, 1,
        "poll before first vector chunk stops right after S=1 scalar strip"
    );
    assert_eq!(backing[0].to_bits(), canary_lo.to_bits());
    assert_eq!(backing[1].to_bits(), (orig[0] + 1.0).to_bits());
    for i in 1..N {
        assert_eq!(
            backing[1 + i].to_bits(),
            orig[i].to_bits(),
            "untouched suffix at {i}"
        );
    }
    assert_eq!(backing[1 + N].to_bits(), canary_hi.to_bits());
    let _ = fixture.interpreter.main_context_mut().rt.take_exception();
    unsafe {
        (*th).poll.store(0, core::sync::atomic::Ordering::Relaxed);
    }
    let (word, done_i) = run_once(resumed);
    assert_eq!(word, vm::jit_api::EXIT_CONTINUE);
    assert_eq!(done_i, N as i64);
    for i in 0..N {
        assert_eq!(
            backing[1 + i].to_bits(),
            (orig[i] + 1.0).to_bits(),
            "element {i} after resume"
        );
    }
    assert_eq!(backing[0].to_bits(), canary_lo.to_bits());
    assert_eq!(backing[1 + N].to_bits(), canary_hi.to_bits());

    // Case 2: controlled poll requested AFTER 2 committed vector chunks (1 + 2*4 = 9).
    // Arm the async exception, clear the poll bit until the trampoline fires after 2 chunks.
    reset(&mut backing);
    poll_countdown.store(2, core::sync::atomic::Ordering::Relaxed);
    fixture
        .interpreter
        .main_context_mut()
        .request_async_exception(exc);
    unsafe {
        (*th).poll.store(0, core::sync::atomic::Ordering::Relaxed);
    }
    let (word, resumed) = run_once(0);
    assert_eq!(word, vm::jit_api::EXIT_RAISE, "controlled mid-chunk poll stopped");
    assert_eq!(
        poll_countdown.load(core::sync::atomic::Ordering::Relaxed),
        0,
        "controlled poll fired after exactly 2 vector chunks"
    );
    assert_eq!(
        unsafe { (*th).pc },
        code.at(header),
        "mid-chunk poll exit resumes at loop header PC"
    );
    assert_eq!(
        resumed, 9,
        "controlled poll after 2 vector chunks must resume at i = 9"
    );
    assert_eq!(backing[0].to_bits(), canary_lo.to_bits());
    for i in 0..9 {
        assert_eq!(
            backing[1 + i].to_bits(),
            (orig[i] + 1.0).to_bits(),
            "committed prefix element {i}"
        );
    }
    for i in 9..N {
        assert_eq!(
            backing[1 + i].to_bits(),
            orig[i].to_bits(),
            "untouched suffix element {i}"
        );
    }
    assert_eq!(backing[1 + N].to_bits(), canary_hi.to_bits());

    // Clear exception and resume from i = 9: must finish [9..24) with zero duplicate writes.
    let _ = fixture.interpreter.main_context_mut().rt.take_exception();
    unsafe {
        (*th).poll.store(0, core::sync::atomic::Ordering::Relaxed);
    }
    poll_countdown.store(1000, core::sync::atomic::Ordering::Relaxed);
    let (word, done_i) = run_once(resumed);
    assert_eq!(word, vm::jit_api::EXIT_CONTINUE);
    assert_eq!(done_i, N as i64);
    for i in 0..N {
        assert_eq!(
            backing[1 + i].to_bits(),
            (orig[i] + 1.0).to_bits(),
            "non-idempotent transform applied once at {i}"
        );
    }
    assert_eq!(backing[0].to_bits(), canary_lo.to_bits());
    assert_eq!(backing[1 + N].to_bits(), canary_hi.to_bits());

    // Case 3: seamless native poll resumption (no async exception armed, poll fires after
    // 2 chunks, Engine::exit services poll and re-enters trace natively with zero duplicates).
    reset(&mut backing);
    poll_countdown.store(2, core::sync::atomic::Ordering::Relaxed);
    unsafe {
        (*th).poll.store(0, core::sync::atomic::Ordering::Relaxed);
    }
    let (word, done_i) = run_once(0);
    assert_eq!(word, vm::jit_api::EXIT_CONTINUE);
    assert!(
        poll_countdown.load(core::sync::atomic::Ordering::Relaxed) < 0,
        "controlled poll fired and resumed natively through subsequent vector chunks"
    );
    assert_eq!(done_i, N as i64);
    for i in 0..N {
        assert_eq!(
            backing[1 + i].to_bits(),
            (orig[i] + 1.0).to_bits(),
            "seamless poll resume applied non-idempotent transform once at {i}"
        );
    }
    assert_eq!(backing[0].to_bits(), canary_lo.to_bits());
    assert_eq!(backing[1 + N].to_bits(), canary_hi.to_bits());
}
