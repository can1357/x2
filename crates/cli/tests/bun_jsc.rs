//! `bun:jsc`: every export exists; serialize/deserialize write JSC's wire bytes (checked
//! against Bun 1.4.4's output) and round-trip; heap and memory statistics have Bun's shape;
//! setTimeZone moves `Date`; drainMicrotasks runs ticks and microtasks; isRope, the seed, the
//! sampling profiler and the JIT tier controls and counters behave as documented in
//! lib/ts/bun/jsc.ts. The script runs with the interpreter alone and with the tracing JIT.

mod support;

use std::path::PathBuf;
use std::process::Command;

const SCRIPT: &str = r#"
import * as jsc from "bun:jsc";
import defaultExport from "bun:jsc";
import { pathToFileURL } from "node:url";

function assert(condition: unknown, label: string): void {
    if (!condition) throw new Error("assertion failed: " + label);
}
const hex = (data: ArrayBufferLike | Uint8Array) =>
    Array.from(data instanceof Uint8Array ? data : new Uint8Array(data), (b) => b.toString(16).padStart(2, "0")).join("");

const NAMES = [
    "bytecodeOrderStats", "callerSourceOrigin", "codeCoverageForFile", "describe", "describeArray",
    "deserialize", "drainMicrotasks", "edenGC", "estimateShallowMemoryUsageOf", "fullGC", "gcAndSweep",
    "generateHeapSnapshotForDebugging", "getProtectedObjects", "getRandomSeed", "heapSize", "heapStats",
    "isRope", "jscDescribe", "jscDescribeArray", "memoryUsage", "noFTL", "noInline", "noOSRExitFuzzing",
    "numberOfDFGCompiles", "optimizeNextInvocation", "percentAvailableMemoryInUse", "profile",
    "releaseWeakRefs", "reoptimizationRetryCount", "samplingProfilerStackTraces", "serialize",
    "setRandomSeed", "setTimeZone", "setTimezone", "startRemoteDebugger", "startSamplingProfiler",
    "totalCompileTime",
];
for (const name of NAMES) {
    assert(typeof (jsc as any)[name] === "function", "export " + name);
    assert(typeof (defaultExport as any)[name] === "function", "default." + name);
}

// Wire bytes, as Bun 1.4.4 writes them.
const shared = new ArrayBuffer(4);
new Uint8Array(shared).set([1, 2, 3, 4]);
const cycle: any = { a: 1 };
cycle.self = cycle;
const WIRE: [unknown, string][] = [
    [undefined, "0e00000003"],
    [null, "0e00000004"],
    [{ a: 1, b: [1, 2] }, "0e00000002010000806107010000806201020000000000000007010000000502000000ffffffffffffffff"],
    [["", "abc", "h\u00e9llo", "\u20acuro", "abc"], "0e0000000105000000000000001101000000100300008061626302000000100500008068e96c6c6f030000001004000000ac20750072006f000400000010feffffff00ffffffff"],
    [[0n, 5n, -(2n ** 70n)], "0e0000000103000000000000002f0000000000010000002f00010000000500000000000000020000002f010200000000000000000000004000000000000000ffffffff"],
    [new Map<unknown, unknown>([[1, { x: new Date(5) }], ["k", new Set([1, "a"])]]), "0e0000001e070201000080780b0000000000001440ffffffff10010000806b1d0710010000806120ffffffff1fffffffff"],
    [/ab+c/gi, "0e000000120400008061622b63020000806769"],
    [[1, , 3], "0e00000001030000000000000007020000000503000000ffffffff"],
    [{ first: new Uint8Array(shared), second: new Uint16Array(shared), dv: new DataView(shared, 1, 2) }, "0e0000000205000080666972737416020000000000000000040000000000000015040000000000000001020304060000807365636f6e6416050000000000000000040000000000000013010200008064761600010000000000000002000000000000001301ffffffff"],
    [cycle, "0e000000020100008061070400008073656c661300ffffffff"],
];
for (const [value, expected] of WIRE) {
    const bytes = jsc.serialize(value);
    assert(bytes instanceof SharedArrayBuffer, "serialize gives a SharedArrayBuffer");
    assert(hex(bytes as SharedArrayBuffer) === expected, "wire bytes of " + expected);
}

