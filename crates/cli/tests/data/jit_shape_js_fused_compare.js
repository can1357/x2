// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// STDOUT-FILE: jit_shape_js_fused_compare.js.out

// The interpreter runs a compare-and-branch inside the `++`/`--`, `x + k` or closure
// variable read before it. Here those pairs cross the immediate-int range (2**46), meet
// NaN and -0, read a binding in its temporal dead zone, take back edges long enough to be
// polled and traced, and fall into a compare that is itself a loop header.
const EDGE = 70368744177663; // 2**46 - 1, the largest immediate int

// `i++`/`i--` then the compare, across the range edge in both directions.
function upAcross(start, n) { let i = start, steps = 0; for (; i < start + n; i++) steps++; return [i, steps]; }
function downAcross(start, n) { let i = start, steps = 0; for (; i > start - n; i--) steps++; return [i, steps]; }
// `x + k`, `k + x` and `x - k` then the compare.
function addAcross(start, n) { let i = start, steps = 0; while (i < start + n) { steps += 1; i += 1; } return [i, steps]; }
function leftAcross(start, n) { let i = start, steps = 0; while (i < start + n) { steps = 1 + steps; i = 1 + i; } return [i, steps]; }
function subAcross(start, n) { let i = start, steps = 0; while (i > start - n) { steps -= 1; i -= 1; } return [i, steps]; }
function bigStep(x) { return [x + EDGE, EDGE + x, x - EDGE, x + 0.5, x - 0.5, 1 - x]; }
function step(x) { let a = x; a++; let b = x; b--; return [a, b, ++x, --x, x++, x--, x]; }

// Every comparison with NaN, -0 and the edge on either side, as taken and untaken branches.
function branches(a, b) {
    let r = "";
    if (a < b) r += "a"; else r += "A";
    if (a <= b) r += "b"; else r += "B";
    if (a > b) r += "c"; else r += "C";
    if (a >= b) r += "d"; else r += "D";
    if (a === b) r += "e"; else r += "E";
    if (a !== b) r += "f"; else r += "F";
    if (a == b) r += "g"; else r += "G";
    if (a != b) r += "h"; else r += "H";
    let n = 0;
    while (a < b && n < 1) { r += "i"; n++; }
    n = 0; do { r += "j"; n++; } while (a >= b && n < 2);
    n = 0; do { r += "k"; n++; } while (a !== b && n < 2);
    return r;
}
function constants(a) {
    let r = "";
    if (a < 5) r += "a"; if (5 < a) r += "b"; if (a <= 5) r += "c"; if (5 <= a) r += "d";
    if (a > 5) r += "e"; if (5 > a) r += "f"; if (a >= 5) r += "g"; if (5 >= a) r += "h";
    if (a === 5) r += "i"; if (5 !== a) r += "j"; if (a == 5) r += "k"; if (5 != a) r += "l";
    return r;
}

// A closure variable read, then the compare: in its dead zone, then initialized.
function deadZone() {
    const count = () => { let n = 0; while (n < limit) n++; return n; };
    let before;
    try { before = count(); } catch (e) { before = e instanceof ReferenceError; }
    let limit = 3;
    const three = count();
    limit = 3000;
    return [before, three, count()];
}

// Back edges through each fused pair, allocating so that polls and collections land on them.
function polled(n) {
    let limit = n;
    const grow = () => { limit += 1; };
    let kept = [];
    let s = 0;
    for (let i = 0; i < n; i++) { s += i; if ((i & 255) === 0) kept = [kept.length, { i }]; }
    let j = 0;
    while (j < n) { s += 2; kept = [j]; j += 1; }
    let k = 0;
    while (k < limit) { s += 3; k += 2; if (k === 10) grow(); }
    for (let d = n; d > 0; d--) s -= 1;
    return [s, j, k, limit, kept.length];
}

// The compare is the loop header: `i++`, `i += 2` or the closure read falls into it once per
// outer iteration, after the loop has been compiled.
function header(n) {
    let total = 0;
    let shared = 1;
    const reset = () => { shared = 1; };
    for (let outer = 0; outer < 60; outer++) {
        let i = 0;
        i++;
        while (true) { if (i >= n) break; total += i; i += 2; }
        let j = -1;
        j += 2;
        while (true) { if (j >= n) break; total += j; j++; }
        reset();
        let k = shared;
        do { if (k >= n) break; total += 1; k += 3; } while (true);
    }
    return total;
}

const values = [-1, 0, -0, 1, 5, 5.5, NaN, Infinity, -Infinity, EDGE, EDGE + 1, -EDGE - 1, -EDGE - 2, "5", null, undefined, true];
function show(v) { return Object.is(v, -0) ? "-0" : String(v); }
let first;
for (let round = 0; round < 3; round++) {
    const out = [];
    for (const start of [0, EDGE - 3, EDGE, -EDGE + 2]) {
        out.push([upAcross(start, 6), downAcross(-start, 6), addAcross(start, 6), leftAcross(start, 6), subAcross(-start, 6)].join(";"));
    }
    for (const a of values) {
        let line = show(a) + ":" + constants(a);
        try { line += " " + bigStep(a).map(show).join(",") + " " + step(a).map(show).join(","); } catch (e) { line += " " + e.constructor.name; }
        for (const b of values) line += " " + branches(a, b);
        out.push(line);
    }
    out.push(deadZone().join(","), polled(4000).join(","), header(40));
    const text = out.join("\n");
    if (round === 0) { first = text; console.log(text); } else console.log(round, text === first);
}
