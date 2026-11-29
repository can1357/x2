// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// STDOUT: jit_slice_append.js.out

function check(ok, message) { if (!ok) throw new Error(message); }

function append(left, source, start, end, rounds) {
    let joined = left;
    for (let i = 0; i < rounds; i++) joined = left + source.slice(start, end);
    return joined;
}
check(append("x", "ab\u{1f600}cd", 1, 5, 1000) === "xb\u{1f600}c", "whole pair");
check(append("\ud83d", "A\u{1f600}B", -2, -1, 100) === "\u{1f600}", "boundary pair");
check(append("<", "A\u{1f600}B", 1, 2, 100) === "<\ud83d", "split end");
check(append("p", "ab", 3, -5, 100) === "p", "reversed");
check(append("p", "ab", undefined, undefined, 100) === "pab", "defaults");

// An older append-buffer prefix remains immutable, even if the source aliases
// the accumulator and its backing is extended on later iterations.
function grow() {
    let value = "abc", saved;
    for (let i = 0; i < 100; i++) {
        if (i === 50) saved = value;
        value += value.slice(0, 3);
    }
    check(value === "abc".repeat(101) && saved === "abc".repeat(51), "shared prefix");
}
grow();

// Not a dying temporary: deoptimization and later reads both need the real slice.
function kept(text, prefix) {
    let total = 0;
    for (let i = 0; i < 300; i++) {
        const part = text.slice(i & 1, 3);
        const joined = prefix + part;
        total += joined.length + part.length;
    }
    return total;
}
check(kept("abcd", "p") === 1800, "live slice");

// The exact same hot call site now has observable conversions and method lookup.
let log = "";
const index = { valueOf() { log += "i"; return 1; } };
const prefix = { [Symbol.toPrimitive]() { log += "p"; return "<"; } };
check(append(prefix, "abc", index, 2, 1) === "<b" && log === "ip", "coercion order");
const receiver = { get slice() { log += "g"; return function() { log += this === receiver ? "t" : "!"; return 7; }; } };
check(append(3, receiver, 0, 2, 1) === 10 && log === "ipgt", "lookup and numeric addition");
const original = String.prototype.slice;
try {
    String.prototype.slice = function() { log += "m"; return "!"; };
    check(append(prefix, "abc", index, 2, 1) === "<!" && log === "ipgtmp", "changed prototype");
} finally { String.prototype.slice = original; }
let caught = false;
try { append(prefix, "abc", { valueOf() { log += "e"; throw 23; } }, 2, 1); }
catch (error) { caught = error === 23; }
check(caught && log === "ipgtmpe", "throw before prefix coercion");
console.log("slice append ok");