// Round trips.
const back: any = jsc.deserialize(jsc.serialize(cycle));
assert(back.self === back && back.a === 1, "cycle round trip");
const views: any = jsc.deserialize(jsc.serialize({ first: new Uint8Array(shared), second: new Uint16Array(shared) }));
assert(views.first instanceof Uint8Array && Array.from(views.first).join() === "1,2,3,4", "Uint8Array round trip");
assert(views.second instanceof Uint16Array && Array.from(views.second).join() === "513,1027", "Uint16Array round trip");
assert(views.first.buffer === views.second.buffer, "views share their buffer");
const map: any = jsc.deserialize(jsc.serialize(new Map([[1, new Date(5)]])));
assert(map instanceof Map && map.get(1).getTime() === 5, "Map and Date round trip");
const err: any = jsc.deserialize(jsc.serialize(new RangeError("boom")));
assert(err instanceof RangeError && err.message === "boom", "error round trip");
const nested = jsc.serialize(jsc.serialize({ a: 1 }));
assert((jsc.deserialize(jsc.deserialize(nested) as ArrayBuffer) as any).a === 1, "serialized bytes serialize");
const node: any = jsc.serialize({ a: 1 }, { binaryType: "nodebuffer" });
assert(node instanceof Buffer && node.buffer instanceof SharedArrayBuffer, "nodebuffer");
assert((jsc.deserialize(node) as any).a === 1, "nodebuffer round trip");
const regexp: any = jsc.deserialize(jsc.serialize(/xyz/gi));
assert(regexp instanceof RegExp && regexp.source === "xyz" && regexp.flags === "gi", "RegExp round trip");

function rejects(body: () => unknown, name: string, message: string, label: string): void {
    try {
        body();
    } catch (error: any) {
        assert(error.name === name && error.message === message, label + ": " + error.name + ": " + error.message);
        return;
    }
    throw new Error(label + ": did not throw");
}
rejects(() => jsc.serialize(() => 1), "DataCloneError", "The object can not be cloned.", "function");
rejects(() => jsc.serialize(Symbol("s")), "DataCloneError", "The object can not be cloned.", "symbol");
rejects(() => jsc.deserialize(new Uint8Array([1, 2, 3])), "TypeError", "Unable to deserialize data.", "short input");
rejects(() => jsc.deserialize(new Uint8Array([14, 0, 0, 0, 19, 200])), "TypeError", "Unable to deserialize data.", "dangling reference");
rejects(() => jsc.deserialize("x"), "TypeError", "First argument must be an ArrayBuffer", "not bytes");
const deep = new Uint8Array(4 + 9 * 40005 + 1 + 4 * 40005);
deep.set([14, 0, 0, 0]);
for (let i = 0; i < 40005; i++) deep.set([1, 1, 0, 0, 0, 0, 0, 0, 0], 4 + 9 * i);
deep[4 + 9 * 40005] = 3;
deep.fill(0xff, 5 + 9 * 40005);
rejects(() => jsc.deserialize(deep), "TypeError", "Unable to deserialize data.", "too deep");

// Heap and memory statistics.
const stats = jsc.heapStats();
for (const key of ["heapSize", "heapCapacity", "extraMemorySize", "objectCount", "protectedObjectCount", "globalObjectCount", "protectedGlobalObjectCount"]) {
    assert(typeof (stats as any)[key] === "number", "heapStats." + key);
}
assert(stats.heapSize > 0 && stats.heapCapacity > 0 && stats.objectCount > 0, "heapStats figures");
assert(typeof stats.objectTypeCounts === "object" && stats.protectedObjectTypeCounts.GlobalObject === 1, "type counts");
const usage = jsc.memoryUsage();
assert(Object.keys(usage).join() === "current,peak,currentCommit,peakCommit,pageFaults", "memoryUsage keys");
assert(usage.current > 0 && usage.peak > 0, "memoryUsage figures");
assert(jsc.gcAndSweep() > 0 && jsc.fullGC() > 0 && jsc.edenGC() > 0 && jsc.heapSize() > 0, "collections");
assert(jsc.getProtectedObjects().length > 0 && jsc.getProtectedObjects().every((o) => Object(o) === o), "protected objects");
assert(jsc.estimateShallowMemoryUsageOf(1) === 0 && jsc.estimateShallowMemoryUsageOf({}) > 0, "shallow size");
assert(typeof jsc.jscDescribe([]) === "string" && typeof jsc.describeArray([1, 2, 3]) === "string", "describe");
const snapshot = jsc.generateHeapSnapshotForDebugging();
assert(snapshot.type === "GCDebugging" && snapshot.nodes.length > 7 && snapshot.edges.length > 0, "heap snapshot");
assert(jsc.percentAvailableMemoryInUse() === null && jsc.bytecodeOrderStats() === null, "null statistics");
assert(jsc.releaseWeakRefs() === undefined, "releaseWeakRefs");
rejects(() => jsc.codeCoverageForFile("x.ts"), "Error", "No source for file", "coverage");
rejects(() => jsc.startRemoteDebugger(1 as any), "TypeError", "host must be a string", "debugger host");

