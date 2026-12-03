// RUN: %tiers %s
// STDOUT-FILE: jit_async_side_trace_await.out
// Side traces inside an async function's body that reach one of its awaits or its return:
// they end before it, and the order of the continuations stays the interpreter's.
const order = [];
async function leaf(i) { return i; }
async function body(i, log) {
  let v = i;
  if (i % 3 === 0) {
    v += await leaf(1);
    if (log) order.push("a" + i);
  } else if (i % 3 === 1) {
    v += 2;
    await null;
    if (log) order.push("b" + i);
  } else {
    if (i % 7 === 0) return -1;
    v += await 3;
    if (log) order.push("c" + i);
  }
  for (let k = 0; k < 2; k++) {
    if ((i + k) % 5 === 0) v += await leaf(k);
    else v += k;
  }
  return v;
}
async function drive(n) {
  let total = 0;
  for (let i = 0; i < n; i++) total += await body(i, false);
  return total;
}
console.log(await drive(6000));
const all = await Promise.all([body(0, true), body(1, true), body(2, true), body(3, true), body(4, true), body(14, true)]);
console.log(all.join(","), order.join(" "));
