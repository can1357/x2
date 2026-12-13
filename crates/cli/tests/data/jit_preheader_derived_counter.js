// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 --deopt-stress %s
// STDOUT: 918

// j is derived from the updated i, not from its own header value. Widening
// its update in the preheader must not freeze the body's index i + 2.
function f(arr) {
  let i = 0, j = 0, sum = 0;
  for (let iter = 0; iter < 20; iter++) {
    sum += j + arr[i] + arr[i + 2];
    i = i + 1;
    sum += arr[i];
    j = i + 2;
  }
  return sum;
}
const arr = new Int32Array(50);
for (let k = 0; k < 50; k++) arr[k] = k + 1;
console.log(f(arr));
