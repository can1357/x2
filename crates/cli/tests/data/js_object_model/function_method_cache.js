// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=4 %s
const first = function (x) { return this.base + x; };
const second = function (x) { return this.base - x; };
const ctx = {base: 6};
function invoke(f) { return f.call(ctx, 2); }
for (let i = 0; i < 150; i++) {
    if (invoke(first) !== 8 || invoke(second) !== 4) throw Error("cold callable");
}
Object.defineProperty(first, "call", {get(){ return () => 3; }, configurable:true});
// STDOUT: 3 4
console.log(invoke(first), invoke(second));
delete first.call;
Object.setPrototypeOf(first, {call(){return 11;}});
// STDOUT: 11 4
console.log(invoke(first), invoke(second));
Object.setPrototypeOf(first, Function.prototype);
// STDOUT: 8
console.log(invoke(first));
