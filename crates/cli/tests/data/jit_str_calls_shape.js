// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// STDOUT: jit_str_calls_shape.js.out

// One loop with a split-join and `charAt`/`at` reads, in and out of range.
function run(n) {
  const s = "alpha,beta,gamma";
  let total = 0;
  let hits = 0;
  for (let i = 0; i < n; i++) {
    total += s.split(",").join(" | ").length;
    if (s.charAt(i % 20) === "a") hits++;
    if (s.at(-1 - (i % 20)) === undefined) hits++;
  }
  return total + " " + hits;
}
console.log(run(3000));
