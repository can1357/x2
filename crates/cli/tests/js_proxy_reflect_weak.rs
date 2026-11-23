//! `Proxy`, `Reflect`, `WeakMap` and `WeakSet`: traps and their invariants, revocation,
//! callable and constructible proxies, `Reflect` on ordinary objects, weak-key identity, and
//! the collector's ephemeron semantics (a value that refers to its key keeps neither alive;
//! chains of keys stay alive exactly while their head does). The script runs with the
//! interpreter alone and with the tracing JIT and prints `ok`.

mod support;

use std::path::PathBuf;
use std::process::Command;

const SCRIPT: &str = r#"
import { collect } from "py:gc";
import { ref } from "py:weakref";

function assert(condition, label) {
    if (!condition) throw new Error("assertion failed: " + label);
}

function throws(body, label) {
    try {
        body();
    } catch (error) {
        assert(error instanceof TypeError, label + ": a TypeError, got " + error);
        return;
    }
    throw new Error(label + ": no TypeError");
}

// Every trap sees its operation; the default behaviour reaches the target.
const log = [];
const target = { a: 1 };
const p = new Proxy(target, {
    get(t, k, r) { log.push("get " + String(k)); return Reflect.get(t, k, r); },
    set(t, k, v, r) { log.push("set " + k); return Reflect.set(t, k, v, r); },
    has(t, k) { log.push("has " + k); return Reflect.has(t, k); },
    deleteProperty(t, k) { log.push("delete " + k); return Reflect.deleteProperty(t, k); },
    ownKeys(t) { log.push("ownKeys"); return Reflect.ownKeys(t); },
    getOwnPropertyDescriptor(t, k) { log.push("gopd " + k); return Reflect.getOwnPropertyDescriptor(t, k); },
    defineProperty(t, k, d) { log.push("define " + k); return Reflect.defineProperty(t, k, d); },
    getPrototypeOf(t) { log.push("getPrototypeOf"); return Reflect.getPrototypeOf(t); },
});
assert(typeof p === "object", "typeof an object proxy");
assert(p.a === 1 && p["a"] === 1 && log.includes("get a"), "get");
p.b = 2;
assert(target.b === 2 && log.includes("set b") && log.includes("define b"), "set defines on the receiver");
assert("a" in p && !("zz" in p) && log.includes("has zz"), "has");
assert(delete p.a && !("a" in target) && log.includes("delete a"), "deleteProperty");
assert(Object.keys(p).join() === "b" && log.includes("ownKeys") && log.includes("gopd b"), "keys");
assert(Object.getPrototypeOf(p) === Object.prototype && log.includes("getPrototypeOf"), "getPrototypeOf");
const seen = [];
for (const key in p) seen.push(key);
assert(seen.join() === "b", "for-in");
const inherits = Object.create(p);
assert(inherits.b === 2 && "b" in inherits, "a proxy on the prototype chain");
assert({ ...p }.b === 2, "spread reads through the traps");

// Callable and constructible proxies.
function add(x, y) { return this === undefined ? x + y : this.base + x + y; }
const traced = new Proxy(add, { apply(t, self, args) { return Reflect.apply(t, self, args) * 10; } });
assert(typeof traced === "function", "typeof a callable proxy");
assert(traced(1, 2) === 30, "apply");
assert(traced.call({ base: 5 }, 1, 2) === 80, "Function.prototype.call");
const holder = { base: 100, traced };
assert(holder.traced(1, 2) === 1030, "a method call passes this");
class Point { constructor(x) { this.x = x; } }
const P = new Proxy(Point, { construct(t, args, newTarget) { return { made: args[0], same: newTarget === P }; } });
const made = new P(7);
assert(made.made === 7 && made.same, "construct");
const Plain = new Proxy(Point, {});
assert(new Plain(3).x === 3 && new Plain(3) instanceof Point, "construct forwards");
throws(() => new (new Proxy(Point, { construct() { return 1; } }))(), "construct must return an object");

// Revocation and creation.
const { proxy: revocable, revoke } = Proxy.revocable({}, {});
revocable.x = 1;
assert(revocable.x === 1, "before revocation");
revoke();
throws(() => revocable.x, "revoked get");
throws(() => { revocable.x = 2; }, "revoked set");
throws(() => Proxy({}, {}), "Proxy without new");
throws(() => new Proxy(1, {}), "a primitive target");

// Invariants.
const frozen = Object.freeze({ fixed: 1 });
throws(() => new Proxy(frozen, { get() { return 2; } }).fixed, "get of a frozen property");
throws(() => "fixed" in new Proxy(frozen, { has() { return false; } }), "has hides nothing frozen");
throws(() => Reflect.ownKeys(new Proxy({}, { ownKeys() { return ["a", "a"]; } })), "duplicate keys");
throws(() => Reflect.ownKeys(new Proxy(frozen, { ownKeys() { return []; } })), "a missing frozen key");
throws(() => Object.getOwnPropertyDescriptor(new Proxy({}, {
    getOwnPropertyDescriptor() { return { value: 1, configurable: false }; },
}), "x"), "a non-configurable descriptor for a missing property");
const strict = new Proxy({}, { set() { return false; } });
throws(() => { strict.x = 1; }, "a falsish set trap");
assert(Reflect.set(strict, "x", 1) === false, "Reflect.set reports the trap");

