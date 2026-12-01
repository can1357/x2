//! The native `wasm` module end to end: Python programs compile, instantiate and call
//! modules built with `wasm::test_builder`, covering argument and result conversion,
//! exports by attribute and subscript, host callbacks and exception propagation, nested
//! re-entrancy into the same instance (including a trap caught between two `WebAssembly`
//! frames), zero-copy linear memory, imported memories and globals, `externref`s, and the
//! collector under stress (host callbacks and `externref`s rooted only through instances).

#![cfg(not(target_os = "emscripten"))]

mod support;

use objects::{Gc, dict, intern};
use vm::{VmThread, call, function};
use wasm::test_builder::ModuleBuilder;
use wasm::types::{InitExpr, MemArg, Op, ValType};

const I32: ValType = ValType::I32;
const I64: ValType = ValType::I64;
const F64: ValType = ValType::F64;
const EXTERN: ValType = ValType::ExternRef;
const WORD: MemArg = MemArg {
    align: 2,
    offset: 0,
};

/// `add`, `swap` (two results), `add64`, `addf`, `div` (`i32.div_s`), `nothing` and the
/// immutable global `seven`.
fn basic_module() -> Vec<u8> {
    let mut m = ModuleBuilder::new();
    let add = m.func(&[I32, I32], &[I32], |f| {
        f.local_get(0).local_get(1).op(Op::I32Add);
    });
    m.export_func("add", add);
    let swap = m.func(&[I32, I32], &[I32, I32], |f| {
        f.local_get(1).local_get(0);
    });
    m.export_func("swap", swap);
    let add64 = m.func(&[I64, I64], &[I64], |f| {
        f.local_get(0).local_get(1).op(Op::I64Add);
    });
    m.export_func("add64", add64);
    let addf = m.func(&[F64, F64], &[F64], |f| {
        f.local_get(0).local_get(1).op(Op::F64Add);
    });
    m.export_func("addf", addf);
    let div = m.func(&[I32, I32], &[I32], |f| {
        f.local_get(0).local_get(1).op(Op::I32DivS);
    });
    m.export_func("div", div);
    let nothing = m.func(&[], &[], |_| {});
    m.export_func("nothing", nothing);
    let seven = m.global(I32, false, InitExpr::I32Const(7));
    m.export_global("seven", seven);
    m.build()
}

/// Imports `env.cb: (i32) -> i32` and `env.pair: (i32) -> (i32, i32)`; exports
/// `run(x) = cb(x) + 1`, `sum_pair(x) = a + b where (a, b) = pair(x)` and `div`.
fn host_module() -> Vec<u8> {
    let mut m = ModuleBuilder::new();
    let cb = m.import_func("env", "cb", &[I32], &[I32]);
    let pair = m.import_func("env", "pair", &[I32], &[I32, I32]);
    let run = m.func(&[I32], &[I32], |f| {
        f.local_get(0).call(cb).i32_const(1).op(Op::I32Add);
    });
    m.export_func("run", run);
    let sum_pair = m.func(&[I32], &[I32], |f| {
        f.local_get(0).call(pair).op(Op::I32Add);
    });
    m.export_func("sum_pair", sum_pair);
    let div = m.func(&[I32, I32], &[I32], |f| {
        f.local_get(0).local_get(1).op(Op::I32DivS);
    });
    m.export_func("div", div);
    m.build()
}

/// One exported memory page (at most four) with `hello` at 100; `load`, `store`, `size`
/// and `grow`.
fn memory_module() -> Vec<u8> {
    let mut m = ModuleBuilder::new();
    let memory = m.memory(1, Some(4));
    m.export_memory("memory", memory);
    m.active_data(memory, 100, b"hello");
    let load = m.func(&[I32], &[I32], |f| {
        f.local_get(0).op(Op::I32Load(WORD));
    });
    m.export_func("load", load);
    let store = m.func(&[I32, I32], &[], |f| {
        f.local_get(0).local_get(1).op(Op::I32Store(WORD));
    });
    m.export_func("store", store);
    let size = m.func(&[], &[I32], |f| {
        f.op(Op::MemorySize(0));
    });
    m.export_func("size", size);
    let grow = m.func(&[I32], &[I32], |f| {
        f.local_get(0).op(Op::MemoryGrow(0));
    });
    m.export_func("grow", grow);
    m.build()
}

