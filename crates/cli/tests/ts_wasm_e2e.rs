//! `TypeScript` and `WebAssembly` through the `x2` binary end to end: the TS core language
//! and type erasure, JS (not Python) semantics, dict-backed JS objects that leave Python
//! untouched, Python ↔ TS calls in both directions, TS loops under the interpreter, the
//! tracing JIT and the baseline tier, `--dump=bc`, WASI binaries run directly, and one
//! program where TS, `WebAssembly` and Python share an instance and its linear memory.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

use wasm::test_builder::ModuleBuilder;
use wasm::types::{MemArg, Op, ValType};

const I32: ValType = ValType::I32;
const WORD: MemArg = MemArg {
    align: 2,
    offset: 0,
};

/// Distinguishes scratch directories of tests running in parallel in one process.
static COUNTER: AtomicUsize = AtomicUsize::new(0);

/// A fresh directory for one test's files, removed on drop.
struct Scratch {
    dir: PathBuf,
}

impl Scratch {
    fn new(name: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "x2_ts_wasm_{name}_{}_{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create the scratch directory");
        Self { dir }
    }

    /// Writes `contents` to `name` inside the directory and returns its path.
    fn write(&self, name: &str, contents: impl AsRef<[u8]>) -> PathBuf {
        let path = self.dir.join(name);
        std::fs::write(&path, contents).expect("write a scratch file");
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Run allocation-triggered collections in the fixture, not during interpreter bootstrap.
const GC_WORKLOAD: &str = "gc-workload";

/// Runs `x2 <flags> <script> <args>` with deterministic hashing, inside the script's directory.
fn run(flags: &[&str], script: &Path, args: &[&str]) -> Output {
    let workload = flags.contains(&GC_WORKLOAD).then(|| {
        let source = std::fs::read_to_string(script).expect("read GC workload");
        let fixture = script.with_added_extension("gc").with_added_extension(
            script.extension().expect("JavaScript workload extension"),
        );
        std::fs::write(
            &fixture,
            format!(
                "import {{ set_threshold as $__x2_gc }} from \"py:gc\";\n\
                 $__x2_gc(1);\n{source}"
            ),
        )
        .expect("write GC workload");
        fixture
    });
    let script = workload.as_deref().unwrap_or(script);
    Command::new(env!("CARGO_BIN_EXE_x2"))
        .args(flags.iter().copied().filter(|&flag| flag != GC_WORKLOAD))
        .arg(script)
        .args(args)
        .current_dir(script.parent().expect("script directory"))
        .env("PYTHONHASHSEED", "0")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run x2")
}

/// Runs `script` expecting success; returns `(stdout, stderr)`.
fn run_ok(flags: &[&str], script: &Path) -> (String, String) {
    let output = run(flags, script, &[]);
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        output.status.success(),
        "x2 {flags:?} {} failed ({:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
        script.display(),
        output.status
    );
    (stdout, stderr)
}

#[test]
fn js_function_can_address_more_than_65536_attribute_sites() {
    let scratch = Scratch::new("wide_attr_sites");
    let accesses = "    o.pad;\n".repeat(1 << 16);
    let script = scratch.write("main.js", format!(
        "function many(o, pad) {{\n\
             if (pad) {{\n{accesses}    }}\n\
             let result = 0;\n\
             for (let i = 0; i < 32; i++) {{\n\
                 o.after = o.before + 1;\n\
                 result = o.method();\n\
             }}\n\
             return result;\n\
         }}\n\
         console.log(many({{pad: 1, before: 39, method() {{ return this.after + 2; }}}}, false));\n"
    ));
    for flags in [
        &["--jit=off", "--baseline=off"][..],
        &["--jit=off", "--baseline=always"],
        &["--jit=on", "--baseline=off", "--jit-hotloop=2"],
        &[],
    ] {
        assert_eq!(run_ok(flags, &script).0, "42\n");
    }
}

