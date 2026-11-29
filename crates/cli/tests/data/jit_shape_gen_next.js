// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// STDOUT: 1490058 0 0end0true,0end1true,1end2true,3end3true 244650 boom 700 true 8991

// `g.next()` and `g.next(v)` of JS generators in a hot loop: the bodies are inlined (no
// generic step), with their `{ value, done }` results; exhaustion, a throw in a body and a
// prototype override changed under a trace keep the interpreter's answers.
function* lcg(seed) {
    while (true) {
        seed = (Math.imul(1103515245, seed) + 12345) & 0x7fffffff;
        yield seed;
    }
}

function* acc() {
    let total = 0;
    while (true) total = (total + (yield total)) | 0;
}

function steps(n) {
    const a = lcg(0);
    const b = acc();
    b.next(99);
    let s = 0;
    for (let i = 0; i < n; i++) s = (s + a.next().value % 1000 - b.next(i).value % 7) | 0;
    return s + " " + b.next().value;
}

function* finite(n) {
    for (let i = 0; i < n; i++) yield i;
    return "end" + n;
}

function exhaust() {
    const out = [];
    for (let k = 0; k < 200; k++) {
        const g = finite(k % 4);
        let r;
        let total = 0;
        while (!(r = g.next()).done) total += r.value;
        out.push(total + r.value + g.next().done);
    }
    return out.slice(-4).join(",");
}

function* thrower(limit) {
    let i = 0;
    while (true) {
        if (i === limit) throw new Error("boom " + i);
        yield i++;
    }
}

function throws() {
    const g = thrower(700);
    let s = 0;
    try {
        for (;;) s += g.next().value;
    } catch (e) {
        return s + " " + e.message + " " + g.next().done;
    }
}

function overrides() {
    const base = { m() { return 1; } };
    const mid = {};
    Object.defineProperty(mid, "hidden", { value: 2, enumerable: false });
    Object.setPrototypeOf(mid, base);
    const object = Object.create(mid);
    let s = 0;
    for (let i = 0; i < 1500; i++) {
        s += object.m() + object.hidden;
        if (i === 1000) Object.setPrototypeOf(mid, { m() { return 10; } });
    }
    return s;
}

console.log(steps(3000), exhaust(), throws(), overrides());