/// Imports memory `env.mem` and the mutable `i32` global `env.g`; exports `load`, `get_g`
/// and `set_g`.
fn shared_module() -> Vec<u8> {
    let mut m = ModuleBuilder::new();
    m.import_memory("env", "mem", 1, None);
    let g = m.import_global("env", "g", I32, true);
    let load = m.func(&[I32], &[I32], |f| {
        f.local_get(0).op(Op::I32Load(WORD));
    });
    m.export_func("load", load);
    let get_g = m.func(&[], &[I32], |f| {
        f.global_get(g);
    });
    m.export_func("get_g", get_g);
    let set_g = m.func(&[I32], &[], |f| {
        f.local_get(0).global_set(g);
    });
    m.export_func("set_g", set_g);
    m.build()
}

/// Imports `env.make: () -> externref`; exports `ident(externref) -> externref`,
/// `fresh() = make()` and the two-slot `externref` table `tab`.
fn refs_module() -> Vec<u8> {
    let mut m = ModuleBuilder::new();
    let make = m.import_func("env", "make", &[], &[EXTERN]);
    let ident = m.func(&[EXTERN], &[EXTERN], |f| {
        f.local_get(0);
    });
    m.export_func("ident", ident);
    let fresh = m.func(&[], &[EXTERN], |f| {
        f.call(make);
    });
    m.export_func("fresh", fresh);
    let tab = m.table(EXTERN, 2, None);
    m.export_table("tab", tab);
    m.build()
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut out, byte| {
        write!(out, "{byte:02x}").expect("write to String");
        out
    })
}

/// Fills the `@NAME@` placeholders of `source` with the test binaries.
fn with_modules(source: &str) -> String {
    source
        .replace("@BASIC@", &hex(&basic_module()))
        .replace("@HOST@", &hex(&host_module()))
        .replace("@MEMORY@", &hex(&memory_module()))
        .replace("@SHARED@", &hex(&shared_module()))
        .replace("@REFS@", &hex(&refs_module()))
}

fn run(vm: &mut VmThread, source: &str) {
    let unit = support::compile(vm, source, "<wasm test>");
    let code = vm
        .load_code(&unit)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    let globals = dict::new(&mut vm.rt).expect("globals");
    let namespace = Gc::<dict::Dict>::exact(globals).expect("dict");
    let name = intern::intern_static(&mut vm.rt, "__name__").expect("name key");
    let value = intern::intern_static(&mut vm.rt, "__main__").expect("module name");
    dict::setitem(&mut vm.rt, namespace, name, value).expect("module name");
    let function = function::new(vm, code, globals, vm.builtins()).expect("function");
    call::run_with_locals(vm, function, globals)
        .unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
}

fn check(source: &str, stress: bool) {
    let mut interp = support::start(support::config(vm::Driver::Match, false, false));
    let vm = interp.main_context_mut();
    builtins::install(vm).unwrap_or_else(|_| panic!("{}", support::describe_pending(vm)));
    if stress {
        vm.rt.heap_mut().set_verify(true);
        vm.rt.heap_mut().set_stress(gc::Stress::On);
    }
    run(vm, &with_modules(source));
}

const BASICS: &str = r#"
import wasm

BASIC = bytes.fromhex("@BASIC@")
HOST = bytes.fromhex("@HOST@")

assert issubclass(wasm.WasmError, Exception)
for name in ("CompileError", "LinkError", "TrapError"):
    assert issubclass(getattr(wasm, name), wasm.WasmError), name

# Compilation from every bytes-like source.
for source in (BASIC, bytearray(BASIC), memoryview(BASIC)):
    module = wasm.compile(source)
    assert isinstance(module, wasm.Module)
    assert module.instantiate().exports.add(1, 1) == 2
module = wasm.Module(BASIC)
assert ("add", "func") in module.exports
assert ("seven", "global") in module.exports
assert module.imports == ()
assert wasm.compile(HOST).imports == (("env", "cb", "func"), ("env", "pair", "func"))
listing = module.disasm()
assert isinstance(listing, str) and listing

for bad in (b"not wasm", b"\0asm\x02\0\0\0", b"\0asm\x01\0\0\0\xff"):
    try:
        wasm.compile(bad)
    except wasm.CompileError:
        pass
    else:
        raise AssertionError(bad)

# Calls through attributes, subscripts and `Instance.call`.
inst = wasm.instantiate(BASIC)
assert isinstance(inst, wasm.Instance)
assert wasm.instantiate(module).exports.add(2, 2) == 4
ex = inst.exports
assert ex is inst.exports
assert ex.add(10, 32) == 42
assert ex["add"](1, 2) == 3
assert ex.add is ex.add
assert inst.call("add", 3, 4) == 7
assert "add" in ex and "nope" not in ex and 5 not in ex
assert len(ex) == 7
assert sorted(ex) == ["add", "add64", "addf", "div", "nothing", "seven", "swap"]
assert "swap" in dir(ex)
try:
    ex.nope
