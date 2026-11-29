// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// STDOUT: jit_str_compare_shape.js.out

// One loop with the fused compares: string relational operators, `toLowerCase` equality,
// `slice`/`substring` equality and `.length`.
function run(n) {
  const xs = ["Hello", "WORLD", "caf\u00e9", "Stra\u00dfe"];
  const ys = ["hello", "world", "CAF\u00c9", "STRASSE"];
  const s = "hello world";
  let x = "";
  let y = "";
  let count = 0;
  for (let i = 0; i < n; i++) {
    x = xs[i % 4];
    y = ys[i % 4];
    if (x.toLowerCase() === y.toLowerCase()) count++;
    if (x.toUpperCase() !== "WORLD") count++;
    if (x < y) count++;
    const a = i % 7;
    if (s.slice(a, a + 5) === "world") count++;
    if (s.substring(a + 5, a) === "world") count++;
    count += s.slice(a).length + s.substring(a, 3).length;
  }
  return count;
}
console.log(run(3000));
