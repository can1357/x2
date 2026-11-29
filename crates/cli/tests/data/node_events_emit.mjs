// RUN: --jit=off --baseline=off %s
// RUN: --jit=off --baseline=off --no-quicken %s
// RUN: --jit=off --baseline=off --step-reenter %s quick
// RUN: --jit=on --baseline=on --jit-hotloop=4 %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=off --baseline=always %s
// RUN: --jit=off --baseline=off --gc-stress %s quick
// RUN: --jit=on --jit-hotloop=4 --gc-verify %s quick
// CWD: %t
// STDOUT: node_events_emit.mjs.out

import { EventEmitter } from "node:events";

function check(actual, expected, label) {
    if (actual !== expected) throw new Error(label + ": " + actual + " !== " + expected);
}

// The same call site sees every shape: one listener, several, none, once, natives.
function fire(ee, event, ...args) {
    switch (args.length) {
        case 0: return ee.emit(event);
        case 1: return ee.emit(event, args[0]);
        case 2: return ee.emit(event, args[0], args[1]);
        case 3: return ee.emit(event, args[0], args[1], args[2]);
        default: return ee.emit(event, ...args);
    }
}

const QUICK = process.argv.includes("quick");
const ROUNDS = QUICK ? 3 : 40;
const HOT = QUICK ? 300 : 20000;

for (let round = 0; round < ROUNDS; round++) {
    // One listener, 0..n arguments, missing parameters undefined, extra ones dropped.
    const ee = new EventEmitter();
    const seen = [];
    ee.on("x", (a, b, c) => { seen.push(`${a}|${b}|${c}`); });
    check(fire(ee, "x"), true, "emit answers true");
    fire(ee, "x", 1);
    fire(ee, "x", 1, 2);
    fire(ee, "x", 1, 2, 3);
    fire(ee, "x", 1, 2, 3, 4, 5);
    check(seen.join(" "), "undefined|undefined|undefined 1|undefined|undefined 1|2|undefined 1|2|3 1|2|3", "arguments");
    check(fire(ee, "none", 1), false, "no listener");

    // `this` is the emitter for a function listener; arrow functions keep their own.
    const self = this;
    let thisSeen;
    const e2 = new EventEmitter();
    e2.on("t", function (v) { thisSeen = this; return v; });
    fire(e2, "t", 7);
    check(thisSeen, e2, "function this");
    const e3 = new EventEmitter();
    e3.on("t", () => { thisSeen = this; });
    fire(e3, "t");
    check(thisSeen, self, "arrow this");

    // Several listeners, in order, with `this`, mixed with natives and `once`.
    const order = [];
    const e4 = new EventEmitter();
    e4.on("m", (v) => order.push("a" + v));
    e4.on("m", function (v) { order.push("b" + v + (this === e4)); });
    e4.once("m", (v) => order.push("once" + v));
    e4.on("m", order.push.bind(order, "bound"));
    e4.on("m", function () { order.push("args" + arguments.length); });
    e4.on("m", async (v) => { order.push("async" + v); });
    e4.on("m", (...rest) => order.push("rest" + rest.length));
    check(fire(e4, "m", 1, 2), true, "several answer true");
    fire(e4, "m", 3);
    check(order.join(","), "a1,b1true,once1,bound,1,2,args2,async1,rest2,a3,b3true,bound,3,args1,async3,rest1", "several");

    // Removing and adding listeners while the array is walked (copy-on-write).
    const log = [];
    const e5 = new EventEmitter();
    const second = () => log.push("second");
    e5.on("c", () => { log.push("first"); e5.removeListener("c", second); e5.on("c", () => log.push("late")); });
    e5.on("c", second);
    fire(e5, "c");
    check(log.join(","), "first,second", "copy-on-write walk");
    log.length = 0;
    fire(e5, "c");
    check(log.join(","), "first,late", "after the walk");

    // A throwing listener unwinds; the array leaves the emitting stack.
    const e6 = new EventEmitter();
    let after = 0;
    e6.on("boom", () => { throw new RangeError("boom" + round); });
    e6.on("boom", () => { after++; });
    try {
        fire(e6, "boom");
        throw new Error("no exception");
    } catch (error) {
        check(error instanceof RangeError && error.message, "boom" + round, "listener exception");
    }
    check(after, 0, "listeners after a throw do not run");
    const walked = e6._events.boom;
    e6.on("boom", () => {});
    check(e6._events.boom, walked, "array mutated in place after the throw");
    const single = new EventEmitter();
    single.on("boom", () => { throw new TypeError("one"); });
    try { fire(single, "boom"); } catch (error) { check(error.message, "one", "single throw"); }

    // Re-entrant emits and deep recursion through emit.
    const e7 = new EventEmitter();
    let depth = 0;
    e7.on("down", (n) => { depth = Math.max(depth, n); if (n < 200) e7.emit("down", n + 1); });
    fire(e7, "down", 0);
    check(depth, 200, "recursion");
    const e8 = new EventEmitter();
    let both = 0;
    e8.on("deep", (n) => { both++; if (n < 150) e8.emit("deep", n + 1); });
    e8.on("deep", () => { both++; });
    fire(e8, "deep", 0);
    check(both, 302, "recursion through an array");
    const deepArray = e8._events.deep;
    e8.on("deep", () => {});
    check(e8._events.deep, deepArray, "emitting stack empty after recursion");

    // Error events keep the native path.
    const e9 = new EventEmitter();
    try { fire(e9, "error", new Error("unhandled")); throw new Error("no exception"); }
    catch (error) { check(error.message, "unhandled", "unhandled error"); }
    let handled;
    e9.on("error", (error) => { handled = error.message; });
    check(fire(e9, "error", new Error("handled")), true, "handled error");
    check(handled, "handled", "error listener");

    // Receivers: a subclass, an ES5 constructor, a mixin, a replaced `_events`, an accessor.
    class Sub extends EventEmitter { constructor() { super(); this.k = 1; } }
    function Es5() { EventEmitter.call(this); this.k = 2; }
    Object.setPrototypeOf(Es5.prototype, EventEmitter.prototype);
    const mixin = Object.assign(function app() {}, EventEmitter.prototype);
    EventEmitter.init.call(mixin);
    const receivers = [new Sub(), new Es5(), mixin, Object.create(EventEmitter.prototype)];
    let hits = 0;
    for (const r of receivers) {
        r.on("r", function (v) { hits += v; check(this, r, "receiver this"); });
        check(fire(r, "r", 1), true, "receiver kinds");
    }
    check(hits, 4, "every receiver");
    const replaced = new EventEmitter();
    replaced.on("x", () => { hits++; });
    replaced._events = Object.create(null);
    check(fire(replaced, "x"), false, "replaced _events");
    replaced._events = undefined;
    check(fire(replaced, "x"), false, "undefined _events");
    const getter = new EventEmitter();
    let reads = 0;
    const table = Object.create(null);
    table.x = () => { hits++; };
    Object.defineProperty(getter, "_events", { get() { reads++; return table; }, configurable: true });
    check(fire(getter, "x"), true, "accessor _events");
    check(reads, 1, "one read of an accessor");

    // Listener counts changing at one site: 1, 2, 1, 0.
    const e10 = new EventEmitter();
    let count = 0;
    const one = () => count++;
    const two = () => { count += 10; };
    e10.on("n", one);
    fire(e10, "n");
    e10.on("n", two);
    fire(e10, "n");
    e10.off("n", one);
    fire(e10, "n");
    e10.off("n", two);
    check(fire(e10, "n"), false, "no listeners left");
    check(count, 22, "counts");

    // Many parameters take the native path; listeners returning values.
    const e11 = new EventEmitter();
    let sum = 0;
    e11.on("p", (a, b, c, d, e, f, g, h, i, j) => { sum += a + b + c + d + e + f + g + h + i + j; return sum; });
    fire(e11, "p", 1, 2, 3, 4, 5, 6, 7, 8, 9, 10);
    check(sum, 55, "ten parameters");
}

