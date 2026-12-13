// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 --deopt-stress %s
// STDOUT: 3452 3489 3526 3563 3600
// STDOUT: 75866302318753 -81363860453045 3881

const data = new Int32Array(201);
for (let i = 0; i < data.length; ++i) data[i] = i * 17 - 103;

// The strip-unrolled index j widens to i64. The product still depends on the
// independent int counter i, whose endpoint check can fail after the pre-roll.
function sample(n, scale) {
  let value = 0;
  for (let i = 1, j = 0; i < n && j < 201; ++i, j += 2) {
    value = data[j] + i * scale;
  }
  return value;
}

console.log(sample(98, 3), sample(99, 3), sample(100, 3), sample(101, 3), sample(103, 3));
console.log(sample(70, 2 ** 40), sample(75, -(2 ** 40)), sample(99, 7));
