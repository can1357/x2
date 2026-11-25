//! JavaScript promises, async functions, microtasks, timers and top-level await through the
//! `x2` binary, and their interplay with Python's `asyncio` in both directions: the job
//! order the specification and Node fix, unhandled-rejection exits, the `internal:loop`
//! host hooks, Python awaitables adopted once by JS, `import()` of modules with a pending
//! top-level await, hot native method calls on async generators and collections, and Python's
//! own async types left unchanged.

mod support;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

/// Distinguishes scratch directories of tests running in parallel in one process.
static COUNTER: AtomicUsize = AtomicUsize::new(0);

/// A fresh directory for one test's files, removed on drop.
struct Scratch {
    dir: PathBuf,
}

impl Scratch {
    fn new(name: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("x2_js_async_{name}_{}_{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create the scratch directory");
        Self { dir }
    }

    /// Writes `contents` to `name` inside the directory and returns its path.
    fn write(&self, name: &str, contents: &str) -> PathBuf {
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

/// Runs `x2 <flags> <script>` with deterministic hashing, inside the script's directory.
fn run(flags: &[&str], script: &Path) -> Output {
    Command::new(support::x2())
        .args(flags)
        .arg(script)
        .current_dir(script.parent().expect("script directory"))
        .env("PYTHONHASHSEED", "0")
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()
        .expect("run x2")
}

/// Runs `script` and checks its exit code and standard output.
fn expect(flags: &[&str], script: &Path, code: i32, stdout: &str) -> String {
    let output = run(flags, script);
    let out = String::from_utf8_lossy(&output.stdout);
    let err = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_eq!(
        (output.status.code(), &*out),
        (Some(code), stdout),
        "x2 {flags:?} {}\nstderr:\n{err}",
        script.display()
    );
    err
}

/// Async context belongs to the subscriber, even for concurrent awaits and several
/// reactions on the same pending promise. The oracle is Bun 1.4.4's `node:async_hooks`.
#[test]
fn async_hooks_context_matches_bun() {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/node_async_hooks.ts");
    let expected = concat!(
        "throw inner outer kept\n",
        "resource outer,scope,true fn:arg:outer 0 17 root request\n",
        "tasks A/A/A/A/A/A/A/A/A B/B/B/B/B/B/B/B/B root C root\n",
        "disable old true\nsame new\n",
        "hooks 2:TickObject:0:41:tick 42:tick 0 0 26\n",
    );
    let err = expect(&[], &script, 0, expected);
    assert!(err.is_empty(), "{err}");
}

/// Compare missing send values, exhausted iterator results, and observable await
/// ordering with Node. Exercise both the cold and hot paths at the same sites.
#[test]
fn generator_iteration_and_await_match_node() {
    let dir = Scratch::new("generator_resume");
    let script = dir.write("main.js", r#"
function* values() {
    for (let i = 0; i < 500; i++) {
        const sent = yield i;
        if (sent !== undefined) throw Error("wrong implicit send");
    }
}
function* empty() {}
let total = 0;
for (const value of values()) total += value;
const g = values();
for (let i = 0; i < 500; i++) total += g.next().value;
const end = g.next();
const [a, b] = empty();
console.log(total, end.done, end.value === undefined, a === undefined, b === undefined);
async function* pieces() {
    yield 1;
    yield {then(resolve) { resolve(2); }};
    yield* [3];
    try { yield Promise.reject("bad"); } catch (e) { yield e; }
}
const events = [];
const iter = pieces();
const first = iter.next().then(x => events.push(x.value));
queueMicrotask(() => events.push("tick"));
first.then(async () => {
    for await (const x of iter) events.push(x);
    console.log(events.join(","));
});
"#);
    let expected = "249500 true true true true\ntick,1,2,3,bad\n";
    match Command::new("node").arg(&script).output() {
        Ok(node) => {
            assert!(node.status.success(), "{}", String::from_utf8_lossy(&node.stderr));
            assert_eq!(node.stdout, expected.as_bytes());
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => panic!("run node: {error}"),
    }
    let python = dir.write("main.py", r#"
def values():
    for i in range(500):
        sent = yield i
        assert sent is None
it = values()
print(sum(it), next(it, None) is None)
"#);
    for flags in [["--jit=off", "--baseline=off"], ["--jit=on", "--baseline=off"], ["--jit=on", "--baseline=on"]] {
        expect(&flags, &script, 0, expected);
        expect(&flags, &python, 0, "124750 True\n");
    }
}

/// A primitive yield cannot skip its await if the first job is already queued:
/// the second job it enqueues must still run before the consumer sees the item.
#[test]
fn async_generator_yield_waits_for_queued_jobs() {
    let dir = Scratch::new("async_generator_jobs");
    let body = r#"
function queueJobs() {
    queueMicrotask(() => {
        console.log("first job");
        queueMicrotask(() => console.log("second job"));
    });
}
async function* stream() {
    if (mode !== "before yield") await 0;
    if (mode !== "queued by job") queueJobs();
    yield 1;
}
async function consume() {
    if (mode === "queued by job") queueMicrotask(queueJobs);
    for await (const value of stream()) console.log("item", value);
}
consume();
"#;
    for mode in ["before yield", "after await", "queued by job"] {
        let script = dir.write(&format!("{mode}.js"), &format!("const mode = {mode:?};\n{body}"));
        let expected = "first job\nsecond job\nitem 1\n";
        expect(&["--jit=off", "--baseline=off"], &script, 0, expected);
        expect(&["--jit=on", "--baseline=on"], &script, 0, expected);
    }
}

/// Reuse an explicit-next handoff site, then switch to a shadowing method and
/// back. A posted job midway through the producer must precede its consumer.
#[test]
fn projected_next_rechecks_own_method_and_delivery_queue() {
    let dir = Scratch::new("projected_next_guards");
    let script = dir.write("main.js", r#"
const order = [];
async function* source() {
    for (let i = 0; i < 100; i++) {
        if (i === 40) queueMicrotask(() => order.push("queued"));
        yield i;
    }
}
async function* relay(it) {
    for (let i = 0; i < 101; i++) {
        if (i === 64) it.next = async () => ({value: 500, done: false});
        if (i === 65) delete it.next;
        const n = (await it.next()).value;
        if (n === 40) order.push("delivered");
        yield n;
    }
}
async function run() {
    let sum = 0;
    for await (const n of relay(source())) sum += n;
    console.log(sum, order.join(","));
}
run();
"#);
    for flags in [&["--jit=off", "--baseline=off"][..], &["--baseline=always"][..]] {
        expect(flags, &script, 0, "5450 queued,delivered\n");
    }
}

// Explicit `.then` calls observe the patch; primitive yields must not call it.
#[test]
fn async_generator_yield_with_patched_promise_prototype() {
    let dir = Scratch::new("async_generator_promise_prototype");
    let script = dir.write(
        "main.js",
        r#"
const proto = Promise.prototype;
const builtin = Object.getOwnPropertyDescriptor(proto, "then");
function patched(label) {
    return function (fulfilled, rejected) {
        console.log(label);
        return builtin.value.call(this, fulfilled, rejected);
    };
}
async function* source() {
    await 0;
    yield 1;
    yield 2;
}
async function run(label) {
    for await (const n of source()) {
        console.log(label, n);
        if (label === "between iterations" && n === 1) proto.then = patched("between then");
    }
    await new Promise(resolve => Promise.resolve().then(resolve));
}
async function main() {
    class SubPromise extends Promise {}
    SubPromise.prototype.then = patched("subclass then");
    for (const label of ["same shape", "new shape", "accessor", "subclass", "between iterations"]) {
        if (label === "same shape" || label === "new shape") proto.then = patched(label + " then");
        if (label === "new shape") proto.extra = true;
        if (label === "accessor") {
            delete proto.then;
            Object.defineProperty(proto, "then", {
                configurable: true,
                get() { console.log("then getter"); return patched("accessor then"); }
            });
        }
        await run(label);
        delete proto.extra;
        Object.defineProperty(proto, "then", builtin);
    }
}
main();
"#,
    );
    let expected = concat!(
        "same shape 1\nsame shape 2\nsame shape then\n",
        "new shape 1\nnew shape 2\nnew shape then\n",
        "accessor 1\naccessor 2\nthen getter\naccessor then\n",
        "subclass 1\nsubclass 2\n",
        "between iterations 1\nbetween iterations 2\nbetween then\n",
    );
    expect(&["--jit=off", "--baseline=off"], &script, 0, expected);
    expect(&["--jit=on", "--baseline=on"], &script, 0, expected);
}

/// T1–T3: an async function runs eagerly up to its first `await`; every promise job runs in
/// one checkpoint before any timer; thenable adoption takes V8's extra ticks.
#[test]
fn promise_jobs_run_in_specification_order() {
    let s = Scratch::new("order");
    let main = s.write(
        "main.ts",
        r#"
const out: string[] = [];
async function f() { out.push("1"); await null; out.push("3"); }
f(); out.push("2");
const asyncArrow = async (x: number) => x;
console.log(typeof asyncArrow(1).then === "function");
setTimeout(() => { out.push("t"); console.log(out.join(" ")); }, 0);
Promise.resolve().then(() => out.push("a")).then(() => out.push("b"));
queueMicrotask(() => out.push("m"));

const ticks: string[] = [];
const p = Promise.resolve();
new Promise<void>(r => r(p)).then(() => ticks.push("newP"));
p.then(() => ticks.push("c1")).then(() => ticks.push("c2")).then(() => ticks.push("c3")).then(() => ticks.push("c4"));
(async () => p)().then(() => ticks.push("asyncRet"));
Promise.resolve(p).then(() => ticks.push("resolveP"));
setTimeout(() => console.log(ticks.join(" ")), 1);
"#,
    );
    for flags in [&["--jit=off", "--baseline=off"][..], &["--jit=on", "--jit-hotloop=4"][..]] {
        expect(flags, &main, 0, "true\n1 2 3 a m b t\nc1 resolveP c2 newP c3 asyncRet c4\n");
    }
}

/// T4, T5: rejections keep the thrown value's identity across `await`; the combinators,
/// `withResolvers`, `finally` and `try` follow the specification.
#[test]
fn promise_rejections_and_combinators() {
    let s = Scratch::new("combinators");
    let main = s.write(
        "main.ts",
        r#"
const err = new Error("x");
try { await Promise.reject(5); } catch (e) { console.log(e === 5); }
try { await (async () => { throw err; })(); } catch (e) { console.log(e === err); }
console.log(JSON.stringify(await Promise.all([1, Promise.resolve(2), new Promise(r => setTimeout(() => r(3), 1))])));
console.log(JSON.stringify(await Promise.all([])));
console.log(JSON.stringify(await Promise.allSettled([1, Promise.reject("no")])));
console.log(await Promise.race([new Promise(r => setTimeout(() => r("slow"), 20)), "fast"]));
console.log(await Promise.any([Promise.reject(1), Promise.resolve(2)]));
try { await Promise.any([]); } catch (e: any) { console.log(e instanceof AggregateError, e.errors.length, e.message); }
const { promise, resolve } = Promise.withResolvers<number>();
resolve(9);
console.log(await promise, await Promise.resolve(4).finally(() => 99), await Promise.try(() => 11));
try { await Promise.reject(7).finally(() => {}); } catch (e) { console.log("finally passes", e); }
console.log(Object.prototype.toString.call(promise));
"#,
    );
    expect(
        &[],
        &main,
        0,
        "true\ntrue\n[1,2,3]\n[]\n\
         [{\"status\":\"fulfilled\",\"value\":1},{\"status\":\"rejected\",\"reason\":\"no\"}]\n\
         fast\n2\ntrue 0 All promises were rejected\n9 4 11\nfinally passes 7\n\
         [object Promise]\n",
    );
}

/// T6: a rejection still unhandled at the end of its checkpoint ends a TypeScript program
/// with exit code 1; one handled later in the same turn is not reported.
#[test]
fn unhandled_rejection_exits_with_code_one() {
    let s = Scratch::new("unhandled");
    let failing = s.write(
        "failing.ts",
        "Promise.reject(new Error(\"boom\"));\nsetTimeout(() => console.log(\"never\"), 50);\nconsole.log(\"sync end\");\n",
    );
    let err = expect(&[], &failing, 1, "sync end\n");
    assert!(err.contains("Uncaught (in promise) Error: boom"), "{err}");
    let handled = s.write(
        "handled.ts",
        r#"
const p = Promise.reject(new Error("late"));
p.catch(() => console.log("handled in the same turn"));
const q = Promise.reject(2);
Promise.resolve().then(() => q.catch(() => console.log("handled by a later job")));
"#,
    );
    let err = expect(&[], &handled, 0, "handled in the same turn\nhandled by a later job\n");
    assert!(err.is_empty(), "{err}");
}

/// A plugin whose asynchronous `onLoad` rejects while a synchronous `import()` waits: the
/// waiter already observes that promise, so the rejection must reach the `import()` (Bun's
/// `ResolveMessage`) and not be reported as an unhandled rejection by the checkpoint inside
/// the wait. The nested loader resolves only after the event loop turns, which is what makes
/// that checkpoint run while the promise is still pending.
#[test]
fn plugin_onload_rejection_rejects_the_import() {
    let s = Scratch::new("plugin_onload_rejection");
    s.write("mid.ts", "import { x } from \"@x2-missing-plugin-dep\";\nexport const m = x && x.k;\n");
    s.write("entry.ts", "import \"./mid.ts?mtime=1\";\nexport const e = 1;\n");
    let main = s.write(
        "main.ts",
        r#"
import { readFileSync } from "node:fs";
const dir = import.meta.dir;
const slow = (p: string) =>
	(async () => {
		await new Promise(resolve => setTimeout(resolve, 1));
		return { contents: readFileSync(p, "utf8"), loader: "ts" };
	})();
Bun.plugin({
	name: "slow-onload",
	setup(build) {
		build.onLoad({ filter: /entry\.ts(?:\?mtime=\d+)?$/ }, () => slow(dir + "/entry.ts"));
		build.onLoad({ filter: /mid\.ts(?:\?mtime=\d+)?$/ }, () => slow(dir + "/mid.ts"));
	},
});
try {
	await import(dir + "/entry.ts?mtime=1");
	console.log("RESOLVED");
} catch (e) {
	console.log("CAUGHT", (e as Error).name);
}
setTimeout(() => console.log("ALIVE"), 20);
"#,
    );
    let err = expect(&[], &main, 0, "CAUGHT ResolveMessage\nALIVE\n");
    assert!(err.is_empty(), "{err}");
}

/// `internal:loop` hooks, `nextTick` before promise jobs, intervals, `unref`, numeric
/// `clearTimeout`, `onIdle`, `setExitCode`, and the timer handles' `Symbol.toPrimitive` and
/// `Symbol.dispose`.
#[test]
fn internal_loop_hooks_and_timer_handles() {
    let s = Scratch::new("loop");
    let main = s.write(
        "main.ts",
        r#"
import * as loop from "internal:loop";
loop.setUnhandledRejectionHandler((reason: any) => { console.log("handler", reason); return true; });
Promise.reject(3);
loop.setUncaughtHandler((e: any) => { console.log("uncaught", e.message); });
setTimeout(() => { throw new Error("timer err"); }, 1);
queueMicrotask(() => { throw new Error("mt err"); });
loop.nextTick((a: number) => console.log("tick", a), 5);
Promise.resolve().then(() => console.log("promise job"));
loop.onIdle(() => { console.log("idle"); });
loop.setExitCode(3);
loop.callLater(1, () => console.log("later"));
const h = setTimeout(() => console.log("never"), 1000);
h.unref();
let n = 0;
const iv = setInterval(() => { n++; if (n === 3) { clearInterval(iv); console.log("interval done"); } }, 1);
const id = setTimeout(() => console.log("cleared by id"), 2);
clearTimeout(+id);
const disposed = setTimeout(() => console.log("cleared by dispose"), 2);
(disposed as any)[Symbol.dispose]();
const immediate = setImmediate(() => console.log("cleared immediate"));
(immediate as any)[Symbol.dispose]();
console.log(typeof loop.now(), h.hasRef(), (id as any)[Symbol.toPrimitive]("number") === +id);
"#,
    );
    expect(
        &[],
        &main,
        3,
        "number false true\ntick 5\nuncaught mt err\npromise job\nhandler 3\n\
         uncaught timer err\nlater\ninterval done\nidle\n",
    );
}

/// T8, T9: Python's asyncio awaits, schedules, gathers, cancels and iterates JavaScript
/// promises and async generators; a JS rejection is raised as the same exception.
#[test]
fn python_asyncio_drives_javascript_promises() {
    let s = Scratch::new("python_host");
    s.write(
        "jsmod.ts",
        r#"
export function delay(ms: number, v: any): Promise<any> { return new Promise(r => setTimeout(() => r(v), ms)); }
export async function jsAsync(): Promise<number> { const v = await delay(10, 41); return v + 1; }
export function neverResolves(): Promise<void> { return new Promise(() => {}); }
export async function jsThrows(): Promise<void> { await null; throw new Error("js boom"); }
export async function* jsGen() { yield 1; await delay(1, 0); yield 2; }
"#,
    );
    let main = s.write(
        "main.py",
        r#"
import asyncio, inspect, time
import jsmod

async def main():
    r = await jsmod.jsAsync()
    r2 = await asyncio.create_task(jsmod.jsAsync())
    async with asyncio.TaskGroup() as tg:
        a = tg.create_task(jsmod.jsAsync())
    async def py():
        await asyncio.sleep(0.001)
        return 1
    g = await asyncio.gather(jsmod.jsAsync(), py())
    t0 = time.monotonic()
    try:
        await asyncio.wait_for(jsmod.neverResolves(), 0.05)
    except TimeoutError:
        print("timeout", time.monotonic() - t0 < 0.5)
    try:
        await jsmod.jsThrows()
    except Exception as e:
        print(type(e).__name__, e)
    xs = [x async for x in jsmod.jsGen()]
    return r, r2, a.result(), g, xs

print(asyncio.run(main()))
print(asyncio.run(jsmod.jsAsync()))
print(inspect.iscoroutinefunction(jsmod.jsAsync))
"#,
    );
    expect(
        &[],
        &main,
        0,
        "timeout True\nError js boom\n(42, 42, 42, [42, 1], [1, 2])\n42\nTrue\n",
    );
}

/// T10–T12: a TypeScript program upgrades to asyncio on first use; a Python coroutine is
/// adopted into one promise however often JS converts it (`then` twice, then `await`), with
/// or without asyncio, and runs as a real Task once asyncio is in play.
#[test]
fn typescript_adopts_python_awaitables_once() {
    let s = Scratch::new("adoption");
    s.write(
        "pyhelp.py",
        r#"
import asyncio
calls = 0
async def py_coro(v):
    global calls
    calls += 1
    await asyncio.sleep(0.001)
    return v
async def needs_task():
    async with asyncio.timeout(1):
        await asyncio.sleep(0)
        return asyncio.current_task() is not None
def make_future():
    loop = asyncio.get_running_loop()
    f = loop.create_future()
    loop.call_later(0.005, f.set_result, "fut")
    return f
def get_calls():
    return calls
"#,
    );
    s.write(
        "pyplain.py",
        "calls = 0\nasync def plain(v):\n    global calls\n    calls += 1\n    return v\ndef get_calls():\n    return calls\n",
    );
    let upgraded = s.write(
        "upgraded.ts",
        r#"
import asyncio from "asyncio";
import { py_coro, needs_task, make_future, get_calls } from "./pyhelp.py";
await asyncio.sleep(0.005);
const jsP = new Promise(r => setTimeout(() => r("js"), 2));
console.log(JSON.stringify(await asyncio.gather(py_coro(1), jsP)));
const c = py_coro(5);
const out: string[] = [];
c.then((v: any) => out.push("a" + v));
c.then((v: any) => out.push("b" + v));
out.push("await" + await c);
console.log(out.join(","), get_calls());
console.log(JSON.stringify(await Promise.all([jsP, py_coro(2), make_future()])));
console.log(await needs_task());
"#,
    );
    expect(&[], &upgraded, 0, "[1,\"js\"]\na5,b5,await5 2\n[\"js\",2,\"fut\"]\ntrue\n");
    let plain = s.write(
        "plain.ts",
        r#"
import { plain, get_calls } from "./pyplain.py";
const c = plain(5);
const out: string[] = [];
c.then((v: any) => out.push("a" + v));
c.then((v: any) => out.push("b" + v));
out.push("await" + await c);
console.log(out.join(","), get_calls());
"#,
    );
    expect(&[], &plain, 0, "a5,b5,await5 1\n");
}

/// T14: `import()` returns before the imported module's top-level await finishes and
/// settles with it, also while an asyncio loop runs (where a blocking wait is impossible); a
/// failed top-level await rejects every `import()` of the module.
#[test]
fn dynamic_import_awaits_top_level_await_without_blocking() {
    let s = Scratch::new("dynamic_import");
    s.write(
        "slow.ts",
        r#"
const log: string[] = (globalThis as any).log ??= [];
log.push("slow start");
export let done = false;
await new Promise(r => setTimeout(r, 5));
done = true;
log.push("slow end");
"#,
    );
    s.write("bad.ts", "await null;\nthrow new Error(\"tla failed\");\n");
    let main = s.write(
        "main.ts",
        r#"
const log: string[] = (globalThis as any).log ??= [];
log.push("before");
const p = import("./slow.ts");
log.push("after import()");
const m = await p;
log.push("done " + m.done);
console.log(log.join(","));
for (let i = 0; i < 2; i++) {
    try { await import("./bad.ts"); } catch (e: any) { console.log("rejected", e.message); }
}
"#,
    );
    let err = expect(
        &[],
        &main,
        0,
        "before,slow start,after import(),slow end,done true\nrejected tla failed\nrejected tla failed\n",
    );
    assert!(err.is_empty(), "{err}");
    s.write(
        "loader.ts",
        "export async function load(): Promise<boolean> { const m = await import(\"./slow.ts\"); return m.done; }\n",
    );
    let python = s.write(
        "main.py",
        "import asyncio, loader\n\nasync def main():\n    return await loader.load()\n\nprint(asyncio.run(main()))\n",
    );
    expect(&[], &python, 0, "True\n");
}

/// T13: calls of async arrows and async generator functions in traced loops still give
/// promises and wrappers.
#[test]
fn jitted_loops_call_async_functions() {
    let s = Scratch::new("jit");
    let main = s.write(
        "main.ts",
        r#"
const asyncArrow = async (i: number) => i * 2;
let promises = 0;
for (let i = 0; i < 100000; i++) { if (asyncArrow(i) instanceof Promise) promises++; }
async function* gen(n: number) { yield n; }
let generators = 0;
for (let i = 0; i < 20000; i++) { if (typeof gen(i).next === "function") generators++; }
let sum = 0;
for (let i = 0; i < 20000; i++) sum += await asyncArrow(i);
console.log(promises, generators, sum);
"#,
    );
    expect(&["--jit=on", "--jit-hotloop=4"], &main, 0, "100000 20000 399980000\n");
}

#[test]
fn eager_async_calls_check_the_queue_after_the_body() {
    let scratch = Scratch::new("eager_call");
    let script = scratch.write("eager.js", r#"
let log = [];
async function child(i) {
    if (i === 100) queueMicrotask(() => log.push("queued"));
    if (i === 101) throw "bad";
    if (i === 102) return {then(resolve) { log.push("adopt"); resolve(17); }};
    if (i === 103) { await 0; log.push("child"); }
    return i;
}
async function loop() {
    for (let i = 0; i < 110; i++) {
        try {
            const v = await child(i);
            if (i >= 100 && i <= 103) log.push(v);
        } catch (e) { log.push(e); }
    }
}
await loop();
console.log(log.join(","));
"#);
    for flags in [&["--jit=on", "--jit-hotloop=4", "--gc-verify"][..], &["--jit=off", "--baseline=off"][..]] {
        expect(flags, &script, 0, "queued,100,bad,adopt,17,child,103\n");
    }
}

/// Native methods of JS runtime objects at hot sites: async generator `next`/`return`/`throw`
/// (the typed entries in traces and baseline code, with and without an argument, rejecting
/// bodies included), a call site whose receiver is sometimes a class with its own `next`, and
/// a `Map` site that later sees a subclass overriding `get`, all as Node gives them.
#[test]
fn hot_native_method_calls_match_node() {
    let dir = Scratch::new("native_methods");
    let script = dir.write("main.js", r#"
async function* count(n) { for (let i = 0; i < n; i++) yield i; }
async function* boom() { throw new Error("boom"); }
const pending = [];
for (let i = 0; i < 3000; i++) {
    const g = count(3);
    pending.push(g.next());
    pending.push(g.return(7));
    pending.push(count(2).return());
    pending.push(boom().next());
    pending.push(count(1).throw());
}
class Own { next() { return "own"; } }
let own = 0;
for (let i = 0; i < 3000; i++) {
    const g = i % 1000 === 999 ? new Own() : count(1);
    if (g.next() === "own") own++;
}
class Five extends Map { get(key) { return 5; } }
const maps = [new Map([[1, 2]]), new Five([[1, 2]])];
let found = 0;
for (let i = 0; i < 3000; i++) {
    const m = maps[i >= 2000 ? i & 1 : 0];
    if (m.has(1) && m.get(1) === 2) found++;
}
Promise.allSettled(pending).then(all => {
    const tally = {};
    for (const r of all) {
        const key = r.status === "fulfilled" ? `${r.value.value}/${r.value.done}` : `rejected:${r.reason && r.reason.message}`;
        tally[key] = (tally[key] || 0) + 1;
    }
    console.log(JSON.stringify(tally), own, found);
});
"#);
    let expected = "{\"0/false\":3000,\"7/true\":3000,\"undefined/true\":3000,\"rejected:boom\":3000,\"rejected:undefined\":3000} 3 2500\n";
    match Command::new("node").arg(&script).output() {
        Ok(node) => {
            assert!(node.status.success(), "{}", String::from_utf8_lossy(&node.stderr));
            assert_eq!(node.stdout, expected.as_bytes());
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => panic!("run node: {error}"),
    }
    for flags in [
        &["--jit=off", "--baseline=off"][..],
        &["--jit=on", "--baseline=off", "--jit-hotloop=4"][..],
        &["--baseline=always"][..],
    ] {
        expect(flags, &script, 0, expected);
    }
}

/// T15: running async TypeScript changes nothing Python can observe of its own async types,
/// `builtins` or the "never awaited" warning.
#[test]
fn python_async_types_are_unchanged() {
    let s = Scratch::new("poison");
    s.write(
        "jsmod.ts",
        "export async function jsAsync(): Promise<number> { await null; return 42; }\n\
         export async function* jsGen() { yield 1; yield 2; }\n",
    );
    let main = s.write(
        "main.py",
        r#"
import asyncio, builtins, gc, inspect, types, warnings

def snapshot():
    return (dir(types.CoroutineType), dir(types.AsyncGeneratorType), dir(types.GeneratorType),
            dir(asyncio.Future), sorted(vars(builtins)))

before = snapshot()
import jsmod

async def drive():
    return await jsmod.jsAsync(), [x async for x in jsmod.jsGen()]

print(asyncio.run(drive()))
print(before == snapshot(), hasattr(builtins, "Promise"))
try:
    asyncio.get_running_loop()
except RuntimeError as e:
    print(e)

async def c():
    pass

co = c()
print(inspect.iscoroutine(co))
with warnings.catch_warnings(record=True) as caught:
    warnings.simplefilter("always")
    del co
    gc.collect()
print([str(w.message) for w in caught])
"#,
    );
    expect(
        &[],
        &main,
        0,
        "(42, [1, 2])\nTrue False\nno running event loop\nTrue\n[\"coroutine 'c' was never awaited\"]\n",
    );
}

/// T14, static imports: a module with a top-level await awaits a dependency's pending
/// top-level await instead of blocking on it, so it also loads while an asyncio loop runs; a
/// failed dependency rejects the importer's evaluation; a synchronous module importing a
/// cached module whose top-level await an `import()` left pending waits for it.
#[test]
fn static_imports_await_pending_top_level_await() {
    let s = Scratch::new("static_tla");
    s.write(
        "dep.ts",
        r#"
const log: string[] = (globalThis as any).log ??= [];
log.push("dep start");
await new Promise(r => setTimeout(r, 5));
log.push("dep end");
export const value = 1;
"#,
    );
    s.write(
        "mid.ts",
        r#"
import { value } from "./dep.ts";
const log: string[] = (globalThis as any).log ??= [];
log.push("mid " + value);
await null;
export const next = value + 1;
"#,
    );
    s.write("bad.ts", "await null;\nthrow new Error(\"dep failed\");\n");
    s.write("uses_bad.ts", "import \"./bad.ts\";\nawait null;\nexport const unreachable = 1;\n");
    s.write(
        "slow.ts",
        "export let done = false;\nawait new Promise(r => setTimeout(r, 5));\ndone = true;\n",
    );
    s.write("sync_user.ts", "import { done } from \"./slow.ts\";\nexport const seen = done;\n");
    let main = s.write(
        "main.ts",
        r#"
import { next } from "./mid.ts";
const log: string[] = (globalThis as any).log;
log.push("main " + next);
console.log(log.join(","));
try { await import("./uses_bad.ts"); } catch (e: any) { console.log("rejected", e.message); }
const pending = import("./slow.ts");
const user = await import("./sync_user.ts");
console.log("sync importer saw", user.seen, (await pending).done);
"#,
    );
    let err = expect(
        &[],
        &main,
        0,
        "dep start,dep end,mid 1,main 2\nrejected dep failed\nsync importer saw true true\n",
    );
    assert!(err.is_empty(), "{err}");
    s.write(
        "loader.ts",
        "export async function load(): Promise<number> { const m = await import(\"./mid.ts\"); return m.next; }\n",
    );
    let python = s.write(
        "main.py",
        "import asyncio, loader\n\nasync def main():\n    return await loader.load()\n\nprint(asyncio.run(main()))\n",
    );
    expect(&[], &python, 0, "2\n");
}