// kCapture: a rejected promise from a listener goes to 'error'.
const captured = [];
const capture = new EventEmitter({ captureRejections: true });
capture.on("x", async (v) => { throw new Error("async" + v); });
capture.on("y", (v) => Promise.reject(new Error("plain" + v)));
capture.on("error", (error) => captured.push(error.message));
for (let i = 0; i < 3; i++) {
    capture.emit("x", i);
    capture.emit("y", i);
}
const off = new EventEmitter();
off.on("y", () => 42);
off.emit("y");

// Unbounded recursion through emit raises a catchable RangeError and leaves nothing behind.
const runaway = new EventEmitter();
runaway.on("r", () => { runaway.emit("r"); });
runaway.on("r", () => {});
try { runaway.emit("r"); throw new Error("no exception"); }
catch (error) { check(error instanceof Error, true, "stack overflow"); }
const runawayArray = runaway._events.r;
runaway.on("r", () => {});
check(runaway._events.r, runawayArray, "emitting stack empty after overflow");

// A hot loop of one emit.
const hot = new EventEmitter();
let total = 0;
hot.on("h", (a) => { total += a; });
for (let i = 0; i < HOT; i++) hot.emit("h", 1);
check(total, HOT, "hot loop");
const hot2 = new EventEmitter();
hot2.on("h", (a) => { total += a; });
hot2.on("h", function (a) { total += a * 2; });
for (let i = 0; i < HOT; i++) hot2.emit("h", 1);
check(total, 4 * HOT, "hot loop of two listeners");

// Exits inside a hot listener: another type, a returned value, a throw caught in the loop.
const exits = new EventEmitter();
let acc = 0;
let thrown = 0;
exits.on("e", function (v) {
    if (typeof v === "string") { acc += v.length; return; }
    if (v % 997 === 996) throw new Error("odd");
    acc += v & 7;
    if (v % 101 === 100) return v;
});
for (let i = 0; i < HOT; i++) {
    try { check(exits.emit("e", i % 251 === 250 ? "abc" : i), true, "hot emit answer"); }
    catch (error) { if (error.message !== "odd") throw error; thrown++; }
}
let expectAcc = 0, expectThrown = 0;
for (let i = 0; i < HOT; i++) {
    const v = i % 251 === 250 ? "abc" : i;
    if (typeof v === "string") { expectAcc += 3; continue; }
    if (v % 997 === 996) { expectThrown++; continue; }
    expectAcc += v & 7;
}
check(acc, expectAcc, "hot exits");
check(thrown, expectThrown, "hot throws");
// Many emitters through one hot site.
let many = 0;
for (let i = 0; i < HOT; i++) {
    const e = new EventEmitter();
    const f = () => { many++; };
    e.on("a", f);
    e.once("b", f);
    e.emit("b");
    e.emit("a");
    e.removeListener("a", f);
    e.emit("a");
}
check(many, 2 * HOT, "lifecycle");

setTimeout(() => {
    check(captured.join(","), "async0,plain0,async1,plain1,async2,plain2", "captured rejections");
    console.log("ok");
}, 10);
