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

/// Runs `x2 <flags> <script> <args>` with deterministic hashing, inside the script's directory.
fn run(flags: &[&str], script: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_x2"))
        .args(flags)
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

/// A TS prelude: `check` throws with its label when a condition fails.
const CHECK: &str = r#"
function check(cond: boolean, label: string): void {
    if (!cond) { throw new Error("check failed: " + label); }
}
"#;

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
fn typescript_core_language_and_type_erasure() {
    let s = Scratch::new("core");
    let script = s.write("core.ts", format!("{CHECK}{CORE}"));
    let (stdout, _) = run_ok(&[], &script);
    assert_eq!(stdout, "core ok\n");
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

const TS_MOD: &str = r#"
import * as math from "math";
import * as py_helper from "./py_helper";

export const obj = { a: 1, b: 2 };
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
        && line.split_whitespace().any(|word| word.starts_with('S') && word.contains("]="))),
        "no deferred dict entries:\n{ir_body}");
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

#[test]
fn typescript_wasm_python_triad() {
    let s = Scratch::new("triad");
    s.write("triad.wasm", triad_module());
    s.write("triad_helper.py", TRIAD_PY);
    let script = s.write("triad.ts", format!("{CHECK}{TRIAD_TS}"));
    let (stdout, _) = run_ok(&[], &script);
    assert_eq!(stdout, "triad ok 2\n");
}
