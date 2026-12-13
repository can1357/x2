// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 --deopt-stress %s
// STDOUT: 39,38,37,36,35,34,33,32,31,30,29,28,27,26,25,24,23,22,21,20,19,18,17,16,15,14,13,12,11,10,9,8,7,6,5,4,3,2,1,0
// STDOUT: part=-4000

// Two loop-carried counters compared against each other (`i < j`) while indexing an array:
// `preheader_wide_counters` must not emit a preheader `CONV int.i64` on the other counter
// (which is loop-varying, not an invariant limit), or body CSE reuses the frozen preheader
// index across all iterations.
function reverseInPlace(n) {
  const a = [];
  for (let i = 0; i < 40; i++) a.push(i);
  for (let k = 0; k < n; k++) {
    for (let i = 0, j = a.length - 1; i < j; i++, j--) {
      const t = a[i];
      a[i] = a[j];
      a[j] = t;
    }
  }
  return a.join(",");
}

function partitionSum(arr) {
  let i = 0;
  let j = arr.length - 1;
  let acc = 0;
  while (i < j) {
    acc += arr[i] * 3 - arr[j];
    i++;
    j--;
  }
  return acc;
}

const arr = new Int32Array(40);
for (let i = 0; i < 40; i++) arr[i] = i * 7 + 1;
let total = 0;
for (let r = 0; r < 40; r++) total += partitionSum(arr);

console.log(reverseInPlace(41));
console.log("part=" + total);
