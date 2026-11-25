//! `Array.prototype.sort`/`toSorted` on the shared timsort and the array builtins' classified
//! callbacks (ADR 0191): node's comparator calls and permutations (V8's timsort, even for
//! comparators answering `NaN`), adaptivity (`n - 1` calls on sorted input), `undefined` and
//! holes, a throwing comparator, explicit collections from inside a comparator, the inline
//! `return x OP y` bodies with their fallbacks, and typed arrays. Every expected value was
//! printed by node v26. The script runs with the interpreter alone, with the tracing JIT and
//! under `--gc-verify`, and prints `ok`.

mod support;

use std::path::PathBuf;
use std::process::Command;

const SCRIPT: &str = r#"
import { collect } from "py:gc";

function check(actual, expected, label) {
    if (actual !== expected) throw new Error(label + ": " + actual + " !== " + expected);
}

function counted(array, compare) {
    let calls = 0;
    array.sort((a, b) => { calls++; return compare(a, b); });
    return calls;
}

// V8's comparator calls, in order.
const log = [];
[5, 1, 4, 2, 3, 9, 8, 7, 6, 0, 11, 10].sort((a, b) => { log.push(a + ":" + b); return a - b; });
check(log.join(" "), "1:5 4:1 4:5 4:1 2:4 2:1 3:4 3:2 9:3 9:5 8:4 8:9 8:5 7:4 7:8 7:5 6:5 6:8 6:7 0:5 0:3 0:2 0:1 11:5 11:8 11:9 10:5 10:8 10:11 10:9", "call order");
const up = Array.from({ length: 1000 }, (_, i) => i);
check(counted(up.slice(), (a, b) => a - b), 999, "sorted input");
check(counted(up.slice().reverse(), (a, b) => a - b), 999, "reversed input");
const scattered = [];
for (let i = 0; i < 1000; i++) scattered.push((i * 7919) % 10007);
check(counted(scattered.slice(), (a, b) => a - b), 8629, "scattered input");

// Inconsistent comparators get node's permutation.
check(["10", "9", "1", "x"].sort((a, b) => a - b).join(), "1,9,10,x", "NaN for some pairs");
check([3, NaN, -0, 0, Infinity, -Infinity, 2.5, -1, 1e300, -1e300].sort((a, b) => a - b).map(String).join(),
    "3,NaN,-Infinity,-1e+300,-1,0,0,2.5,1e+300,Infinity", "NaN elements");
check([3, 1, 2].sort((a, b) => a < b).join(), "3,1,2", "boolean answers");
check([3, 1, 2].sort(() => NaN).join(), "3,1,2", "always NaN");

// Stability, descending order, comparators that are not one operation.
const records = [];
for (let i = 0; i < 300; i++) records.push({ k: (i * 37) % 7, i });
const byKey = records.slice().sort((a, b) => a.k - b.k);
check(byKey.every((r, i) => i === 0 || byKey[i - 1].k < r.k || (byKey[i - 1].k === r.k && byKey[i - 1].i < r.i)), true, "stable");
const projected = (a, b) => a.k - b.k;
const observed = [];
const observedKey = v => ({ get k() { observed.push(v); return v; } });
for (let i = 0; i < 8; i++) [{k: 2}, {k: 1}].sort(projected);
const exotic = [observedKey(3), Object.create(observedKey(1)),
    new Proxy({k: 2}, {get(o, k) { observed.push(o.k); return o[k]; }})];
