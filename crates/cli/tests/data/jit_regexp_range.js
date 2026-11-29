// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// STDOUT: jit_regexp_range.js.out

function check(ok, msg) { if (!ok) throw new Error(msg); }
function count(re, text, n) {
    let hits = 0;
    for (let i = 0; i < n; ++i) if (re.test(text)) ++hits;
    return hits;
}

const whole = /^[b-f]*$/;
const search = /[\u0100-\u017f]/u;
const run = "b".repeat(35);
function capturedTests(inputs) {
    let score = 0;
    for (let i = 0; i < 200; ++i) {
        const text = inputs[i & 1];
        if (whole.test(text)) score += 1;
        if (search.test(text)) score += 2;
    }
    return score;
}
check(capturedTests([run, "xxĀ"]) === 300, "captured predicates with changing subjects");
check(count(whole, run, 200) === 200 && count(search, run, 200) === 0, "same site, different range programs");
for (const i of [0, 1, 15, 16, 17, 31, 32, 34]) {
    const nonmember = run.slice(0, i) + "Ā" + run.slice(i + 1);
    check(count(whole, nonmember, 4) === 0 && count(search, nonmember, 4) === 4, "BMP block and tail");
    check(count(whole, run.slice(0, i) + "\n" + run.slice(i + 1), 4) === 0, "ASCII block and tail");
}
check(count(search, "😀Ā", 4) === 4 && count(search, "\ud800", 4) === 0, "wide search and lone surrogate");
check(count(whole, "", 4) === 4 && count(search, "", 4) === 0, "empty quantifier versus search");
const bounded = /^[\x00-\xff]{2,3}$/;
for (const text of ["", "a", "éaaa", "a😀"]) check(count(bounded, text, 4) === 0, "bounds or nonmember");
for (const text of ["éa", "a\0c"]) check(count(bounded, text, 4) === 4, "covered Latin-1 width");

// An integer may change without affecting this read-only matcher; an object
// must undergo ToLength once, even though its result will not be used.
whole.lastIndex = 13;
check(count(whole, run, 200) === 200 && whole.lastIndex === 13, "integer index preserved");
let conversions = 0;
whole.lastIndex = { valueOf() { ++conversions; return 13; } };
check(count(whole, run, 9) === 9 && conversions === 9, "observable lastIndex on nonglobal test");
whole.lastIndex = 0;
check(count(whole, run, 200) === 200, "rewarm intrinsic");
let execGets = 0;
Object.defineProperty(whole, "exec", { configurable: true, get() { ++execGets; return () => null; } });
check(count(whole, run, 9) === 0 && execGets === 9, "own exec getter exactly once");
delete whole.exec;

const clean = /^[b-f]*$/;
check(count(clean, run, 200) === 200, "warm fresh receiver");
const original = RegExp.prototype.exec;
try {
    RegExp.prototype.exec = function () { return null; };
    check(count(clean, run, 9) === 0, "prototype exec invalidation");
} finally { RegExp.prototype.exec = original; }
let strings = 0;
const subject = { toString() { ++strings; clean.exec = () => null; return run; } };
check(count(clean, subject, 1) === 0 && strings === 1, "subject coercion before exec lookup");
const global = /[b-f]/g;
check(count(global, "b", 4) === 2 && global.lastIndex === 0, "global program remains stateful");
console.log("regexp range ok");
