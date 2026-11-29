// RUN: %tiers %s
// RUN: --jit=on --baseline=off --jit-hotloop=4 %s
// RUN: --jit=on --jit-stress %s
// RUN: --jit=on --baseline=off --jit-hotloop=4 --deopt-stress %s
// STDOUT: 1655.0000000670552 1950.0000001117587 30 210 20100 410800 10000.25

// Captured `const` bindings are trace constants once initialized: a function, an object
// (whose properties may still change), a number. A read in the temporal dead zone throws;
// consts of closures made per call or per loop iteration are each their own binding; `let`
// and function bindings beside them still change.
"use strict";

const scale = Math.fround;
const table = { factor: 3 };
const offset = 0.25;
let shift = 1;
function bump(x) { return x + shift; }

function kernel(n) {
    let s = 0;
    for (let i = 0; i < n; i++) s += scale(i * 0.1) * table.factor + offset + bump(i);
    return s;
}

const out = [];
out.push(kernel(50));
table.factor = 5;
shift = 2;
out.push(kernel(50));

// A const read before its declaration ran: ReferenceError, then the initialized value.
function early(n) {
    let caught = 0, s = 0;
    for (let i = 0; i < n; i++) {
        try { s += later; } catch (e) { caught += e instanceof ReferenceError ? 1 : 100; }
    }
    return caught + s;
}
out.push(early(30));
const later = 7;
out.push(early(30));

// A const of a closure made per call: each closure has its own binding.
function maker(k) {
    const step = k * 2;
    return (n) => {
        let s = 0;
        for (let i = 0; i < n; i++) s += step + i;
        return s;
    };
}
let made = 0;
for (let k = 0; k < 20; k++) made += maker(k)(30);
out.push(made);

// A const per loop iteration, captured: every closure keeps its iteration's value.
const keep = [];
for (let i = 0; i < 40; i++) {
    const v = i * i;
    keep.push(() => v);
}
let kept = 0;
for (let r = 0; r < 20; r++) for (let i = 0; i < keep.length; i++) kept += keep[i]();
out.push(kept);

// Assigning a const throws and leaves it unchanged.
function assign(n) {
    let caught = 0;
    for (let i = 0; i < n; i++) {
        try { eval("offset = 9"); } catch (e) { caught++; }
    }
    return caught * 1000 + offset;
}
out.push(assign(10));
console.log(out.join(' '));