// Reflect on ordinary objects.
const o = {};
assert(Reflect.defineProperty(o, "k", { value: 1 }) === true, "defineProperty");
assert(Reflect.defineProperty(o, "k", { value: 2 }) === false, "redefining a fixed property");
assert(Reflect.set(o, "k", 2) === false && o.k === 1, "set of a read-only property");
assert(Reflect.deleteProperty(o, "k") === false, "deleting a fixed property");
assert(Reflect.has(o, "k") && Reflect.ownKeys(o).join() === "k", "has and ownKeys");
assert(Reflect.get({ get v() { return this; } }, "v", 5) === 5, "get with a receiver");
assert(Reflect.getPrototypeOf(o) === Object.prototype, "getPrototypeOf");
assert(Reflect.setPrototypeOf(o, null) && Reflect.getPrototypeOf(o) === null, "setPrototypeOf");
assert(Reflect.preventExtensions(o) && !Reflect.isExtensible(o), "preventExtensions");
assert(Reflect.setPrototypeOf(o, {}) === false, "setPrototypeOf of a non-extensible object");
assert(Reflect.apply(Math.max, null, [1, 3, 2]) === 3, "apply");
throws(() => Reflect.apply(Math.max, null), "apply without an argument list");
throws(() => Reflect.get(1, "x"), "a primitive target");
const symbol = Symbol("own");
const keyed = { b: 1, 2: 1, a: 1, [symbol]: 1, 1: 1 };
const keys = Reflect.ownKeys(keyed);
assert(keys.length === 5 && keys.slice(0, 4).join() === "1,2,b,a" && keys[4] === symbol, "ownKeys order");
function Made(x) { this.x = x; }
function Other() {}
const instance = Reflect.construct(Made, [4], Other);
assert(instance.x === 4 && Object.getPrototypeOf(instance) === Other.prototype, "construct with newTarget");
const bound = Made.bind(null, 9);
assert(new bound().x === 9 && bound.name === "bound Made" && bound.length === 0, "bound constructors");

// WeakMap and WeakSet: keys meet by identity.
const wm = new WeakMap();
const k1 = {};
const k2 = {};
assert(wm.set(k1, "one") === wm, "set returns the map");
assert(wm.get(k1) === "one" && wm.has(k1) && !wm.has(k2) && wm.get(k2) === undefined, "identity");
assert(wm.get({}) === undefined && !wm.has({ ...k1 }), "an equal object is another key");
assert(wm.delete(k1) && !wm.has(k1) && !wm.delete(k1), "delete");
throws(() => wm.set(1, 1), "a number key");
throws(() => wm.set("s", 1), "a string key");
throws(() => wm.set(Symbol.for("registered"), 1), "a registered symbol key");
const local = Symbol("local");
const list = [];
const fn = function () {};
wm.set(local, 3).set(list, "list").set(fn, "fn");
assert(wm.get(local) === 3 && wm.get(list) === "list" && wm.get(fn) === "fn", "symbols, arrays, functions");
assert(new WeakMap([[k2, 2]]).get(k2) === 2, "constructor entries");
const ws = new WeakSet([k1]);
assert(ws.has(k1) && !ws.has(k2), "WeakSet has");
assert(ws.add(k2) === ws && ws.has(k2), "WeakSet add");
assert(ws.delete(k1) && !ws.has(k1), "WeakSet delete");
throws(() => ws.add(1), "a primitive member");

// Weak keys: helpers keep every strong reference in frames that have returned.
function alive(reference) {
    return reference() !== null;
}
function plantCycle(map) {
    const key = function key() {};
    map.set(key, { back: key });
    return ref(key);
}
const cycles = new WeakMap();
const cycle = plantCycle(cycles);
collect();
assert(!alive(cycle), "a value referring to its key keeps neither alive");

const anchor = {};
function plantChain(map) {
    const first = function first() {};
    const second = function second() {};
    const third = function third() {};
    map.set(third, { end: true });
    map.set(first, second);
    map.set(second, third);
    anchor.first = first;
    return ref(third);
}
const chained = new WeakMap();
const tail = plantChain(chained);
collect();
assert(alive(tail), "a live head keeps its chain of keys");
delete anchor.first;
collect();
assert(!alive(tail), "the chain dies with its head");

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
fn proxy_reflect_and_weak_collections() {
    let dir = std::env::temp_dir().join(format!("x2_proxy_reflect_weak_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create the scratch directory");
    let scratch = Scratch(dir);
    let script = scratch.0.join("proxy.js");
    std::fs::write(&script, SCRIPT).expect("write the script");
    for flags in [
        &["--jit=off", "--baseline=off"][..],
        &["--jit=on", "--jit-hotloop=4"][..],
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