except AttributeError:
    pass
else:
    raise AssertionError("missing export attribute")
try:
    ex["nope"]
except KeyError:
    pass
else:
    raise AssertionError("missing export key")
assert inst.memory is None

# Signatures and conversions.
assert isinstance(ex.add, wasm.Func)
assert ex.add.params == ("i32", "i32") and ex.add.results == ("i32",)
assert ex.swap.results == ("i32", "i32")
assert ex.swap(1, 2) == (2, 1)
assert ex.nothing() is None
assert ex.add(0xFFFFFFFF, 1) == 0
assert ex.add(-1, 0) == -1
assert ex.add(0x7FFFFFFF, 1) == -0x80000000
assert ex.add(True, 1) == 2
assert ex.add64(2**64 - 1, 1) == 0
assert ex.add64(2**63, 0) == -2**63
assert ex.add64(2**40, 2**40) == 2**41
assert ex.addf(1.5, 2) == 3.5
assert ex.seven.value == 7 and ex.seven.type == "i32" and ex.seven.mutable is False
for args, error in (((2**32, 0), OverflowError), ((-2**31 - 1, 0), OverflowError),
                    ((1.5, 1), TypeError), ((1,), TypeError), ((1, 2, 3), TypeError)):
    try:
        ex.add(*args)
    except error:
        pass
    else:
        raise AssertionError(args)
try:
    ex.add64(2**64, 0)
except OverflowError:
    pass
else:
    raise AssertionError("i64 overflow")

# Traps.
for args, code in (((1, 0), "integer divide by zero"), ((-2**31, -1), "integer overflow")):
    try:
        ex.div(*args)
    except wasm.TrapError as error:
        assert error.code == code, error.code
        assert isinstance(error, wasm.WasmError)
    else:
        raise AssertionError(args)
assert ex.div(7, 2) == 3

# Link errors.
try:
    wasm.instantiate(HOST)
except wasm.LinkError:
    pass
else:
    raise AssertionError("missing imports")
try:
    wasm.instantiate(HOST, {"env": {"cb": 5, "pair": 6}})
except wasm.LinkError:
    pass
else:
    raise AssertionError("non-callable import")
"#;

const HOST_CALLS: &str = r#"
import wasm

HOST = bytes.fromhex("@HOST@")

def env(cb, pair=lambda x: (x, x)):
    return {"env": {"cb": cb, "pair": pair}}

calls = []
def double(x):
    calls.append(x)
    return x * 2

inst = wasm.instantiate(HOST, env(double))
assert inst.exports.run(5) == 11
assert calls == [5]
assert wasm.instantiate(HOST, env(double, lambda x: (x, x + 1))).exports.sum_pair(10) == 21
assert wasm.instantiate(HOST, env(double, lambda x: [x, 2])).exports.sum_pair(10) == 12

# A Python exception propagates unchanged out of `WebAssembly`.
def boom(x):
    raise ValueError("boom")

failing = wasm.instantiate(HOST, env(boom))
try:
    failing.exports.run(1)
except ValueError as error:
    assert type(error) is ValueError and str(error) == "boom"
else:
    raise AssertionError("expected ValueError")
assert failing.exports.div(9, 3) == 3

for bad in (lambda x: "nope", lambda x: 2**40):
    try:
        wasm.instantiate(HOST, env(bad)).exports.run(1)
    except (TypeError, OverflowError):
        pass
    else:
        raise AssertionError("bad host result")
try:
    wasm.instantiate(HOST, env(double, lambda x: (1, 2, 3))).exports.sum_pair(1)
except TypeError:
    pass
else:
    raise AssertionError("wrong result count")

# Python -> WebAssembly -> Python -> the same instance.
holder = {}
def reenter(x):
    return holder["inst"].exports.div(x, 2)
holder["inst"] = wasm.instantiate(HOST, env(reenter))
assert holder["inst"].exports.run(10) == 6

# The inner call traps; Python catches it and returns a fallback to the outer frame.
guarded_holder = {}
def guarded(x):
    try:
        return guarded_holder["inst"].exports.div(x, 0)
    except wasm.TrapError as error:
        assert error.code == "integer divide by zero"
        return -100
guarded_holder["inst"] = wasm.instantiate(HOST, env(guarded))
assert guarded_holder["inst"].exports.run(7) == -99
assert guarded_holder["inst"].exports.run(7) == -99

