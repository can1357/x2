// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 --deopt-stress %s
// STDOUT: 212000

// The preheader proves b.length + 20 <= a.length. That covers the first
// load, but the same index reaches the end of b halfway through the loop.
function sum(a, b) {
  let s = 0;
  for (let i = 0; i < b.length; i++) {
    const x = a[i + 20];
    const y = b[i + 20];
    if (y === undefined) break;
    s += x + y;
  }
  return s;
}

const a = new Int32Array(100);
const b = new Int32Array(40);
for (let i = 0; i < 100; i++) a[i] = i + 1;
for (let i = 0; i < 40; i++) b[i] = 1000 + i;
let total = 0;
for (let r = 0; r < 10; r++) total += sum(a, b);
console.log(total);
