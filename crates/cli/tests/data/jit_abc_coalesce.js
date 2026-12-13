// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 --deopt-stress %s
// STDOUT: warm=77760 oobMid=2004641
// STDOUT: warmLast=82560 oobLast=100004278
// STDOUT: swapWarm=66160 swapHit=12001285

// ABC coalescing across same-index typed-array loads:
// 1) Shorter array in the middle or at the end goes out of bounds after warm-up:
//    the coalesced MIN(len) guard must exit and JS must observe `undefined`.
// 2) An array property mutated between iterations breaks invariant-length coalescing.

function sumFour(a0, a1, a2, a3, idx, n) {
  let sum = 0;
  let undefs = 0;
  for (let j = 0; j < n; j++) {
    const c = idx[j];
    const v0 = a0[c];
    const v1 = a1[c];
    const v2 = a2[c];
    const v3 = a3[c];
    if (v0 === undefined) undefs += 1; else sum += v0;
    if (v1 === undefined) undefs += 10; else sum += v1;
    if (v2 === undefined) undefs += 100; else sum += v2;
    if (v3 === undefined) undefs += 1000; else sum += v3;
  }
  return sum + undefs * 100000;
}

// Same-index loads where `holder.b` is swapped to a shorter Int32Array mid-loop.
function sumWithSwap(holder, shortArr, idx, n, swapAt) {
  let sum = 0;
  let undefs = 0;
  for (let j = 0; j < n; j++) {
    const c = idx[j];
    const v0 = holder.a[c];
    const v1 = holder.b[c];
    if (v0 === undefined) undefs += 1; else sum += v0;
    if (v1 === undefined) undefs += 10; else sum += v1;
    if (j === swapAt) {
      holder.b = shortArr;
    }
  }
  return sum + undefs * 100000;
}

const a0 = new Int32Array(64);
const a1Short = new Int32Array(16);
const a2 = new Int32Array(64);
const a3Short = new Int32Array(12);
const aFull = new Int32Array(64);
for (let i = 0; i < 64; i++) {
  a0[i] = i * 3 + 1;
  a2[i] = i * 7 + 2;
  aFull[i] = i * 11 + 5;
}
for (let i = 0; i < 16; i++) a1Short[i] = i * 5 + 3;
for (let i = 0; i < 12; i++) a3Short[i] = i * 13 + 4;

const idxIn = new Uint8Array(32);
for (let i = 0; i < 32; i++) idxIn[i] = i % 10;

// Warm up with all indices < 10 (in bounds for all 4 arrays).
let warm = 0;
for (let r = 0; r < 20; r++) {
  warm += sumFour(a0, a1Short, a2, aFull, idxIn, 32);
}
// Now index 20..25: in bounds for a0, a2, aFull (len 64), OOB for a1Short (len 16).
const idxOobMid = idxIn.slice();
idxOobMid[15] = 20;
idxOobMid[27] = 31;
const oobMid = sumFour(a0, a1Short, a2, aFull, idxOobMid, 32);

// Shortest array is LAST (a3Short len 12): warm in-bounds, then hit index 14 (OOB for a3Short only).
let warmLast = 0;
for (let r = 0; r < 20; r++) {
  warmLast += sumFour(a0, a1Short, a2, a3Short, idxIn, 32);
}
const idxOobLast = idxIn.slice();
idxOobLast[12] = 14;
const oobLast = sumFour(a0, a1Short, a2, a3Short, idxOobLast, 32);

// Holder swap mid-loop: warm without swap, then swap holder.b to a3Short (len 12) at j=8 while idx has 15 later.
const idxSwap = new Uint8Array(24);
for (let i = 0; i < 24; i++) idxSwap[i] = i < 12 ? (i % 10) : 15;
let swapWarm = 0;
for (let r = 0; r < 20; r++) {
  const h = { a: a0, b: aFull };
  swapWarm += sumWithSwap(h, a3Short, idxSwap, 24, 99);
}
const h2 = { a: a0, b: aFull };
const swapHit = sumWithSwap(h2, a3Short, idxSwap, 24, 8);

console.log("warm=" + warm + " oobMid=" + oobMid);
console.log("warmLast=" + warmLast + " oobLast=" + oobLast);
console.log("swapWarm=" + swapWarm + " swapHit=" + swapHit);