# An uncaught inner trap unwinds the outer frames as the same TrapError.
unguarded_holder = {}
def unguarded(x):
    return unguarded_holder["inst"].exports.div(x, 0)
unguarded_holder["inst"] = wasm.instantiate(HOST, env(unguarded))
try:
    unguarded_holder["inst"].exports.run(1)
except wasm.TrapError as error:
    assert error.code == "integer divide by zero"
else:
    raise AssertionError("expected TrapError")

# Deep alternation: run(3) -> cb(3) -> run(2) -> ... -> cb(0).
deep_holder = {}
depth = []
def deep(x):
    depth.append(x)
    if x > 0:
        return deep_holder["inst"].exports.run(x - 1)
    return 100
deep_holder["inst"] = wasm.instantiate(HOST, env(deep))
assert deep_holder["inst"].exports.run(3) == 104
assert depth == [3, 2, 1, 0]

# A re-exported Func of one instance can be imported by another.
first = wasm.instantiate(HOST, env(double))
second = wasm.instantiate(HOST, env(first.exports.run))
assert second.exports.run(5) == 12
"#;

const MEMORY: &str = r#"
import struct
import wasm

MEMORY = bytes.fromhex("@MEMORY@")
SHARED = bytes.fromhex("@SHARED@")
PAGE = 65536

inst = wasm.instantiate(MEMORY)
ex = inst.exports
mem = inst.memory
assert isinstance(mem, wasm.Memory)
assert mem is ex.memory and mem is ex["memory"]
assert len(mem) == PAGE and mem.size == 1 and mem.byte_length == PAGE and mem.maximum == 4
assert mem[100:105] == b"hello" and bytes(mem)[100:105] == b"hello"

mv = memoryview(mem)
assert len(mv) == PAGE and not mv.readonly
mv[0:4] = b"\x2a\x00\x00\x00"
assert ex.load(0) == 42
ex.store(8, 0x01020304)
assert mem[8:12] == bytes([4, 3, 2, 1]) and mem[8] == 4 and mem[-PAGE + 8] == 4
mem[12] = 255
assert ex.load(12) == 255
mem[16:20] = b"\x01\x00\x00\x00"
assert ex.load(16) == 1
assert mem[16:20:2] == b"\x01\x00"
struct.pack_into("<i", mem, 32, -5)
assert struct.unpack_from("<i", mem, 32) == (-5,)
assert ex.load(32) == -5

assert mem.grow(1) == 1 and mem.size == 2 and ex.size() == 2
ex.store(PAGE + 4, 7)
assert mem.read(PAGE + 4, 4) == b"\x07\x00\x00\x00"
assert ex.grow(1) == 2 and mem.size == 3 and len(mem) == 3 * PAGE
assert ex.grow(5) == -1
try:
    mem.grow(5)
except ValueError:
    pass
else:
    raise AssertionError("grow past maximum")
assert mv[0] == 42
mv.release()

mem.write(200, b"abc")
assert mem.read(200, 3) == b"abc"
for action in (lambda: mem.read(len(mem) - 1, 2), lambda: mem.write(len(mem), b"x")):
    try:
        action()
    except ValueError:
        pass
    else:
        raise AssertionError("out of bounds")
try:
    mem[len(mem)]
except IndexError:
    pass
else:
    raise AssertionError("index out of range")
try:
    ex.load(len(mem))
except wasm.TrapError as error:
    assert error.code == "out of bounds memory access"
else:
    raise AssertionError("expected an out-of-bounds trap")

# A memory and a global created by Python, shared by two instances.
shared_mem = wasm.Memory(1, 2)
assert shared_mem.size == 1 and shared_mem.maximum == 2
g = wasm.Global("i32", 5, mutable=True)
imports = {"env": {"mem": shared_mem, "g": g}}
a = wasm.instantiate(SHARED, imports)
b = wasm.instantiate(SHARED, imports)
assert a.memory is None
shared_mem.write(0, b"\x09\x00\x00\x00")
assert a.exports.load(0) == 9 and b.exports.load(0) == 9
memoryview(shared_mem)[4:8] = (1234).to_bytes(4, "little")
assert a.exports.load(4) == 1234
assert a.exports.get_g() == 5
g.value = 17
assert a.exports.get_g() == 17 and b.exports.get_g() == 17
b.exports.set_g(99)
assert g.value == 99 and a.exports.get_g() == 99
assert shared_mem.grow(1) == 1
shared_mem.write(PAGE, b"\x05\x00\x00\x00")
assert a.exports.load(PAGE) == 5

const = wasm.Global("f64", 1.5)
assert const.value == 1.5 and const.mutable is False and const.type == "f64"
try:
    const.value = 2.0
