// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=4 %s
class Box { value = 1; other = 5; }
const box = new Box(), other = new Box(), sym = Symbol();
function read(x) { return x.value; }
function write(x, n) { x.value = n; }
for (let i = 0; i < 100; i++) { write(box, i); read(box); }
Object.defineProperty(box, "value", { get() { return this.other; }, set(n) { this.other = n; }, configurable: true });
let good = true;
for (let i = 0; i < 100; i++) { write(box, i); good &&= read(box) === i; }
Object.defineProperty(box, sym, { get() { return this.value; } });
// STDOUT: true 99 99 1 5
console.log(good, box.other, box[sym], other.value, Reflect.get(box, "value", other));
// STDOUT: false false true
console.log(Reflect.deleteProperty(box, sym), Reflect.set(box, sym, 7), delete box.value);
Object.preventExtensions(box);
// STDOUT: false false
console.log(Reflect.defineProperty(box, "extra", { value: 3 }), Object.isExtensible(box));