// Time zone.
assert(jsc.setTimeZone("America/Anchorage") === "America/Anchorage", "setTimeZone result");
assert(new Date(0).toString().startsWith("Wed Dec 31 1969 14:00:00 GMT-1000"), "Anchorage date: " + new Date(0));
jsc.setTimezone("Asia/Tokyo");
assert(new Date(0).toString().startsWith("Thu Jan 01 1970 09:00:00 GMT+0900"), "Tokyo date: " + new Date(0));
rejects(() => jsc.setTimeZone("Nope/Zone"), "TypeError", 'Invalid timezone: "Nope/Zone"', "bad zone");
rejects(() => (jsc.setTimeZone as any)(), "TypeError", "setTimeZone requires a timezone string", "no zone");

// Microtasks.
const ran: string[] = [];
Promise.resolve().then(() => ran.push("promise"));
queueMicrotask(() => ran.push("queueMicrotask"));
process.nextTick(() => ran.push("nextTick"));
assert(jsc.drainMicrotasks() === undefined, "drainMicrotasks result");
assert(ran.sort().join() === "nextTick,promise,queueMicrotask", "drained: " + ran);

// Strings, seed, origin.
let y: unknown = 123;
assert(jsc.isRope("a" + y + "b") === true && jsc.isRope("abcdefgh") === false && jsc.isRope(1) === false, "isRope");
jsc.setRandomSeed(42);
const first = [Math.random(), Math.random()];
assert(jsc.getRandomSeed() === 42, "seed read back");
jsc.setRandomSeed(42);
assert(Math.random() === first[0] && Math.random() === first[1], "seeded sequence repeats");
const moduleURL = pathToFileURL(import.meta.url.replace(/^file:\/\//, "")).href;
assert(jsc.callerSourceOrigin() === moduleURL, "callerSourceOrigin " + jsc.callerSourceOrigin());

// Tier controls and compile counters.
function hot(n: number): number {
    let sum = 0;
    for (let i = 0; i < n; i++) sum += i;
    return sum;
}
function cold(n: number): number {
    let sum = 0;
    for (let i = 0; i < n; i++) sum += i;
    return sum;
}
assert(jsc.noFTL(cold) === undefined && jsc.noInline(cold) === undefined && jsc.noOSRExitFuzzing(cold) === undefined, "policies");
assert(jsc.optimizeNextInvocation(hot) === undefined, "optimizeNextInvocation");
for (let i = 0; i < 50; i++) {
    hot(200);
    cold(200);
}
const jit = process.argv.includes("jit");
assert(jit ? jsc.numberOfDFGCompiles(hot) > 0 : jsc.numberOfDFGCompiles(hot) === 0, "traces of hot: " + jsc.numberOfDFGCompiles(hot));
assert(jsc.numberOfDFGCompiles(cold) === 0, "noFTL keeps traces out: " + jsc.numberOfDFGCompiles(cold));
assert(jsc.totalCompileTime(hot) >= 0 && (jit || jsc.totalCompileTime(hot) === 0), "compile time");
assert(jsc.reoptimizationRetryCount(hot) >= 0 && jsc.numberOfDFGCompiles(Math.max) === 0, "counters");

// Sampling profiler.
function fib(n: number): number {
    return n < 2 ? n : fib(n - 1) + fib(n - 2);
}
rejects(() => jsc.samplingProfilerStackTraces(), "Error", "Sampling profiler was never started", "never started");
let profiled: any;
const deadline = performance.now() + 5000;
do {
    profiled = jsc.profile(() => {
        const start = performance.now();
        while (performance.now() - start < 20) fib(15);
    }, 100);
} while (profiled.stackTraces.traces.length === 0 && performance.now() < deadline);
assert(profiled.stackTraces.traces.length > 0, "profile samples");
assert(profiled.functions.includes("Top functions as") && profiled.bytecodes.includes("Hottest bytecodes"), "profile reports");
const frame = profiled.stackTraces.traces[0].frames[0];
for (const key of ["sourceID", "name", "location", "sourceURL", "line", "column", "category", "flags"]) {
    assert(key in frame, "frame." + key);
}
rejects(() => jsc.profile(1 as any), "TypeError", "First argument must be a function.", "profile callback");
jsc.startSamplingProfiler();
const traces = jsc.samplingProfilerStackTraces();
assert(Array.isArray(traces.traces) && Array.isArray(traces.sources), "samplingProfilerStackTraces");
// Each call returns the samples since the previous one, as JSC's `stackTracesAsJSON` clears.
const busy = () => {
    const start = performance.now();
    while (performance.now() - start < 30) fib(15);
};
busy();
const earlier = jsc.samplingProfilerStackTraces().traces;
busy();
const later = jsc.samplingProfilerStackTraces().traces;
const cut = earlier.length > 0 ? earlier[earlier.length - 1].timestamp : -Infinity;
assert(later.every((trace: any) => trace.timestamp > cut), "samplingProfilerStackTraces drains");
// An idle event loop records nothing. (The drain above ran JS after taking its samples.)
jsc.samplingProfilerStackTraces();
setTimeout(() => {
    const idle = jsc.samplingProfilerStackTraces().traces.length;
    assert(idle <= 2, "idle samples: " + idle);
    // The same capture must resume when the parked JS host starts executing again.
    const until = performance.now() + 5000;
    let active;
    do {
        busy();
        active = jsc.samplingProfilerStackTraces().traces;
    } while (active.length === 0 && performance.now() < until);
    assert(active.length > 0, "no samples after idle wait");
    (jsc.profile(async (x: number) => x, 1) as Promise<any>).then((result) => {
        assert(typeof result.functions === "string", "profile awaits a promise");
        console.log("ok");
    });
}, 200);
"#;

/// The harness module of Bun's tests imports these.
const HARNESS: &str = r#"
import { heapStats } from "bun:jsc";
const stats = heapStats();
console.log(typeof stats.objectTypeCounts, stats.objectCount > 0);
"#;

/// A fresh directory holding the scripts, removed on drop.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(name: &str) -> Scratch {
    let dir = std::env::temp_dir().join(format!("x2_bun_jsc_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create the scratch directory");
    Scratch(dir)
}

fn run(script: &PathBuf, flags: &[&str], args: &[&str], dir: &PathBuf) -> (bool, String, String) {
    let output = Command::new(support::x2())
        .args(flags)
        .arg(script)
        .args(args)
        .current_dir(dir)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("TZ", "UTC")
        .output()
        .expect("run x2");
    (
        output.status.success(),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn bun_jsc_semantics() {
    let scratch = scratch("semantics");
    let script = scratch.0.join("jsc.ts");
    std::fs::write(&script, SCRIPT).expect("write the script");
    for (flags, mode) in [
        (&["--jit=off", "--baseline=off"][..], "interpreter"),
        (&["--jit=on", "--jit-hotloop=4"][..], "jit"),
    ] {
        let (success, stdout, stderr) = run(&script, flags, &[mode], &scratch.0);
        assert!(
            success && stdout.lines().last() == Some("ok"),
            "x2 {flags:?} failed\nstdout:\n{stdout}\nstderr:\n{stderr}"
        );
    }
}

#[test]
fn bun_jsc_harness_import() {
    let scratch = scratch("harness");
    let script = scratch.0.join("harness.ts");
    std::fs::write(&script, HARNESS).expect("write the script");
    let (success, stdout, stderr) = run(&script, &[], &[], &scratch.0);
    assert!(success && stdout == "object true\n", "stdout:\n{stdout}\nstderr:\n{stderr}");
}

#[test]
fn bun_jsc_sampling_report_at_exit() {
    let scratch = scratch("report");
    let script = scratch.0.join("report.ts");
    std::fs::write(
        &script,
        r#"import { startSamplingProfiler } from "bun:jsc";
startSamplingProfiler("missing/profiles", 100);
function fib(n: number): number { return n < 2 ? n : fib(n - 1) + fib(n - 2); }
const start = performance.now();
while (performance.now() - start < 50) fib(15);
console.log("done");
"#,
    )
    .expect("write the script");
    let (success, stdout, stderr) = run(&script, &[], &[], &scratch.0);
    assert!(success && stdout == "done\n", "stdout:\n{stdout}\nstderr:\n{stderr}");
    let reports: Vec<_> = std::fs::read_dir(scratch.0.join("missing/profiles"))
        .expect("the report directory exists")
        .map(|entry| std::fs::read_to_string(entry.expect("an entry").path()).expect("read the report"))
        .collect();
    assert!(reports.len() == 1 && reports[0].contains("Top functions as"), "{reports:?}");
}