except TypeError:
    pass
else:
    raise AssertionError("immutable global")
# A v128 is an unsigned 128-bit int (its bytes little-endian); negatives wrap.
vec = wasm.Global("v128", -1, mutable=True)
assert vec.type == "v128" and vec.value == 2**128 - 1
vec.value = 2**127
assert vec.value == 2**127
vec.value = -(2**127)
assert vec.value == 2**127
vec.value = 0x0F0E0D0C0B0A09080706050403020100
assert vec.value.to_bytes(16, "little") == bytes(range(16))
for out_of_range in (2**128, -(2**127) - 1):
    try:
        vec.value = out_of_range
    except OverflowError:
        pass
    else:
        raise AssertionError("v128 out of range")
for bad in ({"env": {"mem": shared_mem, "g": const}}, {"env": {"mem": g, "g": g}}):
    try:
        wasm.instantiate(SHARED, bad)
    except wasm.LinkError:
        pass
    else:
        raise AssertionError("incompatible import")
"#;

const REFS: &str = r#"
import wasm

REFS = bytes.fromhex("@REFS@")

made = ["made"]
inst = wasm.instantiate(REFS, {"env": {"make": lambda: made}})
ex = inst.exports
marker = object()
assert ex.ident(marker) is marker
assert ex.ident(None) is None
assert ex.ident(5) == 5 and ex.ident(0.0) == 0.0 and ex.ident(2.5) == 2.5
assert ex.fresh() is made

tab = ex.tab
assert isinstance(tab, wasm.Table) and tab.size == 2 and len(tab) == 2
tab.set(0, "x")
assert tab.get(0) == "x" and tab.get(1) is None
assert tab.grow(1, marker) == 2 and tab.get(2) is marker
try:
    tab.get(3)
except IndexError:
    pass
else:
    raise AssertionError("table index out of range")

own = wasm.Table("externref", 1, 2)
own.set(0, 1)
assert own.get(0) == 1
assert wasm.Table("funcref", 1).get(0) is None
"#;

const GC_STRESS: &str = r#"
import gc
import wasm

HOST = bytes.fromhex("@HOST@")
REFS = bytes.fromhex("@REFS@")

def make_instance():
    log = []
    def cb(x):
        junk = [list(range(5)) for _ in range(3)]
        gc.collect()
        log.append(len(junk))
        return x + len(junk)
    return wasm.instantiate(HOST, {"env": {"cb": cb, "pair": lambda x: (x, [x][0])}}), log

inst, log = make_instance()
gc.collect()
total = 0
for i in range(10):
    total += inst.exports.run(i)
assert total == sum(i + 4 for i in range(10))
assert len(log) == 10
assert inst.exports.sum_pair(4) == 8

run = inst.exports.run
del inst
gc.collect()
assert run(1) == 5

refs = wasm.instantiate(REFS, {"env": {"make": lambda: [1, 2, 3]}})
tab = refs.exports.tab
tab.set(0, [4, 5, 6])
fresh = refs.exports.fresh()
gc.collect()
assert tab.get(0) == [4, 5, 6]
assert fresh == [1, 2, 3]
assert refs.exports.ident({"k": 1}) == {"k": 1}
del refs
gc.collect()
assert tab.get(0) == [4, 5, 6]
"#;

#[test]
fn compile_call_convert_and_trap() {
    check(BASICS, false);
}

#[test]
fn host_callbacks_exceptions_and_reentrancy() {
    check(HOST_CALLS, false);
}

#[test]
fn linear_memory_and_shared_imports() {
    check(MEMORY, false);
}

#[test]
fn externrefs_and_tables() {
    check(REFS, false);
}

#[test]
fn load_from_path() {
    let path = std::env::temp_dir().join(format!("x2-wasm-{}.wasm", std::process::id()));
    std::fs::write(&path, basic_module()).expect("write test module");
    let source = format!(
        "import wasm\nPATH = {:?}\nassert wasm.load(PATH).instantiate().exports.add(2, 3) == 5\n\
         assert wasm.compile(PATH).instantiate().exports.add(4, 3) == 7\n\
         try:\n    wasm.load(PATH + '.missing')\nexcept FileNotFoundError:\n    pass\n\
         else:\n    raise AssertionError('missing file')\n",
        path.to_str().expect("UTF-8 temp path")
    );
    check(&source, false);
    std::fs::remove_file(&path).expect("remove test module");
}

#[test]
fn gc_stress_keeps_callbacks_and_externrefs_alive() {
    check(GC_STRESS, true);
}
