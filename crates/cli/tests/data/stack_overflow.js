// RUN: --jit=off --baseline=off %s
// RUN: --jit=off --baseline=always %s
// RUN: --jit=on --baseline=off %s
// RUN: %s
// STDOUT: true RangeError Maximum call stack size exceeded. true
// STDOUT: true false true true
// STDOUT: RangeError: Maximum call stack size exceeded.
// STDOUT: true RangeError: Maximum call stack size exceeded.
// STDOUT: true
// STDOUT: true
// STDOUT: 1 1
// STDOUT: 60002
// STDOUT: true RangeError: Maximum call stack size exceeded.
// STDOUT: true RangeError: Maximum call stack size exceeded.
// STDOUT: true RangeError: Maximum call stack size exceeded.
// STDOUT: true RangeError: Maximum call stack size exceeded.
// STDOUT: true RangeError: Maximum call stack size exceeded.
// STDOUT: 2000 {"a":[1]} 1,2
// STDOUT: after
// STDERR: empty.out
function f(n) { return f(n + 1) + 1; }
try { f(0); } catch (e) {
  console.log(e instanceof RangeError, e.name, e.message, e.constructor === RangeError);
  const d = Object.getOwnPropertyDescriptor(e, "message");
  console.log(d.value === e.message, d.enumerable, d.writable, d.configurable);
  console.log(e.stack.split("\n")[0]);
}
const g = (n) => g(n + 1);
try { g(0); } catch (e) { console.log(e instanceof RangeError, String(e)); }
class A { constructor() { new A(); } }
try { new A(); } catch (e) { console.log(e instanceof RangeError); }
try { JSON.stringify((function deep(o, d) { return d ? deep({a: o}, d - 1) : o; })({}, 1e6)); }
catch (e) { console.log(e instanceof RangeError); }

function callback() { return [0].map(callback); }
let object = {}, array = [1], proxy = { a: 1 };
for (let i = 0; i < 100000; i++) {
  object = { a: object };
  array = [array];
  proxy = new Proxy(proxy, {});
  if (i === 999) console.log(array.join(), array.flat(Infinity).length);
  if (i === 9999) console.log(JSON.stringify(object).length);
}
for (const overflow of [callback, () => JSON.stringify(object), () => array.join(),
                        () => array.flat(Infinity), () => proxy.a]) {
  try { overflow(); } catch (e) { console.log(e instanceof RangeError, String(e)); }
}

function finite(n) { return n ? finite(n - 1) + 1 : 0; }
console.log(finite(2000), JSON.stringify({ a: [1] }), [[1], [2]].join());
console.log("after");
