// RUN: %tiers %s
// RUN: --jit=on --baseline=off --jit-hotloop=4 %s
// RUN: --jit=on --jit-stress %s
// STDOUT: float 4.75|-2|NaN|3|NaN|1|3|3|NaN|-4|-0|1
// STDOUT: max 7|7|2|-0|3|9
// STDOUT: overflow 7036874417766300|-17|7036874417766000|109951162777600|500|7036874417766300|-3
// STDOUT: untaken 41|42|70368744177666|44|10|46
// STDOUT: store 1,2,3,0,0,0,0,9 skipped 4
// STDOUT: elements 1.5,0.10000000149011612,0,NaN|2.5,-0.2,1,NaN|4,6,0,12
// STDOUT: slots 16|-12|16|-12|16|-12
// STDOUT: truthy 1.5,2.5,2.5,2.5,1.5,2.5,1.5|5,6,5,6
// STDOUT: predicate true,false,true,false,false,true,true,true
// STDOUT: unaries 27|-19.5|-0,0,-3,70368744177664,70368744177664,8.5,NaN

// Small numeric diamonds (`c ? a : b`, `if (c) x = …; else y = …;`) record both arms and
// merge them with SELECT. Each loop runs a stable phase long enough to compile, then values
// that break what the recording saw: NaN and -0 operands, int overflow inside either arm,
// typed stores whose index is out of bounds only on the arm not taken.

function show(x) { return Object.is(x, -0) ? '-0' : String(x); }

// Ternary on floats: both arms observed; NaN fails `>=` (else arm); -0 >= 0 holds.
function float(xs, ys) {
    const out = [];
    for (let i = 0; i < xs.length; i++) {
        const a = xs[i], b = ys[i];
        const r = a >= b ? a - (b - 1) : b * (a - 2);
        out.push(r);
    }
    return out;
}
{
    const xs = [], ys = [];
    for (let i = 0; i < 40; i++) { xs.push(i * 0.25); ys.push(5 - i * 0.125); }
    const tail = [[4.75, 1], [-0, 1], [NaN, 1], [2, 0], [1, NaN], [-0, -0], [2.5, 0.5], [1.75, -0.25], [Infinity, Infinity], [0, 2], [-1, 0], [-0, 0]];
    for (const [a, b] of tail) { xs.push(a); ys.push(b); }
    console.log('float ' + float(xs, ys).slice(40).map(show).join('|'));
}

// If-only running max: `if (m < x) m = x;` keeps m live after the join.
function runningMax(xs) {
    const out = [];
    let m = -Infinity;
    for (let i = 0; i < xs.length; i++) {
        const x = xs[i];
        if (m < x) m = x;
        if (i % 8 === 7) { out.push(m); m = xs[i] - 100; }
    }
    return out;
}
{
    const xs = [];
    for (let i = 0; i < 48; i++) xs.push((i * 5) % 8 - 0.5 + (i >> 3));
    runningMax(xs);
    const ys = [1, 7, 3, 2, 0, 5, 6, 4, NaN, 1, 2, 3, 4, 5, 6, 7, 1, 2, NaN, 2, 2, 2, 2, 2,
        -0, 0, -0, 0, -0, -0, -0, -0, 3, 1, 2, 1, 2, 1, 2, 1, 9, 1, 1, 1, 1, 1, 1, 1];
    // m restarts at the group's last value - 100 (NaN after a NaN); nothing is above NaN.
    console.log('max ' + runningMax(ys).map(show).join('|'));
}

// Int arms: an overflow past the immediate range inside the taken arm exits at the branch.
function overflow(xs, k) {
    const out = [];
    for (let i = 0; i < xs.length; i++) {
        const x = xs[i];
        let y;
        if (x > 0) { y = x * k; } else { y = x - 3; }
        out.push(y);
    }
    return out;
}
{
    const xs = [];
    for (let i = 0; i < 40; i++) xs.push(i % 3 === 0 ? -i : i);
    overflow(xs, 2);
    // 2 ** 46 - 1 is the largest immediate int.
    const big = 2 ** 46 - 1;
    const r = overflow(xs.concat([big, -14, big - 3, 2 ** 40, 5, big, 0]), 100).slice(40);
    console.log('overflow ' + r.map(show).join('|'));
}

// The arm not taken overflows: the recorded int add would exit, the interpreter takes the
// other arm, whose result is exact.
function untaken(cs, xs) {
    const out = [];
    for (let i = 0; i < cs.length; i++) {
        const x = xs[i];
        const y = cs[i] ? i + 1 : x + 3;
        out.push(y);
    }
    return out;
}
{
    const cs = [], xs = [];
    for (let i = 0; i < 40; i++) { cs.push(i & 1); xs.push(i); }
    untaken(cs, xs);
    const big = 2 ** 46 - 1;
    const r = untaken(cs.concat([1, 1, 0, 1, 0, 1]), xs.concat([big, big, big, big, 7, big])).slice(40);
    console.log('untaken ' + r.map(show).join('|'));
}