#[test]
fn js_lexical_lifetimes_keep_only_active_bindings() {
    let s = Scratch::new("js_scope_lifetime");
    s.write("scope_probe.py", "import sys\ndef has(name):\n    return name in sys._getframe(1).f_locals\n");
    let script = s.write("main.js", r#"
import {has} from "py:scope_probe";
function fail() { throw 7; }
function scopes() {
    const keep = {v: 1};
    if (keep.v !== 1) throw "bad initial value";
    let captured;
    for (let i = 0; i < 8; i++) {
        if (has("row")) throw "stale iteration";
        const row = {i};
        if (!has("row")) throw "missing in-scope binding";
        if (i === 3) { const value = row; captured = () => value.i; }
        if (i < 2) continue;
        if (i === 5) break;
    }
    if (has("i") || has("row") || captured() !== 3) throw "loop exit";
    try {
        { const temporary = {}; if (has("temporary")) fail(); }
    } catch (error) {
        if (has("temporary") || !has("error") || error !== 7) throw "catch entry";
    }
    if (has("error") || !has("keep")) throw "catch exit";
    let sum = 0;
    for (let j = 0; j < 3; j++) {
        try { const gone = {}; continue; }
        finally { if (has("gone") || !has("j")) throw "finally scope"; sum += j; }
    }
    return sum;
}
console.log(scopes());
"#);
    for flags in [
        &["--jit=off", "--baseline=off"][..],
        &["--baseline=always"],
        &["--jit=on", "--jit-hotloop=2"],
    ] {
        let mut flags = flags.to_vec();
        flags.push("--js-keep-dead-locals");
        assert_eq!(run_ok(&flags, &script).0, "3\n");
    }
}

#[test]
fn js_gc_prunes_only_dead_unobserved_slots() {
    let s = Scratch::new("js_gc_live_locals");
    s.write("live_probe.py", r#"
import gc, sys
def observe():
    frame = sys._getframe(1)
    before = int("dead" in frame.f_locals)
    gc.collect(0)
    assert before == int("dead" in frame.f_locals)
    return before
def caller():
    return sys._getframe(1)
def has_dead(frame):
    return int("dead" in frame.f_locals)
def fail():
    gc.collect(0)
    raise ValueError("test")
def python_control():
    dead = object()
    gc.collect(0)
    return int("dead" in sys._getframe().f_locals)
"#);
    let script = s.write("main.js", r#"
import {observe, caller, has_dead, fail, python_control} from "py:live_probe";
function escaped() {
    const dead = {v:5};
    if (dead.v !== 5) throw "setup";
    return caller();
}
function ordinary(i) {
    const dead = {v:i};
    if (dead.v !== i) throw "setup";
    const cell = {v:i};
    const read = () => cell.v;
    let saved = {v:i+1};
    let present;
    try {
        present = observe();
        saved = fail();
    } catch {
        if (saved.v !== i + 1) throw "lost exceptional edge";
    } finally {
        if (read() !== i || saved.v !== i + 1) throw "lost cell or finally edge";
    }
    return present;
}
function debugScope() {
    debugger;
    const dead = {v:1};
    return dead.v === 1 ? observe() : -1;
}
function evalScope() {
    const dead = {v:2};
    if (eval("dead.v") !== 2) throw "eval";
    return observe();
}
function argumentsScope(a) {
    const dead = {v:a};
    return arguments[0] === dead.v ? observe() : -1;
}
function* generatorScope() {
    const dead = {v:3};
    yield dead.v;
    yield observe();
}
let asyncSeen = -1;
async function asyncScope() {
    const dead = {v:4};
    if (dead.v === 4) asyncSeen = observe();
}
asyncScope();
let sum = 0;
for (let i = 0; i < 18; i++) sum += ordinary(i);
const g = generatorScope();
console.log(sum, has_dead(escaped()), debugScope(), evalScope(), argumentsScope(3), g.next().value, g.next().value, asyncSeen, python_control());
"#);
    for tier in [
        &["--jit=off", "--baseline=off"][..],
        &["--baseline=always"],
        &["--jit=on", "--jit-hotloop=2"],
    ] {
        assert_eq!(run_ok(tier, &script).0, "0 0 1 1 1 3 1 1 1\n");
        let mut exact = tier.to_vec();
        exact.push("--js-keep-dead-locals");
        assert_eq!(run_ok(&exact, &script).0, "18 1 1 1 1 3 1 1 1\n");
    }
}

#[test]
fn js_class_inline_overflow_preserves_keys_and_shadowing() {
    let s = Scratch::new("js_class_inline_overflow");
    let script = s.write(
        "class_inline_overflow.js",
        r#"
const first = Symbol("first"), second = Symbol("second");
class Box {
    constructor() { this.x = 1; this.y = 2; }
    method() { return 7; }
}
function read(o) { return o.method(); }
const a = new Box(), b = new Box();
let sum = 0;
for (let i = 0; i < 100; i++) sum += read(a);
a[first] = 3;
a.extra = 4;
a[second] = 5;
a.x = 6;
delete a.y;
a.y = 8;
a.method = function() { return 9; };
console.log(sum, read(a), read(b), a.x, a[first], a[second]);
console.log(JSON.stringify(Reflect.ownKeys(a).map(String)));
delete a.method;
console.log(read(a), JSON.stringify(Object.keys(a)));
class Dynamic {}
const d = new Dynamic();
d[first] = 1;
d.name = 2;
d[second] = 3;
delete d[first];
d[first] = 4;
console.log(d[first], d[second], JSON.stringify(Reflect.ownKeys(d).map(String)));
class Inline { method() { return 11; } }
const inline = new Inline();
for (let i = 0; i < 100; i++) read(inline);
inline.method = function() { return 12; };
console.log(read(inline));
delete inline.method;
console.log(read(inline));
"#,
    );
    let expected = "700 9 7 6 3 5\n\
[\"x\",\"extra\",\"y\",\"method\",\"Symbol(first)\",\"Symbol(second)\"]\n\
7 [\"x\",\"extra\",\"y\"]\n\
4 3 [\"name\",\"Symbol(second)\",\"Symbol(first)\"]\n\
12\n\
11\n";
    for flags in [
        &["--jit=off", "--baseline=off"][..],
        &["--baseline=always"][..],
        &["--jit=on", "--jit-hotloop=4"][..],
        &["--jit=off", "--baseline=off", GC_WORKLOAD][..],
    ] {
        let (stdout, _) = run_ok(flags, &script);
        assert_eq!(stdout, expected, "{flags:?}");
    }
}

#[test]
fn dquickts_language_fixtures() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/dquickts");
    for name in ["closure.js", "control.js", "operators.js", "type-grammar.ts"] {
        let file = root.join(name);
        run_ok(&["--jit=off", "--baseline=off"], &file);
        run_ok(&["--jit=on", "--jit-hotloop=4"], &file);
    }
}

#[test]
fn javascript_descriptors_do_not_run_on_python_dict_access() {
    let s = Scratch::new("js_descriptors");
    s.write(
        "props.ts",
        r#"
export const obj = { x: 2, count: 0 };
export function run(n: number) {
    let total = 0;
    for (let i = 0; i < n; i++) total += obj.x;
    return total;
}
export function define() {
    Object.defineProperty(obj, "x", {
        configurable: true,
        get() { this.count++; return 3; }
    });
}
export function keepPrototype() {
    Object.setPrototypeOf(obj, { marker: 42 });
}
export function inherited() { return obj.marker; }
export function copy() {
    const key = Symbol("key");
    const source = { get x() { this.count++; return 4; }, [key]: 2, count: 0 };
    const { x, ...rest } = source;
    const copy = { ...source };
    return x === 4 && !("x" in rest) && rest[key] === 2 && copy.x === 4
        && copy[key] === 2 && source.count === 2;
}
"#,
    );
    let main = s.write(
        "main.py",
        r#"
from props import obj, run, define, copy, keepPrototype, inherited
from gc import collect

assert type(obj) is dict
assert run(2000) == 4000
define()
collect()
assert obj["count"] == 0
assert run(2000) == 6000
assert obj["count"] == 2000
del obj["x"]
obj["x"] = 7
assert run(2000) == 14000
assert obj["count"] == 2000
assert copy()
keepPrototype()
obj.clear()
collect()
assert "marker" not in obj
assert inherited() == 42
"#,
    );
    run_ok(&["--jit=on", "--jit-hotloop=4", "--gc-verify"], &main);
}

#[test]
fn javascript_arguments_keeps_original_inputs_across_arrow_capture() {
    let s = Scratch::new("ts_arguments");
    let main = s.write(
        "args.ts",
        r#"
function collect(first = 100, ...rest: number[]) {
    const original = () => arguments;
    first = 20;
    const args = original();
    if (Array.isArray(args) || args.length !== 2 || !(1 in args)) throw new Error("arguments shape");
    return args["0"] + args[1] + rest[0];
}
const owner = { capture() { return () => arguments[0]; } };
if (collect(2, 10) !== 22 || owner.capture(42)() !== 42) throw new Error("arguments inputs");
"#,
    );
    run_ok(&[], &main);
}

#[test]
fn symbols_keep_identity_as_dict_properties() {
    let s = Scratch::new("ts_symbols");
    s.write(
        "keys.ts",
        "export const key = Symbol.for('test');\nexport const SymbolKey = Symbol('test');\n",
    );
    let main = s.write(
        "main.ts",
        r#"
import { key, SymbolKey } from "./keys.js";
const same = Symbol.for("test");
const obj = { [key]: 40, [SymbolKey]() { return 2; } };
if (key !== same || key === SymbolKey || Symbol.keyFor(key) !== "test") throw new Error("identity");
if (typeof key !== "symbol" || String(SymbolKey) !== "Symbol(test)") throw new Error("symbol primitive");
if (Object.keys(obj).length !== 0 || !(key in obj) || !Object.hasOwn(obj, same)) throw new Error("symbol enumeration");
if (Object.getOwnPropertySymbols(obj)[1] !== SymbolKey) throw new Error("symbol reflection");
class Method {
    [SymbolKey]() { return 2; }
}
class Child extends Method {}
if (new Child()[SymbolKey]() !== 2) throw new Error("computed class method");
console.log(obj[same] + obj[SymbolKey]());
delete obj[key];
if (key in obj) throw new Error("symbol deletion");

function Receiver(value) { this.x = 1; return value; }
function total(value) {
    let sum = 0;
    for (let i = 0; i < 2000; i++) sum += new Receiver(value).x;
    return sum;
}
if (total({ x: 2 }) !== 4000 || total(0n) !== 2000 || total(key) !== 2000) {
    throw new Error("constructor result must distinguish boxed primitives from objects");
}
"#,
    );
    for flags in [
        &["--jit=off", "--baseline=off"][..],
        &["--jit=on", "--jit-hotloop=4"],
        &["--jit=off", "--baseline=always"],
    ] {
        let (stdout, _) = run_ok(flags, &main);
        assert_eq!(stdout, "42\n");
    }
}

#[test]
fn mixed_literal_preserves_python_order_and_js_own_key_order() {
    let s = Scratch::new("mixed_literal_order");
    s.write("rows.ts", r#"
export const row = { x: 0 }, first = Symbol("tag"), second = Symbol("tag");
export function jsKeys() {
    const keys = Reflect.ownKeys(row);
    return keys.length === 5 && keys[0] === "1" && keys[1] === "x" && keys[2] === "y"
        && keys[3] === first && keys[4] === second;
}
export function tag() {
    Object.defineProperty(row, second, { value: 4, configurable: true, writable: true });
}
"#);
    let main = s.write("main.py", r#"
from rows import row, first, second, jsKeys, tag
from gc import collect
keys = row.keys()
row[first] = 1
row['x'] = ['live']
collect()
assert list(row.items()) == [('x', ['live']), (first, 1)]
row['1'] = 2
row['y'] = 3
tag()
assert list(keys) == ['x', first, '1', 'y', second]
assert jsKeys() and len(row) == 5 and row.copy() == row
assert row.popitem() == (second, 4) and row.pop(first) == 1
assert list(row.values()) == [['live'], 2, 3]
"#);
    for flags in [&["--jit=off", "--baseline=off"][..], &["--jit=on", "--jit-hotloop=4"]] {
        run_ok(flags, &main);
    }
}

#[test]
fn frozen_node_modules_are_cached_outside_python_importlib() {
    let s = Scratch::new("ts_path");
    let main = s.write(
        "main.ts",
        r#"
import path from "node:path";
import pathAgain from "node:path";
import { modules } from "py:sys";
if (path !== pathAgain) throw new Error("builtin loaded twice");
if ("node:path" in modules) throw new Error("builtin leaked into sys.modules");
console.log(path.posix.normalize("/usr//lib/../bin/"));
console.log(path.win32.join("C:\\", "one", "two"));
"#,
    );
    let (stdout, _) = run_ok(&[], &main);
    assert_eq!(stdout, "/usr/bin/\nC:\\one\\two\n");
}

#[test]
fn js_host_globals_and_python_keyword_calls_preserve_runtime_boundaries() {
    let s = Scratch::new("ts_host_globals");
    s.write(
        "helper.py",
        "def assemble(head, *, tail, flag=True):\n    return head + tail if flag else 'wrong'\n",
    );
    let main = s.write(
        "main.ts",
        r#"
import { callKw } from "internal:py";
import { assemble } from "./helper.py";
import * as builtins from "py:builtins";
import path from "path";
import nodePath from "node:path";

if (path !== nodePath) throw new Error("bare Node module resolves differently");
if (callKw(assemble, ["a"], { tail: "b", flag: undefined }) !== "ab") {
    throw new Error("keyword calls must leave omitted keywords to Python");
}
if (encodeURI("https://x/é#🙂") !== "https://x/%C3%A9#%F0%9F%99%82" ||
    decodeURI("%2f%EF%AC%81") !== "%2fﬁ" || decodeURIComponent("%2f") !== "/") {
    throw new Error("URI codecs mishandle reserved characters or Unicode");
}
let rejected = false;
try { decodeURIComponent("%ED%A0%80"); } catch (e) { rejected = e instanceof URIError; }
if (!rejected) throw new Error("URI decoder accepted an encoded surrogate");

function privateFrame() {
    const target = {};
    Error.captureStackTrace(target, privateFrame);
    return target;
}
const stack = privateFrame();
if (!stack.stack.includes("main.ts:") || stack.stack.includes("at privateFrame") ||
    Object.keys(stack).length !== 0) {
    throw new Error("stack capture did not omit its helper or is enumerable");
}
if ("URIError" in builtins || "Buffer" in builtins) throw new Error("JS globals leaked into Python");
console.log("host ok");
"#,
    );
    assert_eq!(run_ok(&[], &main).0, "host ok\n");
}

#[test]
fn console_prints_python_values_without_a_js_object_model_as_their_repr() {
    let s = Scratch::new("ts_console_python");
    s.write(
        "helper.py",
        "class Grid:\n    __slots__ = ()\n    def __repr__(self):\n        return 'Grid(\\n  1)'\n",
    );
    let main = s.write(
        "main.ts",
        r#"
import { Grid } from "./helper.py";
import * as builtins from "py:builtins";
import datetime from "py:datetime";

console.log(builtins.tuple([1, 2]), builtins.bytes([65]), builtins);
console.log({ day: datetime.date(2024, 1, 2), grid: Grid() });
console.log(new ArrayBuffer(2), Object.create(null));
"#,
    );
    assert_eq!(
        run_ok(&[], &main).0,
        "[Python tuple: (1, 2)] [Python bytes: b'A'] [Python module: <module 'builtins' (built-in)>]\n\
         {\n  day: [Python date: datetime.date(2024, 1, 2)],\n  grid: [Python Grid: Grid(\n    1)],\n}\n\
         ArrayBuffer(2) [ 0, 0 ] [Object: null prototype] {}\n"
    );
}

#[test]
fn bun_test_compares_python_values_with_python_equality() {
    let s = Scratch::new("ts_bun_test_python");
    let main = s.write(
        "python.test.ts",
        r#"
import { expect, test } from "bun:test";
import * as builtins from "py:builtins";
import datetime from "py:datetime";

test("equal", () => {
    expect(builtins.tuple([1, 2])).toEqual(builtins.tuple([1, 2]));
    expect(builtins.tuple([1, 2])).not.toEqual(builtins.tuple([1, 3]));
    expect(builtins.frozenset([1])).toEqual(builtins.set([1]));
    expect(builtins.frozenset([1])).not.toStrictEqual(builtins.set([1]));
    expect({ d: datetime.date(2024, 1, 2) }).toMatchObject({ d: datetime.date(2024, 1, 2) });
    expect({ d: datetime.date(2024, 1, 2) }).not.toMatchObject({ d: datetime.date(2024, 1, 3) });
});

test("diff", () => {
    expect({ d: datetime.date(2024, 1, 2) }).toEqual({ d: datetime.date(2024, 1, 3) });
});
"#,
    );
    let output = run(&["test"], &main, &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "the diff test must fail:\n{stderr}");
    for line in [
        "-   \"d\": [Python date: datetime.date(2024, 1, 3)],",
        "+   \"d\": [Python date: datetime.date(2024, 1, 2)],",
        "(fail) diff",
        " 1 pass\n 1 fail\n",
    ] {
        assert!(stderr.contains(line), "missing {line:?} in:\n{stderr}");
    }
}

#[test]
fn node_deep_equality_takes_the_python_truth_of_equality() {
    let s = Scratch::new("ts_assert_python");
    // `Vec == Vec` answers an elementwise mask, as numpy arrays do: true or false for one
    // element, `ValueError` for more.
    s.write(
        "helper.py",
        "class Mask:\n    __slots__ = ('same',)\n    def __init__(self, same):\n        self.same = same\n\
         \x20   def __bool__(self):\n        if len(self.same) > 1:\n            raise ValueError('ambiguous')\n\
         \x20       return all(self.same)\n\n\
         class Vec:\n    __slots__ = ('items',)\n    def __init__(self, *items):\n        self.items = items\n\
         \x20   def __eq__(self, other):\n        return Mask([a == b for a, b in zip(self.items, other.items)])\n",
    );
    let main = s.write(
        "main.ts",
        r#"
import assert from "node:assert";
import { isDeepStrictEqual } from "node:util";
import { Vec } from "./helper.py";

console.log(isDeepStrictEqual(Vec(1), Vec(1)), isDeepStrictEqual(Vec(1), Vec(2)), isDeepStrictEqual({ v: Vec(1) }, { v: Vec(2) }));
try {
    assert.deepStrictEqual(Vec(1, 2), Vec(3, 4));
} catch (error) {
    console.log(String(error));
}
"#,
    );
    assert_eq!(run_ok(&[], &main).0, "true false false\nValueError: ambiguous\n");
}

#[test]
fn javascript_arithmetic_takes_python_operators_for_python_values() {
    let s = Scratch::new("ts_python_operators");
    s.write(
        "helper.py",
        "class Vec:\n    __slots__ = ('items',)\n    def __init__(self, *items):\n        self.items = items\n\
         \x20   def __add__(self, k):\n        return Vec(*(x + k for x in self.items))\n\
         \x20   __radd__ = __add__\n\
         \x20   def __truediv__(self, k):\n        return Vec(*(x / k for x in self.items))\n\
         \x20   def __neg__(self):\n        return Vec(*(-x for x in self.items))\n\
         \x20   def __str__(self):\n        return f'Vec{self.items}'\n",
    );
    let main = s.write(
        "main.ts",
        r#"
import { Vec } from "./helper.py";
import * as builtins from "py:builtins";
import datetime from "py:datetime";

const v: any = Vec(1, 2);
console.log(`${v + 1} ${1 + v} ${v / 2} ${-v}`);
console.log(`${datetime.date(2024, 3, 1) - (datetime.date(2024, 1, 1) as any)}`);
console.log("v=" + v, v + "!", `${v > 1}`, `${(v as any) >>> 1}`);
let total: any = Vec(0);
for (let i = 0; i < 2000; i++) total += 1;
console.log(`${total}`);
try {
    builtins.tuple([1]) + 1;
} catch (error) {
    console.log(String(error));
}
"#,
    );
    assert_eq!(
        run_ok(&[], &main).0,
        "Vec(2, 3) Vec(2, 3) Vec(0.5, 1.0) Vec(-1, -2)\n60 days, 0:00:00\nv=Vec(1, 2) Vec(1, 2)! false 0\n\
         Vec(2000,)\nTypeError: can only concatenate tuple (not \"int\") to tuple\n"
    );
}

fn run_cached_ts(source: &Path, cache: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_x2"))
        .arg("-v")
        .arg(source)
        .current_dir(source.parent().expect("source directory"))
        .env("X2_CODE_CACHE", "1")
        .env("XDG_CACHE_HOME", cache)
        .env_remove("PYTHONDONTWRITEBYTECODE")
        .env_remove("PYTHONPYCACHEPREFIX")
        .output()
        .expect("run cached TS entry")
}

/// The object which fulfilled a cache hit for `source`; not a cache creation message.
fn ts_cache_hit(output: &Output, source: &Path) -> Option<PathBuf> {
    let suffix = format!(" matches {}", source.canonicalize().expect("source").display());
    String::from_utf8_lossy(&output.stderr).lines()
        .find_map(|line| Some(PathBuf::from(line.strip_prefix("# ")?.strip_suffix(&suffix)?)))
}

#[test]
fn typescript_file_cache_reuses_and_invalidates_the_compiled_source() {
    let scratch = Scratch::new("ts_file_cache");
    let cache = scratch.dir.join("cache");
    let source = scratch.write("entry.ts", "console.log('first');");
    let invoke = || run_cached_ts(&source, &cache);
    let first = invoke();
    assert!(first.status.success(), "{}", String::from_utf8_lossy(&first.stderr));
    assert_eq!(first.stdout, b"first\n");
    assert!(ts_cache_hit(&first, &source).is_none());

    let second = invoke();
    assert!(second.status.success(), "{}", String::from_utf8_lossy(&second.stderr));
    assert_eq!(second.stdout, b"first\n");
    let object = ts_cache_hit(&second, &source).expect("cached entry");
    // A later append cannot invalidate an earlier immutable extent, but truncating
    // its trailer must. There is only one packed TS object in this cache.
    use std::io::Write;
    assert_eq!(object.file_name().unwrap(), "pack-v1");
    let file = std::fs::OpenOptions::new().write(true).append(true).open(&object).unwrap();
    let end = file.metadata().unwrap().len();
    (&file).write_all(&[0]).unwrap();
    assert_eq!(ts_cache_hit(&invoke(), &source).as_ref(), Some(&object));
    file.set_len(end - 1).unwrap();
    let truncated = invoke();
    assert_eq!(truncated.stdout, b"first\n");
    assert!(ts_cache_hit(&truncated, &source).is_none());

    std::fs::write(&object, b"truncated object").expect("corrupt cache");
    let repaired = invoke();
    assert_eq!(repaired.stdout, b"first\n");
    assert!(ts_cache_hit(&repaired, &source).is_none());

    // A writer replaced the damaged pack as a unit.
    assert_eq!(ts_cache_hit(&invoke(), &source).as_ref(), Some(&object));

    // An unavailable pack falls back to loose objects. Those must still end
    // exactly at their trailer; extra bytes cannot be treated as another object.
    std::fs::remove_file(&object).unwrap();
    std::fs::create_dir(&object).unwrap();
    assert!(ts_cache_hit(&invoke(), &source).is_none());
    let loose = ts_cache_hit(&invoke(), &source).unwrap();
    assert_ne!(loose, object);
    std::fs::OpenOptions::new().append(true).open(&loose).unwrap().write_all(&[0]).unwrap();
    let extended = invoke();
    assert_eq!(extended.stdout, b"first\n");
    assert!(ts_cache_hit(&extended, &source).is_none());

    let mtime = source.metadata().unwrap().modified().unwrap();
    scratch.write("entry.ts", "console.log('other');"); // identical byte length
    std::fs::File::options().write(true).open(&source).unwrap().set_modified(mtime).unwrap();
    let changed = invoke();
    assert!(changed.status.success(), "{}", String::from_utf8_lossy(&changed.stderr));
    assert_eq!(changed.stdout, b"other\n");
    assert!(ts_cache_hit(&changed, &source).is_none());
}

#[test]
fn typescript_file_cache_keys_jsx_modules_by_tsconfig() {
    let scratch = Scratch::new("ts_cache_tsconfig");
    let cache = scratch.dir.join("cache");
    let config = |factory: &str| {
        scratch.write("tsconfig.json", &format!(r#"{{ "compilerOptions": {{ "jsx": "react", "jsxFactory": "{factory}" }} }}"#));
    };
    let source = scratch.write("view.tsx",
        "function h(tag: string) { return 'h:' + tag; }\nfunction g(tag: string) { return 'g:' + tag; }\nconsole.log(<div />);");
    let invoke = || run_cached_ts(&source, &cache);
    config("h");
    assert_eq!(invoke().stdout, b"h:div\n");
    let warm = invoke();
    assert_eq!(warm.stdout, b"h:div\n");
    let pack = ts_cache_hit(&warm, &source).expect("cached entry");
    // The unchanged source's path record must not serve code compiled for other options.
    config("g");
    let changed = invoke();
    assert_eq!(changed.stdout, b"g:div\n");
    assert!(ts_cache_hit(&changed, &source).is_none());
    assert_eq!(ts_cache_hit(&invoke(), &source).as_ref(), Some(&pack));
    // Both variants stay packed: switching back reuses the first object without compiling.
    config("h");
    let back = invoke();
    assert_eq!(back.stdout, b"h:div\n");
    assert_eq!(ts_cache_hit(&back, &source).as_ref(), Some(&pack));
}

#[test]
fn typescript_file_cache_live_copies_bind_separate_code_and_globals() {
    let scratch = Scratch::new("ts_live_copies");
    let source = "let n = 0; export function next() { return ++n; }\n\
                  export function where() { return import.meta.path; }";
    let a = scratch.write("a.ts", source);
    let b = scratch.write("b.ts", source);
    let main = scratch.write("main.ts", r#"
const a = await import("./a.ts");
const b = await import("./b.ts");
console.log(a.next(), a.next(), b.next(), a.where(), b.where());
"#);
    let run = run_cached_ts(&main, &scratch.dir.join("cache"));
    assert!(run.status.success(), "{}", String::from_utf8_lossy(&run.stderr));
    assert!(ts_cache_hit(&run, &b).is_some());
    assert_eq!(String::from_utf8(run.stdout).unwrap(),
        format!("1 2 1 {} {}\n", a.canonicalize().unwrap().display(), b.canonicalize().unwrap().display()));
}

#[test]
fn typescript_file_cache_relocates_nested_imports_but_not_user_literals() {
    let scratch = Scratch::new("ts_content_cache");
    let cache = scratch.dir.join("cache");
    for dir in ["a", "b"] {
        std::fs::create_dir(scratch.dir.join(dir)).unwrap();
        scratch.write(&format!("{dir}/static.ts"), format!("export default 'static-{dir}';"));
        scratch.write(&format!("{dir}/dynamic.ts"), format!("export default 'dynamic-{dir}';"));
    }
    let original = scratch.dir.canonicalize().unwrap().join("a/main.ts");
    let text = format!(r#"import marker from "./static.ts";
async function child() {{
    const other = await import("./dynamic.ts");
    console.log(marker, other.default, import.meta.path, {:?});
}}
await child();"#, original.to_str().unwrap());
    let a = scratch.write("a/main.ts", &text);
    let b = scratch.write("b/copy.ts", &text);
    let warm = run_cached_ts(&a, &cache);
    assert!(warm.status.success(), "{}", String::from_utf8_lossy(&warm.stderr));
    let relocated = run_cached_ts(&b, &cache);
    assert!(relocated.status.success(), "{}", String::from_utf8_lossy(&relocated.stderr));
    assert!(ts_cache_hit(&relocated, &b).is_some(), "{}", String::from_utf8_lossy(&relocated.stderr));
    assert_eq!(String::from_utf8(relocated.stdout).unwrap(),
        format!("static-b dynamic-b {} {}\n", b.canonicalize().unwrap().display(), original.display()));

    // Forced CommonJS rejects the identical ESM input; loader semantics key the object.
    let cjs = scratch.write("b/copy.cts", text);
    let rejected = run_cached_ts(&cjs, &cache);
    assert!(!rejected.status.success());
    assert!(ts_cache_hit(&rejected, &cjs).is_none());
}

/// A cached function's `Function.prototype.toString` text stays in its blob until asked
/// for; it must come back byte-identical (Latin-1, BMP and astral spellings), before and
/// after the function first runs, and `length` must not need it.
#[test]
fn typescript_file_cache_function_source_text_is_identical() {
    let scratch = Scratch::new("ts_cache_source_text");
    let cache = scratch.dir.join("cache");
    let source = scratch.write("entry.ts", r#"
function café(x: number, y = 2): string { return "é—" + x + y; }
const arrow = (s: string) => `😀 ${s}`;
class Grüße<T> {
    #mark = "—";
    constructor(public value: T) {}
    greet(): string { return "Grüße 😀 " + this.#mark; }
    static make() { return new Grüße(1); }
}
async function* letters() { yield "ß"; }
function plain() { return 1; }
const before = [plain.toString(), letters.toString()];
console.log(café(1), arrow("a"), new Grüße(3).greet(), Grüße.make().value);
for (const f of [café, arrow, Grüße, Grüße.prototype.greet, Grüße.make, letters, plain]) {
    console.log(f.length, JSON.stringify(Function.prototype.toString.call(f)));
}
console.log(JSON.stringify(before));
"#);
    let expected = r#"é—12 😀 a Grüße 😀 — 1
1 "function café(x, y = 2){\nreturn ((\"é—\" + x) + y);\n}"
1 "(s) => `😀 ${s}`"
1 "class Grüße { }"
0 "greet(){\nreturn (\"Grüße 😀 \" + this.#mark);\n}"
0 "make(){\nreturn new (Grüße)(1);\n}"
0 "async function* letters(){\n(yield \"ß\");\n}"
0 "function plain(){\nreturn 1;\n}"
["function plain(){\nreturn 1;\n}","async function* letters(){\n(yield \"ß\");\n}"]
"#;
    for hit in [false, true] {
        let run = run_cached_ts(&source, &cache);
        assert!(run.status.success(), "{}", String::from_utf8_lossy(&run.stderr));
        assert_eq!(ts_cache_hit(&run, &source).is_some(), hit);
        assert_eq!(String::from_utf8(run.stdout).unwrap(), expected);
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn node_fs_native_realpath_resolves_links_before_parent_components() {
    let scratch = Scratch::new("native_realpath");
    std::fs::create_dir_all(scratch.dir.join("target/sub")).unwrap();
    std::os::unix::fs::symlink("target/sub", scratch.dir.join("link")).unwrap();
    let script = scratch.write(
        "realpath.mjs",
        r#"
import { realpath, realpathSync, promises } from "node:fs";
const lookup = "link/..", target = realpathSync("target");
console.log(realpathSync(lookup) !== target, realpathSync.native(lookup) === target);
const bytes = await new Promise((resolve, reject) =>
    realpath.native(lookup, { encoding: "buffer" }, (err, path) => err ? reject(err) : resolve(path)));
console.log(Buffer.isBuffer(bytes), bytes.toString() === target, await promises.realpath(lookup) === target);
try { realpathSync.native("missing/.."); } catch (e) { console.log(e.code, e.syscall, e.path); }
"#,
    );
    let (stdout, _) = run_ok(&[], &script);
    assert_eq!(stdout, "true true\ntrue true true\nENOENT realpath missing/..\n");
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn node_fs_callbacks_and_promises_do_not_block_the_submitter() {
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    let scratch = Scratch::new("fs_completion");
    let script = scratch.write(
        "fifo.mjs",
        r#"
import { mkfifo } from "py:os";
import { readFile, writeFileSync } from "node:fs";
import { readFile as readPromise } from "node:fs/promises";

const path = "pipe";
mkfifo(path);
const write = value => setTimeout(() => writeFileSync(path, value), 10);

const viaCallback = await new Promise((resolve, reject) => {
    readFile(path, "utf8", (error, data) => error === null ? resolve(data) : reject(error));
    write("callback");
});
if (viaCallback !== "callback") throw new Error("wrong callback result");

const pending = readPromise(path, "utf8");
write("promise");
if (await pending !== "promise") throw new Error("wrong promise result");

let pendingRead = false;
try { await readPromise("missing"); } catch (error) { pendingRead = error.code === "ENOENT"; }
if (!pendingRead) throw new Error("lost filesystem rejection");
console.log("fs completion ok");
"#,
    );
    let run = |script: &Path| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_x2"))
            .arg(script)
            .current_dir(&scratch.dir)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start FIFO test");
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if child.try_wait().expect("poll FIFO test").is_some() {
                break child.wait_with_output().expect("collect FIFO test");
            }
            if Instant::now() >= deadline {
                child.kill().expect("stop blocked FIFO test");
                let output = child.wait_with_output().expect("collect blocked FIFO test");
                panic!(
                    "{} blocked the event loop or process exit: {}",
                    script.display(),
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    let output = run(&script);
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(output.stdout, b"fs completion ok\n");

    let exiting = scratch.write(
        "exit.mjs",
        r#"
import { readFile } from "node:fs/promises";
readFile("pipe");
setTimeout(() => process.exit(12), 10);
"#,
    );
    let output = run(&exiting);
    assert_eq!(output.status.code(), Some(12), "{}", String::from_utf8_lossy(&output.stderr));
}

#[cfg(unix)]
#[test]
fn node_fs_promises_preserve_descriptor_offsets_and_copy_symlinks() {
    let scratch = Scratch::new("fs_promises");
    let script = scratch.write(
        "files.mjs",
        r#"
import files, { open, cp, symlink, readlink } from "fs/promises";
import { promises } from "node:fs";
import assert from "node:assert/strict";

assert.equal(files, promises);
assert.equal(require("node:fs/promises"), files);
await files.mkdir("src");
const handle = await open("src/file", "wx+");
try {
    await files.writeFile(handle, ["abc", Buffer.from("def")]);
    const view = Buffer.alloc(4, 0x2d);
    const { bytesRead, buffer } = await handle.read(view, 1, 2, 0);
    assert.equal(buffer, view);
    assert.equal(bytesRead, 2);
    assert.equal(view.toString(), "-ab-");
    await handle.write("!");
    assert.equal((await handle.stat({ bigint: true })).size, 7n);
} finally {
    await handle.close();
}
await assert.rejects(() => handle.readFile(), { code: "EBADF" });
await symlink("file", "src/link");
await cp("src", "dst", { recursive: true, verbatimSymlinks: true });
assert.equal(await readlink("dst/link"), "file");
assert.equal(await files.readFile("dst/link", "utf8"), "abcdef!");
await assert.rejects(() => cp("src", "src/nested", { recursive: true }));
assert.equal(await files.exists("src/nested"), false);
console.log("ok");
"#,
    );
    let (stdout, _) = run_ok(&[], &script);
    assert_eq!(stdout, "ok\n");
}

#[cfg(unix)]
#[test]
fn node_fs_worker_transfer_preserves_handle_on_clone_failure() {
    let scratch = Scratch::new("fs_transfer");
    let script = scratch.write(
        "move.cjs",
        r#"
const { Worker, isMainThread, workerData, parentPort } = require("worker_threads");
const fs = require("fs/promises");
const assert = require("assert/strict");
const { once } = require("events");

async function run() {
    if (!isMainThread) {
        const [handle, alias] = workerData;
        assert.equal(alias, handle);
        await handle.write("worker");
        await handle.close();
        parentPort.postMessage("done");
        return;
    }
    const handle = await fs.open("file", "wx+");
    try {
        const fd = handle.fd;
        assert.throws(() => new Worker(__filename, {
            workerData: [handle, () => 1], transferList: [handle],
        }), { name: "DataCloneError" });
        assert.equal(handle.fd, fd);
        await handle.write("main/");
        const worker = new Worker(__filename, { workerData: [handle, handle], transferList: [handle] });
        assert.equal(handle.fd, -1);
        assert.deepEqual(await once(worker, "message"), ["done"]);
        console.log(await fs.readFile("file", "utf8"));
    } finally {
        await handle.close();
    }
}
run().catch(error => { console.error(error); process.exitCode = 1; });
"#,
    );
    let (stdout, _) = run_ok(&[], &script);
    assert_eq!(stdout, "main/worker\n");
}

#[test]
fn typed_arrays_and_python_memoryviews_share_storage() {
    let s = Scratch::new("ts_buffers");
    s.write(
        "ts_bytes.ts",
        r#"
export const bytes = new Uint8Array(4);
export const words = new BigUint64Array(2);
export function readWord() {
    const n = words[0];
    if (typeof n !== "bigint" || !words.includes(n) || words.includes(42)) {
        throw new Error("64-bit loads must be BigInt");
    }
    return n;
}
new DataView(words.buffer).setBigUint64(8, 0xffffffffffffffffn, true);
export function unwrap(owner: unknown): Uint8Array {
    return new Uint8Array(ArrayBuffer.fromBuffer(owner));
}
export function readLast(): number { return bytes[3]; }
export function setFirst(value: number): void { bytes[0] = value; }
"#,
    );
    let main = s.write(
        "main.py",
        r#"
from ts_bytes import bytes, words, unwrap, readLast, readWord, setFirst

wide = memoryview(words)
assert wide.format == "Q", wide.format
assert wide[1] == 2**64 - 1
wide[0] = 42
assert int(readWord()) == 42

view = memoryview(bytes)
assert view.format == "B", view.format
view[3] = 19
assert readLast() == 19
setFirst(23)
assert view[0] == 23

owner = bytearray(b"abc")
js_view = unwrap(owner)
borrowed = memoryview(js_view)
borrowed[0] = ord("x")
assert owner == b"xbc"
owner[1] = ord("z")
assert borrowed[1] == ord("z")
print(readLast() + view[0])
"#,
    );
    let (stdout, _) = run_ok(&[], &main);
    assert_eq!(stdout, "42\n");
}

#[test]
fn node_buffer_uses_typed_array_views_and_shared_codecs() {
    let s = Scratch::new("ts_node_buffer");
    let main = s.write(
        "main.ts",
        r#"
import { Buffer } from "node:buffer";
const b = Buffer.from("6c7079", "hex");
const view = b.slice(1);
if (!Buffer.isBuffer(view)) throw new Error("slice lost the Buffer class");
view[0] = 97;
const output = Buffer.alloc(4);
if (output.write("😀x") !== 4) throw new Error("UTF-8 code point split");
console.log(b.toString());
console.log(output.toString("hex"));
"#,
    );
    let (stdout, _) = run_ok(&[], &main);
    assert_eq!(stdout, "lay\nf09f9880\n");
}

#[test]
fn typescript_async_uses_the_python_await_protocol() {
    let s = Scratch::new("ts_asyncio");
    s.write(
        "js_tasks.ts",
        r#"
import { sleep } from "py:asyncio";

export async function fetch_value(n: number): Promise<number> {
    const settled = await sleep(0.001, n);
    return settled + 1;
}
"#,
    );
    let main = s.write(
        "main.py",
        r#"
import asyncio
from js_tasks import fetch_value

async def main():
    results = await asyncio.gather(fetch_value(20), fetch_value(20))
    assert sum(results) == 42, results
    assert not hasattr(asyncio.Future, "then")
    return sum(results)

print(asyncio.run(main()))
"#,
    );
    let (stdout, _) = run_ok(&[], &main);
    assert_eq!(stdout, "42\n");
}

#[test]
fn python_coroutine_has_a_then_view_in_typescript() {
    let s = Scratch::new("ts_then");
    s.write("py_tasks.py", "async def fetch():\n    return 41\n");
    let main = s.write(
        "main.ts",
        r#"
import { fetch } from "./py_tasks.py";
console.log(await fetch().then((value: number) => value + 1));
"#,
    );
    let (stdout, _) = run_ok(&[], &main);
    assert_eq!(stdout, "42\n");
}

#[test]
fn python_import_waits_for_typescript_top_level_await() {
    let s = Scratch::new("ts_top_level_await");
    s.write(
        "js_module.ts",
        "export const result: number = await Promise.resolve(42);\n",
    );
    let main = s.write("main.py", "from js_module import result\nprint(result)\n");
    let (stdout, _) = run_ok(&[], &main);
    assert_eq!(stdout, "42\n");
}

#[test]
fn typescript_async_starts_eagerly_and_resumes_on_a_microtask() {
    let s = Scratch::new("ts_microtasks");
    let main = s.write(
        "main.ts",
        r#"
async function run(): Promise<void> {
    console.log("first");
    await null;
    console.log("last");
}
run();
console.log("middle");
"#,
    );
    let (stdout, _) = run_ok(&[], &main);
    assert_eq!(stdout, "first\nmiddle\nlast\n");
}

#[test]
fn typescript_catch_does_not_swallow_python_system_exit() {
    let s = Scratch::new("ts_system_exit");
    s.write("py_helper.py", "def stop():\n    raise SystemExit(23)\n");
    let main = s.write(
        "main.ts",
        r#"
import { stop } from "./py_helper.py";
try { stop(); } catch { console.log("caught"); }
"#,
    );
    let output = run(&[], &main, &[]);
    assert_eq!(output.status.code(), Some(23), "{:?}", output);
    assert!(output.stdout.is_empty());
}

/// Shared prelude (`CHECK`) and the `.js` fixtures it prefixes: plain JavaScript, so the
/// JavaScript-only parser accepts them. `check` throws with its label when a condition fails.
const CHECK: &str = r#"
function check(cond, label) {
    if (!cond) { throw new Error("check failed: " + label); }
}
"#;

#[test]
fn js_array_elisions_reflection_and_inherited_indices() {
    let s = Scratch::new("array_elisions");
    let script = s.write("array_elisions.js", r#"
function check(ok, label) { if (!ok) throw new Error(label); }
const a = [,undefined,,];
check(a.length === 3 && Object.keys(a).join() === "1", "literal elisions");
check(a.hasOwnProperty(1) && !a.hasOwnProperty(2), "undefined is present");
check(Object.hasOwn(a,"length") && !a.propertyIsEnumerable("length"), "length descriptor");
check(Object.getOwnPropertyNames(a).join() === "1,length", "own names");
check(!(0 in a) && a[0] === undefined, "missing");
Array.prototype[0] = "array";
Object.prototype[2] = undefined;
Object.prototype[8] = 81;
check(a[0] === "array" && (0 in a) && !Object.hasOwn(a,0), "array prototype");
check(a[2] === undefined && (2 in a) && !Object.hasOwn(a,2), "inherited undefined");
check(a[8] === 81 && (8 in a) && a.length === 3, "prototype past length");
const b = [,...a,,];
check(b.length === 5 && Object.keys(b).join() === "1,2,3" && b[1] === "array", "spread densifies only source");
let keys = "";
for (const k in a) keys += k + ",";
check(keys === "1,0,2,8,", "enumerate own and inherited once: " + keys);
a[0] = undefined;
check(a[0] === undefined && Object.hasOwn(a,0), "shadow with own undefined");
delete a[0];
check(a[0] === "array" && a.length === 3 && !Object.hasOwn(a,0), "delete reveals prototype");
a.length = 1;
a[5] = "tail";
check(a.length === 6 && Object.keys(a).join() === "5" && !(1 in a), "truncate and gap growth");
delete Array.prototype[0];
delete Object.prototype[2];
delete Object.prototype[8];
const c = Array(3);
const copied = Array.from(c, (v, i) => {
    if (i === 0) { c[2] = "later"; c[3] = "new"; }
    return v;
});
check(Object.keys(copied).join() === "0,1,2,3" && copied[2] === "later" && copied[3] === "new", "live Array.from");
function snapshot() {
    let x = [7];
    x = [, ...x, ,];
    return x.length === 3 && x[1] === 7 && !(2 in x);
}
check(snapshot(), "spread reads old target");
console.log("sparse indices ok");
"#);
    for flags in [
        &["--jit=off", "--baseline=off"][..],
        &["--baseline=always"][..],
        &["--jit=on", "--jit-hotloop=3"][..],
    ] {
        let (out, _) = run_ok(flags, &script);
        assert_eq!(out, "sparse indices ok\n", "{flags:?}");
    }
}

#[test]
fn javascript_number_typed_arrays() {
    let s = Scratch::new("typed_arrays");
    let script = s.write(
        "typed_arrays.js",
        r#"
function check(cond, label) { if (!cond) throw new Error(label); }
const signed = new Int8Array([255, -130, 2.9]);
check(signed.length === 3 && signed[0] === -1 && signed[1] === 126 && signed[2] === 2, "signed 8");
check(new Int16Array([65535])[0] === -1 && new Uint16Array([-1])[0] === 65535, "16 bit");
check(new Int32Array([2147483648])[0] === -2147483648 && new Uint32Array([-1])[0] === 4294967295, "32 bit");
const a = new Uint8Array({length: 2.9, 0: "258", 1: true});
check(a.byteLength === 2 && a.byteOffset === 0 && a.BYTES_PER_ELEMENT === 1, "metadata");
check(Int16Array.BYTES_PER_ELEMENT === 2 && Float32Array.prototype.BYTES_PER_ELEMENT === 4, "static widths");
check(a instanceof Uint8Array && a.constructor === Uint8Array && a.length === 2 && a[0] === 2 && a[1] === 1, "array-like");
const copy = new Uint8Array(a);
const widened = new Uint16Array(a);
a[0] = 4;
check(copy[0] === 2 && widened[0] === 2 && [...a].join() === "4,1", "copies and iteration");
const clamp = new Uint8ClampedArray([-1, 0.5, 1.5, 2.5, 3.5, 255.9, NaN, Infinity]);
check([...clamp].join() === "0,0,2,2,4,255,0,255", "clamp ties to even");
const f32 = new Float32Array([16777217, -0, NaN, Infinity]);
const f64 = new Float64Array(f32);
check(f32[0] === 16777216 && 1 / f32[1] === -Infinity && f32[2] !== f32[2], "float32");
check(f64.byteLength === 32 && f64[0] === 16777216 && f64[3] === Infinity, "float64");
const sparse = [4, ,];
Array.prototype[1] = 71;
check(new Float64Array(sparse)[1] === 71, "inherited array element");
delete Array.prototype[1];
const sparseFloat = new Float64Array(sparse);
check(sparseFloat[1] !== sparseFloat[1], "array hole converts from undefined");
let coerced = 0;
const value = {valueOf() { ++coerced; return 257; }};
a[-1] = value;
a[1.5] = value;
a["-0"] = value;
a[2] = value;
a["1e-7"] = value;
a[-0] = value;
check(coerced === 6 && a[0] === 1 && a[2] === undefined && a["-0"] === undefined && a[1.5] === undefined, "integer exotic indices");
a["01"] = value;
a["1.0"] = 5;
check(a["01"] === value && a["1.0"] === 5 && coerced === 6, "ordinary property spellings");
check((1 in a) && !("2" in a) && Object.keys(a).join() === "0,1,01,1.0", "own keys");
check(delete a["2"] && !(delete a[1]) && delete a["01"] && !("01" in a), "deletion");
check(new Uint8Array("3").length === 3 && new Uint8Array(-0.9).length === 0, "ToIndex");
let badLength = false, needsNew = false, rejectsBigInt = false;
try { new Uint8Array(-1); } catch (e) { badLength = e instanceof RangeError; }
check(badLength, "negative length throws RangeError");
try { Uint8Array(1); } catch (e) { needsNew = e instanceof TypeError; }
check(needsNew, "calling without new throws TypeError");
const big = 18446744073709551617n;
try { a[100] = big; } catch (e) { rejectsBigInt = e instanceof TypeError; }
check(rejectsBigInt, "out-of-bounds Number TypedArray store rejects BigInt");
console.log("typed arrays ok");
"#,
    );
    let (stdout, _) = run_ok(&[GC_WORKLOAD, "--gc-verify"], &script);
    assert_eq!(stdout, "typed arrays ok\n");
}

#[test]
fn js_constant_forms_and_updates_preserve_order_in_all_tiers() {
    let s = Scratch::new("const_forms");
    s.write(
        "index_host.py",
        r"class Indexed:
    def __init__(self):
        self.key = None
    def __getitem__(self, key):
        self.key = key
        return 8
    def __setitem__(self, key, value):
        assert key is self.key
        self.result = value

box = Indexed()
",
    );
    use std::fmt::Write as _;
    let mut seed_loads = String::new();
    for i in 0..260 {
        writeln!(seed_loads, "    sink('seed{i}');").unwrap();
    }
    let body = r#"
import * as host from "./index_host";

function hot(sink: any) {
    // SEEDS
    let sum = 0;
    for (let i = 0; 200 > i; ++i) {
        if (i < 50) sum += 3 - i;
        else sum += i - 2;
    }
    return sum;
}
check(hot(() => undefined) === 17300, "hot asymmetric operations with wide constants");

function strings(x: any) {
    check("💡" + x === "💡4" && x + "💡" === "4💡", "operand order");
    check(8 / x === 2 && x / 8 === 0.5, "asymmetric division");
}
strings(4);
let order = "";
const left = { valueOf() { order += "l"; return 4; } };
const right = { valueOf() { order += "r"; return 3; } };
if (!(left > right)) throw new Error("relational comparison");
check(order === "lr", "relational coercion order");
let zero = -0;
const oldZero = zero++;
check(1 / oldZero === -Infinity && zero === 1, "postfix signed zero");
let invalid: any = "no number";
const oldInvalid = invalid--;
check(oldInvalid !== oldInvalid && invalid !== invalid, "postfix NaN");

let keyCalls = 0;
let valueCalls = 0;
const key: any = { toString() { return ++keyCalls === 1 ? "a" : "b"; } };
const o: any = { a: { valueOf() { valueCalls++; return "-0"; } }, b: 17 };
let receiverReads = 0;
let keyReads = 0;
function readReceiver() { receiverReads++; return o; }
function readKey() { keyReads++; return key; }
const old = readReceiver()[readKey()]++;
check(1 / old === -Infinity && typeof o.a === "object" && o.b === 1, "recoerce key on store");
check(keyCalls === 2 && valueCalls === 1 && receiverReads === 1 && keyReads === 1,
      "evaluate target and coerce numeric value once; coerce key on each access");
check(++o.b === 2 && o.b-- === 2 && o.b === 1, "prefix and postfix");

let effects = "";
const ordered = { x: 3 };
const orderedKey = { toString() { effects += "K"; return "x"; } };
function orderedTarget() { effects += "O"; return ordered; }
function orderedIndex() { effects += "I"; return orderedKey; }
function orderedRhs() { effects += "R"; ordered.x = 100; return 4; }
const compound = orderedTarget()[orderedIndex()] += orderedRhs();
const postfix = orderedTarget()[orderedIndex()]++;
const prefix = ++orderedTarget()[orderedIndex()];
const assigned = orderedTarget()[orderedIndex()] = orderedRhs();
const skipped = orderedTarget()[orderedIndex()] ||= orderedRhs();
ordered.x = 0;
const taken = orderedTarget()[orderedIndex()] ||= orderedRhs();
check(effects === "OIKRKOIKKOIKKOIRKOIKOIKRK", "computed reference evaluation order");
check(compound === 7 && postfix === 7 && prefix === 9 && assigned === 4 &&
      skipped === 4 && taken === 4 && ordered.x === 4, "computed reference results");

let k = "a";
const box: any = { a: "first", b: "second" };
box[k] = (k = "b");
check(box.a === "b" && box.b === "second", "computed write snapshots key");
k = "a";
box[k] += (k = "c");
check(box.a === "bc" && box.c === undefined, "compound write snapshots key");

function storeAndCall(receiver: any, value: any, other: any) {
    receiver.x = value;
    return receiver.read((receiver = other, 1));
}
const receiver = { x: 0, read(arg: number) { return this.x + arg; } };
check(storeAndCall(receiver, 7, {x: 99}) === 8, "method snapshots receiver");
check(receiver["read"](2) === 9, "computed method receiver");

const foreign = host.box;
const previous = foreign[key]++;
check(previous === 8 && foreign.result === 9 && keyCalls === 2, "Python index passthrough");
console.log("constant forms ok");
"#;
    let script = s.write(
        "const_forms.ts",
        format!("{CHECK}{}", body.replace("    // SEEDS", &seed_loads)),
    );
    for flags in [
        &["--jit=off", "--baseline=off"][..],
        &["--baseline=always"][..],
        &["--jit=on", "--jit-hotloop=3"][..],
    ] {
        let (out, _) = run_ok(flags, &script);
        assert_eq!(out, "constant forms ok\n", "{flags:?}");
    }
}

const CORE: &str = r#"
interface Point { x: number; y: number; }
type Pair<A, B> = [A, B];
function id<T>(x: T): T { return x; }
const ident = <T,>(x: T): T => x;
check(id<number>(4) === 4, "generic call");
check(ident("s") === "s", "generic arrow");
const grid: Array<Array<number>> = [[1, 2], [3, 4]];
check(grid[1][0] === 3, "nested generic array");
const p: Point = { x: 1, y: 2 } satisfies Point;
const pair: Pair<string, number> = ["a", 1];
const anyVal: unknown = 5;
check((anyVal as number) + 1 === 6, "as");
const maybe: Point | undefined = p;
check(maybe!.y === 2 && pair[1] === 1, "non-null");

enum Color { Red, Green = 5, Blue }
check(Color.Green === 5 && Color.Blue === 6, "enum values");
check(Color[0] === "Red" && Color[6] === "Blue", "enum reverse mapping");
const enum Dir { Up = 1, Down = 2 }
check(Dir.Up + Dir.Down === 3, "const enum");

namespace Geo { export const scale = 3; export function triple(n: number): number { return n * scale; } }
check(Geo.triple(2) === 6, "namespace");

class Animal {
    static count = 0;
    constructor(public name: string, private _age: number) { Animal.count++; }
    get age(): number { return this._age; }
    set age(v: number) { this._age = v; }
    speak(): string { return this.name + " makes a sound"; }
    static make(n: string): Animal { return new Animal(n, 1); }
}
class Dog extends Animal {
    constructor(name: string) { super(name, 3); }
    speak(): string { return super.speak() + " (woof)"; }
}
const d = new Dog("rex");
d.age = d.age + 1;
check(d.speak() === "rex makes a sound (woof)", "super method");
check(d.age === 4 && d instanceof Animal, "accessors / instanceof");
check(Animal.make("cat").name === "cat" && Animal.count === 2, "static");

const fns: Array<() => number> = [];
for (let i = 0; i < 4; i++) fns.push(() => i);
check(fns.map(f => f()).join(",") === "0,1,2,3", "per-iteration capture");
function counter() { let n = 0; return () => ++n; }
const c = counter(); c(); check(c() === 2, "closure");

const { x, ...restObj } = { x: 1, y: 2, z: 3 };
const [first, , ...restArr] = [10, 20, 30, 40];
check(x === 1 && Object.keys(restObj).join() === "y,z", "object destructuring");
check(first === 10 && restArr.length === 2 && [...restArr, 50][2] === 50, "array destructuring");
const merged = { ...restObj, w: 9 };
check(merged.w === 9 && merged.y === 2, "object spread");

const deep: { a?: { b?: number } } | null = { a: {} };
check(deep?.a?.b === undefined && (null as any)?.q === undefined, "optional chaining");
check((deep?.a?.b ?? 7) === 7 && (0 ?? 7) === 0, "nullish coalescing");
check(`p=${p.x + p.y}!` === "p=3!", "template literal");

function catchIt(f: () => void): string {
    let log = "";
    try { f(); log += "no"; }
    catch (e) { log += typeof e === "object" ? (e as Error).message : String(e); }
    finally { log += "|f"; }
    return log;
}
check(catchIt(() => { throw "boom"; }) === "boom|f", "throw string");
check(catchIt(() => { throw 42; }) === "42|f", "throw number");
check(catchIt(() => { throw new Error("msg"); }) === "msg|f", "throw Error");
const err = new Error("e2"); check(err instanceof Error && err.message === "e2", "Error object");

function sw(v: number | string): string {
    switch (v) { case 1: return "one"; case "1": return "str"; case 2: case 3: return "few"; default: return "many"; }
}
check([1, "1", 3, 9].map(sw).join() === "one,str,few,many", "switch is strict");
function byLength(x: unknown) {
    switch (x) { case "a": return 1; case "aa": return 2; case "aaa": return 3; case "aaaa": return 4; default: return 0; }
}
function byInitial(x: unknown) {
    switch (x) { case "aa": return 1; case "bb": return 2; case "cc": return 3; case "dd": return 4; default: return 0; }
}
check(["a", "aaaa", "bb", 3, ""].map(byLength).join() === "1,4,0,0,0", "length selects only a candidate");
check(["aa", "bb", "c", "da", ""].map(byInitial).join() === "1,2,0,0,0", "initial selects only a candidate");

let found = "";
outer: for (let i = 0; i < 3; i++) {
    for (let j = 0; j < 3; j++) {
        if (j === 1) continue outer;
        if (i === 2) break outer;
        found += `${i}${j};`;
    }
}
check(found === "00;10;", "labeled loops");

function* gen(n: number): Generator<number> { for (let i = 0; i < n; i++) yield i * i; }
check([...gen(4)].join() === "0,1,4,9", "generator");
const g = gen(2); g.next(); g.next();
check(g.next().done === true, "generator done");
console.log("core ok");
"#;

#[test]
fn synchronous_native_iterators_in_async_consumers_capture_next_once() {
    let s = Scratch::new("async_iterator_capture");
    let script = s.write("main.js", r#"
(async () => {
    const map = new Map([[1, 11], [2, 22]]);
    const cursor = map.keys();
    const proto = Object.getPrototypeOf(cursor);
    const next = proto.next;
    let gets = 0, sum = 0;
    Object.defineProperty(proto, "next", {configurable: true, get() {
        if (this !== cursor) throw new Error("wrong async receiver");
        gets++;
        return next;
    }});
    for await (const k of cursor) {
        if (!sum) Object.defineProperty(proto, "next", {
            configurable: true, writable: true, value() { return {done: true}; }
        });
        sum += k;
    }
    const values = await Promise.all(map.values());
    if (sum !== 3 || gets !== 1 || values.length || Object.keys(Object.fromEntries(map)).length)
        throw new Error("sync acquisition");
    console.log("capture ok");
})();
"#);
    for flags in [&["--jit=off", "--baseline=off"][..], &["--jit=on", "--jit-hotloop=3"][..]] {
        let (out, _) = run_ok(flags, &script);
        assert_eq!(out, "capture ok\n");
    }
}

#[test]
fn patched_js_iterator_methods_leave_python_next_slots_intact() {
    let s = Scratch::new("iterator_slots");
    s.write("helpers.py", r#"
def step(iterator):
    return next(iterator)
def numbers():
    yield 7
    yield 8
class Counter:
    def __init__(self):
        self.n = 0
    def __iter__(self):
        return self
    def __next__(self):
        self.n += 1
        if self.n > 2:
            raise StopIteration
        return self.n
    @property
    def next(self):
        raise AssertionError("JS next consulted on Python iterator")
"#);
    let script = s.write("main.js", r#"
import { step, numbers, Counter } from "./helpers.py";
const it = new Map([[1, 2]]).keys();
Object.getPrototypeOf(it).next = function () { throw new Error("public next"); };
const gen = (function* () {})();
Object.getPrototypeOf(gen).next = function () { throw new Error("JS generator next"); };
if (step(it) !== 1 || [...numbers()].join() !== "7,8" || [...new Counter()].join() !== "1,2")
    throw new Error("crossed Python/JS iterator protocols");
console.log("slots ok");
"#);
    let (out, _) = run_ok(&["--jit=on", "--jit-hotloop=3"], &script);
    assert_eq!(out, "slots ok\n");
}

#[test]
fn javascript_builtin_iterators_follow_the_iteration_protocol() {
    let s = Scratch::new("builtin_iterators");
    let script = s.write("iterators.js", r#"const out = [];
const tag = (v) => Object.prototype.toString.call(v);
const m = new Map([[1, "a"], [2, "b"]]);
const keys = m.keys();
out.push(typeof keys.next, keys.next(), keys[Symbol.iterator]() === keys, tag(keys), tag(new Set().values()),
    tag([].keys()), tag(""[Symbol.iterator]()), tag(new Uint8Array(1).values()), tag(m), String(m.entries()));
const live = m.entries();
m.set(3, "c");
m.delete(2);
out.push([...live], live.next());
const late = m.keys();
out.push(late.next(), late.next(), late.next());
m.set(4, "d");
out.push(late.next());
const empty = new Map();
const pending = empty[Symbol.iterator]();
empty.set("k", "v");
out.push(pending.next(), [...new Set([1, 2, 2, 3]).entries()], Array.from(m), new Map(m.entries()).size);
const s = new Set([1]);
for (const v of s) if (v < 4) s.add(v + 1);
const visited = [];
const order = new Map([[1, 1], [2, 2], [3, 3]]);
for (const [k] of order) { visited.push(k); if (k === 1) { order.delete(2); order.set(4, 4); } }
out.push([...s], visited);
const arr = [10, 20];
const values = arr.values();
arr.push(30);
const ai = arr[Symbol.iterator]();
out.push([...values], ai.next(), ai[Symbol.iterator]() === ai, [...arr.keys()], Array.from(arr.entries()));
const si = "a\u{1F600}"[Symbol.iterator]();
out.push(si.next().value, si.next().value.length, si.next());
function* gen() { yield 1; yield 2; yield 3; }
const g = gen();
out.push(g.next(), g[Symbol.iterator]() === g, [...g]);
function args() {
    const it = arguments[Symbol.iterator]();
    const [first, ...rest] = arguments;
    return [it.next(), [...arguments], first, rest, Array.from(arguments)];
}
out.push(args(5, 6, 7));
const [x, y] = new Map([[7, 8], [9, 10]]).keys();
const typed = new Uint8Array([4, 5]).entries();
out.push(x, y, typed[Symbol.iterator]() === typed, [...typed], Math.max(...new Set([3, 9, 2])));
console.log(JSON.stringify(out));
"#);
    for flags in [
        &["--jit=off", "--baseline=off"][..],
        &["--baseline=always"][..],
        &["--jit=on", "--jit-hotloop=3"][..],
    ] {
        let (stdout, _) = run_ok(flags, &script);
        assert_eq!(stdout, r#"["function",{"value":1,"done":false},true,"[object Map Iterator]","[object Set Iterator]","[object Array Iterator]","[object String Iterator]","[object Array Iterator]","[object Map]","[object Map Iterator]",[[1,"a"],[3,"c"]],{"done":true},{"value":1,"done":false},{"value":3,"done":false},{"done":true},{"done":true},{"value":["k","v"],"done":false},[[1,1],[2,2],[3,3]],[[1,"a"],[3,"c"],[4,"d"]],3,[1,2,3,4],[1,3,4],[10,20,30],{"value":10,"done":false},true,[0,1,2],[[0,10],[1,20],[2,30]],"a",2,{"done":true},{"value":1,"done":false},true,[2,3],[{"value":5,"done":false},[5,6,7],5,[6,7],[5,6,7]],7,9,true,[[0,4],[1,5]],9]
"#, "{flags:?}");
    }
}

#[test]
fn javascript_number_formatting_rounds_the_exact_value() {
    let s = Scratch::new("number_formatting");
    let script = s.write("numbers.js", r#"const out = [];
// A requested precision uses ties toward larger magnitude, including decimal
// scales below zero; shortest notation and signed zero have different rules.
for (const [actual, want] of [
    [(125).toPrecision(2), "1.3e+2"], [(-125).toExponential(1), "-1.3e+2"],
    [(2 ** -20).toFixed(19), "0.0000009536743164063"],
    [(-0).toFixed(100), "0." + "0".repeat(100)],
    [(Number.MIN_VALUE).toPrecision(2), "4.9e-324"],
    [(12300).toExponential(), "1.23e+4"], [(0.0000123).toExponential(), "1.23e-5"],
]) if (actual !== want) throw Error(actual + " vs " + want);
for (const x of [666500333.3333335, 0.5, 2.5, -2.5, 1.005, 1.45, 8.345, -0.0001, 1e21, 123.456, 0.000001234, 5e-324, 1.7976931348623157e308, -0, 25, 999.9999]) {
    out.push(x.toFixed(2), x.toExponential(3), x.toPrecision(4));
}
for (const x of [0.1, -255.5, 1 / 3, 2 ** 60 + 2 ** 10]) out.push(x.toString(2), x.toString(7), x.toString(16));
for (const x of [666500333.3333335, 1.005, 1.45, -0.0001, 1e21, 123.456, 0.000001234, -0]) out.push(x.toString(36));
out.push((666500333.3333335).toFixed(6), (0.5).toFixed(0), (1.5).toFixed(0), (2.5).toExponential(0),
    (25).toExponential(0), (123.456).toExponential(), (0.00001).toPrecision(1), (1e-7).toPrecision(2),
    (123456).toPrecision(2), (NaN).toFixed(2), (Infinity).toExponential(200), (-Infinity).toPrecision(200),
    (1e20).toFixed(2), (0).toExponential(2), (-0).toFixed(1));
for (const [f, a] of [["toFixed", 101], ["toExponential", -1], ["toPrecision", 0], ["toString", 37], ["toFixed", Infinity]]) {
    try { (1)[f](a); out.push("no"); } catch (e) { out.push(e instanceof RangeError ? e.message : "wrong"); }
}
console.log(JSON.stringify(out));
"#);
    for flags in [
        &["--jit=off", "--baseline=off"][..],
        &["--baseline=always"][..],
        &["--jit=on", "--jit-hotloop=3"][..],
    ] {
        let (stdout, _) = run_ok(flags, &script);
        assert_eq!(stdout, r#"["666500333.33","6.665e+8","6.665e+8","0.50","5.000e-1","0.5000","2.50","2.500e+0","2.500","-2.50","-2.500e+0","-2.500","1.00","1.005e+0","1.005","1.45","1.450e+0","1.450","8.35","8.345e+0","8.345","-0.00","-1.000e-4","-0.0001000","1e+21","1.000e+21","1.000e+21","123.46","1.235e+2","123.5","0.00","1.234e-6","0.000001234","0.00","4.941e-324","4.941e-324","1.7976931348623157e+308","1.798e+308","1.798e+308","0.00","0.000e+0","0.000","25.00","2.500e+1","25.00","1000.00","1.000e+3","1000","0.0001100110011001100110011001100110011001100110011001101","0.04620462046204620463","0.1999999999999a","-11111111.1","-513.33333333333333334","-ff.8","0.010101010101010101010101010101010101010101010101010101","0.2222222222222222222","0.55555555555554","1000000000000000000000000000000000000000000000000010000000000","2031000661631341101500","1000000000000400","b0tey5.c000a","1.06ha2voha2i","1.g777777777","-0.004nym8equapq","5v1j4f4ds7c000","3f.gez4w97ry","0.00022m5dmj1cvj","0","666500333.333333","1","2","3e+0","3e+1","1.23456e+2","0.00001","1.0e-7","1.2e+5","NaN","Infinity","-Infinity","100000000000000000000.00","0.00e+0","0.0","toFixed() digits argument must be between 0 and 100","toExponential() argument must be between 0 and 100","toPrecision() argument must be between 1 and 100","toString() radix argument must be between 2 and 36","toFixed() digits argument must be between 0 and 100"]
"#, "{flags:?}");
    }
}

#[test]
fn typescript_control_flow_iterator_and_capture_semantics() {
    let s = Scratch::new("control_flow");
    let script = s.write("control.ts", format!("{CHECK}{}", r#"
let events = "";
function mark(label, value) { events += label; return value; }
function select(v) {
    switch (v) {
        case 5: return "five";
        case false: return "false";
        case -0: return "zero";
        case 0: return "duplicate";
        case "0": return "string";
        case mark("t", 6): return "six";
        case "😀": return "astral";
        default: events += "d";
        case 7: events += "f"; break;
        case 8: return "eight";
        case null: return "null";
    }
    return "end";
}
check(select(0) === "zero" && select("0") === "string" && events === "", "first static match without effects");
check(select(false) === "false" && select(6) === "six" && events === "t", "strict types and effectful case");
events = "";
check(select("😀") === "astral" && select(null) === "null" && events === "tt", "typed lookup after effect");
events = "";
check(select(99) === "end" && events === "tdf", "default fallthrough");

const [a, b] = [1, 2, 3];
const [short, missing, ...none] = [4];
const [firstChar, nextChar] = "😀é";
check(a === 1 && b === 2 && short === 4 && missing === undefined && none.length === 0, "short/extra/rest");
check(firstChar === "😀" && nextChar === "é", "string iterator code points");

function walk(s) {
    let out = "";
    for (const c of s) out += `[${c}]`;
    return out;
}
for (let i=0; i<100; i++) check(walk("éa") === "[é][a]", "Latin-1 for-of");
check(walk("😀é") === "[😀][é]", "astral input after warmup");
const originalIteration = String.prototype[Symbol.iterator];
String.prototype[Symbol.iterator] = function* () { yield "changed"; };
try { check(walk("éa") === "[changed]", "string iterator acquisition is guarded"); }
finally { String.prototype[Symbol.iterator] = originalIteration; }

let calls = "";
const custom = {
    [Symbol.iterator]() {
        calls += "i";
        let index = 0;
        return {
            next() {
                ++index;
                calls += index;
                return { done: index > 3, get value() { calls += "v"; return index; } };
            },
            return() { calls += "r"; return {}; }
        };
    }
};
const [, second] = custom;
check(second === 2 && calls === "i12vr", "elision does not read value, partial pattern closes");
calls = "";
const [head, ...tail] = custom;
check(head === 1 && tail.join() === "2,3" && calls === "i1v2v3v4", "rest drains without close");
calls = "";
let noniterable;
try { [noniterable] = {0: 4}; } catch (e) { noniterable = e instanceof TypeError; }
check(noniterable, "plain object is not iterable");

const target = {};
const keyRef = {toString() { calls += "s"; return "x"; }};
function targetKey() { calls += "k"; return keyRef; }
[target[targetKey()]] = custom;
check(target.x === 1 && calls === "ik1vsr", "assignment captures target before step, then coerces key at store");
calls = "";
for (const value of custom) {
    if (value === 1) continue;
    break;
}
check(calls === "i1v2vr", "for-of exits close except same-loop continue");

const abortToken = {};
let seen;
function* yieldsUndefined() {
    try { yield undefined; yield 4; }
    finally { calls += "g"; }
}
try {
    const [unused = (() => { throw abortToken; })()] = yieldsUndefined();
} catch (e) { seen = e; }
check(seen === abortToken && calls.endsWith("g"), "abrupt default closes and preserves exception");
const grown = [undefined];
const [initial = (grown.push(9), 8), later] = grown;
const empty = [];
const [done = (empty.push(9), 8), sticky] = empty;
check(initial === 8 && later === 9 && done === 8 && sticky === undefined, "live iteration with sticky exhaustion");

const original = Array.prototype[Symbol.iterator];
check(original === Array.prototype.values, "builtin iterator identity");
Array.prototype[Symbol.iterator] = function* () { yield 20; };
const [overridden] = [1, 2];
Array.prototype[Symbol.iterator] = original;
const own = [1, 2];
own[Symbol.iterator] = function* () { yield 30; };
const [customOwn] = own;
delete own[Symbol.iterator];
const [restored] = own;
check(overridden === 20 && customOwn === 30 && restored === 1, "prototype and own iterator overrides");

const moving = {a: 0, b: 0, c: 0};
const visited = [];
for (const key in moving) {
    visited.push(key);
    if (key === "a") { delete moving.b; moving.d = 0; }
}
check(visited.join() === "a,c", "for-in skips deletions and additions");
function keysOfEmpty() { let out = ""; for (const k in {}) out += k; return out; }
check(keysOfEmpty() === "" && keysOfEmpty() === "", "empty snapshot");
Object.prototype.inheritedByEmpty = 1;
try { check(keysOfEmpty() === "inheritedByEmpty", "empty snapshot cannot hide inherited key"); }
finally { delete Object.prototype.inheritedByEmpty; }
const inherited = Object.create({hidden: 1, duplicate: 2});
inherited.first = 1;
inherited.hidden = 2;
inherited.duplicate = 3;
let inheritedKeys = "";
for (const key in inherited) {
    if (key === "first") delete inherited.hidden;
    inheritedKeys += key + ",";
}
check(inheritedKeys === "first,duplicate,hidden,", "deleted own key no longer hides prototype key");
let numericKeys = "";
for (const key in {"10": 0, a: 0, "2": 0}) numericKeys += key + ",";
check(numericKeys === "2,10,a,", "numeric key order");

const sparse = [0, undefined, 2];
Array.prototype[2] = 17;
let sparseKeys = "";
for (const key in sparse) {
    if (key === "0") delete sparse[2];
    sparseKeys += key + ",";
}
let sparseValues = "";
for (const value of sparse) sparseValues += value + ",";
delete Array.prototype[2];
check(sparseKeys === "0,1,2," && sparseValues === "0,undefined,17,", "live sparse inherited key and value");

let initClosure;
const refs = [];
for (let i = 0, initial = () => i; i < 20; ++i) {
    if (i === 0) { initClosure = initial; i = 1; }
    if (i % 3 === 1) refs.push(() => i);
}
check(initClosure() === 0 && refs.map(f => f()).join() === "1,4,7,10,13,16,19", "separate initializer and iteration cells");
const loopRefs = [];
for (const x of [11, 12]) loopRefs.push(() => x);
for (const key in {a: 1, b: 2}) loopRefs.push(() => key);
check(loopRefs.map(f => f()).join() === "11,12,a,b", "for-each capture is per iteration");
const shadow = [1];
let tdz = false;
try { for (let shadow of shadow) { } } catch (e) { tdz = e instanceof ReferenceError; }
check(tdz, "lexical loop RHS sees its own TDZ");

class SubError extends Error { }
const failure = new SubError("detail");
let caught;
try { throw failure; } catch (e) { caught = e; }
check(caught === failure && caught instanceof SubError, "throw preserves Error subclass identity");
function shadowedError() {
    const Error = function () { return abortToken; };
    try { throw new Error(); } catch (e) { return e; }
}
check(shadowedError() === abortToken, "shadowed Error and constructor replacement");
const thrown = {toString() { throw "wrong"; }};
try { throw thrown; } catch (e) { caught = e; }
check(caught === thrown, "throw does not coerce arbitrary object");
console.log("control ok");
"#));
    for flags in [
        &["--jit=off", "--baseline=off", GC_WORKLOAD, "--gc-verify"][..],
        &["--baseline=always"][..],
        &["--jit=on", "--jit-hotloop=3"][..],
    ] {
        let (stdout, _) = run_ok(flags, &script);
        assert_eq!(stdout, "control ok\n");
    }
}

#[test]
fn typescript_core_language_and_type_erasure() {
    let s = Scratch::new("core");
    let script = s.write("core.ts", format!("{CHECK}{CORE}"));
    let (stdout, _) = run_ok(&[], &script);
    assert_eq!(stdout, "core ok\n");
}

#[test]
fn typescript_object_literal_shapes_and_spread_semantics() {
    let s = Scratch::new("object_literals");
    let script = s.write(
        "objects.ts",
        format!("{CHECK}{}", r#"
let log = "";
function mark(label, value) { log += label; return value; }
function literal(v) {
    return {a: mark("a", v), ...{b() { return this.a; }, 2: mark("b", 2), a: mark("c", v + 1)}, a: mark("d", v + 2)};
}
const first = literal(1), second = literal(4);
check(first.b() === 3 && second.b() === 6 && first.b !== second.b, "method and static spread shape");
check(log === "abcdabcd" && Object.keys(first).join() === "2,a,b", "static spread evaluation and overwrite order");

const key = {toString() { return mark("k", "computed"); }};
log = "";
const computed = {[key]: mark("v", 8), ["m"]() { return this.computed; }};
check(computed.m() === 8 && computed.m.name === "m" && log === "kv", "computed key evaluation");

log = "";
let source;
source = {
    omitted: 8,
    get 10() { return mark("a", 10); },
    get 2() { delete source.omitted; source.added = 6; return mark("b", 2); },
    get z() { return mark("c", {value: 4}); }
};
const copy = {x: 1, ...source, x: 7, ...null, ...undefined, ...false};
check(log === "bac" && copy.z.value === 4 && copy.x === 7, "getters once and in JS own-key order");
check(Object.keys(copy).join() === "2,10,x,z", "spread snapshots keys before getters");

let hits = 0;
const proto = {
    get x() { hits++; return this.backing; },
    set x(v) { hits += 10; this.backing = v + 1; }
};
const inherited = {__proto__: proto, backing: 0};
let sum = 0;
for (let i = 0; i < 128; i++) { inherited.x = i; sum += inherited.x; }
check(hits === 1408 && sum === 8256 && !Object.hasOwn(inherited, "x"), "inherited accessor receiver");
check("x" in inherited && hits === 1408, "presence does not evaluate a getter");
check(Object.keys({...inherited}).join() === "backing", "spread does not copy inherited properties");
const opt = Symbol("option"), hidden = Symbol("hidden");
class Options { [opt] = 23; }
const options = new Options();
Object.defineProperty(options, hidden, {value: 42});
const copiedOptions = {__proto__: null, ...options};
check(copiedOptions[opt] === 23 && !Object.hasOwn(copiedOptions, hidden), "spread copies enumerable own symbols from class instances");
const fallback = {["__proto__"]: 9, "__proto__": null, a: 1, a: 7};
check(Object.getPrototypeOf(fallback) === null && fallback.__proto__ === 9 && fallback.a === 7,
      "prototype setter is distinct from a computed key");
const __proto__ = proto;
check(Object.getPrototypeOf({__proto__: __proto__}) === proto &&
      Object.hasOwn({__proto__}, "__proto__"), "proto shorthand is an own property");
const initialized = {__proto__: proto, ...{x: 5}};
const replaced = {get x() { return mark("bad", 1); }, ...{x: 7}};
const reset = {get x() { return 3; }, x: 1, set x(v) { this.backing = v; }};
reset.x = 5;
check(initialized.x === 5 && hits === 1408 && replaced.x === 7 && log === "bac" &&
      reset.x === undefined && reset.backing === 5, "definitions replace accessor descriptors without calling setters");

const sparse = {...[, undefined, 3]};
const text = {..."😀"};
check(Object.keys(sparse).join() === "1,2" && sparse[1] === undefined &&
      text[0].charCodeAt(0) === 0xd83d && text[1].charCodeAt(0) === 0xde00, "sparse and UTF-16 spread");
const symbol = {...{[Symbol.iterator]() { return 10; }}};
check(symbol[Symbol.iterator]() === 10 && Object.keys(symbol).length === 0, "spread preserves a symbol key");

function previous() {
    let value = {a: 42};
    const input = {a: 3};
    value = {...input, previous: value.a};
    return value.previous;
}
const row = {aa: 1, bb: 2};
function assignRow() { return Object.assign({}, row); }
const independent = assignRow(); independent.aa = 7;
check(row.aa === 1 && independent.bb === 2, "assign does not alias source values");
let writes = 0;
Object.defineProperty(Object.prototype, "bb", {configurable: true, set(v) { writes += this.aa + v; }});
const intercepted = assignRow();
check(writes === 3 && !Object.hasOwn(intercepted, "bb") && ({...row}).bb === 2, "assign rechecks inherited setter; spread ignores it");
delete Object.prototype.bb;
const numeric = {}; numeric.x = 3; numeric["9"] = 4; numeric["1"] = 5;
check(Object.keys({...numeric}).join() === "1,9,x" && Object.keys(Object.assign({}, numeric)).join() === "1,9,x", "numeric dynamic shape order");
check(previous() === 42, "literal initialization does not set assignment target early");
console.log("object literals ok");
"#),
    );
    for flags in [
        &["--jit=off", "--baseline=off", GC_WORKLOAD, "--gc-verify"][..],
        &["--jit=on", "--jit-hotloop=4"][..],
        &["--jit=off", "--baseline=always"][..],
    ] {
        let (out, _) = run_ok(flags, &script);
        assert_eq!(out, "object literals ok\n", "{flags:?}");
    }

    let dump = s.write("shape.js", "function make(x) { return {a: x, ...{b() { return this.a; }, a: x + 1}}; }");
    let (stdout, stderr) = run_ok(&["--dump=bc"], &dump);
    let listing = format!("{stdout}{stderr}");
    assert_eq!(listing.matches("BUILD_DICT_SHAPE").count(), 1, "{listing}");
    assert!(!listing.contains("JsObjectSpread"), "{listing}");

    let invalid = s.write("duplicate_proto.js", "const x = {__proto__: null, '__proto__': {}};");
    let output = run(&[], &invalid, &[]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("Duplicate __proto__"));
}

const SEMANTICS: &str = r##"
const big = 2 ** 46 + 1;
check(typeof big === "number" && big * 2 ** 10 === 72057594037928960, "overflow to float");
check(2 ** 53 + 1 === 2 ** 53, "float precision");
check(1 / 0 === Infinity && -1 / 0 === -Infinity, "infinity");
check(0 / 0 !== 0 / 0 && Number.isNaN(0 / 0), "nan");
check(-5 % 3 === -2 && 5.5 % 2 === 1.5, "remainder sign");
check(7 / 2 === 3.5, "true division");
check((0x80000000 | 0) === -2147483648, "int32 or");
check((-1 >>> 0) === 4294967295, "unsigned shift");
check((1 << 32) === 1 && (1 << 31) === -2147483648, "shift count mod 32");
check((~5) === -6 && (5 ^ 3) === 6 && (2 ** 32 + 7 & 0xff) === 7, "bitwise int32");
check((true as any) !== 1 && (true as any) == 1, "strict vs loose bool");
check(null == undefined && null !== undefined, "null undefined");
check(NaN !== NaN && ("1" as any) == 1 && ("" as any) == 0, "loose coercions");
check(Boolean(NaN) === false && Boolean([]) === true && Boolean({}) === true, "truthiness objects");
check(Boolean("") === false && Boolean(-0.0) === false && Boolean("0") === true, "truthiness primitives");
check("😀".length === 2 && "😀".charCodeAt(0) === 0xd83d, "utf-16 length");
check("a" + 1 + 2 === "a12" && 1 + 2 + "a" === "3a", "string concatenation");

function loose(a: any, b?: any): string { return `${a}:${b}`; }
check((loose as any)(1) === "1:undefined", "missing args");
check((loose as any)(1, 2, 3) === "1:2", "excess args");
function rest(...xs: number[]): boolean { return Array.isArray(xs) && xs.length === 3; }
check(rest(1, 2, 3), "rest is Array");
check(loose.length === 2, "function length");

const proto = { greet(): string { return "hi " + (this as any).name; } };
const o = Object.create(proto); o.name = "bob";
check(o.greet() === "hi bob" && Object.getPrototypeOf(o) === proto, "prototype chain");
check(!o.hasOwnProperty("greet") && o.hasOwnProperty("name"), "own properties");
const bare = Object.create(null);
check(Object.getPrototypeOf(bare) === null && bare.toString === undefined, "null prototype");

const arr = [3, 1, 2];
check(arr.map(v => v * 2).filter(v => v > 2).reduce((a, b) => a + b, 0) === 10, "array pipeline");
check([...arr].sort().join("-") === "1-2-3" && arr.indexOf(2) === 2 && arr.includes(1), "array search");
check([10, 9, 1].sort().join() === "1,10,9", "default sort is lexicographic");
arr.push(4); check(arr.length === 4 && arr.pop() === 4 && arr.slice(1).join() === "1,2", "push/pop/slice");
check([1, [2, [3]]].flat(Infinity).join() === "1,2,3" && Array.from({ length: 3 }, (_, i) => i).join() === "0,1,2", "flat/from");
check("Hello".toUpperCase() === "HELLO" && " x ".trim() === "x" && "a,b".split(",").length === 2, "string methods");
check("abc".padStart(5, "*") === "**abc" && "abcabc".replaceAll("b", "") === "acac" && "abc".at(-1) === "c", "string methods 2");
check(Object.keys({ b: 1, a: 2 }).join() === "b,a" && Object.entries({ k: 1 })[0][1] === 1, "object methods");
check(Object.assign({}, { q: 1 }).q === 1 && Object.freeze !== undefined, "object assign");
check((255).toString(16) === "ff" && (3.14159).toFixed(2) === "3.14" && Number("12") === 12, "number methods");
check(Number.parseInt("42px") === 42 && Number.isInteger(5.0) && String(1.0) === "1", "number parse");
function add(this: any, a: number, b: number): number { return this.base + a + b; }
check(add.call({ base: 1 }, 2, 3) === 6 && add.apply({ base: 0 }, [1, 1]) === 2 && add.bind({ base: 10 }, 1)(1) === 12, "function methods");
check(Math.max(1, 5, 3) === 5 && Math.floor(-1.5) === -2 && Math.round(2.5) === 3 && Math.abs(-2) === 2, "math");
check(Math.sqrt(16) === 4 && Math.PI > 3.14 && Math.trunc(-4.7) === -4 && Math.sign(-3) === -1, "math 2");
const json = JSON.stringify({ a: [1, "x", null, true], b: { c: 1.5 } });
check(json === '{"a":[1,"x",null,true],"b":{"c":1.5}}', "json stringify");
check(JSON.parse(json).b.c === 1.5 && JSON.parse("[1,2]").length === 2, "json parse");
const m = new Map<string, number>([["a", 1]]); m.set("b", 2);
check(m.get("b") === 2 && m.size === 2 && m.has("a") && [...m.keys()].join() === "a,b", "map");
const set = new Set([1, 2, 2, 3]);
check(set.size === 3 && set.has(2) && !set.has(4), "set");
const re = /(\d+)-(\w+)/;
const mm = re.exec("id 12-ab");
check(mm !== null && mm[1] === "12" && mm[2] === "ab" && /^a/i.test("Abc"), "regexp");
check("a1b22c".replace(/\d+/g, "#") === "a#b#c", "regexp replace");
console.log("semantics ok");
"##;

#[test]
fn js_semantics_not_python_semantics() {
    let s = Scratch::new("semantics");
    let script = s.write("semantics.ts", format!("{CHECK}{SEMANTICS}"));
    let (stdout, _) = run_ok(&[], &script);
    assert_eq!(stdout, "semantics ok\n");
}

#[test]
fn js_regexp_unicode_scripts_and_escape() {
    let s = Scratch::new("regexp_scripts_escape");
    let source = r##"
const eastAsian = [
    [/^\p{Script=Han}$/u, "汉", "𠀀"],
    [/^\p{Script=Hiragana}$/u, "あ", "ゐ"],
    [/^\p{Script=Katakana}$/u, "ア", "ｱ"],
    [/^\p{Script=Hangul}$/u, "한", "ᄀ"],
];
for (const [re, first, second] of eastAsian) {
    check(re.test(first) && re.test(second) && !re.test("z"), re.source);
    for (const [other, char] of eastAsian) check(re.test(char) === (other === re), char);
}
check(!/\p{sc=Kana}/u.test("ー") && /\p{sc=Zyyy}/u.test("ー"), "primary script");
check(/[\p{Script_Extensions=Hira}&&\p{scx=Katakana}]/v.test("ー"), "shared script extensions");
check(/\P{scx=Hira}/u.test("A") && !/\P{scx=Hira}/u.test("ー"), "negation");
check(/\p{sc=Qaac}/u.test("Ϣ") && /\p{sc=Qaai}/u.test("\u0300"), "historical aliases");
for (const invalid of ["sc=han", "SC=Han", "Han", "sc=Jpan", "sc=OldItalic", "sc=Not_A_Script"]) {
    let error;
    try { new RegExp("\\p{" + invalid + "}", "u"); } catch (e) { error = e; }
    check(error instanceof SyntaxError, invalid);
}
const binary = [
    ["Alphabetic", "Alpha", "a"], ["Bidi_Control", "Bidi_C", "\u200e"], ["Bidi_Mirrored", "Bidi_M", "("],
    ["Changes_When_Casefolded", "CWCF", "A"], ["Changes_When_Casemapped", "CWCM", "a"],
    ["Changes_When_Lowercased", "CWL", "A"], ["Changes_When_NFKC_Casefolded", "CWKCF", "A"],
    ["Changes_When_Titlecased", "CWT", "a"], ["Changes_When_Uppercased", "CWU", "a"], ["Dash", "Dash", "-"],
    ["Default_Ignorable_Code_Point", "DI", "\u00ad"], ["Deprecated", "Dep", "\u0149"], ["Diacritic", "Dia", "^"],
    ["Emoji", "Emoji", "1"], ["Emoji_Component", "EComp", "#"], ["Emoji_Modifier", "EMod", "🏿"],
    ["Emoji_Modifier_Base", "EBase", "👋"], ["Emoji_Presentation", "EPres", "🚀"],
    ["Extended_Pictographic", "ExtPict", "☺"], ["Extender", "Ext", "\u00b7"], ["Grapheme_Base", "Gr_Base", "a"],
    ["Grapheme_Extend", "Gr_Ext", "\u0300"], ["IDS_Binary_Operator", "IDSB", "\u2ff0"],
    ["IDS_Trinary_Operator", "IDST", "\u2ff2"], ["ID_Continue", "IDC", "1"], ["ID_Start", "IDS", "a"],
    ["Ideographic", "Ideo", "汉"], ["Join_Control", "Join_C", "\u200d"], ["Logical_Order_Exception", "LOE", "\u0e40"],
    ["Math", "Math", "+"], ["Noncharacter_Code_Point", "NChar", "\uffff"], ["Pattern_Syntax", "Pat_Syn", "!"],
    ["Pattern_White_Space", "Pat_WS", "\u200e"], ["Quotation_Mark", "QMark", "\""], ["Radical", "Radical", "\u2e80"],
    ["Regional_Indicator", "RI", "🇺"], ["Sentence_Terminal", "STerm", "."], ["Soft_Dotted", "SD", "i"],
    ["Terminal_Punctuation", "Term", ","], ["Unified_Ideograph", "UIdeo", "汉"], ["Variation_Selector", "VS", "\ufe0f"],
    ["XID_Continue", "XIDC", "1"], ["XID_Start", "XIDS", "a"],
];
for (const [long, short, member] of binary) {
    const both = new RegExp(`^[\\p{${long}}&&\\p{${short}}]$`, "v");
    check(both.test(member) && !both.test("\0"), long);
}
const textStyle = /((?=\p{Extended_Pictographic})\P{Emoji_Presentation})[\uFE0E\uFE0F]?/u;
check(textStyle.exec("🚀☺\uFE0F")[0] === "☺\uFE0F" && !textStyle.test("🚀"), "text-presentation pictographs");
for (const flags of ["", "u"]) {
    const m = new RegExp("[[](?<letter>[a-z])\\1", flags).exec("[aa");
    check(m[1] === "a" && m.groups.letter === "a", "capture after literal opening bracket");
}
const family = "\u{1f469}\u200d\u{1f469}\u200d\u{1f466}";
check(/^\p{RGI_Emoji}/v.exec(family + "!")[0] === family, "longest RGI sequence before a single emoji");
check(/^[\p{RGI_Emoji_Flag_Sequence}]$/v.test("🇬🇷") && !/^\p{RGI_Emoji}$/v.test("x"), "string-valued property");

const escape = RegExp.escape;
check(escape.length === 1 && escape.name === "escape", "native function metadata");
for (const [text, expected] of [
    ["", ""], ["a9", "\\x619"], ["Az", "\\x41z"], ["0a", "\\x30a"], ["_a", "_a"],
    ["^$\\.*+?()[]{}|/", "\\^\\$\\\\\\.\\*\\+\\?\\(\\)\\[\\]\\{\\}\\|\\/"],
    [",- =<>#&!%:;@~'`\"", "\\x2c\\x2d\\x20\\x3d\\x3c\\x3e\\x23\\x26\\x21\\x25\\x3a\\x3b\\x40\\x7e\\x27\\x60\\x22"],
    ["\t\n\v\f\r\u00a0\u1680\u2002\u2028\u2029\u3000\ufeff", "\\t\\n\\v\\f\\r\\xa0\\u1680\\u2002\\u2028\\u2029\\u3000\\ufeff"],
    ["\0\b\u0085", "\0\b\u0085"], ["🍕é", "🍕é"],
    ["\ud800x\udfff", "\\ud800x\\udfff"], ["\ud83c" + "\udf55", "🍕"],
]) {
    const pattern = escape(text);
    check(pattern === expected, "escaped text: " + expected);
    check(new RegExp("^(?:" + pattern + ")$", "u").test(text), "roundtrip: " + expected);
}
for (const invalid of [undefined, null, 12, new String("x"), {toString() { throw new Error("coerced"); }}]) {
    let error;
    try { escape(invalid); } catch (e) { error = e; }
    check(error instanceof TypeError, "primitive strings only");
}
console.log("regexp ok");
"##;
    let script = s.write("regexp.js", format!("{CHECK}{source}"));
    let (out, _) = run_ok(&[], &script);
    assert_eq!(out, "regexp ok\n");
}

#[test]
fn js_iterator_subclass_and_grapheme_boundaries() {
    let scratch = Scratch::new("iterator_subclass");
    let script = scratch.write("iterator.js", r#"
class Once extends Iterator {
    next() { return { value: "first", done: false }; }
}
const it = new Once();
console.log(it instanceof Once, it[Symbol.iterator]() === it, it.next().value);
try { new Iterator(); } catch (e) { console.log(e.name); }
const words = new Intl.Segmenter().segment("x👩‍👩‍👦e\u0301");
for (const {index, segment} of words) console.log(index, segment.length);
"#);
    let (out, _) = run_ok(&[], &script);
    assert_eq!(out, "true true first\nTypeError\n0 1\n1 8\n9 2\n");
}

#[test]
fn js_regexp_streams() {
    let s = Scratch::new("regexp_stream");
    let script = s.write("stream.ts", r#"
function check(ok: boolean, label: string) { if (!ok) throw new Error(label); }
check(typeof RegExp.prototype.stream === "function", "prototype");
const re = /foo$/g;
re.lastIndex = 10;
const a = re.stream(), b = re.stream();
check(!a.matched && a.push("xff") === undefined, "initial state and push return");
a.push("oo");
check(a.matched && !b.matched && re.lastIndex === 10, "independent unanchored streams");
a.push("");
check(a.matched, "empty chunk");
a.push("x");
check(!a.matched, "end assertion invalidated");

const sticky = /ab/y;
sticky.lastIndex = 7;
const atZero = sticky.stream(), notAtZero = sticky.stream();
atZero.push("a");
atZero.push({ toString() { return "b"; } });
notAtZero.push("xab");
check(atZero.matched && !notAtZero.matched && sticky.lastIndex === 7, "sticky from zero");

for (const flags of ["u", "v"]) {
    const pair = new RegExp("^😀$", flags).stream();
    const high = new RegExp("^\\ud83d$", flags).stream();
    for (const state of [pair, high]) state.push("\ud83d");
    check(!pair.matched && high.matched, "provisional lone surrogate " + flags);
    for (const state of [pair, high]) { state.push(""); state.push("\ude00"); }
    check(pair.matched && !high.matched, "completed pair " + flags);
}
const raw = /^..$/.stream();
raw.push("\ud83d");
check(!raw.matched, "one raw unit");
raw.push("\ude00");
check(raw.matched, "two raw units");
const reentrant = /^ab$/.stream();
reentrant.push({ toString() { reentrant.push("a"); return "b"; } });
check(reentrant.matched, "reentrant ToString");

for (const rx of [/(a)\1/, /(?=a)a/, /(?<=a+)b/]) check(rx.stream() === undefined, rx.source);
check(/(?<=(a+))b/.exec("aab")[1] === "aa", "capturing lookbehind fallback");
check(/(ä)\1/iu.test("äÄ"), "folded backreference fallback");
console.log("stream ok");
"#);
    let (out, _) = run_ok(&[], &script);
    assert_eq!(out, "stream ok\n");
}

#[test]
fn js_function_prototype_is_available_before_construction() {
    let s = Scratch::new("function_prototype");
    let script = s.write(
        "function_prototype.js",
        r#"
function check(cond, label) { if (!cond) throw new Error(label); }
function Packet(x) { this.x = x; }
const key = "proto" + "type";
const initial = Packet[key];
Packet.prototype.read = function () { return this.x + 1; };
check(initial === Packet.prototype && Object.hasOwn(Packet, key), "stable own prototype");
function make(Ctor, x) { return new Ctor(x); }
const first = make(Packet, 10);
let sum = 0;
for (let i = 0; i < 32; ++i) sum += make(Packet, i).read();
check(sum === 528 && first instanceof Packet, "new uses the lazily installed prototype");

const replacement = { read() { return this.x + 100; } };
Packet.prototype = replacement;
const next = make(Packet, 10);
check(Packet[key] === replacement && next.read() === 110 && next instanceof Packet,
    "future construction uses the live replacement");
check(first.read() === 11 && !(first instanceof Packet), "old instances keep their prototype");

const overridden = function () {};
Object.defineProperty(overridden, key, { value: replacement });
check(overridden.prototype === replacement, "preexisting prototype value wins");
overridden.prototype = 42;
check(Object.getPrototypeOf(new overridden()) === Object.prototype && overridden.prototype === 42,
    "a primitive replacement is not rewritten");
const Other = function () {};
check(Other.prototype !== initial && Other.prototype === Other.prototype, "per-function identity");

const arrow = () => {};
const obj = { method() { return this; } };
async function asyncFunction() {}
function* generator() {}
check(arrow.prototype === undefined && obj.method.prototype === undefined &&
    asyncFunction.prototype === undefined && obj.method() === obj, "nonconstructor reads");
for (const f of [arrow, obj.method, asyncFunction, generator]) {
    let rejected = false;
    try { new f(); } catch (e) { rejected = e instanceof TypeError; }
    check(rejected, "nonconstructor new");
}
console.log("function prototype ok");
"#,
    );
    for flags in [
        &["--jit=off", "--baseline=off", GC_WORKLOAD, "--gc-verify"][..],
        &["--baseline=always"][..],
        &["--jit=on", "--jit-hotloop=3"][..],
    ] {
        let (out, _) = run_ok(flags, &script);
        assert_eq!(out, "function prototype ok\n", "{flags:?}");
    }
}

#[test]
fn python_native_list_mutations_after_dense_to_sparse_transition() {
    let s = Scratch::new("py_sparse_list_writes");
    s.write(
        "writers.py",
        r#"
def write(rows, index, value):
    for row in rows:
        row[0] = value
        row[index] = value
        row[2:5] = row[2:5][::-1]
        row.pop()
        row.append(value)
"#,
    );
    let script = s.write(
        "sparse.js",
        r#"
import * as writers from "./writers";
const rows = [];
for (let i = 0; i < 128; ++i) rows.push([0, 1, 2, 3, 4, 5, 6]);
const row = [0, 1, 2, 3, 4, 5, 6];
for (const i of [0, 1, 2, 5, 6]) delete row[i];
rows.push(row);
writers.write(rows, 1, undefined);
for (const i of [0, 1, 4, 6]) {
    if (!(i in row) || row[i] !== undefined) throw new Error("missing own item " + i);
}
if (row[2] !== 4 || row[3] !== 3 || 5 in row) throw new Error("wrong range");
console.log("ok");
"#,
    );
    for flags in [
        &["--jit=off", "--baseline=off"][..],
        &["--jit=off", "--baseline=always"][..],
        &["--jit=on", "--jit-hotloop=3"][..],
    ] {
        let (out, _) = run_ok(flags, &script);
        assert_eq!(out, "ok\n", "{flags:?}");
    }
}

#[test]
fn js_sparse_array_copy_mutation_iteration_and_json() {
    let s = Scratch::new("sparse_array_library");
    let script = s.write("sparse.ts", format!("{CHECK}{}", r#"
const a = new Array(5);
a[2] = undefined;
a[4] = 3;
check(a.includes(undefined) && a.indexOf(undefined) === 2 && a.lastIndexOf(undefined) === 2, "search");
Array.prototype[1] = 7;
const copied = a.slice();
const combined = a.concat(a);
const flat = [a].flat();
const fm = a.flatMap((x) => [, x]);
check(a.at(1) === 7 && a.indexOf(7) === 1 && a.join("/") === "/7///3", "inherited read");
check(flat.join() === "7,,3" && fm.join() === "7,,3", "flatten ignores holes");
check(JSON.stringify(a) === "[null,7,null,null,3]", "inherited JSON element");
delete Array.prototype[1];
check(copied.length === 5 && !(0 in copied) && copied[1] === 7 && (2 in copied) && !(3 in copied), "slice");
check(combined.length === 10 && !(5 in combined) && combined[6] === 7 && (7 in combined), "concat");
const overlap = [1, , undefined, 4];
overlap.copyWithin(1, 0, 3);
check(overlap[1] === 1 && !(2 in overlap) && (3 in overlap) && overlap[3] === undefined, "overlapping copy");

const moving = [, 2, , 4];
Array.prototype[0] = 8;
moving.reverse();
check(moving.pop() === 8, "reverse copies inherited first");
delete Array.prototype[0];
const removed = moving.splice(0, 2, 9);
check(removed.length === 2 && removed[0] === 4 && !(1 in removed), "removed holes");
check(moving.join() === "9,2", "splice shifts present elements");
const shifted = [, , 3];
Array.prototype[1] = 6;
check(shifted.shift() === undefined && shifted[0] === 6, "shift reads inherited");
delete shifted[1];
shifted.unshift(4);
delete Array.prototype[1];
check(shifted.length === 3 && shifted.join() === "4,6,6", "unshift moves inherited value");
const fill = new Array(3);
fill.fill(undefined, 1, 2);
check(!(0 in fill) && (1 in fill) && !(2 in fill), "fill creates own undefined");
const sorted = [, 3, undefined, , 1];
sorted.sort((x, y) => { sorted[5] = 8; return x - y; });
check(sorted.length === 6 && sorted[0] === 1 && sorted[1] === 3 && (2 in sorted)
      && sorted[2] === undefined && !(3 in sorted) && !(4 in sorted) && sorted[5] === 8, "sort writeback");

const source = [1, , 3];
const iter = source.entries();
check(iter.next().value.join() === "0,1", "first entry");
Array.prototype[1] = 9;
check(iter.next().value.join() === "1,9", "live inherited entry");
source.length = 2;
check(iter.next().done, "truncated iterator");
source.push(5);
check(iter.next().done, "done is sticky");
const from = Array.from(source, (x, i) => { if (i === 0) source[2] = 6; return x; });
delete Array.prototype[1];
check(from.join() === "1,9,6" && (1 in from), "Array.from live map");
const live = [1, 2, 3];
check(JSON.stringify(live, (key, v) => {
    if (key === "0") { delete live[1]; live[2] = 8; live[3] = 4; }
    return v;
}) === "[1,null,8]", "JSON captures length, not values");
const revived = JSON.parse("[1,2,3]", (k, v) => k === "1" ? undefined : v);
check(revived.length === 3 && !(1 in revived), "reviver deletes index");
console.log("sparse array library ok");
"#));
    for flags in [
        &["--jit=off", "--baseline=off", GC_WORKLOAD, "--gc-verify"][..],
        &["--jit=off", "--baseline=always"][..],
        &["--jit=on", "--jit-hotloop=4"][..],
    ] {
        let (out, err) = run_ok(flags, &script);
        assert_eq!(out, "sparse array library ok\n", "{flags:?}: {err}");
    }
}

#[test]
fn js_json_lexical_edges_and_layout_reuse() {
    let s = Scratch::new("js_json_layout");
    let script = s.write("json.ts", format!("{CHECK}{}", r#"
const first = JSON.parse('[{"x":1,"y":0},{"x":2,"y":-0}]');
const next = JSON.parse('[{"x":3,"y":4},{"y":1,"x":2,"y":5}]');
first[1].x = 7;
check(first[0].x === 1 && next[0].x === 3 && 1 / first[1].y === -Infinity, "fresh values and negative zero");
check(JSON.stringify(next) === '[{"x":3,"y":4},{"y":5,"x":2}]', "duplicate and reordered keys");
check(JSON.stringify([1e-7, 1e-6, 1e20, 1e21, Infinity]) === '[1e-7,0.000001,100000000000000000000,1e+21,null]', "float notation");
check(JSON.stringify(JSON.parse('"\\ud800"')) === '"\\ud800"', "lone surrogate");
check(JSON.stringify([1], null, 2) === '[\n  1\n]', "numeric space");
check(JSON.stringify([1], null, '123456789😀') === '[\n123456789\ud83d1\n]', "space is ten UTF-16 units");
// Known Node v26.2.0 differential: V8 truncates gap at NUL, whereas ECMA-262 keeps it.
check(JSON.stringify([1], null, 'x\x00y') === '[\nx\x00y1\n]', "NUL in gap");
console.log("ok");
"#));
    let (out, err) = run_ok(&["--jit=off", "--baseline=off", GC_WORKLOAD, "--gc-verify"], &script);
    assert_eq!(out, "ok\n", "{err}");
}

#[test]
fn js_array_callbacks_read_live_values_at_captured_indices() {
    let s = Scratch::new("js_array_callbacks");
    let script = s.write(
        "callbacks.ts",
        format!(
            "{CHECK}{}",
            r#"
const holes = [1, , 3, 4] as any[];
let visits = "";
const mapped = holes.map((v, i, source) => {
    visits += i;
    if (i === 0) {
        delete source[2];
        source[3] = undefined;
        source.push(5);
    }
    return v === undefined ? 9 : v;
});
check(visits === "03" && mapped.length === 4, "map captures length and skips holes");
check(!(1 in mapped) && !(2 in mapped) && (3 in holes) && mapped[3] === 9,
      "holes differ from a present undefined");
let found = "";
holes.find((v, i) => { found += i; return false; });
check(found === "01234", "find visits holes");

const evolving = [10, 20, 30, 40];
const receiver = { total: 1 };
let seen = "";
evolving.forEach(function(this: any, value, index, source) {
    this.total += value;
    seen += index;
    if (index === 0) {
        source[1] = 5;
        source.length = 3;
    }
    if (index === 1) {
        source[2] = 6;
        source.push(7, 8);
    }
}, receiver);
check(seen === "0123" && receiver.total === 29, "forEach observes shrink, regrowth and thisArg");

const protoRead = [1, 2, 3];
let inherited = "";
protoRead.forEach((value, index, source) => {
    inherited += `${index}:${value};`;
    if (index === 0) {
        source.length = 1;
        Array.prototype[2] = 12;
    }
});
delete Array.prototype[2];
check(inherited === "0:1;2:12;", "inheritance after shrinking");

const some = [0, 1, 2];
check(!some.some((value, i, a) => { a.length = 1; return i !== 0; }), "some skips truncated slots");
const every = [1, 2, 3];
check(every.every((value, i, a) => { a.length = 1; return value === 1; }), "every skips truncated slots");
const find = [0, 1, 2];
check(find.findIndex((value, i, a) => {
    if (i === 0) { a.length = 0; }
    return value === undefined;
}) === 1, "findIndex visits truncated slots");
const right = [1, 2, 3];
check(right.reduceRight((acc, v, i, a) => {
    a.length = 1;
    return acc + v;
}, 0) === 4, "reduceRight live indices and accumulator");
check([, , 5, 6].reduce((acc, value) => acc + value) === 11, "reduce searches for initial value");

const held = [{ token: "survivor" }];
const result = held.filter((value) => {
    held.length = 0;
    for (let i = 0; i < 32; i++) {
        check({ temp: `item=${i}` }.temp.length > 4, "allocate in callback");
    }
    return true;
});
check(result[0].token === "survivor", "filter roots values removed by callback");

const coercion = [1, 2, 3, 4];
const removed = coercion.splice({ valueOf() { coercion.length = 2; return 1; } } as any, 2, 90);
check(removed.length === 2 && removed[0] === 2 && !(1 in removed), "splice captures pre-coercion length");
check(coercion.length === 3 && coercion[1] === 90 && !(2 in coercion), "splice move after coercion");
console.log("array callbacks ok");
"#
        ),
    );
    let (out, err) = run_ok(&["--jit=off", "--baseline=off", GC_WORKLOAD, "--gc-verify"], &script);
    assert_eq!(out, "array callbacks ok\n", "{err}");
}

#[test]
fn js_collection_native_arity_and_number_strings_across_tiers() {
    let s = Scratch::new("js_collection_native");
    let script = s.write(
        "native.ts",
        format!(
            "{CHECK}{}",
            r#"
function hot(n: number): number {
    const map = new Map() as any;
    const set = new Set() as any;
    const stack = [];
    let sum = 0;
    for (let i = 0; i < n; i++) {
        const key = i & 31;
        map.set(key, i, "ignored");
        set.add(key, "ignored");
        if (set.has(key, "ignored") && map.has(key)) sum += map.get(key, "ignored");
        if (i & 1) {
            check(map.delete(key) && !map.delete(key), "map deletes once");
            check(set.delete(key, false) && !set.delete(key), "set deletes once");
        }
        stack.push(i);
    }
    check(stack.unshift(-2, -1) === n + 2 && stack.shift() === -2, "bulk shift");
    check(stack.splice(64, 3, 1000, 1001).join() === "63,64,65", "bulk splice removed");
    check(stack.length === n && stack[64] === 1000 && stack[66] === 66, "bulk splice tail");
    stack.length = 512;
    stack[400] = undefined;
    check(stack.length === 512 && (400 in stack) && !(399 in stack), "bulk sparse resize");
    stack.length = 2;
    check(stack.join() === "-1,0", "bulk shrink");
    return sum + map.size + set.size;
}

const m = new Map([["seed", 7]], "ignored") as any;
check(m.set() === m && m.has() && m.get() === undefined, "missing map inputs");
check(m.set("missing") === m && m.has("missing") && m.get("missing") === undefined, "missing value");
check(m.set(NaN, 8) === m && m.get(0 / 0) === 8, "NaN map key");
m.set(-0, 9);
check(m.get(0) === 9 && 1 / [...m.keys("ignored")][4] === Infinity, "normalized zero key");
const box = { total: 0 };
m.forEach(function(this: any, value) {
    if (value !== undefined) this.total += value;
}, box, "ignored");
check(box.total === 24, "Map forEach thisArg");
check(m.clear("ignored") === undefined && m.size === 0, "zero-arg native ignores extras");

const s = new Set() as any;
check(s.add() === s && s.has() && s.delete() && !s.has(), "missing set argument");
s.add("x").add("x");
check(s.size === 1 && [...s.values("ignored")].join() === "x", "set insertion order");

Array.prototype[1] = "inherited";
const inheritedMap = new Map([["inherited entry", ,]]);
const inheritedSet = new Set([7, ,]);
delete Array.prototype[1];
check(inheritedMap.get("inherited entry") === "inherited" && inheritedSet.has("inherited"),
      "collection constructors read inherited array slots");

const arrayIterator = Array.prototype[Symbol.iterator];
Array.prototype[Symbol.iterator] = function() {
    let done = false;
    return { next() {
        if (done) return { done: true };
        done = true;
        return { done: false, value: "custom" };
    } };
};
const custom = new Set([1, 2]);
Array.prototype[Symbol.iterator] = arrayIterator;
check(custom.size === 1 && custom.has("custom"), "constructor honors iterator replacement");

check(String(undefined) === "undefined" && String(null) === "null", "nullish strings");
check(String(true) === "true" && String(false) === "false", "boolean strings");
check(String(-0) === "0" && String(NaN) === "NaN", "signed zero and NaN");
check(String(Infinity) === "Infinity" && String(-Infinity) === "-Infinity", "infinity strings");
check(String(-70368744177663) === "-70368744177663", "negative immediate integer");
check(String(1e-6) === "0.000001" && String(1e-7) === "1e-7" && String(1e21) === "1e+21",
      "decimal exponent boundaries");
check(String("\uD800") === "\uD800", "lone surrogate unchanged");
let conversions = 0;
check(String({ toString() { conversions++; return "verbatim"; } }) === "verbatim" && conversions === 1,
      "observable object conversion");

// The same size-read site observes a mutating table, then a guest accessor. Neither
// the result nor the receiver's getset descriptor can be treated as a constant.
const measured = new Map();
let reads = 0;
const other = { get size() { return ++reads; } };
function sizes(n) {
    let sum = 0;
    for (let i = 0; i < n; ++i) {
        measured.set(i, true);
        const receiver = i < 96 ? measured : other;
        sum += receiver.size;
    }
    return sum;
}
check(sizes(128) === (96 * 97 + 32 * 33) / 2 && reads === 32, "guarded collection size");

check(hot(160) === 12752, "hot collection sum");
console.log("collection natives ok");
"#
        ),
    );
    for flags in [
        &["--jit=off", "--baseline=off", GC_WORKLOAD, "--gc-verify"][..],
        &["--jit=on", "--jit-hotloop=4"][..],
        &["--jit=off", "--baseline=always"][..],
    ] {
        let (out, err) = run_ok(flags, &script);
        assert_eq!(out, "collection natives ok\n", "{flags:?}: {err}");
    }

    s.write(
        "backings.ts",
        "export function backings() { return [new Map(), new Set()]; }",
    );
    let interop = s.write(
        "interop.py",
        r#"
from backings import backings
mapping, members = backings()
hash_calls = equal_calls = 0

class Key:
    def __hash__(self):
        global hash_calls
        hash_calls += 1
        return 8125

    def __eq__(self, other):
        global equal_calls
        equal_calls += 1
        return isinstance(other, Key)

left, right = Key(), Key()
assert mapping.set(left, 7, "ignored") is mapping
hash_calls = equal_calls = 0
assert mapping.delete(right, "ignored") is False
assert mapping.get(left) == 7 and mapping.delete(left) is True
assert (hash_calls, equal_calls) == (0, 0)
assert members.add(left) is members
hash_calls = equal_calls = 0
assert members.add(right, "ignored") is members and members.size == 2
assert members.has(left) is True and members.has(right) is True
assert (hash_calls, equal_calls) == (0, 0)
print("collection interop ok")
"#,
    );
    let (out, err) = run_ok(&["--jit=off", "--baseline=off", "--gc-verify"], &interop);
    assert_eq!(out, "collection interop ok\n", "{err}");
}

/// BigInt hot loops (payload `===`, `0n` falsy) and the visible surface: printing,
/// errors, `BigInt.prototype`, `toJSON`. The expected text is Bun's output.
const BIGINTS: &str = r#"
function strictZero(limit) {
  let hits = 0;
  for (let i = 0n; i < limit; i += 1n) if (i % 3n === 0n) hits++;
  return hits;
}
function oddBits(n) {
  let odd = 0, falsy = 0;
  while (n > 0n) {
    if (n & 1n) odd++;
    if (!(n & 2n)) falsy++;
    n >>= 1n;
  }
  return [odd, falsy];
}
function mixed(limit) {
  let same = 0;
  for (let i = 0; i < limit; i++) {
    const v = i % 2 ? BigInt(i) : i;
    if (v === 7) same++;
    if (v === 7n) same += 10;
    if (v == 9) same += 100;
  }
  return same;
}
console.log(strictZero(3000n), oddBits((2n ** 300n - 1n) / 3n).join(), mixed(3000));
console.log(1n, -0x10n, [2n ** 64n], { k: 0b11n }, new Map([[1n, 2n]]), `${-5n}`, String(7n) + 1);
console.log(7n / -2n, -7n % 2n, (255n).toString(16), (-255n).toString(2), BigInt.asIntN(8, 255n), BigInt.asUintN(64, -1n));
console.log(typeof 1n, typeof BigInt.prototype, (1n).constructor === BigInt, Object.getPrototypeOf(1n) === BigInt.prototype);
console.log(1n == 1, 1n === 1, 2n > 1.5, "0x10" == 16n, 1n < "x", 0n == "", [0n, -0n].includes(0n));
for (const f of [() => 1n + 1, () => +1n, () => 1n >>> 0n, () => 2n ** -1n, () => 1n / 0n,
                 () => BigInt(1.5), () => BigInt("1.5"), () => BigInt(undefined), () => JSON.stringify(1n),
                 () => BigInt.prototype.toString.call(1), () => (1n).toString(37), () => new BigInt(1)]) {
  try { f(); } catch (e) { console.log(e.name + ": " + e.message); }
}
function divide(a, b) { return a / b; }
for (let i = 0; i < 100; i++) {
  if (divide(-7n, 3n) !== -2n) throw new Error("BigInt division must truncate toward zero");
}
let zero;
try { divide(7n, 0n); } catch (e) { zero = e.name; }
console.log(zero, divide(9, 2), divide({ valueOf() { return 9n; } }, 2n));
BigInt.prototype.toJSON = function () { return this.toString() + "n"; };
console.log(JSON.stringify({ a: 12n, b: [3n] }));
"#;

const BIGINTS_OUT: &str = "1000 150,150 110
1n -16n [ 18446744073709551616n ] {
  k: 3n,
} Map(1) {
  1n: 2n,
} -5 71
-3n -1n ff -11111111 -1n 18446744073709551615n
bigint object true true
true false true true false true true
TypeError: Invalid mix of BigInt and other type in addition.
TypeError: Conversion from 'BigInt' to 'number' is not allowed.
TypeError: BigInt does not support >>> operator
RangeError: Negative exponent is not allowed
RangeError: 0 is an invalid divisor value.
RangeError: Not an integer
SyntaxError: Failed to parse String to BigInt
TypeError: Invalid argument type in ToBigInt operation
TypeError: JSON.stringify cannot serialize BigInt.
TypeError: 'this' value must be a BigInt or BigIntObject
RangeError: toString() radix argument must be between 2 and 36
TypeError: function is not a constructor (evaluating 'new BigInt(1)')
RangeError 4.5 4n
{\"a\":\"12n\",\"b\":[\"3n\"]}
";

#[test]
fn js_bigint_semantics_match_bun_in_every_tier() {
    let s = Scratch::new("bigints");
    let script = s.write("bigints.js", BIGINTS);
    for flags in [
        &["--jit=off", "--baseline=off"][..],
        &["--baseline=always"],
        &["--jit=on", "--baseline=off", "--jit-hotloop=4"],
        &["--jit=on", "--jit-hotloop=4"],
    ] {
        let (actual, stderr) = run_ok(flags, &script);
        assert_eq!(actual, BIGINTS_OUT, "x2 {flags:?}\nstderr:\n{stderr}");
    }
}

#[test]
fn js_bigint_storage_does_not_grant_python_int_slots() {
    let s = Scratch::new("bigint-interop");
    s.write("ints.ts", r#"
export function add(x) { return x + 1n; }
export function n(bits) { return (1n << BigInt(bits)) + 1n; }
export function div(a, b) { return [a / b, a % b]; }
"#);
    let script = s.write("interop.py", r#"
from ints import n, add, div
from operator import index
class I(int): pass
for bits in (5, 80, 255, 4500):
    x = n(bits)
    y = (1 << bits) + 1
    assert not isinstance(x, int)
    assert type(int(x)) is int and index(x) == y == int(x)
    assert int(add(x)) == y + 1
    if bits < 1024:
        assert float(x) == float(y) and complex(x) == complex(y)
        for method, recv in ((float.__add__, 0.0), (complex.__add__, 0j), (int.__add__, 0)):
            assert method(recv, I(y)) == method(recv, y)
            assert method(recv, x) is NotImplemented
    try:
        add(y)
    except Exception as e:
        assert "Invalid mix of BigInt" in str(e), str(e)
    else:
        raise AssertionError("JS BigInt addition accepted Python int")
    q, r = div(n(bits + 1), x)
    assert int(q) == 1 and int(r) == (1 << bits)
print("ok")
"#);
    let (out, err) = run_ok(&["--jit=off", "--baseline=off", "--gc-verify"], &script);
    assert_eq!(out, "ok\n", "{err}");
}

#[test]
fn js_bigint_literals_survive_constant_pool_and_marshal_roundtrip() {
    let s = Scratch::new("bigint-constants");
    s.write(
        "values.ts",
        "export function word() { return 9007199254740993n; }\n\
         export function wide() { return 0x10000000000000000000000000000000001n; }\n",
    );
    let script = s.write("read_values.py", r#"
from values import word, wide
import marshal, types
for fn, expected in ((word, 9007199254740993), (wide, 2**136 + 1)):
    for code in (fn.__code__, marshal.loads(marshal.dumps(fn.__code__))):
        rebuilt = types.FunctionType(code, fn.__globals__)
        value = rebuilt()
        assert type(value).__name__ == "BigInt" and int(value) == expected
        assert any(constant is value for constant in code.co_consts)
print("ok")
"#);
    let (out, err) = run_ok(&["--jit=off", "--baseline=off"], &script);
    assert_eq!(out, "ok\n", "{err}");
}

const HOT_NUMBERS: &str = r#"
function crossing(n: number): string {
    let pos = 70368744177660;
    let neg = -70368744177660;
    for (let i = 0; i < n; i++) {
        pos += 1;
        neg -= 1;
    }
    return `${pos}/${neg}`;
}

function exactNumber(n: number, base: number): number {
    let sum = 0.5;
    for (let i = 0; i < n; i++) {
        const a = base + i;
        const pos = a + 10000;
        const neg = -a - 10000;
        const prod = a * 128;
        if (!pos || !(neg < -70368744177664) || !(0 < prod)) {
            throw new Error("lost exact wide Number");
        }
        sum += pos + neg + (prod - 9007199254740992) + 0.25;
    }
    return sum;
}

function roundedProducts(n: number, base: number, factor: number): number {
    let sum = 0;
    for (let i = 0; i < n; i++) {
        sum += (base + (i & 1)) * factor - base * factor;
    }
    return sum;
}

function signedRemainder(n: number, dividend: number, divisor: number): number {
    let sum = 0;
    for (let i = 0; i < n; i++) {
        sum += (dividend - (i & 1)) % divisor;
    }
    return sum;
}

function negativeZero(n: number, divisor: number): number {
    let count = 0;
    for (let i = 0; i < n; i++) {
        const r = (-6 - (i & 1) * 3) % divisor;
        if (!r && 1 / r === -Infinity) count += 1;
    }
    return count;
}

function zeroProducts(n: number, factor: number): number {
    let sum = 0;
    for (let i = 0; i < n; i++) {
        if (1 / ((i & 0) * factor) === -Infinity) sum += 1;
    }
    return sum;
}

function primitives(n: number, t: any, f: any, receiver: any): number {
    let sum = 0;
    for (let i = 0; i < n; i++) {
        if (!t || f || +undefined || receiver == null || undefined === receiver) {
            throw new Error("bad primitive or nullish branch");
        }
        sum += +t + +f + +null + ~t + ~f + ~null + ~undefined;
    }
    return sum;
}

console.log(crossing(500), exactNumber(500, 70368744176640));
console.log(roundedProducts(2000, 134217729, 67108863));
console.log(roundedProducts(2000, 134217729, 67108865));
console.log(signedRemainder(1000, -7, 3), signedRemainder(1000, -7, -3),
            signedRemainder(1000, -7, Infinity), signedRemainder(1000, 7, -70368744177664));
console.log(Number.isNaN(signedRemainder(1000, -7, 0)),
            Number.isNaN(signedRemainder(1000, -7, -0.0)),
            negativeZero(1000, 3), negativeZero(1000, -3));
console.log(zeroProducts(1000, -8), zeroProducts(1000, 8));
console.log(primitives(1000, true, false, {}), primitives(1000, true, false, []));
"#;

#[test]
fn js_numeric_traces_preserve_number_rounding_and_signed_zero() {
    let s = Scratch::new("numbers");
    let script = s.write("numbers.ts", HOT_NUMBERS);
    let (reference, _) = run_ok(&["--jit=off", "--baseline=off"], &script);
    assert_eq!(
        reference,
        "70368744178160/-70368744178160 -49567874.5\n\
         67108863000\n67108866000\n-1500 -1500 -7500 6500\n\
         true true 1000 1000\n1000 0\n-4000 -4000\n"
    );
    let flags = ["--jit=on", "--jit-hotloop=4"];
    let (actual, events) = run_ok(&flags, &script);
    assert_eq!(actual, reference, "JIT output differs\nstderr:\n{events}");

    let (ir, events) = run_ok(
        &["--jit=on", "--jit-hotloop=4", "--jit-dump=ir,trace"],
        &script,
    );
    for function in ["exactNumber", "signedRemainder", "primitives"] {
        let marker = format!(" Loop at {function} pc ");
        let (trace, stats) = events
            .lines()
            .find_map(|line| line.strip_prefix("[jit] summary trace ")?.split_once(&marker))
            .unwrap_or_else(|| panic!("no loop trace for {function}:\n{events}"));
        let header = format!("trace {trace} start ");
        let body = ir
            .split("[jit] ir\n")
            .find(|body| body.starts_with(&header))
            .unwrap_or_else(|| panic!("no IR listing for {function}, trace {trace}"));
        if function == "exactNumber" {
            let exits = stats
                .split_once(" counted exits")
                .and_then(|(summary, _)| summary.split_whitespace().last())
                .and_then(|count| count.parse::<u32>().ok());
            assert!(exits.is_some_and(|n| n < 10), "unexpected loop exits: {stats}");
        }
        assert!(
            body.contains("PHI") && !body.contains("CALLG"),
            "expected a native loop without interpreter dispatch for {function}:\n{body}"
        );
    }
}

const TS_MOD: &str = r#"
import * as math from "math";
import * as py_helper from "./py_helper";

export const obj = { a: 1, b: 2 };
export function pair(a: number, b: number) { return { a, b }; }
export const arr = [1, 2, 3];
export const proto_obj = Object.create({ p: 9 });
export function add(a: number, b: number): number { return a + b; }
export class Counter {
    constructor(public start: number) {}
    bump(by: number): number { this.start += by; return this.start; }
}

export const sqrt9 = math.sqrt(9);
export const helped = py_helper.double(21);
const box = new py_helper.Box(5);
export const boxed = box.get() + 1;
let caught = "";
try { py_helper.fail("bad"); } catch (e) { caught = String(e); }
export const caught_msg = caught;
export const proto_p = proto_obj.p;
"#;

const PY_HELPER: &str = r#"
def double(x):
    return x * 2

class Box:
    def __init__(self, v):
        self.v = v
    def get(self):
        return self.v

def fail(msg):
    raise ValueError(msg)
"#;

const PY_MAIN: &str = r#"
import builtins, importlib.machinery
import ts_mod

assert type(ts_mod.obj) is dict, type(ts_mod.obj)
assert list(ts_mod.obj.keys()) == ["a", "b"]
assert ts_mod.obj["a"] == 1

# A cached global lookup must follow this dict's replacement storage, not its old slots.
import types
def read_a():
    return a
peer = ts_mod.pair(40, 2)
original = peer.copy()
load = types.FunctionType(read_a.__code__, peer)
for _ in range(100):
    assert load() == 40
peer["a"] = 41
assert load() == 41
peer[0] = "extra"
peer["a"] = 42
assert load() == 42
assert list(peer.items()) == [("a", 42), ("b", 2), (0, "extra")]
assert original == {"a": 40, "b": 2} and ts_mod.obj["a"] == 1
assert type(ts_mod.arr) is list and ts_mod.arr == [1, 2, 3]
assert isinstance(ts_mod.proto_obj, dict) and list(ts_mod.proto_obj.keys()) == []
assert ts_mod.proto_p == 9

assert ts_mod.add(2, 3) == 5
c = ts_mod.Counter(10)
assert c.bump(5) == 15 and c.start == 15

assert ts_mod.sqrt9 == 3
assert ts_mod.helped == 42
assert ts_mod.boxed == 6
assert "bad" in ts_mod.caught_msg, ts_mod.caught_msg

assert not hasattr({}, "hasOwnProperty")
assert not hasattr([], "push")
assert not hasattr("abc", "charCodeAt")
assert not hasattr(builtins, "console")
assert not hasattr(builtins, "Math")
assert importlib.machinery.SOURCE_SUFFIXES == [".py"], importlib.machinery.SOURCE_SUFFIXES
assert {"a": 1, "b": 2} == ts_mod.obj and [1, 2] + [3] == ts_mod.arr
print("interop ok")
"#;

#[test]
fn named_attribute_reexports_follow_replacement_and_star_visibility() {
    let s = Scratch::new("js_attribute_reexport");
    s.write("state.py", "value = 3\n__all__ = ['value']\ndef update():\n    global value\n    value = 7\n    __all__.clear()\n");
    s.write("named.mjs", "export { value, value as alias } from './state.py';\n");
    s.write("star.mjs", "export * from './state.py';\n");
    let main = s.write("main.mjs", r#"
import { value, alias } from "./named.mjs";
import { value as visible } from "./star.mjs";
import { update } from "./state.py";
function read() { return [value, alias, visible].join(","); }
console.log(read());
update();
console.log(read());
"#);
    assert_eq!(run_ok(&[], &main).0, "3,3,3\n7,7,\n");
}

#[test]
fn js_private_module_bindings_and_live_imports_across_tiers() {
    let s = Scratch::new("js_bindings");
    s.write(
        "binding_source.ts",
        r#"
export let live = 7;
export function changeLive(value) { live = value; }
export default 2;
"#,
    );
    s.write(
        "binding_user.ts",
        r#"
import def, { live, changeLive } from "binding_source";
let hidden = 3;
const bound = -0, loneSurrogate = "\uD800";
export const readPrimitive = () => 1 / bound;
export const readSurrogate = () => loneSurrogate;
function readLate() { return late; }
export function earlyConst() { return delayed; }
export let constTdz = false;
try { earlyConst(); } catch { constTdz = true; }
const delayed = 17;
export const laterConst = () => delayed;
let rhsEvaluated = false;
export let tdzRead = false;
export let tdzWrite = false;
try { readLate(); } catch { tdzRead = true; }
try { late = (rhsEvaluated = true, 3); } catch { tdzWrite = rhsEvaluated; }
let late = 5;
export let aliasOriginal = readLate();
let mirrored = 1;
export { mirrored as alias };
export function bumpAlias() { return ++mirrored; }
export function read() { return [hidden, live, def, late]; }
export function update() { hidden = hidden + 1; changeLive(live + 1); }
function recurse(n) { return n === 0 ? 1 : n * recurse(n - 1); }
function patched(n) { return n === 0 ? 7 : 9 + patched(n - 1); }
export const factorial = recurse;
export const alternate = patched;
"#,
    );
    let main = s.write(
        "main.py",
        r#"
import binding_user as user
import binding_source as source

assert user.tdzRead and user.tdzWrite and user.aliasOriginal == 5
assert user.readPrimitive() == float("-inf")
assert user.readPrimitive.__closure__ is None
assert user.readSurrogate() == "\ud800"
assert user.constTdz and user.earlyConst() == user.laterConst() == 17
user.earlyConst.__closure__[0].cell_contents = 29
assert user.earlyConst() == user.laterConst() == 29
for name in (
    "hidden", "bound", "loneSurrogate", "readLate", "late", "mirrored",
    "recurse", "patched", "live", "def", "delayed",
):
    assert name not in vars(user) and not hasattr(user, name), name
try:
    eval("hidden", user.read.__globals__)
except NameError:
    pass
else:
    raise AssertionError("private binding visible to eval")
views = dict(zip(user.read.__code__.co_freevars, user.read.__closure__))
views["hidden"].cell_contents = 19
assert user.read() == [19, 7, 2, 5]
user.update()
assert user.read() == [20, 8, 2, 5]
source.live = 11
source.default = 13
assert user.read() == [20, 11, 13, 5]
assert user.bumpAlias() == user.alias == 2

f = user.factorial
for _ in range(500):
    assert f(5) == 120
f.__closure__[0].cell_contents = lambda n: n + 10
assert f(5) == 70
f.__closure__[0].cell_contents = f
f.__code__ = user.alternate.__code__
assert f(2) == 25
print("bindings ok")
"#,
    );
    for flags in [
        &["--jit=off", "--baseline=off"][..],
        &["--jit=on", "--jit-hotloop=3"][..],
        &["--baseline=always"][..],
    ] {
        let (out, err) = run_ok(flags, &main);
        assert_eq!(out, "bindings ok\n", "{flags:?}: {err}");
    }
}

#[test]
fn js_static_attribute_layout_from_fields_parameters_and_this_writes() {
    let s = Scratch::new("js_class_layout");
    s.write(
        "classes.ts",
        r#"
export class Base {
    base = 1;
}
export class Child extends Base {
    field = 2;
    ["known"] = 3;
    #privateField = 4;
    static ignored = 5;
    constructor(public parameter: number, name: string) {
        super();
        this.direct = 6;
        this[name] = 7;
    }
    method() {
        this.field += 1;
        const arrow = () => { this.arrow = 8; };
        arrow();
        function separate() { this.unrelated = 9; }
    }
    static touch() { this.alsoIgnored = 10; }
    getPrivate() { return this.#privateField; }
}
"#,
    );
    let main = s.write(
        "main.py",
        r##"
import classes

assert classes.Base.__static_attributes__ == ("base",)
assert classes.Child.__static_attributes__ == (
    "arrow", "direct", "field", "known", "parameter"
)
c = classes.Child(11, "dynamic")
assert (c.base, c.field, c.known, c.parameter, c.direct, c.dynamic) == (1, 2, 3, 11, 6, 7)
assert c.getPrivate() == 4 and not hasattr(c, "#privateField")
c.method()
assert c.arrow == 8 and c.field == 3
# The five public derived names use slots; the private field uses its lexical brand.
assert c.__sizeof__() - classes.Base().__sizeof__() == 5 * 8
print("layout ok")
"##,
    );
    let (out, err) = run_ok(&["--jit=off", "--baseline=off"], &main);
    assert_eq!(out, "layout ok\n", "{err}");
}

#[test]
fn dict_backed_objects_bidirectional_calls_and_no_python_poisoning() {
    let s = Scratch::new("interop");
    s.write("ts_mod.ts", TS_MOD);
    s.write("py_helper.py", PY_HELPER);
    let main = s.write("main.py", PY_MAIN);
    let (stdout, _) = run_ok(&[], &main);
    assert_eq!(stdout, "interop ok\n");
}

#[test]
fn js_literal_reads_follow_the_receiver_after_python_reorders_keys() {
    let s = Scratch::new("js_shapes");
    s.write(
        "mutate.py",
        "def reorder(d):\n    del d['left']\n    d['extra'] = 1000\n    d['left'] = -7\n",
    );
    let script = s.write(
        "tree.js",
        r#"
import { reorder } from "./mutate";
function node(left, right) { return { left, right }; }
function total(nodes) {
    let sum = 0;
    for (let i = 0; i < 600; i++) sum += nodes[i % 3].left;
    return sum;
}
const a = node(1, 2);
const b = node(4, 8);
const c = { right: 16, left: 32 };
const nodes = [a, b, c];
console.log(total(nodes));
b.left = 10;
reorder(a);
console.log(total(nodes));
"#,
    );
    for flags in [
        &["--jit=off", "--baseline=off"][..],
        &["--jit=on", "--jit-hotloop=2"][..],
    ] {
        let (stdout, stderr) = run_ok(flags, &script);
        assert_eq!(stdout, "7400\n7000\n", "{flags:?}: {stderr}");
    }
}

const CONSTRUCTOR_TRACES: &str = r#"
class ClassPacket {
    constructor(x, replace) {
        this.x = x;
        if (replace) return { x: x + 100 };
        return 7;
    }
}
function hotClassNew(n) {
    let sum = 0;
    for (let i = 0; i < n; ++i) {
        const p = new ClassPacket(i & 15, i >= 128);
        sum += p.x;
    }
    return sum;
}

function Packet(x, replace) {
    this.x = x;
    if (replace) return { x: x + 100 };
    return 7;
}
Packet.prototype.k = 7;
const old = new Packet(0, false);
function hotFunctionNew(n) {
    let sum = 0;
    for (let i = 0; i < n; ++i) {
        if (i === 96) Packet.prototype = { k: 9 };
        if (i === 144) Packet.prototype = 0;
        if (i === 160) Packet.prototype = { k: 11 };
        const p = new Packet(i & 7, i === 191);
        sum += p.x + (p.k ?? 0);
    }
    return sum;
}

class Base {
    constructor(x) { return { x }; }
}
class Derived extends Base {
    field = 19;
    constructor(x, early) {
        if (early) return { x: x + 40 };
        const receiver = super(x + 1);
        receiver.extra = this.x + 1;
    }
}
class Inherited extends Base {}
class BadReturn extends Base {
    constructor(x) { super(x); return 0; }
}
let superCalls = 0;
class SuperOnce { constructor() { superCalls++; } }
class DoubleSuper extends SuperOnce { constructor() { super(); super(); } }

class Once {
    constructor(state) {
        state.calls++;
        if (state.calls === 100) throw "constructor";
    }
}
function hotThrow(state) {
    let caught = 0;
    for (let i = 0; i < 160; ++i) {
        try {
            new Once(state);
        } catch (e) {
            if (e === "constructor") caught++;
        }
    }
    return caught;
}
check(hotClassNew(256) === 14720, "class primitive/object returns");
check(new ClassPacket(3, false) instanceof ClassPacket, "class receiver kept");
check(!(new ClassPacket(3, true) instanceof ClassPacket), "class return overrides receiver");
check(hotFunctionNew(192) === 2217 && old.k === 7, "function prototype replacement");
check(!(old instanceof Packet) && new Packet(3, false) instanceof Packet, "live prototype identity");
let argEffects = 0;
function Args(x = 13) { this.x = x; }
class ClassArgs { constructor(x = 17) { this.x = x; } }
check(new Args().x === 13 && new ClassArgs().x === 17, "missing parameters use JS defaults");
check(new Args(5, ++argEffects).x === 5 && new ClassArgs(...[6]).x === 6
      && argEffects === 1, "excess arguments are evaluated then dropped");
const d = new Derived(2, false);
check(d.x === 3 && d.extra === 4 && d.field === 19 && !(d instanceof Derived), "super replaces this");
check(new Derived(2, true).x === 42 && new Inherited(9).x === 9, "early and inherited replacement");
try { new BadReturn(1); check(false, "derived primitive accepted"); }
catch (e) { check(e instanceof TypeError, "derived nonobject result"); }
try { new DoubleSuper(); check(false, "repeated super accepted"); }
catch (e) { check(e instanceof ReferenceError && superCalls === 2, "second super rebind"); }
const state = { calls: 0 };
check(hotThrow(state) === 1 && state.calls === 160, "throw deopt must not replay writes");
console.log("constructors ok");
"#;

#[test]
fn js_private_slot_reads_follow_the_current_receiver_and_value() {
    let s = Scratch::new("js_private_slot");
    let p = s.write("brand.js", r#"
class Source {
    #value;
    constructor(value) { this.#value = value; }
    #read() { return this.#value; }
    get() { return this.#read(); }
    set(value) { this.#value = value; }
    replaceMethod(value) { this.#read = value; }
}
function scan(source) {
    let n=0;
    for(let i=0;i<120;i++) n += source.get();
    return n;
}
const a = new Source(2);
if(scan(a)!==240) throw Error('first');
const b = new Source(3);
if(scan(b)!==360) throw Error('second');
a.set(7);
if(scan(a)!==840) throw Error('replaced');
a.set(() => 41);
if(a.get()()!==41) throw Error('changed tag');
let raised=false;
try { Source.prototype.get.call({}); } catch(e) { raised=e instanceof TypeError; }
if(!raised) throw Error('private read accepted wrong brand');
raised = false;
try { b.replaceMethod(() => 0); } catch(e) { raised=e instanceof TypeError; }
if(!raised || b.get()!==3) throw Error('private method became writable');
console.log('ok');
"#);
    let (out, _) = run_ok(&["--jit=on","--jit-hotloop=4","--gc-verify"], &p);
    assert_eq!(out, "ok\n");
}

#[test]
fn function_call_inlines_the_live_target_and_honors_overrides() {
    let s = Scratch::new("function_call");
    let p = s.write("call.js", r#"
const make = n => function (x, y) { return this.k + n + x + (y === undefined ? 0 : y); };
function loop(f) {
    let sum = 0;
    for (let i = 0; i < 200; ++i) sum += f.call({k:1}, i);
    return sum;
}
const a = make(2), b = make(4);
if (loop(a) !== 20500 || loop(b) !== 20900) throw Error("target or this");
a.call = () => 7;
if (loop(a) !== 1400) throw Error("shadowed call");
console.log("ok");
"#);
    let (out, _) = run_ok(&["--jit=on", "--jit-hotloop=4", "--gc-verify"], &p);
    assert_eq!(out, "ok\n");
}

#[test]
fn js_member_references_call_the_resolved_target_not_its_call_property() {
    let s = Scratch::new("js_reference_call");
    let script = s.write("reference.js", r#"
class C {
    #field;
    constructor(v, f) { this.v = v; this.#field = f; }
    #method(x) { return this.v + x; }
    run(x) { return this.#method(x) + this.#field(x); }
}
function read(x, extra = 3) { return this.v + x + extra; }
const arrow = x => x + 1;
const fail = () => { throw Error('read call/apply instead of invoking the reference'); };
Object.defineProperties(read, {call:{get:fail},apply:{get:fail}});
Object.defineProperty(arrow, 'call', {get:fail});
const a = new C(2, read), b = new C(10, arrow);
const o = { v: 7, f: read };
let sum = 0;
for (let i = 0; i < 500; ++i) {
    sum += a.run(i) + b.run(i) + o['f'](i);
}
if (o['f'](...[2]) !== 12 || o['f']?.(1, 4, 99) !== 12) throw Error('spread / optional');
let got = null;
const proxy = new Proxy(read, { apply(_target, receiver, args) { got = receiver; return args[0]; } });
o.f = proxy;
if (o['f'](42) !== 42 || got !== o) throw Error('proxy receiver');
console.log(sum);
"#);
    // (2i+7) + (2i+11) + (i+10) = 5i+28.
    for flags in [&["--jit=off", "--baseline=off"][..], &["--jit=on", "--jit-hotloop=5"][..]] {
        let (out, _) = run_ok(flags, &script);
        assert_eq!(out, "637750\n");
    }
    let spread = s.write("spread.js", "function max(data) { return Math.max(...data); }");
    let (out, err) = run_ok(&["--dump=bc"], &spread);
    let listing = format!("{out}{err}");
    assert!(listing.contains("JsReferenceApply"), "{listing}");
    assert!(!listing.contains("CALL_EX"), "spread pack copied into a tuple: {listing}");
}

#[test]
fn js_indexed_character_equality_compares_units_and_preserves_exit_operands() {
    let scratch = Scratch::new("indexed_char_eq");
    let script = scratch.write("compare.js", r#"
function count(a, b, offset = 0) {
    let n = 0;
    for (let i = 0; i < 256; ++i) {
        const j = (i & 3) + offset;
        const x = a[j], y = b[j];
        if (x === y) ++n;
        else if (x === "\xff") n += 4;
    }
    return n;
}
if (count("a\0\xe9\xff", "a\0\xe9x") !== 448) throw Error("Latin-1");
if (count("a\0\xe9\xff", "\u0100\0\xe9") !== 384) throw Error("wide or missing RHS");
if (count("a\0\ud83d\ude00", "a\0\ud83d\ude01") !== 192) throw Error("UTF-16");
if (count("ab", "xa", -1) !== 128) throw Error("negative string index");
const a = ["a", "b", "c", "d"], b = ["x", "a", "c", "d"];
if (count(a, b) !== 128) throw Error("dense array");
a[-1] = "property";
if (count(a, b, -1) !== 64) throw Error("negative array property");
console.log("characters ok");
"#);
    let (ir, events) = run_ok(&["--jit=on", "--baseline=off", "--jit-hotloop=4", "--jit-dump=ir,trace"], &script);
    assert!(ir.lines().any(|line| line == "characters ok"));
    let body = assert_member_trace(&ir, &events, "count");
    assert!(body.contains("u8 XLOAD") && !body.contains("call:str_eq"), "{body}");
}

#[test]
fn js_case_compare_reloads_captured_operand_after_deopt() {
    let scratch = Scratch::new("captured_fold");
    let script = scratch.write("fold.js", r#"
function make(target) {
    function scan(text) {
        let hits = 0;
        for (let i = 0; i < 300; i++) if (text.toLowerCase() === target) hits++;
        return hits;
    }
    return [scan, value => {target = value;}];
}
const [scan, set] = make("id");
if (scan("ID") !== 300) throw Error("warmup");
set(17);
if (scan("ID") !== 0) throw Error("changed type");
set("i\u0307");
if (scan("\u0130") !== 300) throw Error("changed text");
console.log("fold ok");
"#);
    let args = ["--baseline=off", "--jit-hotloop=4", "--jit-dump=ir,trace"];
    let (ir, events) = run_ok(&args, &script);
    assert!(ir.ends_with("fold ok\n"));
    let body = assert_member_trace(&ir, &events, "make.<locals>.scan");
    assert!(body.contains("call:str_eq_fold"), "{body}");
}

#[test]
fn js_inlined_callbacks_restore_the_current_closure_on_exit() {
    let scratch = Scratch::new("js_closure_exit");
    let script = scratch.write("closure_exit.js", r#"
function make(seed) {
    let captured = seed;
    return (i) => {
        captured++;
        if (i === 123) return captured + 10000;
        return captured;
    };
}
function drive(f) {
    let sum = 0;
    for (let i = 0; i < 160; i++) sum += f(i);
    return sum;
}
for (let seed = 0; seed < 60; seed++) {
    const sum = drive(make(seed));
    if (sum !== 160 * seed + 22880) throw Error(`wrong closure: ${seed} ${sum}`);
}
console.log("closures ok");
"#);
    let flags = ["--baseline=off", "--jit=on", "--jit-hotloop=4", "--gc-verify"];
    let mut stress = flags.to_vec();
    stress.push("--deopt-stress");
    assert_eq!(run_ok(&stress, &script).0, "closures ok\n");
    let mut diagnostics = flags.to_vec();
    diagnostics.push("--jit-dump=ir,trace");
    let (ir, events) = run_ok(&diagnostics, &script);
    let body = assert_member_trace(&ir, &events, "drive");
    assert!(body.contains("func.code") && body.contains(" depth 1 "), "{body}");
}

#[test]
fn js_captures_from_separate_closures_can_alias_on_a_later_call() {
    let s = Scratch::new("js_cross_closure_alias");
    let script = s.write("cells.js", r#"
function pair(n) {
    function dec() { return --n; }
    function scan(step) {
        let count = 0;
        for (let i = 0; i < n; i++) { step(); count++; }
        return count;
    }
    return [dec, scan];
}
const [a, scan] = pair(120);
const [b] = pair(120);
console.log(scan(b), scan(a));
"#);
    let (ir, events) = run_ok(&["--baseline=off", "--jit=on", "--jit-hotloop=4", "--jit-dump=ir,trace"], &script);
    assert!(ir.ends_with("120 60\n"), "{ir}");
    let body = assert_member_trace(&ir, &events, "pair.<locals>.scan");
    let (_, loop_body) = body.split_once(" nil LOOP").expect("closed native loop");
    assert!(!loop_body.lines().any(|line| line.contains(" FLOAD ") && line.contains("cell.contents")),
            "the guarded distinct loop bound must stay out of the back edge: {body}");
}

#[test]
fn js_raises_through_live_inlined_closures() {
    let s = Scratch::new("js_dynamic_raise");
    let script = s.write("raise.js", r#"
function make(label) { return function fail(i) { throw new RangeError(label); }; }
function call(f, i) { return f(i); }
function drive(f) {
    let last;
    for (let i = 0; i < 128; i++) {
        try { call(f, i); }
        catch (e) { if (!(e instanceof RangeError)) throw e; last = e; }
    }
    return last.message;
}
console.log(drive(make("first")), drive(make("second")));
"#);
    let (ir, events) = run_ok(&["--baseline=off", "--jit=on", "--jit-hotloop=4", "--jit-dump=ir,trace", "--gc-verify"], &script);
    assert!(ir.ends_with("first second\n"), "{ir}");
    assert!(assert_member_trace(&ir, &events, "drive").contains("call:raise_through"));
}

#[test]
fn js_baseline_class_new_checks_target_and_binds_arguments_once() {
    let scratch = Scratch::new("baseline_class_new");
    let script = scratch.write("construct.js", r#"
let calls = 0;
class Packet {
    constructor(a, b, c) { calls++; this.value = a + 10 * b + 100 * c; }
}
class Other {
    constructor(a, b) { calls++; this.value = b - a; }
}
function construct(C, n) {
    let p;
    for (let i = 0; i < n; i++) p = new C(i, i + 1, i + 2);
    return p.value;
}
console.log(construct(Packet, 2048), construct(Other, 1), calls);
"#);
    let (out, log) = run_ok(
        &["--jit=off", "--baseline=always", "--baseline-hotfunc=64", "--jit-dump=trace", "--gc-verify"],
        &script,
    );
    assert_eq!(out, "227427 1 2049\n", "{log}");
    baseline_templates(&log, "construct", &["CALL_NATIVE"]);
    // A template that always fails its guards also compiles without a generic instruction.
    // Only the changed constructor or a cold site should visit the handler.
    if let Some(steps) = log
        .lines()
        .find_map(|line| line.strip_prefix("[baseline] steps CALL_NATIVE: "))
    {
        let (generic, misses) = steps.split_once(" generic, ").unwrap();
        let misses = misses.strip_suffix(" template misses").unwrap();
        assert!(generic.parse::<u64>().unwrap() + misses.parse::<u64>().unwrap() < 16, "{log}");
    }
}

#[test]
fn js_constructor_traces_guard_live_construction_and_resume_body_exits() {
    let s = Scratch::new("js_constructors");
    let script = s.write("constructors.js", format!("{CHECK}{CONSTRUCTOR_TRACES}"));
    for flags in [
        &["--jit=off", "--baseline=off"][..],
        &["--jit=off", "--baseline=always"][..],
        &["--jit=on", "--jit-hotloop=4", "--deopt-stress", "--gc-verify"][..],
    ] {
        let (out, events) = run_ok(flags, &script);
        assert_eq!(out, "constructors ok\n", "{flags:?}: {events}");
    }
    let (listing, events) = run_ok(
        &["--baseline=off", "--jit=on", "--jit-hotloop=4", "--jit-dump=ir,trace", "--gc-verify"],
        &script,
    );
    assert!(listing.ends_with("constructors ok\n"), "{listing}");
    let class = assert_member_trace(&listing, &events, "hotClassNew");
    assert!(class.contains(" NEWOBJ ") && class.contains(" depth 1 "), "{class}");
    let function = assert_member_trace(&listing, &events, "hotFunctionNew");
    assert!(
        function.lines().any(|line| {
            let mut words = line.split_whitespace();
            words.any(|word| word == "CALLA") && words.any(|word| word == "call:js_new_receiver")
        }) && function.contains(" depth 1 "),
        "expected receiver allocation and an inlined constructor frame:\n{function}"
    );
}

#[test]
fn js_constructor_return_none_keeps_receiver_and_releases_materialized_frames() {
    let s = Scratch::new("js_constructor_return_none");
    s.write("packets.js", r#"
class Packet {
    constructor(value, observe) {
        this.value = value;
        if (observe) observe();
    }
}
export function make(value, observe) { return new Packet(value, observe); }
"#);
    let plain = s.write("plain.js", r#"
import { make } from "./packets.js";
const count = +process.argv[2];
let sum = 0;
for (let i = 0; i < count; i++) sum += make(i, null).value;
console.log(sum);
"#);
    let flags = &["--jit=off", "--baseline=always", "--jit-dump=trace"];
    // Opcode counters cover the entire process, including module import. Compare
    // two warmed runs of the same script: 96 more constructor returns must add
    // exactly zero generic steps or template misses.
    let constructor_returns = |count, sum| {
        let output = run(flags, &plain, &[count]);
        let log = String::from_utf8(output.stderr).unwrap();
        assert!(output.status.success(), "{log}");
        assert_eq!(output.stdout, sum, "{log}");
        assert!(log.lines().any(|line| line.starts_with("[baseline] compile Packet.__init__:")),
                "constructor was not compiled:\n{log}");
        log.lines().filter(|line| line.starts_with("[baseline] steps RETURN_NONE:"))
            .map(str::to_owned).collect::<Vec<_>>()
    };
    assert_eq!(constructor_returns("32", &b"496\n"[..]),
               constructor_returns("128", &b"8128\n"[..]));

    // The same return must hand off the frame's locals if the body exposed its frame.
    let materialized = s.write("capture.py", r#"
import sys
from packets import make
frames = []
def observe():
    frames.append(sys._getframe(1))
for i in range(128):
    packet = make(i, observe if i == 37 else None)
    assert packet.value == i
frame, = frames
assert frame.f_code.co_name == '__init__'
print(frame.f_locals.get('value', 'absent'))
assert frame.f_back.f_code.co_name == 'make'
"#);
    let mut keep = flags.to_vec();
    keep.push("--js-keep-dead-locals");
    assert_eq!(run_ok(&keep, &materialized).0, "37\n");
    assert_eq!(run_ok(flags, &materialized).0, "absent\n");
}

#[test]
fn js_constructor_interop_revalidates_class_hooks_and_honors_metaclass_calls() {
    let s = Scratch::new("js_constructor_interop");
    s.write(
        "ctors.js",
        r#"
export class Packet { constructor(x) { this.x = x; } }
export class Alternate { constructor(x) { this.x = x + 10; } }
export function make(C, x) { return new C(x); }
export function total(C, n) {
    let sum = 0;
    for (let i = 0; i < n; i++) sum += new C(i).x;
    return sum;
}
"#,
    );
    let script = s.write(
        "main.py",
        r#"
from ctors import Alternate, Packet, make, total

assert total(Packet, 128) == 8128
Packet.__init__.__code__ = Alternate.__init__.__code__
assert total(Packet, 128) == 9408

def init(self, x):
    self.x = x + 100
Packet.__init__ = init
assert total(Packet, 128) == 20928

def after_new(self, x):
    self.x = x + 20

def replace_init(cls, x):
    cls.__init__ = after_new
    return object.__new__(cls)

Packet.__new__ = staticmethod(replace_init)
assert make(Packet, 5).x == 25
Packet.__new__ = staticmethod(lambda cls, x: {'x': x + 1})
assert make(Packet, 5) == {'x': 6}

class Meta(type):
    def __call__(cls, x):
        return {'x': x + 70}

class Custom(Packet, metaclass=Meta):
    pass

assert make(Custom, 1) == {'x': 71}
print("constructor interop ok")
"#,
    );
    for flags in [
        &["--jit=off", "--baseline=off"][..],
        &["--jit=on", "--jit-hotloop=4", "--gc-verify"][..],
    ] {
        let (out, events) = run_ok(flags, &script);
        assert_eq!(out, "constructor interop ok\n", "{flags:?}: {events}");
    }
}

#[test]
fn js_class_prototype_identity_and_mutation_across_tiers() {
    let s = Scratch::new("js_class_prototype");
    s.write("foreign.py", r#"
class Meta(type):
    @property
    def prototype(cls):
        return cls.visible

    @prototype.setter
    def prototype(cls, value):
        cls.visible = value

class Foreign(metaclass=Meta):
    visible = 41
"#);
    let script = s.write(
        "class_prototype.js",
        format!("{CHECK}{}", r##"
import { Foreign } from "./foreign";
class Counter {
    constructor(x) { this.x = x; }
    step(v) { return this.x + v; }
    static label() { return "counter"; }
    #privateMethod() { return 100; }
}
class Derived extends Counter {}
class Hooked extends Foreign {}
function twice(v) { return this.x + 2 * v; }
function own(v) { return this.x - v; }
function hotClassPrototype(n) {
    const a = new Counter(40);
    const b = new Derived(60);
    let sum = 0;
    for (let i = 0; i < n; ++i) {
        if (i === 64) a.step = own;
        if (i === 128) Counter.prototype.step = twice;
        sum += a.step(i & 7) + b.step(i & 7);
    }
    return sum + ":" + a.step(7) + ":" + b.step(7);
}
const p = Counter.prototype;
check(p !== Counter && p === Counter["prototype"] && p.constructor === Counter, "owner");
const instance = new Counter(1);
check(Object.getPrototypeOf(instance) === p && instance.constructor === Counter, "instance prototype");
check(Object.getPrototypeOf(Derived.prototype) === p, "derived prototype");
check(Object.getPrototypeOf(Derived) === Counter, "derived constructor");
check(p["#privateMethod"] === undefined && p.label === undefined && Counter.step === undefined, "private and static members");
check(hotClassPrototype(256) === "26496:33:74", "method invalidation and own receiver");
p.x = 10;
check(p.step(2) === 14 && new Derived(2).step(3) === 8, "prototype receiver");
p["label"] = (v) => v + 1;
check(Counter.label() === "counter" && new Counter(0).label(5) === 6, "static collision");
delete p.label;
check(p.label === undefined && Counter.label() === "counter", "prototype deletion");
class Access {
    get total() { return this.storage + 1; }
    set total(next) { this.storage = next; }
}
Access.prototype.total = 15;
check(Access.prototype.total === 16 && new Access().total === 16, "prototype accessors");
function detach() { return (class Detached {}).prototype; }
const detached = detach();
check(detached.constructor.prototype === detached, "prototype keeps its owner alive");
check(Hooked.prototype === 41 && Foreign.prototype === 41, "metaclass descriptor get");
Hooked.prototype = 42;
check(Hooked.prototype === 42 && Foreign.prototype === 41, "metaclass descriptor set");
console.log("class prototypes ok");
"##),
    );
    for flags in [
        &["--jit=off", "--baseline=off", GC_WORKLOAD, "--gc-verify"][..],
        &["--jit=on", "--baseline=off", "--jit-hotloop=4", "--gc-verify"][..],
        &["--jit=off", "--baseline=always"][..],
    ] {
        let (out, err) = run_ok(flags, &script);
        assert_eq!(out, "class prototypes ok\n", "{flags:?}: {err}");
    }
}

const HOT_LOOPS: &str = r#"
class Particle {
    constructor(public x: number, public v: number) {}
    step(): void { this.x += this.v; }
}

function numeric(n: number): number {
    let acc = 0;
    for (let i = 0; i < n; i++) { acc += i * 0.5 - (i % 7); }
    return acc;
}

function xorshift(n: number): number {
    let s = 2463534242;
    for (let i = 0; i < n; i++) {
        s ^= s << 13; s ^= s >>> 17; s ^= s << 5;
        s = s >>> 0;
    }
    return s;
}

function dictMutation(n: number): string {
    const d: { [k: string]: number } = { hits: 0, misses: 0 };
    for (let i = 0; i < n; i++) {
        if ((i & 3) === 0) d.hits += 1; else d.misses += 2;
    }
    return `${d.hits}/${d.misses}`;
}

function arraySum(n: number): number {
    const a: number[] = [];
    for (let i = 0; i < n; i++) a.push(i);
    let total = 0;
    for (let i = 0; i < a.length; i++) total += a[i];
    return total;
}

function particles(n: number): number {
    const ps = [new Particle(0, 1), new Particle(10, -0.5), new Particle(3, 0.25)];
    for (let i = 0; i < n; i++) { for (const p of ps) p.step(); }
    return ps.reduce((s, p) => s + p.x, 0);
}

console.log(numeric(5000));
console.log(xorshift(5000));
console.log(dictMutation(5000));
console.log(arraySum(5000));
console.log(particles(5000));
"#;

#[test]
fn ts_loops_agree_across_interpreter_jit_and_baseline() {
    let s = Scratch::new("tiers");
    let script = s.write("loops.ts", HOT_LOOPS);
    let (reference, _) = run_ok(&["--jit=off", "--driver=match"], &script);
    assert_eq!(reference.lines().count(), 5, "{reference}");
    assert!(reference.contains("1250/7500\n"), "{reference}");
    assert!(reference.contains("12497500\n"), "{reference}");

    let (jit_out, jit_err) = run_ok(
        &["--jit=on", "--jit-hotloop=4", "--jit-dump=trace"],
        &script,
    );
    assert_eq!(jit_out, reference, "JIT output differs\nstderr:\n{jit_err}");
    let jit_lines: Vec<&str> = jit_err.lines().filter(|l| l.contains("[jit]")).collect();
    let installed_count = jit_lines
        .iter()
        .filter(|l| l.contains("install trace") || l.contains("install side trace"))
        .count();
    assert!(
        installed_count >= 4,
        "expected >=4 compiled traces (numeric, xorshift, dictMutation, arraySum), got {installed_count}:\n{jit_err}"
    );
    for func in ["numeric", "xorshift", "dictMutation", "arraySum"] {
        assert!(
            jit_lines
                .iter()
                .any(|l| l.contains("summary trace") && l.contains(func)),
            "expected a compiled trace summary for `{func}`:\n{jit_err}"
        );
    }

    let (baseline_out, baseline_err) = run_ok(&["--baseline=always"], &script);
    assert_eq!(
        baseline_out, reference,
        "baseline output differs\nstderr:\n{baseline_err}"
    );
}

const TRUTHY_LOOP: &str = r#"
const vals = [1.0, 0.0, -0.0, NaN, 2.5];
let truthy = 0;
let falsy = 0;
for (let i = 0; i < 1000; i++) {
    const v = vals[i % 5];
    if (v) truthy++; else falsy++;
    while (v && false) {}
}
console.log(truthy, falsy);
"#;

#[test]
fn js_br_truthy_nan_and_negative_zero_in_traced_loop() {
    let s = Scratch::new("truthy");
    let script = s.write("truthy.ts", TRUTHY_LOOP);
    let (interp, _) = run_ok(&["--jit=off"], &script);
    assert_eq!(interp, "400 600\n");
    let (jit, err) = run_ok(&["--jit=on", "--jit-hotloop=2"], &script);
    assert_eq!(jit, "400 600\n", "stderr:\n{err}");
}

const METHOD_DISPATCH_AND_SHADOWING: &str = r#"
class Counter {
    x: number = 0;
    step(v: number): number {
        this.x = (this.x + v) & 65535;
        return this.x;
    }
}

function runCounter(n: number): number {
    const c = new Counter();
    let s = 0;
    for (let i = 0; i < n; i++) s = (s + c.step(i & 31)) | 0;
    return s;
}

function runShadowInstance(n: number): number {
    const c: any = new Counter();
    let s = 0;
    for (let i = 0; i < n; i++) {
        if (i === 50) {
            c.step = (v: number): number => v + 7;
        }
        s = (s + c.step(i & 7)) | 0;
    }
    return s;
}

function runOverwriteClassMethod(n: number): number {
    class Box {
        v: number = 1;
        get(d: number): number { return this.v + d; }
    }
    const b = new Box();
    let s = 0;
    for (let i = 0; i < n; i++) {
        if (i === 50) {
            (Box as any).get = function(this: any, d: number): number {
                return this.v + d * 2;
            };
        }
        s = (s + b.get(i & 7)) | 0;
    }
    return s;
}

function runDictMethods(n: number): number {
    const o: any = {
        x: 1,
        inc(v: number): number { this.x = (this.x + v) & 65535; return this.x; },
        arrow: (v: number): number => v + 3,
    };
    let s = 0;
    for (let i = 0; i < n; i++) {
        if (i === 60) {
            o.inc = function(this: any, v: number): number {
                this.x = (this.x + v + 1) & 65535;
                return this.x;
            };
        }
        s = (s + o.inc(i & 7) + o.arrow(i & 3)) | 0;
    }
    return s;
}

console.log(runCounter(500));
console.log(runShadowInstance(200));
console.log(runOverwriteClassMethod(200));
console.log(runDictMethods(200));
"#;

#[test]
fn js_method_dispatch_inlines_and_handles_shadowing_and_overwrite() {
    let s = Scratch::new("js_method_dispatch");
    let script = s.write("method_shadow.ts", METHOD_DISPATCH_AND_SHADOWING);
    let (reference, _) = run_ok(&["--jit=off", "--baseline=off"], &script);
    let (jit_out, jit_err) = run_ok(
        &["--jit=on", "--jit-hotloop=4", "--jit-dump=trace"],
        &script,
    );
    assert_eq!(jit_out, reference, "JIT output differs\nstderr:\n{jit_err}");
    assert!(
        jit_err.lines().any(|line| {
            line.starts_with("[jit] summary trace ") && line.contains(" Loop at runCounter ")
        }),
        "expected a native loop trace for runCounter:\n{jit_err}"
    );
    let (baseline_out, baseline_err) = run_ok(&["--baseline=always"], &script);
    assert_eq!(
        baseline_out, reference,
        "baseline output differs\nstderr:\n{baseline_err}"
    );
}

const DICT_PROP_LOOPS: &str = r#"
function hotFields(n: number): number {
    const o = { x: 1, y: 2 };
    for (let i = 0; i < n; i++) {
        o.x = (o.x + o.y) & 65535;
        o.y = (o.y + 1) & 255;
    }
    return o.x + o.y;
}

function identicalWritesAndExitFlush(n: number): number {
    const o = { x: 7, y: 0 };
    let sum = 0;
    for (let i = 0; i < n; i++) {
        // Every 4th iteration writes identical bits to o.x.
        o.x = (i & 3) === 0 ? o.x : ((o.x + 3) & 1023);
        o.y = i & 1 ? o.y : ((o.y + 1) & 63);
        sum += o.x + o.y;
    }
    return sum + o.x * 1000 + o.y;
}

function aliasedDicts(n: number, alias: boolean): number {
    const a = { x: 1, y: 2 };
    const b = alias ? a : { x: 10, y: 20 };
    for (let i = 0; i < n; i++) {
        a.x = (a.x + b.y) & 65535;
        b.y = (b.y + 1) & 255;
    }
    return a.x + a.y + b.x + b.y;
}

function heapBarriers(n: number): string {
    const o: { s: string; k: number } = { s: "a", k: 0 };
    for (let i = 0; i < n; i++) {
        o.s = (i & 1) === 0 ? "p" + i : o.s;
        o.k = (o.k + 1) & 1023;
    }
    return o.s + ":" + o.k;
}

console.log(hotFields(2000));
console.log(hotFields(2000));
console.log(identicalWritesAndExitFlush(2000));
console.log(aliasedDicts(1500, false));
console.log(aliasedDicts(1500, true));
console.log(heapBarriers(1500));
"#;

#[test]
fn js_traced_named_slots_recheck_metadata_and_key_position() {
    let scratch = Scratch::new("js_named_slot");
    let script = scratch.write("slots.js", r#"
const tag = Symbol("tag");
const rows = [];
for (let i = 0; i < 128; i++) {
    const r = Object.assign({}, JSON.parse(`{"id":${i},"name":"item"}`));
    if (i % 3 === 0) r.extra = i;
    Object.defineProperty(r, tag, {value:i, configurable:true});
    rows.push(r);
}
function read() {
    let n = 0;
    for (let i = 0; i < rows.length; i++) n += rows[i].id + (rows[i].rank ?? 0);
    return n;
}
for (let j = 0; j < 40; j++) if (read() !== 8128) throw Error("warmup");
let called = 0;
Object.defineProperty(rows[42], "id", {get() { called++; return 100; }});
Object.setPrototypeOf(rows[43], {get rank() { called++; return 9; }});
delete rows[44].id;
rows[44].id = 2;
rows[45].rank = 3;
for (let j = 0; j < 40; j++) if (read() !== 8156) throw Error("slot");
if (called !== 80) throw Error(`getter count ${called}`);
console.log("named slots ok");
"#);
    for stress in [false, true] {
        let mut args = vec!["--baseline=off", "--jit-hotloop=4", "--gc-verify"];
        if stress { args.push("--deopt-stress"); }
        assert_eq!(run_ok(&args, &script).0, "named slots ok\n");
    }
}

#[test]
fn js_dynamic_named_stores_guard_interceptors_before_publication() {
    let scratch = Scratch::new("js_dynamic_store");
    let script = scratch.write("stores.js", r#"
function stores(target, keys, value) {
    for (let i = 0; i < keys.length; i++) target[keys[i]] = value;
}
function check(ok) { if (!ok) throw Error("bad store"); }
const keys = [];
for (let i = 0; i < 512; i++) keys.push("dynamic-name-" + i);
const result = {};
const payload = [17];
stores(result, keys, payload);
check(Object.keys(result).join() === keys.join());
check(result[keys[511]] === payload);
delete result[keys[1]];
stores(result, ["dynamic-name-" + Number("1"), keys[511]], 31);
check(Object.keys(result).pop() === keys[1] && result[keys[511]] === 31);

// Same length as the intrinsic accessor, neither identity nor content equal.
const names = Array(64).fill("abcdefghi");
const child = {};
const proto = {viaProto: true};
names.push(["__pr", "oto__"].join(""));
stores(child, names, proto);
check(Object.getPrototypeOf(child) === proto && child.abcdefghi === proto);
check(!Object.hasOwn(child, "__proto__"));

// Invalidate the proof after warmup. A shadowed own property still wins.
let sets = 0, gets = 0;
const shadow = {dynamicIntercept: 0};
Object.defineProperty(Object.prototype, "dynamicIntercept", {
    configurable: true,
    set(value) { sets++; this.written = value; },
    get() { gets++; return -1; },
});
stores(result, ["dynamicIntercept"], payload);
stores(shadow, ["dynamicIntercept"], 12);
check(sets === 1 && gets === 0 && result.written === payload && shadow.dynamicIntercept === 12);
check(!Object.hasOwn(result, "dynamicIntercept"));
Object.defineProperty(Object.prototype, "dynamicIntercept", {value: 2, writable: false});
let threw = false;
try { stores(result, ["dynamicIntercept"], 13); } catch (e) { threw = e instanceof TypeError; }
check(threw && !Object.hasOwn(result, "dynamicIntercept"));
delete Object.prototype.dynamicIntercept;

// A key conversion can install an own setter; neither conversion nor setter
// may be replayed. A symbol of the same description stays a distinct key.
const sym = Symbol("dynamic-name-0");
let conversions = 0;
const coercion = {get [Symbol.toPrimitive]() {
    gets++;
    return () => {
        conversions++;
        Object.defineProperty(result, keys[0], {configurable: true, set() { sets++; }});
        return keys[0];
    };
}};
stores(result, [coercion, sym], 42);
check(conversions === 1 && sets === 2 && gets === 1 && result[sym] === 42);
Object.preventExtensions(shadow);
threw = false;
try { stores(shadow, ["newName"], 1); } catch (e) { threw = e instanceof TypeError; }
check(threw && !Object.hasOwn(shadow, "newName"));
let traps = 0;
const proxy = new Proxy({}, {set(_, key, value, receiver) {
    traps++; check(key === keys[0] && value === payload && receiver === through); return true;
}});
let through = proxy;
stores(through, [keys[0]], payload);
through = Object.create(proxy);
stores(through, [keys[0]], payload);
check(traps === 2 && !Object.hasOwn(through, keys[0]));
console.log("stores ok");
"#);
    for flags in [
        &["--jit=off", "--baseline=off"][..],
        &["--jit=on", "--baseline=off", "--jit-hotloop=4", "--deopt-stress", "--gc-verify"],
    ] {
        assert_eq!(run_ok(flags, &script).0, "stores ok\n");
    }
    let (listing, events) = run_ok(&["--jit=on", "--baseline=off", "--jit-hotloop=4", "--jit-dump=ir,trace"], &script);
    let fast_insert = events.lines().filter_map(|line| {
        let (id, name) = line.strip_prefix("[jit] summary trace ")?.split_once(" Loop")?;
        if !name.contains(" at stores pc ") { return None; }
        let header = format!("trace {id} start ");
        listing.split("[jit] ir\n").find(|ir| ir.starts_with(&header))
    }).any(|ir| ir.contains("call:js_dict_set") && !ir.contains("call:dict_lookup"));
    assert!(fast_insert, "no single-probe named insertion loop:\n{events}");
}

#[test]
fn js_dict_property_loops_keep_typed_phis_and_handle_identical_alias_and_gc() {
    let s = Scratch::new("js_dict_props");
    let script = s.write("dict_props.ts", DICT_PROP_LOOPS);
    let (reference, _) = run_ok(&["--jit=off", "--baseline=off"], &script);
    let (jit_out, jit_err) = run_ok(&["--jit=on", "--jit-hotloop=4", "--gc-verify"], &script);
    assert_eq!(jit_out, reference, "JIT output differs\nstderr:\n{jit_err}");

    // Listings are on stdout; trace IDs and their function names are on stderr.
    let (listing, events) = run_ok(&["--jit=on", "--jit-hotloop=4", "--jit-dump=ir,trace"], &script);
    let trace_id = events.lines().find_map(|line| {
        let (id, _) = line.strip_prefix("[jit] summary trace ")?.split_once(" Loop at hotFields pc ")?;
        Some(id)
    }).expect("hotFields loop trace");
    let header = format!("trace {trace_id} start ");
    let ir_body = listing.split("[jit] ir\n").find(|ir| ir.starts_with(&header))
        .expect("hotFields IR listing");
    assert!(ir_body.lines().any(|line| line.starts_with("snap ")
        && line.split_whitespace().any(|word| word.starts_with('S') && word.contains("}="))),
        "no deferred inline dictionary slots:\n{ir_body}");
    assert!(
        !ir_body.contains("dict.mutations"),
        "hot dict value overwrites should not touch dict.mutations:\n{ir_body}"
    );
    assert!(
        !ir_body.contains("val PHI"),
        "hot numeric dict fields should carry typed PHIs, not val PHI:\n{ir_body}"
    );
    let (baseline_out, baseline_err) = run_ok(&["--baseline=always"], &script);
    assert_eq!(
        baseline_out, reference,
        "baseline output differs\nstderr:\n{baseline_err}"
    );
}

fn baseline_templates(log: &str, function: &str, forbidden_generic: &[&str]) {
    let prefix = format!("[baseline] compile {function}:");
    let compiled = log
        .lines()
        .find(|line| line.starts_with(&prefix))
        .unwrap_or_else(|| panic!("{function} did not compile in the baseline tier:\n{log}"));
    let generic = compiled
        .split_once("generic [")
        .expect("baseline generic list")
        .1;
    for op in forbidden_generic {
        assert!(!generic.contains(op), "{op} was compiled as a generic step: {compiled}");
    }
}

#[test]
fn js_baseline_numbers_truth_and_constants() {
    let s = Scratch::new("js_baseline_numbers");
    let script = s.write("numbers.ts", &format!("{CHECK}{}", r#"
function calculate(a: any, b: any) {
    return [a + b, a - b, a * b, a / b, a % b, 8.125 - a, a - 1.25];
}
function compare(a: any, b: any, truthValue?: any) {
    let mask = 0;
    if (a < b) mask |= 1;
    if (a <= b) mask |= 2;
    if (a > b) mask |= 4;
    if (a >= b) mask |= 8;
    if (a === b) mask |= 16;
    if (a !== b) mask |= 32;
    if (2.5 < a) mask |= 64;
    if (a <= 2.5) mask |= 128;
    if (a === null) mask |= 256;
    if (undefined === a) mask |= 512;
    if (truthValue) mask |= 1024;
    return mask;
}
function truth(x: any) {
    return compare(NaN, NaN, x) >>> 10;
}
function negated(a: any, b: any) {
    return [1 / (a * b), 1 / (a % b), 1 / -a, !!a, !b];
}
function concat(a: any, b: any) { return a + b; }
function same(a: any, b: any) { return a === b; }

const result = calculate(3.5, -2);
check(result[0] === 1.5 && result[1] === 5.5 && result[2] === -7, "mixed +-*");
check(result[3] === -1.75 && result[4] === 1.5, "mixed /%");
check(result[5] === 4.625 && result[6] === 2.25, "constant sides");
check(calculate(9007199254740992, 1)[0] === 9007199254740992, "Number rounding");
check(calculate(70368744177663, 1)[0] === 70368744177664, "immediate overflow");
check(calculate(1, 0)[3] === Infinity && Number.isNaN(calculate(1, 0)[4]), "zero divisor");
check(compare(NaN, 1) === 32 && compare(2, NaN) === 160, "unordered branches");
check(compare(3.5, 2) === 108 && compare(2, 2.5) === 163, "mixed ordering");
check(compare(null, null) === 410 && compare(undefined, undefined) === 528, "nullish identity");
check(compare(-0.0, 0) === 154 && same(-0.0, 0), "zero equality");
const zero = negated(0, -2);
const rem = negated(-4, 2);
check(zero[0] === -Infinity && zero[1] === Infinity && zero[2] === -Infinity
    && zero[3] === false && zero[4] === false && rem[1] === -Infinity, "signed zero");
check(truth(NaN) + truth(-0.0) + truth("") === 0
    && truth(0.5) + truth("😀") + truth([]) + truth({}) === 4, "truthiness");
const text = concat("😀", "content");
const obj = {};
check(same(text, "😀content") && !same(text, "😀contens") && same(obj, obj)
    && !same(obj, {}) && !same(NaN, NaN), "strict equality");
let conversions = 0;
const coercible = { valueOf() { conversions++; return 5; } };
check(concat(coercible, 7) === 12 && conversions === 1, "one slow coercion");
console.log("baseline numbers ok");
"#));
    let (reference, _) = run_ok(&["--jit=off", "--baseline=off"], &script);
    assert_eq!(reference, "baseline numbers ok\n");
    // Trace recording has entry priority over the baseline compiler when both are enabled.
    let (out, log) = run_ok(&["--jit=off", "--baseline=always", "--jit-dump=trace"], &script);
    assert_eq!(out, reference, "{log}");
    baseline_templates(&log, "calculate", &["JS_BINOP"]);
    baseline_templates(&log, "compare", &["JS_BR_CMP", "JS_BR_TRUTHY"]);
    baseline_templates(&log, "negated", &["JS_UNARY", "JS_BINOP"]);
}

#[test]
fn js_entry_trace_truthiness_across_varying_arguments() {
    let s = Scratch::new("truth_entry");
    let script = s.write(
        "truth.ts",
        r#"
function truth(x: any): number {
    if (x) return 1;
    return 0;
}
for (let i = 0; i < 8; i++) {
    console.log(truth(NaN), truth(-0.0), truth(""), truth(0.5), truth("😀"), truth([]), truth({}));
}
"#,
    );
    let flags = [
        "--jit=on",
        "--baseline=always",
        "--jit-hotloop=2",
        "--jit-dump=trace",
    ];
    let (out, log) = run_ok(&flags, &script);
    assert_eq!(out, "0 0 0 1 1 1 1\n".repeat(8), "{log}");
    assert!(
        log.lines()
            .any(|line| line.starts_with("[jit] summary trace ") && line.contains(" Entry at truth ")),
        "expected the varying-input truth entry trace:\n{log}"
    );
}

#[test]
fn js_baseline_instance_slots_observe_method_shadow_and_replacement() {
    let s = Scratch::new("js_baseline_instance_slots");
    let script = s.write("slots.js", r#"
class Box {
    constructor(x) { this.x = x; }
    get() { return this.x; }
}
function update(b, x) { b.x = x; return b.get() + b.x; }
const b = new Box(0);
for (let i = 0; i < 100; ++i) {
    if (update(b, i) !== 2*i) throw Error("bad field");
}
b.get = function () { return 40; };
if (update(b, 2) !== 42) throw Error("own method shadow");
delete b.get;
Box.prototype.get = function () { return 9; };
if (update(b, 3) !== 12) throw Error("replaced method");
const other = new Box(0);
if (update(other, 7) !== 16) throw Error("different receiver");
console.log("instance slots ok");
"#);
    let (out, log) = run_ok(&["--jit=off", "--baseline=always", "--baseline-hotfunc=16",
                               "--jit-dump=trace", "--gc-verify"], &script);
    assert_eq!(out, "instance slots ok\n", "{log}");
    assert!(log.contains("[baseline] compile update:"), "{log}");
}

#[test]
fn js_baseline_slots_and_literal_safepoints() {
    let s = Scratch::new("js_baseline_slots");
    let script = s.write("slots.ts", &format!("{CHECK}{}", r#"
function makeRecord(x: number) {
    return { x: x, y: x + 10, m(v: number) { return this.x + v; } };
}
function getX(o: any, write?: boolean, value?: any) {
    if (write) o.x = value;
    return o.x;
}
function setX(o: any, value: any) { getX(o, true, value); }
function getKey(o: any, key: any) { return o[key]; }
function setKey(o: any, key: any, value: any) { o[key] = value; }
function callMethod(o: any) { return o.m(3); }
function textSize(o: any) { return o.length; }

let sum = 0;
for (let i = 0; i < 32; i++) {
    const left = makeRecord(i);
    const right = makeRecord(-i);
    setX(left, i + 1);
    setKey(left, "y", { nested: i });
    check(getX(right) === -i && getKey(right, "y") === 10 - i, "fresh slots");
    check(getKey(left, "y").nested === i, "heap store");
    sum += callMethod(left);
    delete left.x;
    check(getX(left) === undefined, "deleted slot");
    setX(left, 100);
    check(callMethod(left) === 103, "reinserted slot");
}
check(sum === 624 && textSize("😀") === 2, "shape and UTF-16");
const inherited = { x: 7, m(v: number) { return this.x + v; } };
const child = Object.create(inherited);
check(callMethod(child) === 10, "prototype method");
inherited.m = function (this: any, v: number) { return this.x - v; };
check(callMethod(child) === 4, "overwritten prototype method");
let calls = 0;
const key = { toString() { calls++; return "value"; } };
setKey(child, key, 9);
check(getKey(child, key) === 9 && calls === 2, "one key conversion per access");
const items = [1, 2];
setKey(items, 1, 7);
setKey(items, 4, 9);
check(getKey(items, 1) === 7 && getKey(items, 3) === undefined
    && getKey(items, 4) === 9, "element update and growth");
const changing: any = { x: 1, m(_x: any) { return this.x; } };
for (let i = 0; i < 40; i++) {
    setX(changing, i);
    check(callMethod(changing) === i, "method gets live receiver");
}
changing.m = (first: number, second = 7) => first + second;
check(callMethod(changing) === 10, "replacement drops receiver and fills default");
Object.defineProperty(changing, "x", { get() { return 91; }, configurable: true });
check(getX(changing) === 91, "descriptor invalidates own slot");
function optional(o: any) { return o.optionalField; }
const absent = {other: 1};
for (let i = 0; i < 40; i++) {
    check(optional(absent) === undefined && getKey(absent, "optionalField") === undefined, "own miss");
}
let inheritedReads = 0;
Object.defineProperty(Object.prototype, "optionalField", {
    get() { inheritedReads++; return 21; }, configurable: true
});
try {
    check(optional(absent) === 21 && getKey(absent, "optionalField") === 21 && inheritedReads === 2,
        "new prototype accessor must invalidate absence");
} finally { delete (Object.prototype as any).optionalField; }
function invoke(f: any) { return f(6, 10, 14); }
function plain(this: any, v: number) { return this === undefined ? v : 0; }
check(invoke(plain) === 6, "plain call inserts undefined this, drops extra arguments");
Object.defineProperty(Array.prototype, "1", { value: 82, configurable: true, writable: true });
try {
    const sparse = [5, 6];
    delete sparse[1];
    check(getKey(sparse, 1) === 82, "hole sees prototype");
} finally { delete (Array.prototype as any)[1]; }
let thrown = false;
try { getX(null); } catch (err) { thrown = true; }
check(thrown, "miss raises at the original instruction");
console.log("baseline slots ok");
"#));
    let (reference, _) = run_ok(&["--jit=off", "--baseline=off"], &script);
    assert_eq!(reference, "baseline slots ok\n");
    let (out, log) = run_ok(&["--jit=off", "--baseline=always", "--jit-dump=trace"], &script);
    assert_eq!(out, reference, "{log}");
    for (function, op) in [
        ("makeRecord", "BUILD_DICT_SHAPE"),
        ("getX", "JS_GET_PROP"),
        ("getX", "JS_SET_PROP"),
        ("getKey", "JS_GET_ELEM"),
        ("setKey", "JS_SET_ELEM"),
        ("callMethod", "JS_LOAD_METHOD"),
    ] {
        baseline_templates(&log, function, &[op]);
    }
    assert!(
        !log.lines()
            .any(|line| line.starts_with("[baseline] steps BUILD_DICT_SHAPE:")),
        "literal allocation took a generic step:\n{log}"
    );
    let (stressed, log) = run_ok(
        &[
            "--jit=off",
            "--baseline=always",
            "--baseline-stress",
            GC_WORKLOAD,
            "--gc-verify",
        ],
        &script,
    );
    assert_eq!(stressed, reference, "{log}");
}

#[test]
fn js_quickened_members_alternate_shapes_and_follow_live_prototypes() {
    let s = Scratch::new("js_quickened_members");
    s.write("members_ic.js", r#"
class First {
    x = 1;
    call() { return this.x + 100; }
}
class Second {
    y = -1;
    x = 2;
    call() { return this.x + 200; }
}
export function access(object, value) {
    object.x = value;
    return object.x;
}
export function method(object) { return object.call(); }
export function inherited(object) { return object.probe(); }
export function elem(object, key) { return object[key]; }
export function store(object, key, value) { object[key] = value; }
function plus(a, b) { return a + b; }

export function exercise() {
    const a = new First();
    const b = new Second();
    const c = {x: 3, pad: 1, call() { return this.x + 300; }};
    const d = {pad: 2, x: 4, call() { return this.x + 400; }};
    const pool = [a, b, c, d];
    for (let i = 0; i < 192; i++) {
        const k = i % 4;
        if (access(pool[k], i) !== i || method(pool[k]) !== i + 100 * (k + 1)) {
            throw new Error("polymorphic access " + i);
        }
    }
    First.prototype.call = function () { return this.x - 99; };
    if (method(a) !== 89 || method(b) !== 389) throw new Error("class version");
    c.call = () => 500;
    if (method(c) !== 500) throw new Error("own override");
    let getter = 0;
    let setter = 0;
    const accessor = {
        get x() { getter += 1; return this.data; },
        set x(v) { setter += 1; this.data = v; }
    };
    if (access(accessor, 57) !== 57 || getter !== 1 || setter !== 1) {
        throw new Error("property cache must not bypass literal accessors");
    }

    Object.prototype.probe = function () { return this.length + 10; };
    const list = [1, 2];
    const object = {length: 3};
    for (let i = 0; i < 128; i++) {
        if (inherited(list) !== 12 || inherited("a😀") !== 13 || inherited(object) !== 13) {
            throw new Error("prototype family/UTF-16");
        }
    }
    Array.prototype.probe = function () { return this.length + 20; };
    String.prototype.probe = function () { return this.length + 30; };
    Object.prototype.probe = () => 40;
    if (inherited(list) !== 22 || inherited("a😀") !== 33 || inherited(object) !== 40) {
        throw new Error("prototype redefinition");
    }
    object.probe = () => 50;
    if (inherited(object) !== 50) throw new Error("prototype shadowing");
    delete Array.prototype.probe;
    delete String.prototype.probe;
    delete Object.prototype.probe;

    for (let i = 0; i < 48; i++) {
        store(list, 1, i);
        if (elem(list, 1) !== i) throw new Error("array element");
    }
    Array.prototype["1"] = 109;
    list.length = 1;
    if (elem(list, 1) !== 109) throw new Error("length / inherited index");
    list.length = 2;
    if (elem(list, 1) !== 109) throw new Error("sparse index");
    store(list, 1, undefined);
    if (elem(list, 1) !== undefined) throw new Error("explicit undefined is present");
    delete Array.prototype["1"];
    store(accessor, "x", 71);
    if (elem(accessor, "x") !== 71 || getter !== 2 || setter !== 2) {
        throw new Error("element cache must not bypass literal accessors");
    }
    const indexed = {alpha: 17, beta: 19};
    for (let i = 0; i < 48; i++) {
        const key = i % 2 === 0 ? "alpha" : "beta";
        store(indexed, key, i);
        if (elem(indexed, key) !== i) throw new Error("computed dict key");
    }
    for (let i = 0; i < 48; i++) {
        if (plus(i, 2) !== i + 2) throw new Error("numeric binop");
    }
    let calls = 0;
    const coercible = {valueOf() { calls += 1; return 15; }};
    if (plus(coercible, 6) !== 21 || calls !== 1) throw new Error("coercion runs once");
    return "quickened members ok";
}
"#);
    let main = s.write("main.py", r#"
import _x2
import members_ic

print(members_ic.exercise())
_x2.dis(members_ic.access, adaptive=True)
_x2.dis(members_ic.method, adaptive=True)
_x2.dis(members_ic.inherited, adaptive=True)
"#);
    let (out, err) = run_ok(&["--jit=off", "--baseline=off", "--cache-stats"], &main);
    assert!(out.starts_with("quickened members ok\n"), "{out}\n{err}");
    for opcode in ["JS_GET_PROP_CACHED", "JS_SET_PROP_CACHED", "JS_LOAD_METHOD_CACHED"] {
        let line = out.lines().find(|line| line.contains(opcode)).expect(opcode);
        assert!(line.contains("specialised") && line.contains("ways=4"), "{line}");
    }
    assert!(
        out.lines().any(|line| line.contains("JS_LOAD_METHOD_CACHED specialised")
            && line.contains("ways=3")),
        "{out}"
    );
    let (stress, _) = run_ok(&["--jit=off", "--baseline=off", "--deopt-stress"], &main);
    assert!(stress.starts_with("quickened members ok\n"), "{stress}");
}

#[test]
fn dump_bc_shows_js_opcodes() {
    let s = Scratch::new("dumpbc");
    let script = s.write(
        "dump.ts",
        "const o = { a: 1 };\nconst n: number = o.a + 2;\nconsole.log(n);\n",
    );
    let (stdout, stderr) = run_ok(&["--dump=bc"], &script);
    let all = format!("{stdout}{stderr}");
    assert!(all.contains("JS_BINOP"), "{all}");
    assert!(all.contains("JS_GET_PROP"), "{all}");
}

/// A WASI preview1 command: writes `hello from wasi\n` to stdout, queries the argument
/// sizes and exits with status 42.
fn wasi_module() -> Vec<u8> {
    const W: &str = "wasi_snapshot_preview1";
    let mut m = ModuleBuilder::new();
    let fd_write = m.import_func(W, "fd_write", &[I32, I32, I32, I32], &[I32]);
    let args_sizes_get = m.import_func(W, "args_sizes_get", &[I32, I32], &[I32]);
    let proc_exit = m.import_func(W, "proc_exit", &[I32], &[]);
    let memory = m.memory(1, None);
    m.export_memory("memory", memory);
    // iovec { buf: 16, len: 16 } at 0, the text at 16.
    m.active_data(memory, 0, &[16, 0, 0, 0, 16, 0, 0, 0]);
    m.active_data(memory, 16, b"hello from wasi\n");
    let start = m.func(&[], &[], |f| {
        f.i32_const(32).i32_const(36).call(args_sizes_get).op(Op::Drop);
        f.i32_const(1)
            .i32_const(0)
            .i32_const(1)
            .i32_const(40)
            .call(fd_write)
            .op(Op::Drop);
        f.i32_const(42).call(proc_exit);
    });
    m.export_func("_start", start);
    m.func_name(start, "_start");
    m.build()
}

#[test]
fn wasm_dump_asm_lists_functions_without_unknown_bytes() {
    let s = Scratch::new("wasmdump");
    let module = s.write("tmp.wasm", wasi_module());
    let (stdout, stderr) = run_ok(&["--wasm-dump=asm"], &module);
    let all = format!("{stdout}{stderr}");
    assert!(all.contains("_start"), "no function listing:\n{all}");
    assert!(!all.contains(".byte"), "unknown bytes in listing:\n{all}");
    assert!(!all.contains(".word"), "unknown words in listing:\n{all}");
}

#[test]
fn wasi_binary_runs_with_args_and_exit_status() {
    let s = Scratch::new("wasirun");
    let module = s.write("tmp.wasm", wasi_module());
    let output = run(&[], &module, &["foo", "bar"]);
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "hello from wasi\n",
        "stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.status.code(), Some(42));
}

/// Imports `env.host: (i32) -> i32`; exports `memory`, `compute(x) = host(x) * 2`,
/// `store(addr, v)` and `load(addr)`.
fn triad_module() -> Vec<u8> {
    let mut m = ModuleBuilder::new();
    let host = m.import_func("env", "host", &[I32], &[I32]);
    let memory = m.memory(1, None);
    m.export_memory("memory", memory);
    m.active_data(memory, 64, b"wasm");
    let compute = m.func(&[I32], &[I32], |f| {
        f.local_get(0).call(host).i32_const(2).op(Op::I32Mul);
    });
    m.export_func("compute", compute);
    let store = m.func(&[I32, I32], &[], |f| {
        f.local_get(0).local_get(1).op(Op::I32Store(WORD));
    });
    m.export_func("store", store);
    let load = m.func(&[I32], &[I32], |f| {
        f.local_get(0).op(Op::I32Load(WORD));
    });
    m.export_func("load", load);
    m.build()
}

const TRIAD_TS: &str = r#"
import * as wasm from "wasm";
import * as triad_helper from "./triad_helper";

const mod = wasm.load("triad.wasm");
let hostCalls = 0;
const inst = mod.instantiate({ env: { host: (x: number): number => { hostCalls++; return x + 1; } } });
const ex = inst.exports;
check(ex.compute(20) === 42 && hostCalls === 1, "ts -> wasm -> ts host");
ex.store(0, 1234);
check(ex.load(0) === 1234, "store/load");
const mem = ex.memory;
check(mem[64] === 119 && mem[67] === 109, "read data segment");
mem[8] = 7;
check(ex.load(8) === 7, "ts writes memory");
const fromPy = triad_helper.poke(inst);
check(fromPy === 42 && hostCalls === 2, "python calls the same instance");
check(ex.load(16) === 4242, "python wrote memory");
check(mem[4] === 1, "python wrote byte");
console.log("triad ok", hostCalls);
"#;

const TRIAD_PY: &str = r#"
import wasm

def poke(inst):
    assert type(inst) is wasm.Instance
    ex = inst.exports
    mem = ex.memory
    assert ex.load(0) == 1234
    assert mem[8] == 7
    assert bytes(mem[64:68]) == b"wasm"
    ex.store(16, 4242)
    mem[4] = 1
    return ex.compute(20)
"#;

const MEMBER_TRACES: &str = r#"
function hotLookup(obj: any, k: string, n: number): number {
    let sum = 0;
    for (let i = 0; i < n; i++) {
        if ("missing" in obj) sum += 100;
        if (obj.missing === undefined) sum++;
        if (k in obj) sum += 2;
        sum += obj[k];
    }
    return sum;
}

const root: any = Object.prototype;
root.memberTraceN = 3;
const exact: any = { own: 1 };
check(hotLookup(exact, "memberTraceN", 128) === 768, "missing and inherited");
check(hotLookup(exact, ["o", "wn"].join(""), 128) === 512, "fresh key finds an own field after inherited reads");
exact.missing = undefined;
root.memberTraceN = 9;
check(hotLookup(exact, "memberTraceN", 128) === 14336, "present undefined and changed prototype");
const proto = { memberTraceN: 5 };
const child = Object.create(proto);
check(hotLookup(child, "memberTraceN", 128) === 1024, "custom prototype");
child.memberTraceN = 20;
check(hotLookup(child, "memberTraceN", 128) === 2944, "own shadow");
delete child.memberTraceN;
check(hotLookup(child, "memberTraceN", 128) === 1024, "delete reveals prototype");
check(hotLookup(Object.create({ memberTraceN: 7 }), "memberTraceN", 128) === 1280, "different prototype");
delete root.memberTraceN;
const middle = Object.create({ memberTraceN: 8 });
const leaf = Object.create(middle);
check(hotLookup(leaf, "memberTraceN", 128) === 1408, "inherited through two links");
Object.setPrototypeOf(middle, { memberTraceN: 13 });
check(hotLookup(leaf, "memberTraceN", 128) === 2048, "replaced middle link without changing own keys");
for (let i = 0; i < 12; i++) middle["field" + i] = i;
check(hotLookup(leaf, "memberTraceN", 128) === 2048, "materialized middle retains its link");
Object.setPrototypeOf(middle, null);
check(Number.isNaN(hotLookup(leaf, "memberTraceN", 128)), "null middle link stops lookup");

function hotUtf16(text: string, k: number, high: string, low: string, n: number): number {
    let sum = 0;
    for (let i = 0; i < n; i++) {
        if (text[k] === high) sum++;
        if (text[k + 1] === low) sum++;
        if (text[k + 99] === undefined) sum++;
        sum += text.length;
    }
    return sum;
}
const hi = String.fromCharCode(0xd83d);
const lo = String.fromCharCode(0xdca9);
const one = 3 / 3;
check(hotUtf16("a💩z", one, hi, lo, 128) === 896, "width-4 UTF16 length and both surrogates");
check(hotUtf16("abcd", one, hi, lo, 128) === 640, "UTF16 trace exits for a different width");

function hotArray(items: any[], n: number): number {
    let sum = 0;
    for (let i = 0; i < n; i++) {
        const idx = i / 1;
        items[idx] = i;
        sum += items[idx];
    }
    return sum;
}
const dense = [];
check(hotArray(dense, 128) === 8128 && dense.length === 128, "append integral float indices");
check(hotArray(dense, 128) === 8128, "overwrite integral float indices");
check(dense[-1] === undefined && dense[-1.5] === undefined, "negative array indices");
dense[-1] = 42;
check(dense[127] === 127, "negative set is not Python negative indexing");

function hotGaps(list: any[], n: number): void {
    for (let i = 0; i < n; i++) list[2 * i + 1] = i;
}
function hotHoles(list: any[], n: number): number {
    let sum = 0;
    for (let i = 0; i < n; i++) {
        if (0 in list) sum += list[0];
        else if (list[0] === undefined) sum++;
    }
    return sum;
}
const gaps = [];
hotGaps(gaps, 128);
check(gaps.length === 256 && gaps[0] === undefined && gaps[254] === undefined &&
      gaps[255] === 127, "indexed growth across gaps");
check(!(254 in gaps) && 255 in gaps, "gap presence differs from explicit value");
check(hotHoles(gaps, 128) === 128, "true absence in sparse indexed reads");
Array.prototype[0] = 45;
check(hotHoles(gaps, 128) === 5760, "sparse reads observe added prototype index");
Array.prototype[0] = 3;
check(hotHoles(gaps, 128) === 384, "sparse reads observe overwritten prototype index");
gaps[0] = undefined;
check(0 in gaps && gaps[0] === undefined, "own undefined shadows inherited index");
delete Array.prototype[0];

function hotMethods(a: any, s: string, num: number, n: number): number {
    let sum = 0;
    for (let i = 0; i < n; i++)
        sum += a.read() + s.charCodeAt(0) + num.toString().length;
    return sum;
}
const methodProto = { read: function () { return this.x; } };
const receiver = Object.create(methodProto);
receiver.x = 7;
check(hotMethods(receiver, "a", 10, 128) === 13568, "native and inherited methods");
methodProto.read = function () { return this.x * 2; };
const charCodeAt = String.prototype.charCodeAt;
String.prototype.charCodeAt = function () { return this.length + 5; };
check(hotMethods(receiver, "abc", 100, 128) === 3200, "overridden prototype callees and receiver");
String.prototype.charCodeAt = charCodeAt;
receiver.read = () => 20;
check(hotMethods(receiver, "a", 10, 128) === 15232, "own arrow does not bind receiver");

function hotPush(list: any[], n: number): number {
    for (let i = 0; i < n; i++) list.push(i);
    return list[n - 1];
}
check(hotPush([], 128) === 127, "native array receiver");
function growWithLengths(list: any[], n: number): number {
    let sum = 0;
    for (let i = 0; i < n; i++) sum += list.push(i);
    return sum;
}
const grown = [];
check(growWithLengths(grown, 1100) === 605550 && grown.length === 1100 &&
      grown.every((v, i) => v === i), "push returns its committed length across backing growth");
const nativePush = Array.prototype.push;
Array.prototype.push = function (x) { this[this.length] = x + 1; return this.length; };
check(hotPush([], 128) === 128, "overridden array method receives this");
Array.prototype.push = nativePush;

class RawMethod {
    x = 7;
    read() { return this.x; }
}
function hotRawMeth(obj: any, n: number): number {
    let sum = 0;
    for (let i = 0; i < n; i++) sum += obj.read();
    return sum;
}
const raw = new RawMethod();
check(hotRawMeth(raw, 128) === 896, "class descriptor receiver");
raw.read = function () { return this.x * 2; };
check(hotRawMeth(raw, 128) === 1792, "own raw JS function receives this on a class instance");

class MemberClass {}
function hotClassify(obj: any, ctor: any, n: number): number {
    let sum = 0;
    for (let i = 0; i < n; i++) {
        if (typeof obj === "object") sum++;
        if (obj instanceof ctor) sum += 2;
    }
    return sum;
}
check(hotClassify(new MemberClass(), MemberClass, 128) === 384, "class instanceof and Obj typeof");
check(hotClassify({}, MemberClass, 128) === 128, "class instance guard");
check(hotClassify(MemberClass, MemberClass, 128) === 0, "callable Obj typeof");
function MemberCtor() { this.n = 1; }
const made = new MemberCtor();
check(hotClassify(made, MemberCtor, 128) === 384, "function instanceof");
MemberCtor.prototype = {};
check(hotClassify(made, MemberCtor, 128) === 128, "replaced function prototype");
MemberCtor.prototype = 3;
let badPrototype = false;
try { hotClassify(made, MemberCtor, 128); } catch (e) { badPrototype = e instanceof TypeError; }
check(badPrototype, "primitive function prototype throws");
let badIn = false, keyCoercions = 0;
const strangeKey = { toString() { keyCoercions++; return "x"; } };
try { strangeKey in 1; } catch (e) { badIn = e instanceof TypeError; }
check(badIn && keyCoercions === 0, "in validates the RHS before coercing the key");
check(!(strangeKey in exact) && keyCoercions === 1, "in coerces the key once for an object RHS");
console.log("members ok");
"#;

fn assert_member_trace<'a>(listing: &'a str, events: &str, function: &str) -> &'a str {
    let at = format!(" Loop at {function} pc ");
    let id = events.lines().find_map(|line| {
        let (id, _) = line.strip_prefix("[jit] summary trace ")?.split_once(&at)?;
        Some(id)
    }).unwrap_or_else(|| panic!("missing native loop trace for {function}:\n{events}"));
    let header = format!("trace {id} start ");
    let body = listing.split("[jit] ir\n").find(|ir| ir.starts_with(&header))
        .unwrap_or_else(|| panic!("missing IR listing for {function} (trace {id})"));
    assert!(!body.contains("CALLG"), "generic fallback for {function}:\n{body}");
    body
}

#[test]
fn js_member_traces_guard_prototype_mutation_and_numeric_indices() {
    let s = Scratch::new("js_members");
    let script = s.write("members.ts", format!("{CHECK}{MEMBER_TRACES}"));
    let (reference, _) = run_ok(&["--baseline=off", "--jit=off"], &script);
    assert_eq!(reference, "members ok\n");
    let (stressed, _) = run_ok(&["--baseline=off", "--jit-stress"], &script);
    assert_eq!(stressed, reference);
    let (listing, events) = run_ok(
        &["--baseline=off", "--jit=on", "--jit-hotloop=4", "--jit-dump=ir,trace", "--gc-verify"],
        &script,
    );
    assert!(listing.lines().any(|line| line == "members ok"));
    for function in [
        "hotLookup",
        "hotUtf16",
        "hotArray",
        "hotGaps",
        "hotHoles",
        "hotPush",
        "hotClassify",
    ] {
        assert_member_trace(&listing, &events, function);
    }
}

#[test]
fn js_named_field_trace_indexes_shared_materialized_layouts() {
    let s = Scratch::new("js_shared_named_layout");
    let script = s.write("shared_field.js", r#"
function row(n) {
    const o = {};
    for (let i = 0; i < 20; i++) {
        if ((n & 1) && i === 4) o.provider = n;
        o["key" + i] = i;
    }
    if (!(n & 1)) o.provider = n;
    return o;
}
const rows = [];
for (let i = 0; i < 32; i++) {
    const o = row(i);
    if (o.provider !== i) throw Error("initial value");
    if (i >= 16) rows.push(o);
}
function sum(rows) {
    let total = 0;
    for (let i = 0; i < 1024; i++) total += rows[i & 15].provider;
    return total;
}
if (sum(rows) !== 24064) throw Error("cross-receiver value");
rows[0].provider = 32;
if (sum(rows) !== 25088) throw Error("updated value");
delete rows[0].provider;
rows[0].other = 99;
Object.defineProperty(rows[0], "provider", {get() { return 48; }});
if (sum(rows) !== 26112) throw Error("replaced by getter");
console.log("shared layout ok");
"#);
    let (ir, events) = run_ok(&["--baseline=off", "--jit=on", "--jit-hotloop=4", "--jit-dump=ir,trace"], &script);
    assert!(ir.lines().any(|line| line == "shared layout ok"), "{ir}");
    let body = assert_member_trace(&ir, &events, "sum");
    assert!(body.contains("dict.plain_layout") && !body.contains("call:dict_get") && !body.contains(" DPROBE "), "{body}");
}

#[test]
fn js_named_field_trace_probes_across_materialized_offsets() {
    let s = Scratch::new("js_moving_field");
    let script = s.write("moving_field.js", r#"
function makeRow(at) {
    const row = {};
    for (let i = 0; i < 20; i++) {
        if (i === at) row.field = at;
        row["key" + i] = i;
    }
    Object.defineProperty(row, Symbol(), {value: 1});
    return row;
}
function sum(rows) {
    let total = 0;
    for (let i = 0; i < 2048; i++) total += rows[i & 1].field;
    return total;
}
const rows = [makeRow(1), makeRow(9)];
console.log(sum(rows));
delete rows[0].field;
let reads = 0;
Object.setPrototypeOf(rows[0], {get field() { reads++; return 3; }});
if (sum(rows) !== 12288 || reads !== 1024) throw Error("inherited getter after deletion");
Object.defineProperty(rows[0], "field", {value: 5, enumerable: true});
if (sum(rows) !== 14336 || reads !== 1024) throw Error("own value after reinsertion");
"#);
    let (ir, events) = run_ok(
        &["--baseline=off", "--jit=on", "--jit-hotloop=4", "--jit-dump=ir,trace"], &script,
    );
    assert!(ir.lines().any(|line| line == "10240"), "{ir}");
    let body = assert_member_trace(&ir, &events, "sum");
    assert!(body.contains(" DPROBE "), "expected a direct detached-table probe for .field:\n{body}");
}

#[test]
fn js_computed_own_probes_recheck_descriptors_keys_and_receiver() {
    let s = Scratch::new("js_keyed_own");
    let script = s.write("keyed.js", r#"
function update(o, keys, n) {
    let total = 0;
    for (let i = 0; i < n; i++) {
        const k = keys[i & 1], v = o[k];
        if (k in o) total += v;
        o[k] = v + 1;
    }
    return total;
}
function present(o, keys) {
    let hits = 0;
    for (let i = 0; i < 64; i++) if (keys[i & 1] in o) hits++;
    return hits;
}
const o = {};
for (let i = 0; i < 64; i++) o["name" + i] = i;
const names = Object.keys(o), a = names[3], b = names[17];
if (update(o, [a, b], 128) !== (3 + 17) * 64 + 63 * 64) throw Error("own overwrite");
if (present(o, [a, b]) !== 64) throw Error("own presence");
delete o[a];
if (present(o, [a, b]) !== 32) throw Error("deleted key");
let reads = 0, writes = 0;
const proto = {};
Object.defineProperty(proto, a, {get() { reads++; return 7; }, set(v) { writes += v; }});
Object.setPrototypeOf(o, proto);
if (update(o, [a, a], 32) !== 224 || reads !== 32 || writes !== 256) throw Error("inherited accessor");
Object.defineProperty(o, a, {get() { reads++; return 9; }, set(v) { writes += v; }});
if (update(o, [a, a], 32) !== 288 || reads !== 64 || writes !== 576) throw Error("own accessor");
const sym = Symbol("name3");
o[sym] = 1;
if (update(o, [sym, sym], 2) !== 3 || o[sym] !== 3) throw Error("symbol spelling is not a string");
const indexed = {"0": 10, "01": 20, "4294967294": 30, "4294967295": 40};
if (update(indexed, ["0", "01"], 4) !== 62 || update(indexed, ["4294967294", "4294967295"], 4) !== 142)
    throw Error("numeric-string property");
const list = [5]; list["01"] = 8;
if (update(list, ["0", "01"], 4) !== 28 || list.length !== 1) throw Error("array index vs expando");
let gets = 0, sets = 0, has = 0;
const proxy = new Proxy({x: 1}, {
    get(t, k) { gets++; return t[k]; },
    set(t, k, v) { sets++; t[k] = v; return true; },
    has(t, k) { has++; return k in t; }
});
if (update(proxy, ["x", "x"], 16) !== 136 || gets !== 16 || sets !== 16 || has !== 16)
    throw Error("proxy traps were skipped or repeated");
// These sites warm on *absent* keys. Adding an accessor later must make both
// the negative read and ordinary insertion decline, even on a fresh receiver.
function create(o, k, v) { o[k] = v; }
function read(o, k) { return o[k]; }
for (let i = 0; i < 100; ++i) {
    const fresh = {};
    if (read(fresh, "keyedTrap") !== undefined) throw Error("expected absent");
    create(fresh, "keyedTrap", i);
    if (fresh.keyedTrap !== i) throw Error("expected own data");
}
const fresh = {};
let intercepted = 0;
Object.defineProperty(Object.prototype, "keyedTrap", {
    configurable: true, get() { return 97; }, set(v) { intercepted += v; }
});
create(fresh, "keyedTrap", 3);
if (intercepted !== 3 || Object.hasOwn(fresh, "keyedTrap") || read(fresh, "keyedTrap") !== 97)
    throw Error("stale prototype guard");
delete Object.prototype.keyedTrap;
console.log("keyed objects ok");
"#);
    let (ir, events) = run_ok(&["--baseline=off", "--jit=on", "--jit-hotloop=4", "--jit-dump=ir,trace"], &script);
    assert!(ir.lines().any(|line| line == "keyed objects ok"), "{ir}");
    for tier in ["--baseline=off", "--baseline=always"] {
        let (out, _) = run_ok(&["--jit=off", tier], &script);
        assert_eq!(out.trim(), "keyed objects ok");
    }
    for function in ["update", "present"] {
        let body = assert_member_trace(&ir, &events, function);
        assert!(body.contains(" DPROBE ") && !["call:dict_get", "call:js_dict_set", "call:dict_lookup"]
            .iter().any(|helper| body.contains(*helper)), "{body}");
    }
}

#[test]
fn js_collection_mutation_probes_keep_live_iterator_order() {
    let s = Scratch::new("js_keyed_collections");
    let script = s.write("collections.js", r#"
function rotate(m, t, n) {
    let count = 0;
    for (let i = 0; i < n; i++) {
        const a = i & 31, b = (a + 16) & 31;
        m.set(a, i);
        if (m.delete(b)) count++;
        t.add(a);
        t.add(a);
        if (t.has(a)) count++;
        if (t.delete(b)) count++;
    }
    return count;
}
const m = new Map(), t = new Set();
for (let i = 16; i < 32; i++) { m.set(i, i); t.add(i); }
const mi = m.keys(), ti = t.values();
if (mi.next().value !== 16 || ti.next().value !== 16) throw Error("first key");
if (rotate(m, t, 1024) !== 3072 || m.size !== 16 || t.size !== 16) throw Error("churn count");
for (let i = 16; i < 32; i++) {
    if (mi.next().value !== i || ti.next().value !== i || m.get(i) !== 992 + i) throw Error("live cursor");
}
if (!mi.next().done || !ti.next().done) throw Error("repeated entry");
function toggle(m, t, keys) {
    let count = 0;
    for (let i = 0; i < 64; i++) {
        const k = keys[i & 1];
        if (m.delete(k)) count++;
        if (t.delete(k)) count++;
        m.set(k, i); t.add(k);
    }
    return count;
}
for (const pair of [[3, 3], [-0, 0], [NaN, NaN], ["same", ["sa","me"].join("")], [1n, 1n]]) {
    const m = new Map(), t = new Set(); m.set(pair[0], 0); t.add(pair[0]);
    if (toggle(m, t, pair) !== 128 || m.size !== 1 || t.size !== 1) throw Error("SameValueZero");
}
const p = {}, q = {};
const byId = new Map(), ids = new Set(); byId.set(p, 1); ids.add(p);
if (toggle(byId, ids, [p, q]) !== 126 || byId.size !== 2 || ids.size !== 2) throw Error("identity");
console.log("keyed collections ok");
"#);
    let (ir, events) = run_ok(&["--baseline=off", "--jit=on", "--jit-hotloop=4", "--jit-dump=ir,trace"], &script);
    assert!(ir.lines().any(|line| line == "keyed collections ok"), "{ir}");
    let body = assert_member_trace(&ir, &events, "rotate");
    assert!(body.contains(" TPROBE ") && body.contains("call:js_table_append") && body.contains("call:js_table_remove"),
        "expected probed append and delete:\n{body}");
}

const TYPED_ARRAY_TRACES: &str = r#"
function hotTyped(items: any, idx: number, oob: number, v: number, n: number): number {
    let sum = 0;
    for (let i = 0; i < n; i++) {
        items[idx] = v;
        items[oob] = 55;
        sum += items[idx];
        if (items[oob] === undefined) sum++;
    }
    return sum;
}
const bytes = new Uint8Array(2);
check(hotTyped(bytes, 3 / 3, 9 / 3, 261, 128) === 768, "typed index conversion and bounds");
check(bytes.length === 2 && bytes[0] === 0 && bytes[1] === 5 &&
      bytes[1.5] === undefined, "no out-of-bounds writes");
const floats = new Float32Array(2);
check(hotTyped(floats, -0, 9 / 3, 1.5, 128) === 320, "different typed receiver and negative zero index");
floats[1] = -0;
check(1 / floats[1] === -Infinity, "float stores preserve signed zero");
let coercions = 0;
const boxed = { valueOf() { coercions++; return 258; } };
check(hotTyped(bytes, 3 / 3, 9 / 3, boxed as any, 32) === 96 &&
      coercions === 32 && bytes[1] === 2, "coercible typed store falls back once");

function hotTypedAt(views: any[], index: number, n: number): number {
    let sum = 0;
    for (let i = 0; i < n; i++) sum += views[i & 1].at(index);
    return sum;
}
const first = new Int16Array([-2, 3]), second = new Int16Array([7]);
const views = [first, second];
check(hotTypedAt(views, -1, 128) === 640, "at uses the current receiver and length");
check(Number.isNaN(hotTypedAt(views, -2, 2)), "negative out-of-range at");
const extracted = first.at;
first.at = second.at;
check(hotTypedAt(views, -1, 2) === 14 && extracted(-1) === 3, "bound expando keeps its receiver");
delete first.at;

const kind = Int16Array.prototype;
const shared = Object.getPrototypeOf(kind);
const original = shared.at;
check(original.call(second, -1) === 7, "borrowed at");
first.at = original;
check(hotTypedAt(views, -1, 2) === 10, "unbound expando takes the call receiver");
delete first.at;
let wrong = false;
try { original.call({}, 0); } catch (e) { wrong = e instanceof TypeError; }
check(wrong, "borrowed at rejects incompatible receiver");
Object.defineProperty(kind, "at", {
    configurable: true, get() { return () => this[0] + 10; }
});
check(hotTypedAt(views, -1, 2) === 25, "kind prototype getter receives the live view");
delete kind.at;
Object.setPrototypeOf(kind, { at() { return 19; } });
check(hotTypedAt(views, -1, 2) === 38, "reparented kind prototype");
Object.setPrototypeOf(kind, shared);
shared.at = function () { return this[0]; };
check(hotTypedAt(views, -1, 2) === 5, "shared descriptor replaced");
shared.at = original;
Object.setPrototypeOf(first, { at() { return 11; } });
check(hotTypedAt(views, -1, 2) === 18, "reparented instance");
class SubView extends Int16Array { at(i) { return 20; } }
check(hotTypedAt([new SubView(1), second], -1, 2) === 27, "subclass override");

const buffer = new ArrayBuffer(4, {maxByteLength: 8});
const fixed = new Int16Array(buffer, 0, 2);
fixed[1] = 17;
check(hotTypedAt([fixed, fixed], -1, 128) === 2176, "live fixed view");
buffer.resize(2);
let shrunk = false;
try { hotTypedAt([fixed, fixed], -1, 2); } catch (e) { shrunk = e instanceof TypeError; }
check(shrunk, "at must reject an out-of-bounds view");
buffer.resize(4);
buffer.transfer();
let detached = false;
try { hotTypedAt([fixed, fixed], -1, 2); } catch (e) { detached = e instanceof TypeError; }
check(detached, "at must reject a detached buffer");
console.log("typed members ok");
"#;

#[test]
fn js_typed_array_member_traces_preserve_bounds_and_conversion() {
    let s = Scratch::new("js_typed_members");
    let script = s.write("typed_members.ts", format!("{CHECK}{TYPED_ARRAY_TRACES}"));
    let (reference, _) = run_ok(&["--baseline=off", "--jit=off"], &script);
    assert_eq!(reference, "typed members ok\n");
    let (listing, events) = run_ok(
        &["--baseline=off", "--jit=on", "--jit-hotloop=4", "--jit-dump=ir,trace", "--gc-verify"],
        &script,
    );
    assert!(listing.lines().any(|line| line == "typed members ok"));
    assert_member_trace(&listing, &events, "hotTyped");
    // The later prototype mutations may retire this trace; inspect its installed IR
    // rather than requiring it to remain the live anchor at shutdown.
    assert!(listing.split("[jit] ir\n").any(|ir|
        ir.contains("jsta.expandos") && ir.contains("u16 XLOAD") && !ir.contains("CALLG")
    ), "no direct Int16Array.at method lookup and element load:\n{listing}");
}

#[test]
fn js_typed_array_length_construction_and_fill_trace() {
    let s = Scratch::new("js_typed_new_fill");
    let script = s.write("new_fill.js", format!("{CHECK}{}", r#"
function make(C, n, value, from, to, count) {
    let last, previous, sum = 0;
    for (let i = 0; i < count; i++) {
        const a = new C(n);
        sum += a[0];
        previous = last;
        last = a.fill(value, from, to);
        sum += a[0];
    }
    return [last, previous, sum];
}
const [a, b, sum] = make(Uint8Array, 4, 257, -20, -1, 300);
check(sum === 300 && a !== b && a.buffer !== b.buffer, "fresh zeroes and identity");
check(a.buffer === a.buffer && Object.getPrototypeOf(a) === Uint8Array.prototype &&
      a[2] === 1 && a[3] === 0, "prototype, stable buffer, relative end");
new Uint8Array(a.buffer)[0] = 15;
check(a[0] === 15 && b[0] === 1, "mutable aliased storage");
check(make(Float64Array, "2.9", -3, 0, 10, 3)[2] === -9, "new kind, fractional string");
check(make(Uint8ClampedArray, true, 300, 0, 1, 3)[2] === 765, "bool length, clamping");
for (const n of [0, -0.9, null, undefined, NaN]) {
    check(make(Uint16Array, n, 3, -2, 9, 1)[0].byteLength === 0, "empty length");
}
for (const n of [-1, Infinity, 2 ** 53]) {
    let failed = false;
    try { make(Uint8Array, n, 0, 0, 1, 1); } catch (e) { failed = e instanceof RangeError; }
    check(failed, "invalid length");
}
let lengthReads = 0;
const source = {get length() { lengthReads++; return 2; }, 0: 7};
check(make(Uint8Array, source, 9, 5, -9, 1)[2] === 14 && lengthReads === 1,
      "array-like fallback, reversed range");
class Sub extends Uint8Array { fill() { return this; } }
check(make(Sub, 2, 9, 0, 1, 1)[2] === 0, "subclass override");
let conversions = 0;
const input = {valueOf() { conversions++; return 11; }};
check(make(Uint8Array, 2, input, 0, 1, 1)[2] === 11 && conversions === 1, "coercion once");

function fillView(view) {
    for (let i = 0; i < 100; i++) view.fill(3, 0, 1);
}
const backing = new ArrayBuffer(4, {maxByteLength: 8});
const view = new Uint8Array(backing, 1, 2);
fillView(view);
check(new Uint8Array(backing)[1] === 3, "view offset");
backing.resize(1);
let shrunk = false;
try { fillView(view); } catch (e) { shrunk = e instanceof TypeError; }
check(shrunk, "out-of-bounds view");
backing.resize(4);
backing.transfer();
let detached = false;
try { fillView(view); } catch (e) { detached = e instanceof TypeError; }
check(detached, "detached view");
console.log("new fill ok");
"#));
    let (reference, _) = run_ok(&["--baseline=off", "--jit=off"], &script);
    assert_eq!(reference, "new fill ok\n");
    let (listing, _) = run_ok(
        &["--baseline=off", "--jit=on", "--jit-hotloop=4", "--jit-dump=ir", "--gc-verify"], &script,
    );
    assert!(listing.lines().any(|line| line == "new fill ok"));
    assert!(listing.split("[jit] ir\n").any(|ir| ir.contains("call:js_new_typed_array")
        && ir.contains("call:js_typed_fill") && !ir.contains("CALLG")), "missing typed-array loop:\n{listing}");
}

#[test]
fn js_buffer_alloc_uses_typed_array_trace() {
    let s = Scratch::new("buffer_alloc_trace");
    let script = s.write("buffer_alloc.js", format!("{CHECK}{}", r#"
import { Buffer } from 'node:buffer';
function allocate() {
    let b;
    for (let i = 0; i < 300; i++) b = Buffer.alloc(8);
    return b;
}
const b = allocate();
check(Object.getPrototypeOf(b) === Buffer.prototype && b.length === 8 && b[7] === 0, 'Buffer.alloc');
console.log('buffer alloc ok');
"#));
    let (listing, _) = run_ok(&["--jit=on", "--baseline=off", "--jit-hotloop=4", "--jit-dump=ir", "--gc-verify"], &script);
    assert!(listing.lines().any(|line| line == "buffer alloc ok"));
    assert!(listing.contains("call:js_new_typed_array"), "no native Buffer allocation:\n{listing}");
}

#[test]
fn typescript_wasm_python_triad() {
    let s = Scratch::new("triad");
    s.write("triad.wasm", triad_module());
    s.write("triad_helper.py", TRIAD_PY);
    let script = s.write("triad.ts", format!("{CHECK}{TRIAD_TS}"));
    let (stdout, _) = run_ok(&[], &script);
    assert_eq!(stdout, "triad ok 2\n");
}

#[test]
fn javascript_yield_star_uses_iterator_methods() {
    let s = Scratch::new("js_yield_star");
    let script = s.write(
        "yield-star.js",
        format!("{CHECK}{}", r#"
function* entries() { yield* new Map([["a", 1], ["b", 2]]).entries(); }
check(JSON.stringify([...entries()]) === '[["a",1],["b",2]]', "native map iteration");

let nextReads = 0, returns = 0;
const source = {
    [Symbol.iterator]() { return this; },
    get next() {
        nextReads++;
        return value => value === undefined ? {value: 1, done: false} : {value, done: true};
    },
    throw(value) { return {value: "caught:" + value, done: false}; },
    return(value) { returns++; return {value: "return:" + value, done: true}; },
};
function* forward() { return "finished:" + (yield* source); }
const iterator = forward();
check(iterator.next().value === 1, "initial next");
check(iterator.throw("error").value === "caught:error", "forwarded throw");
check(iterator.next("sent").value === "finished:sent" && nextReads === 1, "cached next and completion");
const returning = forward();
returning.next();
check(returning.return("stop").value === "return:stop" && returns === 1, "forwarded return");

function* withFinally() { try { yield 1; } finally { yield 2; } }
const closing = withFinally();
closing.next();
check(closing.return(3).value === 2, "return may suspend in finally");
const end = closing.next();
check(end.done && end.value === 3, "pending return is preserved");
console.log("yield star ok");
"#),
    );
    for flags in [
        &["--jit=off", "--baseline=off"][..],
        &["--jit=on", "--jit-hotloop=4"][..],
    ] {
        assert_eq!(run_ok(flags, &script).0, "yield star ok\n");
    }
}

#[test]
fn javascript_async_iteration_matches_node_microtask_order() {
    let s = Scratch::new("js_async_iteration");
    let script = s.write(
        "async_iteration.js",
        r#"const out = [];
let tick = 0;
(function ticker(n) { if (n) Promise.resolve().then(() => { tick++; ticker(n - 1); }); })(12);
const at = (label, p) => p.then(v => out.push(`${label}@${tick} ${JSON.stringify(v)}`), e => out.push(`${label}@${tick} E ${e && e.message || e}`));
async function* g2() { try { yield 1; } finally { out.push('finally@' + tick); } }
const i2 = g2(); at('next', i2.next()); at('return', i2.return(7)); at('after', i2.next());
(async () => { for await (const x of [1, Promise.resolve(2)]) out.push(`sync ${x}@${tick}`); out.push('sync done@' + tick); })();
const ai = { [Symbol.asyncIterator]() { let n = 0; return { next() { n++; return Promise.resolve({ value: n, done: n > 2 }); }, return() { out.push('ai return@' + tick); return Promise.resolve({ done: true }); } }; } };
(async () => { for await (const x of ai) out.push(`ai ${x}@${tick}`); for await (const x of ai) { out.push(`brk ${x}@${tick}`); break; } })();
const it = { i: 0, [Symbol.iterator]() { return this; }, next() { this.i++; return this.i === 1 ? { value: Promise.reject(new Error('r')), done: false } : { value: 2, done: this.i > 2 }; }, return() { out.push('sync return@' + tick); return {}; } };
(async () => { try { for await (const x of it) out.push('x ' + x); } catch (e) { out.push(`caught ${e.message}@${tick}`); } })();
async function* inner() { try { const a = yield 1; out.push('got ' + a); return 'inner-ret'; } finally { out.push('inner finally'); } }
async function* outer() { const r = yield* inner(); out.push('result ' + r); }
(async () => { const o = outer(); await o.next('x'); await o.next('A'); const o2 = outer(); await o2.next(); out.push(JSON.stringify(await o2.return('R'))); })();
async function* catcher() { try { yield 1; } catch (e) { yield 'recovered ' + e; } }
async function* outer2() { yield* catcher(); }
(async () => { const o = outer2(); await o.next(); out.push(JSON.stringify(await o.throw('X'))); })();
setTimeout(() => console.log(out.join('\n')), 5);
"#,
    );
    for flags in [
        &["--jit=off", "--baseline=off"][..],
        &["--baseline=always"][..],
        &["--jit=on", "--jit-hotloop=3"][..],
    ] {
        let (out, _) = run_ok(flags, &script);
        assert_eq!(out, r#"ai 1@1
sync return@1
next@2 {"value":1,"done":false}
finally@2
sync 1@2
ai 2@2
caught r@2
return@3 {"value":7,"done":true}
after@3 {"done":true}
got A
sync 2@4
brk 1@4
ai return@4
inner finally
result inner-ret
sync done@6
{"value":"recovered X","done":false}
inner finally
{"value":"R","done":true}
"#, "{flags:?}");
    }
}

#[test]
fn javascript_main_recursion_finalization_and_aggregate_error() {
    let s = Scratch::new("js_async_main");
    let script = s.write(
        "async_main.js",
        r#"function f(n) { return n === 0 ? 0 : 1 + f(n - 1); }
console.log(f(5000));
async function* numbers() { let i = 2; while (true) yield i++; }
async function* sieve(src, p) { for await (const i of src) if (i % p) yield i; }
async function primes(n) { let s = numbers(), t = 0; for (let k = 0; k < n; k++) { const p = (await s.next()).value; t += p; s = sieve(s, p); } return t; }
primes(1100).then(t => console.log('primes', t));
function* g() { try { yield 1; } finally { console.log('never'); } }
const it = g(); it.next();
async function a() { try { await new Promise(() => {}); } finally { console.log('never'); } }
a();
Promise.any([Promise.reject(1)]).catch(e => console.log(e instanceof AggregateError, e.constructor === AggregateError, e.name, e.errors));
setTimeout(() => console.log('timer'), 1);
"#,
    );
    for flags in [
        &["--jit=off", "--baseline=off"][..],
        &["--baseline=always"][..],
        &["--jit=on", "--jit-hotloop=3"][..],
    ] {
        let (out, _) = run_ok(flags, &script);
        assert_eq!(out, "5000\ntrue true AggregateError [ 1 ]\nprimes 4522315\ntimer\n", "{flags:?}");
    }
}

#[test]
fn javascript_unhandled_rejection_exits_1_before_timers() {
    let s = Scratch::new("js_unhandled_rejection");
    let script = s.write(
        "unhandled.js",
        r#"console.log('before');
setTimeout(() => console.log('not reached'), 0);
Promise.reject(new Error('unhandled!'));
"#,
    );
    let output = run(&[], &script, &[]);
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(String::from_utf8_lossy(&output.stdout), "before\n");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Error: unhandled!"), "{stderr}");
}

/// The interpreter, the tracing JIT and the baseline tier.
const JS_TIERS: [&[&str]; 3] = [
    &["--jit=off", "--baseline=off"],
    &["--jit=on", "--jit-hotloop=4"],
    &["--jit=off", "--baseline=always"],
];

#[test]
fn js_array_non_index_numeric_properties() {
    let s = Scratch::new("js_array_numeric_properties");
    let script = s.write(
        "array.js",
        r#"const a = [1, 2];
a[-0] = 3;
a[-1] = 7;
a[1.5] = 11;
a[NaN] = 13;
a[4294967295] = 17;
a["4294967296"] = 19;
console.log(a.length, a[0], a[-1], a[0-1], "-1" in a, -1 in a);
console.log(a["1.5"], a["NaN"], a["4294967295"], a[4294967296]);
function sum(a, j) {
    let n = 0;
    for (let i = 0; i < 80; i++) n += a[j];
    return n;
}
console.log(sum(a, 0), sum(a, -1), sum(a, 1.5), sum(a, NaN), sum(a, 4294967295));
"#,
    );
    for flags in JS_TIERS {
        let (out, _) = run_ok(flags, &script);
        assert_eq!(out, "2 3 7 7 true true\n11 13 17 19\n240 560 880 1040 1360\n", "{flags:?}");
    }
}

#[test]
fn commonjs_process_argv_exit_code_and_stdout_order_match_node() {
    let s = Scratch::new("cjs_process");
    let main = s.write(
        "main.js",
        r#"const path = require("path");
console.log(process.argv.length, path.basename(process.argv[1]), process.argv.slice(2).join(","));
console.log(path.basename(__filename), __dirname === path.dirname(__filename), this === module.exports);
console.log(require.main === module, module.id, typeof require.resolve, typeof process.env.PATH);
const a = require("./a");
console.log("a", JSON.stringify(a), require("./a") === a, require.cache[require.resolve("./a")].loaded);
console.log("data", JSON.stringify(require("./data.json")));
try { require("./missing"); } catch (e) { console.log(e.code, e.message.split("\n")[0]); }
try { require("node:nope"); } catch (e) { console.log(e.code, e.message); }
console.log(require("fs") === require("node:fs"), typeof require("events"), require("os").EOL === "\n");
process.stdout.write("one ");
console.log("two");
process.stdout.write(Buffer.from("three\n"));
process.stderr.write("err\n");
process.on("exit", (code) => console.log("exit", code, process.exitCode));
process.nextTick(() => console.log("tick"));
Promise.resolve().then(() => console.log("promise"));
console.log("sync end");
process.exitCode = 3;
"#,
    );
    s.write(
        "a.js",
        "exports.first = true;\nconst b = require(\"./b\");\nexports.fromB = b.value;\nexports.sawPartial = b.sawPartial;\n",
    );
    s.write(
        "b.js",
        "const a = require(\"./a\");\nmodule.exports = { value: 42, sawPartial: JSON.stringify(a) };\n",
    );
    s.write("data.json", "{\"k\": [1, 2]}\n");
    for flags in JS_TIERS {
        let output = run(flags, &main, &["x", "y"]);
        assert_eq!(output.status.code(), Some(3), "{flags:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "4 main.js x,y\nmain.js true true\ntrue . function string\n\
             a {\"first\":true,\"fromB\":42,\"sawPartial\":\"{\\\"first\\\":true}\"} true true\n\
             data {\"k\":[1,2]}\nMODULE_NOT_FOUND Cannot find module './missing'\n\
             ERR_UNKNOWN_BUILTIN_MODULE No such built-in module: node:nope\ntrue function true\n\
             one two\nthree\nsync end\ntick\npromise\nexit 3 3\n",
            "{flags:?}"
        );
        assert!(String::from_utf8_lossy(&output.stderr).contains("err\n"), "{flags:?}");
    }
}

#[test]
fn process_exit_preserves_hooks_but_only_python_mains_finalize_live_objects() {
    let s = Scratch::new("exit_finalizers");
    s.write("probe.py", "import atexit\nclass Live:\n    def __del__(self): print('del')\nlive = Live()\natexit.register(lambda: print('atexit', end=''))\n");
    let js = s.write("main.js", "import 'py:probe'; process.on('exit', () => console.log('exit'));\n");
    let py = s.write("main.py", "import probe\n");
    assert_eq!(run_ok(&[], &js).0, "exit\natexit");
    assert_eq!(run_ok(&[], &py).0, "atexitdel\n");
}

#[test]
fn process_exit_emits_exit_and_skips_finally_handlers_and_timers() {
    let s = Scratch::new("cjs_exit");
    let script = s.write(
        "exit.js",
        r#"process.on("exit", (c) => console.log("exiting", c));
console.log("before");
setTimeout(() => console.log("never"), 1000);
try { process.exit(5); } catch { console.log("caught"); }
console.log("after");
"#,
    );
    for flags in JS_TIERS {
        let output = run(flags, &script, &[]);
        assert_eq!(output.status.code(), Some(5), "{flags:?}");
        assert_eq!(String::from_utf8_lossy(&output.stdout), "before\nexiting 5\n", "{flags:?}");
    }
}

#[test]
fn es_module_imports_commonjs_through_the_require_cache() {
    let s = Scratch::new("cjs_esm");
    s.write("a.js", "exports.first = true;\nexports.fromB = 42;\n");
    let main = s.write(
        "esm.mjs",
        r#"import cjs, { first, fromB } from "./a.js";
import { createRequire } from "node:module";
const require = createRequire(import.meta.url);
console.log(cjs.first, first, fromB, require("./a.js") === cjs, typeof module);
"#,
    );
    for flags in JS_TIERS {
        let (stdout, _) = run_ok(flags, &main);
        assert_eq!(stdout, "true true 42 true undefined\n", "{flags:?}");
    }
}

#[test]
fn node_fs_crypto_and_util_basics_match_bun() {
    let s = Scratch::new("cjs_fs");
    let script = s.write(
        "fsc.js",
        r#"const fs = require("fs"), crypto = require("crypto");
fs.writeFileSync("out.txt", "héllo\n");
fs.appendFileSync("out.txt", Buffer.from([0x21, 0x0a]));
console.log(JSON.stringify(fs.readFileSync("out.txt", "utf8")), fs.readFileSync("out.txt").length, fs.existsSync("out.txt"), fs.existsSync("nope"));
console.log(fs.readdirSync(".").filter((n) => n.endsWith(".txt")));
try { fs.readFileSync("nope.txt"); } catch (e) { console.log(e.code, e.syscall, e.message); }
console.log(crypto.createHash("md5").update("abc").digest("hex"));
console.log(crypto.createHash("sha256").update(Buffer.from("abc")).digest("base64"));
console.log(crypto.createHmac("sha1", "key").update("data").digest("hex"));
console.log(crypto.randomBytes(8).length, require("util").format("%s=%d %j", "x", 5, { a: 1 }));
"#,
    );
    for flags in JS_TIERS {
        let (stdout, _) = run_ok(flags, &script);
        assert_eq!(
            stdout,
            "\"héllo\\n!\\n\" 9 true false\n[ \"out.txt\" ]\n\
             ENOENT open ENOENT: no such file or directory, open 'nope.txt'\n\
             900150983cd24fb0d6963f7d28e17f72\nungWv48Bz+pBQUDeXa4iI7ADYaOWF3qctBD/YfIAFa0=\n\
             104152c5bfdca07bc633eebd46199f0255c9f49d\n8 x=5 {\"a\":1}\n",
            "{flags:?}"
        );
    }
}
