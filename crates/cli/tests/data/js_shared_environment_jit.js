// RUN: %tiers %s
// RUN: --jit=on --jit-hotloop=2 %s
// RUN: --deopt-stress %s
// STDOUT-FILE: js_shared_environment_jit.out
// Hot loops inside an activation: the environment is found in the slot (state B),
// created in the trace (state A), conditionally created, and read by inlined callees.
function hot(n, k) {
  let total = 0;
  const scale = k + 1;
  const fs = [];
  for (let i = 0; i < n; i++) {
    const add = (v) => (total += v * scale);     // per-iteration? captures total, scale: shared
    const get = () => total + k;
    add(i);
    if (i % 7 === 3) fs.push(get);
    if (i % 5 === 0) { const both = () => add(1) + get(); total += both() & 1; }
  }
  return total + fs.length + (fs.length ? fs[fs.length - 1]() : 0);
}
function lateSite(n, flag) {
  let acc = 0;
  const base = n * 2;
  let first;
  for (let i = 0; i < n; i++) {
    if (flag && i > n - 3) { first = () => acc + base; acc += first(); }
    acc += i;
  }
  const tail = () => acc - base;
  const more = (d) => (acc += d);
  more(3);
  return [tail(), first ? first() : -1].join(":");
}
function nested(n) {
  let sum = 0;
  for (let i = 0; i < n; i++) {
    const o = (function (a, b) {
      const c = a ^ b;
      let m = 0;
      return { x: () => a + c, y: () => b + c + m, z: (v) => (m += v), w: () => () => a + b + c + m };
    })(i, n);
    o.z(i & 3);
    sum += o.x() + o.y() + o.w()();
  }
  return sum;
}
function* genHot(n) {
  let s = 0;
  const step = 3;
  for (let i = 0; i < n; i++) {
    const f = () => s + step;
    const g = (v) => (s += v);
    g(i);
    if (i % 16 === 0) yield f;
  }
  return () => s;
}
const out = [];
for (let r = 0; r < 30; r++) {
  const a = hot(50 + r, r);
  const b = lateSite(40, r % 2 === 0);
  const c = nested(60);
  let d = 0;
  const it = genHot(64);
  for (let v = it.next(); ; v = it.next()) { d += v.value(); if (v.done) break; }
  if (r % 9 === 0 || r === 29) out.push([r, a, b, c, d].join(" "));
}
console.log(out.join("\n"));
