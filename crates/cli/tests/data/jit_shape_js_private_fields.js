// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// STDOUT: private fields ok

function check(ok, why) { if (!ok) throw Error(why); }
class Counter {
    #count = 0;
    #step;
    constructor(step) { this.#step = step; }
    bump() { this.#count += this.#step; return this.#count; }
    has(o) { return #count in o; }
}
class Pair extends Counter {
    #left;
    #right;
    constructor(left, right) { super(1); this.#left = left; this.#right = right; }
    sum() { return this.#left + this.#right + this.bump(); }
}
function bumps(n) {
    const counter = new Counter(2);
    let sum = 0;
    for (let i = 0; i < n; i++) sum += counter.bump();
    return sum;
}
function allocations(n) {
    let sum = 0;
    for (let i = 0; i < n; i++) sum += new Pair(i, 1).sum();
    return sum;
}
function brandChecks(n) {
    const counter = new Counter(1);
    const pair = new Pair(1, 2);
    let sum = 0;
    for (let i = 0; i < n; i++) sum += (counter.has(counter) ? 1 : 0) + (counter.has(pair) ? 10 : 0);
    // A receiver without the brand keeps its (absent) elements aside: checked once, cold.
    return sum + (counter.has({}) ? 100 : 0);
}
check(bumps(1000) === 1001000, "bumps");
check(allocations(1000) === 501500, "allocations");
check(brandChecks(1000) === 11000, "brand checks");
console.log("private fields ok");