let calls = 0;
const reference = exotic.slice().sort((a, b) => { calls++; return a.k - b.k; });
const expectedReads = observed.splice(0).join();
exotic.sort(projected);
check(observed.join(), expectedReads, "projected getter/proxy comparison order");
check(exotic.every((v, i) => v === reference[i]), true, "projected exotic result");
check([{k:"3"}, {k:"1"}, {k:"2"}].sort(projected).map(o => o.k).join(), "1,2,3", "projected coercion");
check([{k:NaN}, {k:2}, {k:1}].sort(projected).map(o => o.k).join(), "NaN,1,2", "projected NaN");
const shrinking = [3, 2, 1, 0];
shrinking.sort((a, b) => { shrinking.length = 0; return a - b; });
check(shrinking.join(), "0,1,2,3", "writeback after truncation");
const growing = [3, 2, 1, 0];
growing.sort((a, b) => { growing[5] = 99; return a - b; });
check(growing.join(), "0,1,2,3,,99", "writeback preserves appended indices");
check([5, 1, 4, 2, 3].sort((a, b) => b - a).join(), "5,4,3,2,1", "descending");
check([3, 1, 2].sort(function (a, b) { return this.s * (a - b); }.bind({ s: -1 })).join(), "3,2,1", "bound");
check([3, 1, 2].sort(new Proxy((a, b) => a - b, {})).join(), "1,2,3", "proxy");
check([3, 1, 2].sort((a, b = 0) => a - b).join(), "1,2,3", "default parameter");
check([3, 1, 2].sort((a, b) => ({ valueOf() { return a - b; } })).join(), "1,2,3", "object answers");
const boxes = [3, 1, 2].map(v => ({ v, valueOf() { return this.v; } }));
check(boxes.sort((a, b) => a - b).map(o => o.v).join(), "1,2,3", "valueOf operands");

// The default order, undefined and holes.
const mixed = [3, undefined, , 1, "10", 2, , undefined, null, "b", "a"];
check(mixed.slice().sort().map(String).join(), "1,10,2,3,a,b,null,undefined,undefined,,", "default order");
const holes = [3, , undefined, 1];
holes.sort((a, b) => a - b);
check([0 in holes, 1 in holes, 2 in holes, 3 in holes].join(), "true,true,true,false", "holes after undefined");
check(String(holes[2]), "undefined", "undefined after the values");
check([3, , 1].toSorted().map(String).join(), "1,3,undefined", "toSorted reads holes");
const original = [3, 1, 2];
check(original.toSorted((a, b) => b - a).join() + "/" + original.join(), "3,2,1/3,1,2", "toSorted copies");
check([{ toString() { return "b"; } }, { toString() { return "a"; } }, "c"].sort().map(String).join(), "a,b,c", "toString keys");

// A throwing comparator leaves the array as it was.
const thrown = [3, 1, 2];
try {
    thrown.sort((a, b) => { if (a === 1 || b === 1) throw new RangeError("boom"); return a - b; });
    throw new Error("no exception");
} catch (error) {
    check(error instanceof RangeError, true, "comparator exception");
}
check(thrown.join(), "3,1,2", "unchanged after an exception");

// The traced native call still enters JS and observes exceptions and reentrant sorting.
let throwNow = false;
const callback = (a, b) => {
    if (throwNow) throw new RangeError("late");
    return [a - b].toSorted((x, y) => x - y)[0];
};
for (let i = 0; i < 100; i++) {
    throwNow = i === 99;
    const input = [3, 1, 2];
    try {
        input.sort(callback);
        check(throwNow, false, "hot comparator did not throw");
        check(input.join(), "1,2,3", "hot comparator");
    } catch (error) {
        check(throwNow && error instanceof RangeError, true, "hot comparator exception");
        check(input.join(), "3,1,2", "unchanged after hot exception");
    }
}

// Collections from inside the comparator keep every element.
const objects = [];
for (let i = 0; i < 2000; i++) objects.push({ v: (i * 7919) % 10007, pad: [i] });
let compared = 0;
objects.sort((a, b) => { if (++compared % 500 === 0) collect(); return a.v - b.v; });
check(objects.every((o, i) => i === 0 || objects[i - 1].v <= o.v) && objects[1999].pad.length === 1, true, "collected while sorting");

