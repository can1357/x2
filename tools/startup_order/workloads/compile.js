// First-compile workload for generate.py (ADR 0212), run before jit.js: one small integer loop,
// the shape of most programs' first hot loop, so the code its compile runs comes first in the
// compilation block. The loop body uses the common integer operators, so their recorders are
// among it.

function mix(n) {
  let total = 0;
  for (let i = 0; i < n; i++) {
    total += (i ^ 3) + (i & 7) - (i | 1) + i * 2 + (i << 1) + (i >> 1) + Math.floor(i / 3) + (i % 5);
    if (total > 2 ** 40) total = 0;
  }
  return total;
}

console.log(mix(5000));