// A typed store in one arm: indices past the end (and negative ones) only when the arm is
// not taken (`k < 8` false) or taken with no effect (`-1`).
function store(out, ks, vs) {
    let skipped = 0;
    for (let i = 0; i < ks.length; i++) {
        const k = ks[i];
        let s = 0;
        if (k < 8) { out[k] = vs[i]; s = 1; } else { s = 2; }
        skipped += s - 1;
    }
    return skipped;
}
{
    const out = new Uint8Array(8);
    const ks = [], vs = [];
    for (let i = 0; i < 40; i++) { ks.push(i % 3 === 0 ? 8 + i : 3 + (i & 3)); vs.push(0); }
    store(out, ks, vs);
    const pk = [0, 1, 2, 100, 7, 8, 1000, -1, 2 ** 40], pv = [1, 2, 3, 4, 9, 6, 7, 8, 9];
    const skipped = store(out, pk, pv);
    console.log('store ' + Array.from(out).join(',') + ' skipped ' + skipped);
}

// Float32, Float64 and Int32 element stores selected by the arms, both arms storing.
function elements(f32, f64, i32, xs) {
    for (let i = 0; i < xs.length; i++) {
        const x = xs[i], j = i & 3;
        if (x >= 0) { f32[j] = x; f64[j] = x + 1; } else { f32[j] = -x; f64[j] = x * 2; }
        if (i % 2 === 0) i32[j] = x * 3; else i32[j] = (j + 1) * 3;
    }
}
{
    const f32 = new Float32Array(4), f64 = new Float64Array(4), i32 = new Int32Array(4);
    const xs = [];
    for (let i = 0; i < 40; i++) xs.push(i - 20.5);
    xs.push(1.5, 0.1, -0, NaN, 1.5, -0.1, 0, NaN);
    elements(f32, f64, i32, xs);
    const all = [f32, f64, i32].map((a) => Array.from(a).map(show).join(','));
    console.log('elements ' + all.join('|'));
}

// The arms write different slots; both stay live after the join.
function slots(xs) {
    let p = 0, q = 0;
    const out = [];
    for (let i = 0; i < xs.length; i++) {
        const x = xs[i];
        if (x & 1) { p = x * 2 + p; } else { q = q - x; }
        if (i % 10 === 9) { out.push(p, q); p = 0; q = 0; }
    }
    return out;
}
{
    const xs = [];
    for (let i = 0; i < 30; i++) xs.push(i % 5);
    console.log('slots ' + slots(xs).join('|'));
}

// Truth tests: a float (0, -0 and NaN are false) and an int.
function truthy(fs, ns) {
    const a = [], b = [];
    for (let i = 0; i < fs.length; i++) {
        const f = fs[i];
        let v = 2.5;
        if (f) v = 1.5;
        a.push(v);
    }
    for (let i = 0; i < ns.length; i++) b.push(ns[i] ? 5 : 6);
    return [a, b];
}
{
    const fs = [], ns = [];
    for (let i = 0; i < 40; i++) { fs.push(i & 1 ? 0.5 : 0); ns.push(i & 2); }
    truthy(fs, ns);
    const [a, b] = truthy(fs.concat([0.25, 0, -0, NaN, -3, 0, Infinity]), ns.concat([7, 0, -1, 0]));
    console.log('truthy ' + a.slice(40).join(',') + '|' + b.slice(40).join(','));
}

// A comparison as an arm value: bools merge too.
function predicate(xs, ys, cs) {
    const out = [];
    for (let i = 0; i < xs.length; i++) {
        const x = xs[i], y = ys[i];
        const ok = cs[i] ? x < y : x === y;
        out.push(ok);
    }
    return out;
}
{
    const xs = [], ys = [], cs = [];
    for (let i = 0; i < 40; i++) { xs.push(i * 0.5); ys.push(10); cs.push(i & 1); }
    predicate(xs, ys, cs);
    const r = predicate(xs.concat([1, NaN, -0, NaN, 5, 0, 2, 2]), ys.concat([2, 1, 0, NaN, 1, -0, 3, 2]), cs.concat([1, 1, 0, 0, 1, 0, 1, 0]));
    console.log('predicate ' + r.slice(40).join(','));
}

// Unary arms: `++`/`--` counters and negation, an int `-x` whose operand later is 0 (-0).
function unaries(xs) {
    let n = 0, m = 0.5;
    const out = [];
    for (let i = 0; i < xs.length; i++) {
        const x = xs[i];
        if (x > 2) n++; else m--;
        out.push(x < 4 ? -x : x + 1);
    }
    return [n, m, out.slice(40).map(show).join(',')];
}
{
    const xs = [];
    for (let i = 0; i < 40; i++) xs.push(1 + i % 5);
    console.log('unaries ' + unaries(xs.concat([0, -0, 3, 2 ** 46 - 1, -(2 ** 46), 7.5, NaN])).join('|'));
}
