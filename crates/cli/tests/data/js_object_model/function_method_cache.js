// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=4 %s
// STDOUT: function_method_cache.out
const first = function (x) { return this.base + x; };
const second = function (x) { return this.base - x; };
const ctx = {base: 6};
function invoke(f) { return f.call(ctx, 2); }
for (let i = 0; i < 150; i++) {
    if (invoke(first) !== 8 || invoke(second) !== 4) throw Error("cold callable");
}
Object.defineProperty(first, "call", {get(){ return () => 3; }, configurable:true});
console.log(invoke(first), invoke(second));
delete first.call;
Object.setPrototypeOf(first, {call(){return 11;}});
console.log(invoke(first), invoke(second));
Object.setPrototypeOf(first, Function.prototype);
console.log(invoke(first));
