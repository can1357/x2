// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// STDOUT: jit_js_destructuring_shape.js.out

// Array destructuring, spread and `for … of` over arrays: every loop traces without a
// generic interpreter step.
function main() {
  let a = 0, b = 1, s = 0;
  const pair = [3, 4];
  const v = [];
  for (let i = 0; i < 64; i++) v.push(i);
  for (let i = 0; i < 2000; i++) {
    [a, b] = [b, (a + b) % 1000003];
    const [x, y = 0] = pair;
    const [h, ...t] = pair;
    const w = [...pair, i];
    for (const e of pair) s += e;
    s += x + y + h + t.length + w.length;
    const j = i % 63;
    [v[j], v[j + 1]] = [v[j + 1], v[j]];
  }
  console.log(a, b, s, v[0]);
}
main();
