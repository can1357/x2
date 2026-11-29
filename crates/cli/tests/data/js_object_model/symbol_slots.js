// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=4 %s
const a = Symbol("key"), b = Symbol("key");
class Holder { [a] = 0; }
const first = new Holder(), second = new Holder();
delete second[a];
second[b] = 10;
function step(obj, key) { const old = obj[key]; obj[key] = old + 1; return old; }
for (let i = 0; i < 100; i++) { step(first, a); step(second, b); }
// STDOUT: 100 110 undefined undefined
console.log(first[a], second[b], second[a], first[b]);
let saved = 3;
Object.defineProperty(second, b, { get() { return saved; }, set(n) { saved = 2 * n; } });
// STDOUT: 3 8 100
console.log(step(second, b), saved, first[a]);
