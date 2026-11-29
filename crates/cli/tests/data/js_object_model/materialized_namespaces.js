// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=4 %s
class Counter { value = 0; read() { return this.value; } }
function full(reverse) {
    const obj = new Counter();
    delete obj.value;
    for (let i = 0; i < 80; i++) {
        if (i === (reverse ? 16 : 48)) obj.value = 0;
        obj["p" + (reverse ? 79-i : i)] = i;
    }
    return obj;
}
function step(obj) { obj.value += 1; return obj.read(); }
const a = full(false), b = full(true);
for (let i = 0; i < 200; i++) { step(a); step(b); }
// STDOUT: 201 201 0 79
console.log(step(a), step(b), a.p0, b.p0);
b.read = function () { return -this.value; };
// STDOUT: 202 -202
console.log(step(a), step(b));
delete b.read;
let saved = 7;
Object.defineProperty(b, "value", {get() { return saved; }, set(v) { saved = 2*v; }});
// STDOUT: 203 16 16
console.log(step(a), step(b), saved);
