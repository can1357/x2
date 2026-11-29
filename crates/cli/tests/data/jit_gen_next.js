// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// STDOUT: 63080
// STDOUT: 44850 135000 1200 end true 
// STDOUT: 12005 value,done undefined:true undefined:true undefined:true 3:false undefined:true undefined:true
// STDOUT: 737812 2000

// `gen.next()` stepped from hot loops: the generator bodies are inlined into the loop's trace,
// with `{ value, done }` results that the trace builds virtually and the exits rebuild.

function* lcg(seed) {
    while (true) {
        seed = (Math.imul(1103515245, seed) + 12345) & 0x7fffffff;
        yield seed;
    }
}

// Two generators stepped alternately: each resume writes its own image.
function pairs(n) {
    const a = lcg(0);
    const b = lcg(1);
    let s = 0;
    for (let i = 0; i < n; i++) {
        s += a.next().value % 1000 - b.next().value % 1000;
    }
    return s;
}

// The body changes the type it yields mid-run (int, then float, then string): the trace's
// guards inside the inlined body exit, and the exit rebuilds the suspended frame.
function* drift(n) {
    for (let i = 0; i < n; i++) {
        if (i < 300) yield i;
        else if (i < 600) yield i + 0.5;
        else yield "s" + i;
    }
    return "end";
}

function drifting(n) {
    const g = drift(n);
    let ints = 0, floats = 0, strings = 0, last;
    for (;;) {
        const r = g.next();
        if (r.done) { last = r.value; break; }
        if (typeof r.value === "string") strings += r.value.length;
        else if (Number.isInteger(r.value)) ints += r.value;
        else floats += r.value;
    }
    return [ints, floats, strings, last, g.next().done, g.next().value].join(" ");
}

// Results escape into an array: the virtual results are materialized with both keys in
// order, and a finished generator keeps answering `{ value: undefined, done: true }`.
function* short(k) {
    for (let i = 0; i < k; i++) yield i * 3;
    return k;
}

function escaping(rounds) {
    const kept = [];
    let doneCount = 0;
    for (let r = 0; r < rounds; r++) {
        const g = short(r % 7);
        for (let i = 0; i < 9; i++) {
            const step = g.next();
            if (step.done) doneCount++;
            if (i === 8 || (r % 97 === 3 && i === 1)) kept.push(step);
        }
    }
    const shapes = new Set(kept.map((step) => Object.keys(step).join(",")));
    const values = kept.slice(0, 6).map((step) => `${step.value}:${step.done}`).join(" ");
    return `${doneCount} ${[...shapes].join("|")} ${values}`;
}

// `Generator.prototype.next` replaced mid-loop: the guarded callee exits, and the new
// method runs (it still delegates to the original).
function patched(n) {
    const g = lcg(7);
    const proto = Object.getPrototypeOf(g);
    const original = proto.next;
    let calls = 0;
    let s = 0;
    for (let i = 0; i < n; i++) {
        if (i === n >> 1) {
            proto.next = function (v) { calls++; return original.call(this, v); };
        }
        s = (s + g.next().value) % 1000003;
    }
    proto.next = original;
    return `${s} ${calls}`;
}

console.log(pairs(20000));
console.log(drifting(900));
console.log(escaping(2000));
console.log(patched(4000));
