// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off --jit-hotloop=7 %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --deopt-stress %s
// STDOUT: array subclass members ok
"use strict";

function check(ok, what) {
    if (!ok) throw new Error("FAILED: " + what);
}

class Stack extends Array {
    peek() { return this[this.length - 1]; }
    second() { return this[1]; }
}

class Counted extends Stack {
    constructor() { super(); this.pushes = 0; }
    add(x) { this.push(x); this.pushes++; return this.length; }
}

// Subclass methods, `length` and in-bounds element reads
// and writes, hot in one loop (jit_trace_shapes checks it makes no generic call).
function hot(n, s) {
    let total = 0;
    for (let i = 0; i < n; i++) {
        s[i & 3] = i;
        total += s.peek() + s.second() + s.length + s[(i + 1) & 3];
    }
    return total;
}
{
    const s = new Stack(), plain = [];
    for (let i = 0; i < 4; i++) { s.push(0); plain.push(0); }
    let expected = 0;
    for (let i = 0; i < 300; i++) {
        plain[i & 3] = i;
        expected += plain[3] + plain[1] + 4 + plain[(i + 1) & 3];
    }
    check(hot(300, s) === expected, "hot members");
}

// Own properties stored by the constructor; methods reached through two subclass levels.
function counted(n) {
    const c = new Counted();
    let total = 0;
    for (let i = 0; i < n; i++) total += c.add(i) + c.peek() + c.pushes;
    return total + ":" + c.length + ":" + c.pushes;
}
{
    let expected = 0;
    for (let i = 0; i < 300; i++) expected += (i + 1) + i + (i + 1);
    check(counted(300) === expected + ":300:300", "constructor own properties");
}

// A method patched on the subclass prototype, then one shadowing Array.prototype, mid-loop.
function patched(n, at) {
    const s = new Stack();
    s.push(1, 2, 3);
    let total = 0;
    for (let i = 0; i < n; i++) {
        if (i === at) Stack.prototype.peek = function () { return 100; };
        if (i === 2 * at) Stack.prototype.indexOf = function () { return 1000; };
        total += s.peek() + s.indexOf(2);
    }
    Stack.prototype.peek = function () { return this[this.length - 1]; };
    delete Stack.prototype.indexOf;
    return total;
}
check(patched(300, 100) === 100 * (3 + 1) + 100 * (100 + 1) + 100 * (100 + 1000), "patched prototypes");

// Array.prototype itself patched mid-loop.
function patchedArray(n, at) {
    const s = new Stack();
    s.push(5, 6);
    const original = Array.prototype.includes;
    let total = 0;
    for (let i = 0; i < n; i++) {
        if (i === at) Array.prototype.includes = function () { return 7; };
        total += +s.includes(6);
    }
    Array.prototype.includes = original;
    return total;
}
check(patchedArray(300, 150) === 150 + 150 * 7, "patched Array.prototype");

// Own properties shadowing a method mid-loop, before and after a storage exists.
function shadowed(n, at) {
    const s = new Stack(), t = new Stack();
    s.push(1, 2);
    t.push(3, 4);
    t.label = "x";
    let total = 0;
    for (let i = 0; i < n; i++) {
        if (i === at) {
            const own = (value) => ({ value, writable: true, configurable: true, enumerable: true });
            Object.defineProperty(s, "peek", own(function () { return 10; }));
            Object.defineProperty(t, "second", own(function () { return 20; }));
        }
        total += s.peek() + t.second();
    }
    return total;
}
check(shadowed(300, 150) === 150 * (2 + 4) + 150 * (10 + 20), "own properties shadow");

// An accessor defined on the subclass prototype mid-loop.
function accessors(n, at) {
    const s = new Stack();
    s.push(1, 2);
    let total = 0;
    for (let i = 0; i < n; i++) {
        if (i === at) {
            Object.defineProperty(Stack.prototype, "second", { get() { return () => 50; }, configurable: true });
        }
        total += s.second() + s.peek();
    }
    delete Stack.prototype.second;
    Stack.prototype.second = function () { return this[1]; };
    return total;
}
check(accessors(300, 150) === 150 * (2 + 2) + 150 * (50 + 2), "prototype accessor");

// Elements turning into holes and out-of-range reads mid-loop.
function holes(n, at) {
    const s = new Stack();
    s.push(1, 2, 3, 4);
    let total = 0;
    for (let i = 0; i < n; i++) {
        if (i === at) delete s[2];
        if (i === 2 * at) s.length = 1;
        const v = s[2];
        total += v === undefined ? 1000 : v;
        s[0] = i;
    }
    return total + ":" + s[0];
}
check(holes(300, 100) === (100 * 3 + 200 * 1000) + ":299", "holes and truncation");

console.log("array subclass members ok");