// reduce: inline bodies, their fallbacks, four arguments.
check([1, 2, 3, 4].reduce((a, b) => a + b), 10, "reduce sum");
check(["a", "b", "c"].reduce((a, b) => a + b), "abc", "reduce strings");
check([1, 2, 3].reduceRight((a, b) => a - b), 0, "reduceRight");
check([1, 2, 3].reduce((acc, v, i, arr) => acc + v * i + arr.length, 0), 17, "reduce arguments");
check([2 ** 46, 2 ** 46, 2 ** 46].reduce((a, b) => a + b), 211106232532992, "reduce past small ints");

// The iteration methods.
check([1, 2].map(function (x) { return x * this.m; }, { m: 3 }).join(), "3,6", "map thisArg");
check([1, , 3].map(x => x * 2).length, 3, "map keeps holes");
check([1, 2, 3, 4].filter((x, i) => i % 2 === 0).join(), "1,3", "filter");
const removeDuringFilter = [{ n: 1 }, , { n: 3 }];
const accepted = removeDuringFilter.filter((value, i, array) => {
    delete array[i];
    if (i === 0) array[1] = { n: 2 };
    collect();
    return value.n !== 2;
});
check(accepted.map(x => x.n).join(), "1,3", "filter retains accepted values across mutation and collection");
let visited = 0;
[1, 2, 3].forEach((x, i, a) => { visited += x * i + a.length; });
check(visited, 17, "forEach");
check([1, 2, 3].findLast(x => x < 3) + [1, 2, 3].findIndex(x => x > 5), 1, "find");
check([1, 2].some(x => x > 1) && ![1, 2].every(x => x > 1), true, "some/every");
check([1, 2].flatMap(x => [x, x * 10]).join(), "1,10,2,20", "flatMap");
function* one() { yield 1; }
check([1, 2].map(one).map(it => it.next().value).join(), "1,1", "generator callbacks");
const deep = n => n === 0 ? 0 : [n].map(x => deep(x - 1) + 1)[0];
check(deep(200), 200, "nested callbacks");

// The receiver, ignored/excess parameters, and observable `arguments` follow JS binding
// across repeated entry; callbacks may mutate their source or invoke another native.
const receiver = { n: 0 };
new Map([["k", 7], ["j", 9]]).forEach(function(value, key, map) {
    check(map.get(key), value, "map forEach arguments");
    this.n += value;
}, receiver);
new Set([2, 3]).forEach(function(value, again) {
    check(value, again, "set forEach arguments");
    this.n += value;
}, receiver);
check(receiver.n, 21, "forEach receiver");
const byName = row => row.v;
let getterReads = 0, trapReads = 0;
const shapes = Array.from({length: 80}, (_, i) => ({["key" + i]: i, v: i}));
shapes.push(Object.create({get v() { getterReads++; return 80; }}));
shapes.push(Object.defineProperty({v: 0}, "v", {get() { getterReads++; return 81; }}));
shapes.push(new Proxy({v: 82}, {get(o,k) { trapReads++; return o[k]; }}));
for (let i = 0; i < 30; ++i) {
    const values = shapes.map(byName);
    check(values[0]+values[79]+values[80]+values[81]+values[82], 322, "mixed property reads");
}
check(getterReads, 60, "own and inherited getters visible");
check(trapReads, 30, "proxy trap visible");
check([1, 2].map(function() { return arguments.length + this.n; }, receiver).join(), "24,24", "arguments/prior receiver");
check("ababa".replace(/(a)(b)?/g, (match, a, b, i, subject) => `${i}${b ?? ":"}${subject.length}`),
    "0b52b54:5", "replacer captures/offset/subject");

// Typed arrays.
check(Array.from(new Float64Array([3, NaN, -0, 0, 1]).sort((a, b) => a - b)).map(String).join(), "0,0,1,3,NaN", "typed NaN comparator");
check(Array.from(new Uint8Array([3, 1, 2]).sort((a, b) => b - a)).join(), "3,2,1", "typed descending");
check(new Int16Array([1, 2, 3]).reduceRight((a, b) => a - b), 0, "typed reduceRight");
check(Array.from(new Int8Array([1, 2, 3]).map(x => x * 2)).join(), "2,4,6", "typed map");

