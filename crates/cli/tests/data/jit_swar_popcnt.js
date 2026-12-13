// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 --deopt-stress %s
// STDOUT: edges=0,1,32,31,1,32,16,16,2,16,16
// STDOUT: pop=34620 mask=35430 mul=43770 s23=69240
// STDOUT: side=-361 wide=2070

// 32-bit SWAR popcount fold (-> POPCNT) across edge values, deterministic random int32s,
// and near-miss sequences that must NOT fold to POPCNT.
function popcount(x) {
  x -= (x >>> 1) & 0x55555555;
  x = (x & 0x33333333) + ((x >>> 2) & 0x33333333);
  x = (x + (x >>> 4)) & 0x0f0f0f0f;
  return Math.imul(x, 0x01010101) >>> 24;
}

// Near-miss 1: wrong mask constant (0x55555554 instead of 0x55555555).
function nearMissMask(x) {
  x -= (x >>> 1) & 0x55555554;
  x = (x & 0x33333333) + ((x >>> 2) & 0x33333333);
  x = (x + (x >>> 4)) & 0x0f0f0f0f;
  return Math.imul(x, 0x01010101) >>> 24;
}

// Near-miss 2: wrong multiplier constant (0x01010102 instead of 0x01010101).
function nearMissMulConst(x) {
  x -= (x >>> 1) & 0x55555555;
  x = (x & 0x33333333) + ((x >>> 2) & 0x33333333);
  x = (x + (x >>> 4)) & 0x0f0f0f0f;
  return Math.imul(x, 0x01010102) >>> 24;
}

// Near-miss 3: wrong final shift (>>> 23 instead of >>> 24).
function nearMissShift23(x) {
  x -= (x >>> 1) & 0x55555555;
  x = (x & 0x33333333) + ((x >>> 2) & 0x33333333);
  x = (x + (x >>> 4)) & 0x0f0f0f0f;
  return Math.imul(x, 0x01010101) >>> 23;
}

// Near-miss 4: wide 47-bit integer operand without low-32 truncation before final use.
function nearMissWide(x) {
  const y = x - ((x >>> 1) & 0x55555555);
  const z = (y & 0x33333333) + ((y >>> 2) & 0x33333333);
  const w = (z + (z >>> 4)) & 0x0f0f0f0f;
  return (Math.imul(w, 0x01010101) >>> 24) + Math.floor(x / 0x100000000);
}

const edges = [
  0,
  1,
  -1,
  0x7fffffff,
  0x80000000 | 0,
  0xffffffff,
  0x55555555,
  0xaaaaaaaa | 0,
  0x80000001 | 0,
  0x0f0f0f0f,
  0xf0f0f0f0 | 0,
];

// Deterministic random int32 values (xorshift32).
const vals = edges.slice();
let rng = 0x12345678 | 0;
for (let i = 0; i < 64; i++) {
  rng ^= rng << 13;
  rng ^= rng >>> 17;
  rng ^= rng << 5;
  vals.push(rng | 0);
}

// Run hot loops to trigger root-trace and side-trace compilation.
let sumPop = 0;
let sumMask = 0;
let sumSigned = 0;
let sumShift23 = 0;
for (let round = 0; round < 30; round++) {
  let acc = 0;
  for (let i = 0; i < vals.length; i++) {
    acc += popcount(vals[i]);
  }
  sumPop += acc;

  let m = 0;
  let s = 0;
  let s23 = 0;
  for (let i = 0; i < vals.length; i++) {
    m += nearMissMask(vals[i]);
    s += nearMissMulConst(vals[i]);
    s23 += nearMissShift23(vals[i]);
  }
  sumMask += m;
  sumSigned += s;
  sumShift23 += s23;
}

// Side-trace popcount (exiting a bitwise loop with bit-31-set int32 values).
function sidePop(n, seed) {
  let pv = -1;
  let mv = 0;
  for (let i = 0; i < n; i++) {
    const eq = (seed + i * 2654435761) | 0;
    const xv = eq | mv;
    const xh = (((eq & pv) + pv) ^ pv) | eq;
    const ph = ((mv | ~(xh | pv)) << 1) | 1;
    pv = ((pv & xh) << 1) | ~(xv | ph);
    mv = ph & xv;
  }
  return popcount(pv) - popcount(mv);
}

let sumSide = 0;
for (let r = 0; r < 30; r++) {
  sumSide += sidePop(24, r * 17 + 3);
}

const wideInputs = [0, 1, 0x100000001, 0x3ffffffff, -0x200000001, 0x180000000];
let sumWide = 0;
for (let r = 0; r < 30; r++) {
  for (let i = 0; i < wideInputs.length; i++) {
    sumWide += nearMissWide(wideInputs[i]);
  }
}

console.log("edges=" + edges.map(popcount).join(","));
console.log("pop=" + sumPop + " mask=" + sumMask + " mul=" + sumSigned + " s23=" + sumShift23);
console.log("side=" + sumSide + " wide=" + sumWide);
