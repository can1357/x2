// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s

// Accumulators that leave the int range (2**46) and are floats from then on. Each loop's
// trace loads its accumulator as an int: the type check fails at every later pass.

// The check exits inside the iteration (the loop's anchor is the multiply).
function plain(n) {
    let s = 0;
    for (let i = 0; i < n; i++) s += i * 1048576;
    return s;
}

function* squares(n) {
    for (let i = 0; i < n; i++) yield i * i;
}

// The check is the trace's first guard: its exit resumes at the loop's own anchor.
function consumed(n) {
    let s = 0;
    for (const v of squares(n)) s += v;
    return s;
}

// Two recurrences that feed each other change type together.
function fib(n) {
    let a = 0, b = 1;
    for (let i = 0; i < n; i++) {
        const t = a + b;
        a = b;
        b = t;
    }
    return a;
}

// STDOUT: 20971415142400000 2666646666700000 true
console.log(plain(200000), consumed(200000), fib(1200) > 1e200);