// Trace-visible traversal captures length once, NOT a snapshot of the values.
// Mutate an unvisited slot, add beyond the captured length, and force a side exit
// inside the callback; each callback receives its original source and index once.
function walk() {
    const src = Array.from({length: 120}, (_, i) => i);
    const calls = [];
    function visit(v, i, a) {
        if (a !== src || arguments.length !== 3) throw Error("callback arguments");
        if (i === 2) { delete a[3]; a[7] = 123; a[128] = 456; }
        calls.push(i);
        return i < 6 ? String(v) : v + 1;
    }
    visit.call = () => { throw Error("callback.call was consulted"); };
    const out = src.map(visit);
    check(out.length, 120, "captured map length");
    check(3 in out, false, "map skips deleted slot");
    check(out[7], 124, "map reads current value");
    check(calls.length, 119, "no callback replay");
    check(src.filter((_, i) => i === 7).join(), "123", "filter current value");
    check(src.findIndex((v, i) => i === 3 && v === undefined), 3, "find visits a hole");
    check(src.findLast((_, i) => i === 128), 456, "reverse find");
    check(src.some((_, i) => i === 7), true, "short circuit some");
    check(src.every((_, i) => i !== 7), false, "short circuit every");
    let calls2 = 0;
    src.forEach(() => { calls2++; });
    check(calls2, 120, "forEach skips holes");
    check(src.reduceRight((acc, v, i) => i === 0 ? acc + v : acc, 17), 17, "reverse reduce");
}
walk();

console.log("ok");
"#;

/// A fresh directory holding the script, removed on drop.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn map_kernels_distinguish_caller_pc_and_callback_code_but_use_live_captures() {
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/callback_kernel_sites.js");
    for (trace, flags) in [
        (false, &["--jit=off", "--baseline=off"][..]),
        (true, &["--jit=on", "--baseline=off", "--jit-hotloop=4", "--jit-dump=trace,asm"][..]),
    ] {
        let output = Command::new(support::x2()).args(flags).arg(script).output().expect("run x2");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{flags:?}: {stderr}");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.lines().any(|line| line == "callback sites ok"));
        if !trace { continue; }
        assert!(stdout.split("=== trace ").any(|block| block.starts_with(|c: char| c.is_ascii_digit())
            && block.lines().next().is_some_and(|line| line.contains(" loop at map "))
            && block.contains(" LOOP") && block.contains(" ASTORE ")
            && !block.contains(":defineResultIndex")), "no closed map loop with a direct result store");

        let first = stderr.find("initial forwarded traversal complete").expect("traversal marker");
        let trial = stderr.find("[jit] callback kernel map at forwarded pc ").expect("forwarding trial");
        assert!(first < trial, "an untrained interprocedural callback got an eager kernel: {stderr}");
        let mut shift = std::collections::BTreeSet::new();
        let mut scale = std::collections::BTreeSet::new();
        for line in stderr.lines() {
            let Some(event) = line.strip_prefix("[jit] callback kernel map at ") else { continue; };
            let (site, callback) = event.rsplit_once(": ").expect("site and callback");
            let (caller, pc) = site.rsplit_once(" pc ").expect("caller and PC");
            if !caller.contains("project") { continue; }
            let pc = pc.parse::<u32>().expect("bytecode PC");
            if callback.contains("shift") { shift.insert(pc); }
            if callback.contains("scale") { scale.insert(pc); }
        }
        assert!(shift.len() == 2 && scale.len() == 1 && scale.is_subset(&shift),
            "expected shift kernels at two map PCs and a scale kernel at their shared site: {stderr}");
    }
}

