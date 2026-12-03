//! End-to-end checks that need a native harness: generated workloads and Wasm modules,
//! filesystem and cache setup, and assertions over bytecode, JIT traces and diagnostics.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

use wasm::test_builder::ModuleBuilder;
use wasm::types::{InitExpr, MemArg, Op, SimdOp, ValType};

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

/// Shared prelude (`CHECK`) and the `.js` fixtures it prefixes: plain JavaScript, so the
/// JavaScript-only parser accepts them. `check` throws with its label when a condition fails.
const CHECK: &str = r#"
function check(cond, label) {
    if (!cond) { throw new Error("check failed: " + label); }
}
"#;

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

#[test]
fn typescript_object_literal_bytecode_and_duplicate_proto_diagnostics() {
    let s = Scratch::new("object_literals");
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
fn js_spread_reference_uses_apply_bytecode() {
    let s = Scratch::new("js_reference_call");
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

#[cfg(target_arch = "aarch64")]
#[test]
fn js_numeric_loop_order_and_precise_exits() {
    let s = Scratch::new("js_numeric_loop");
    let script = s.write("numeric-loop.js", format!("{CHECK}{}", r#"
function mix(src, dst, n, m) {
    let i = 0, x = 0;
    while (i < n) {
        let v = src[i];
        dst[i] = v + 1;
        x = v * m;
        if (x < 0) dst[i] = x;
        i = i + 1;
    }
    return x;
}
let data = new Int32Array([2,-3,91,92]);
let src = data.subarray(0,3), dst = data.subarray(1);
check(mix(src,dst,src.byteLength/4,3) === 12 && data[3] === 5, "overlapping views and integral Number limit");
data[0] = 2147483646;
check(mix(data,data,1,2) === 4294967292 && data[0] === 2147483647, "mid-iteration overflow");
data[0] = -2;
check(Object.is(mix(data,data,1,0), -0) && data[0] === -1, "negative zero after store");
let calls = 0;
const other = {get 0() { calls++; return -2; }};
check(mix(other,data,1,3) === -6 && data[0] === -6 && calls === 1, "ordinary receiver");
const short = new Int32Array([2]);
check(Number.isNaN(mix(short,data,2,2)) && data[0] === 3 && data[1] === 0, "out of view");
const immutable = new Int32Array(new ArrayBuffer(4).transferToImmutable());
let raised = false;
try { mix(short, immutable, 1, 1); } catch (err) { raised = err instanceof TypeError; }
check(raised && immutable[0] === 0, "readonly store raises before writing");
const shared = new Int32Array(new SharedArrayBuffer(4));
shared[0] = 9;
check(mix(shared, shared, 1, 3) === 27 && shared[0] === 10, "shared view fallback");
data.buffer.transfer();
check(Number.isNaN(mix(data,short,1,1)) && short[0] === 0, "detached view on later entry");
console.log("numeric loop ok");
"#));
    let (out, log) = run_ok(&["--jit=off", "--baseline=always", "--jit-dump=trace"], &script);
    assert_eq!(out, "numeric loop ok\n", "{log}");
    assert!(log.lines().any(|line| line.contains("JS region mix pc ") && !line.contains("entered 0,")), "{log}");
    assert!(log.lines().any(|line| line.contains("JS region mix pc ") && !line.contains("guard 0,")), "{log}");
}

#[cfg(target_arch = "aarch64")]
#[test]
fn js_numeric_region_observes_live_method_and_length() {
    let s = Scratch::new("js_numeric_method");
    let script = s.write("method.js", format!("{CHECK}{}", r#"
function scaled(a) {
    let i = 0;
    while (i < a.length) {
        const v = a[i];
        let word;
        if (v < 0) return word;
        word = Math.imul(v, 0x9e3779b1);
        a[i] = word;
        i++;
    }
    return i;
}
const a = new Int32Array(5);
for (let n=0; n<4; n++) {
    a.fill(1);
    check(scaled(a) === 5 && a[4] === -1640531535, "signed product of unsigned constant");
}
a.fill(1); a[2] = -1;
check(scaled(a) === undefined && a[1] === -1640531535 && a[3] === 1, "undefined on early exit");
const imul = Math.imul;
let gets = 0, calls = 0;
Object.defineProperty(Math, "imul", {
    configurable: true, get() { gets++; return function () { calls++; return 7; }; }
});
a.fill(1);
check(scaled(a) === 5 && gets === 5 && calls === 5 && a[4] === 7, "method getter is not a data slot");
Object.defineProperty(Math, "imul", {configurable:true, writable:true, value:imul});
let lengths = 0;
Object.defineProperty(a, "length", {get() { lengths++; return 1; }});
a.fill(1);
check(scaled(a) === 1 && lengths === 2 && a[0] === -1640531535 && a[1] === 1, "receiver length getter");
console.log("method ok");
"#));
    let (out, log) = run_ok(&["--jit=off", "--baseline=always", "--jit-dump=trace"], &script);
    assert_eq!(out, "method ok\n", "{log}");
    assert!(log.lines().any(|l| l.contains("JS region scaled pc ") && !l.contains("entered 0,")), "{log}");
}

/// A numeric region whose bindings always fail (its array is a `Uint16Array`, not the
/// `Int32Array` a region binds) is retired: its header stops calling the binding at every
/// pass, and the loop keeps running correctly as an ordinary loop.
#[cfg(target_arch = "aarch64")]
#[test]
fn js_numeric_region_that_never_binds_is_retired() {
    let s = Scratch::new("js_region_retired");
    let script = s.write("retired.js", format!("{CHECK}{}", r#"
function sum(src, n) {
    let i = 0, x = 0;
    while (i < n) {
        x = (x + src[i]) | 0;
        i = i + 1;
    }
    return x;
}
const narrow = new Uint16Array([1, 2, 3, 4]);
let total = 0;
for (let k = 0; k < 5000; k++) total = (total + sum(narrow, 4)) | 0;
check(total === 50000, "sum over the narrow view");
console.log("retired ok");
"#));
    let (out, log) = run_ok(&["--jit=off", "--baseline=always", "--jit-dump=trace"], &script);
    assert_eq!(out, "retired ok\n", "{log}");
    let line = log.lines().find(|l| l.contains("JS region sum pc ")).unwrap_or_else(|| panic!("{log}"));
    let rejected: u64 = line
        .split("view ")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|count| count.parse().ok())
        .unwrap_or_else(|| panic!("{line}"));
    assert!(rejected < 1000, "a region that never binds keeps rejecting: {line}");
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
    assert!(listing.split("[jit] ir\n").any(|ir| ir.contains("NEWTYPED")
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
    assert!(listing.contains("NEWTYPED"), "no inline Buffer allocation:\n{listing}");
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

/// Imports `env.vec: (v128) -> ()`; exports `id: (v128) -> v128`, `call_vec()` (calls
/// `vec`), `plain() -> i32` and the immutable `v128` global `g`.
fn v128_module() -> Vec<u8> {
    let mut m = ModuleBuilder::new();
    let vec = m.import_func("env", "vec", &[ValType::V128], &[]);
    let id = m.func(&[ValType::V128], &[ValType::V128], |f| {
        f.local_get(0);
    });
    m.export_func("id", id);
    let call_vec = m.func(&[], &[], |f| {
        f.op(Op::Simd(SimdOp::V128Const([7; 16]))).call(vec);
    });
    m.export_func("call_vec", call_vec);
    let plain = m.func(&[], &[I32], |f| {
        f.i32_const(7);
    });
    m.export_func("plain", plain);
    let g = m.global(ValType::V128, false, InitExpr::V128Const([1; 16]));
    m.export_global("g", g);
    m.build()
}

/// Imports the immutable `v128` global `env.g`; exports `ok() -> i32`.
fn v128_global_import_module() -> Vec<u8> {
    let mut m = ModuleBuilder::new();
    m.import_global("env", "g", ValType::V128, false);
    let ok = m.func(&[], &[I32], |f| {
        f.i32_const(1);
    });
    m.export_func("ok", ok);
    m.build()
}

const V128_JS: &str = r#"
function throwsType(fn, label) {
    try { fn(); } catch (e) { check(e instanceof TypeError, label + ": " + e); return; }
    throw new Error(label + " did not throw");
}
check(WebAssembly.validate(V128_BYTES), "validate a SIMD module");
let called = false;
const ex = new WebAssembly.Instance(new WebAssembly.Module(V128_BYTES), { env: { vec: () => { called = true; } } }).exports;
check(ex.plain() === 7, "plain export");
throwsType(() => ex.id(0), "export with a v128 signature");
throwsType(() => ex.call_vec(), "JS import with a v128 signature");
check(!called, "the JS import never ran");
throwsType(() => ex.g.value, "v128 global get");
throwsType(() => ex.g.valueOf(), "v128 global valueOf");
throwsType(() => { ex.g.value = 1; }, "v128 global set");
throwsType(() => new WebAssembly.Global({ value: "v128" }), "v128 Global from JS");
throwsType(() => new WebAssembly.Global({ value: "v128", mutable: true }, 0), "v128 Global from JS with a value");
const importer = new WebAssembly.Module(IMPORTER_BYTES);
try {
    new WebAssembly.Instance(importer, { env: { g: 1 } });
    throw new Error("a Number for a v128 global import linked");
} catch (e) {
    check(e instanceof WebAssembly.LinkError, "Number for a v128 global import: " + e);
}
check(new WebAssembly.Instance(importer, { env: { g: ex.g } }).exports.ok() === 1, "exported v128 global as an import");
WebAssembly.compile(V128_BYTES).then((m) => console.log("v128 ok", m instanceof WebAssembly.Module));
"#;

#[test]
fn javascript_webassembly_keeps_v128_out_of_js() {
    let s = Scratch::new("js_wasm_v128");
    let script = s.write(
        "v128.js",
        format!(
            "{CHECK}const V128_BYTES = new Uint8Array({:?});\nconst IMPORTER_BYTES = new Uint8Array({:?});\n{V128_JS}",
            v128_module(),
            v128_global_import_module(),
        ),
    );
    let (stdout, _) = run_ok(&[], &script);
    assert_eq!(stdout, "v128 ok true\n");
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

/// Node's ciphers over libcrypto: an AES-GCM seal/open with the tag appended (the tampered
/// copy must not open), AES-CBC with and without padding (test-crypto-padding.js's vectors),
/// and an unknown cipher name. Expected output is Node 26's.
#[test]
fn node_crypto_ciphers_match_node() {
    let s = Scratch::new("cjs_cipher");
    let script = s.write(
        "cipher.js",
        r#"const crypto = require("crypto");
const okm = Buffer.from(crypto.hkdfSync("sha256", Buffer.alloc(32, 7), Buffer.from("salt"), Buffer.from("info"), 44));
const key = okm.subarray(0, 32), nonce = okm.subarray(32);
const c = crypto.createCipheriv("aes-256-gcm", key, nonce);
const sealed = Buffer.concat([c.update("secret", "utf8"), c.final(), c.getAuthTag()]);
console.log(sealed.toString("hex"));
const open = (bytes) => {
  const d = crypto.createDecipheriv("aes-256-gcm", key, nonce);
  d.setAuthTag(bytes.subarray(bytes.length - 16));
  return Buffer.concat([d.update(bytes.subarray(0, bytes.length - 16)), d.final()]).toString("utf8");
};
console.log(open(sealed));
const tampered = Buffer.from(sealed); tampered[0] ^= 1;
try { open(tampered); console.log("opened"); } catch (e) { console.log(/unable to authenticate|bad decrypt/.test(e.message)); }
const enc = (pad, text) => {
  const e = crypto.createCipheriv("aes-128-cbc", "S3c.r.e.t.K.e.Y!", "blahFizz2011Buzz");
  e.setAutoPadding(pad);
  return e.update(text, "ascii", "hex") + e.final("hex");
};
console.log(enc(true, "Hello node world!"));
console.log(enc(false, "Hello node world!AbC09876dDeFgHi"));
try { enc(false, "Hello node world!"); } catch (e) { console.log(/wrong final block length|not multiple of block length/i.test(e.message)); }
try { crypto.createCipheriv("aes-127", Buffer.alloc(16), null); } catch (e) { console.log(e.code, e.message); }
"#,
    );
    for flags in JS_TIERS {
        let (stdout, _) = run_ok(flags, &script);
        assert_eq!(
            stdout,
            "ee24c7285ea0c191ee313c670e1cadccc65c903cfa94\nsecret\ntrue\n\
             7f57859550d4d2fdb9806da2a750461a9fe77253cd1cbd4b07beee4e070d561f\n\
             7f57859550d4d2fdb9806da2a750461ab46e71b3d78ebe2d9684dfc87f7575b9\ntrue\n\
             ERR_CRYPTO_UNKNOWN_CIPHER Unknown cipher\n",
            "{flags:?}"
        );
    }
}