#[test]
fn filter_appends_accepted_values_without_recording_growth_in_the_loop() {
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/filter_result.js");
    for (trace, flags) in [
        (false, &["--jit=off", "--baseline=off"][..]),
        (true, &["--jit=on", "--baseline=off", "--jit-hotloop=4", "--jit-dump=trace,asm"][..]),
    ] {
        let output = Command::new(support::x2()).args(flags).arg(script).output().expect("run x2");
        assert!(output.status.success(), "{flags:?}: {}", String::from_utf8_lossy(&output.stderr));
        if trace {
            let listing = String::from_utf8_lossy(&output.stdout);
            assert!(listing.split("=== trace ").any(|block| {
                block.lines().next().is_some_and(|header| header.contains(" loop at filter ") && header.contains("internal:callback-array"))
                    && block.contains(" LOOP") && block.contains(" ASTORE ")
                    && block.contains("list.cap") && !block.contains("call:list_append") && !block.contains(":appendResult")
            }), "no closed filter loop with an in-capacity append");
        }
    }
}

#[test]
fn filter_count_survives_a_guard_after_the_loop_register_shuffle() {
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/filter_counter_exit.js");
    let output = Command::new(support::x2()).arg("--jit=on").arg(script).output().expect("run x2");
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
}

/// A singleton filter runs the guest predicate, with ordinary callback
/// arguments and `this`, inside the caller's trace. Guards precede side effects.
#[test]
fn singleton_filter_records_arbitrary_predicates_without_replay() {
    let dir = std::env::temp_dir().join(format!("x2_single_filter_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let scratch = Scratch(dir);
    let script = scratch.0.join("single.js");
    std::fs::write(&script, r#"
let calls = 0, original;
function select(items, wanted) {
    return items.filter((item, i, src) => {
        if (src !== items || i !== 0) throw new Error("callback args");
        calls++;
        if (wanted === 77) { delete src[0]; return true; }
        if (wanted === 88) throw 88;
        return item.id === wanted;
    });
}
const rows = [{id: 2}];
for (let i=0; i<160; i++) if (select(rows, i & 2).length !== ((i & 2) ? 1 : 0)) throw Error("out");
try { select(rows, 88); throw Error("expected throw"); } catch(e) { if(e!==88) throw e; }
original = rows[0];
if (select(rows, 77)[0] !== original || calls !== 162 || 0 in rows) throw Error("callback replay");
let getters=0;
Object.defineProperty(rows, 0, {get(){getters++;return original;}});
if(select(rows, 2)[0] !== original || getters!==1 || calls!==163) throw Error("accessor");
console.log("single ok");
"#).unwrap();
    let out = Command::new(support::x2())
        .args(["--jit=on", "--baseline=off", "--jit-hotloop=4", "--jit-dump=ir"]).arg(&script).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(stdout.lines().any(|line| line == "single ok"));
    assert!(stdout.contains("call:js_can_single_filter"), "no guest singleton implementation:\n{stdout}");
}

#[test]
fn array_sort_and_callbacks_match_node() {
    let dir = std::env::temp_dir().join(format!("x2_js_array_callbacks_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create the scratch directory");
    let scratch = Scratch(dir);
    let script = scratch.0.join("callbacks.js");
    std::fs::write(&script, SCRIPT).expect("write the script");
    for flags in [
        &["--jit=off", "--baseline=off"][..],
        &["--jit=on", "--baseline=on", "--jit-hotloop=4"][..],
        &["--jit=on", "--baseline=off", "--jit-hotloop=4", "--deopt-stress", "--gc-verify"][..],
        &["--jit=off", "--baseline=always"][..],
        &["--jit=off", "--baseline=off", "--gc-verify"][..],
    ] {
        let output = Command::new(support::x2())
            .args(flags)
            .arg(&script)
            .current_dir(&scratch.0)
            .env("PYTHONHASHSEED", "0")
            .env("PYTHONDONTWRITEBYTECODE", "1")
            .output()
            .expect("run x2");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.lines().last() == Some("ok"),
            "x2 {flags:?} failed ({:?})\nstdout:\n{stdout}\nstderr:\n{stderr}",
            output.status
        );
    }
}
