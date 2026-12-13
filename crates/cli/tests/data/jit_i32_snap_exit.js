// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 --deopt-stress %s
// STDOUT: root=734313340
// STDOUT: side=-4634559640 sideExit=-33694261
// STDOUT: upper=-653078003080 upperMid=-27070415605

// SnapEntry::I32 / BoxType::I32 / SLOAD_I32 + high-PHI-pressure bitwise loop:
// 1) Bit-31-set (negative int32) values live across root-trace guard exits AND
//    inherited by side traces, then read back in the interpreter.
// 2) Values whose upper bits (>32 bits) matter must NOT be tagged I32.

function bitwiseStrip(e0, e1, e2, e3, idx, n, bailAt) {
  let pv0 = -1, mv0 = 0;
  let pv1 = -1, mv1 = 0;
  let pv2 = -1, mv2 = 0;
  let pv3 = -1, mv3 = 0;
  for (let j = 0; j < n; j++) {
    const c = idx[j];
    // Rare guard trigger to force a side trace while all 8 PHIs are live (with bit 31 set).
    if (c === bailAt) {
      // Side trace inherits pv0..mv3 via SLOAD_I32 and can also exit on j === bailAt.
      if (j === bailAt) {
        return (pv0 < 0 ? 1 : 0) + (pv1 < 0 ? 2 : 0) + (pv2 < 0 ? 4 : 0) + (pv3 < 0 ? 8 : 0) +
               pv0 + mv0 + pv1 + mv1 + pv2 + mv2 + pv3 + mv3;
      }
      pv0 = (pv0 ^ 0x80000001) | 0;
      mv1 = (mv1 | 0x80000000) | 0;
      continue;
    }
    const q0 = e0[c];
    const xv0 = q0 | mv0;
    const xh0 = (((q0 & pv0) + pv0) ^ pv0) | q0;
    const ph0 = mv0 | ~(xh0 | pv0);
    const mh0 = pv0 & xh0;
    const hp0 = ph0 >>> 31;
    const hm0 = mh0 >>> 31;
    const phs0 = (ph0 << 1) | 1;
    pv0 = (mh0 << 1) | ~(xv0 | phs0);
    mv0 = phs0 & xv0;

    const q1 = e1[c];
    const xv1 = q1 | mv1;
    const eqh1 = q1 | hm0;
    const xh1 = (((eqh1 & pv1) + pv1) ^ pv1) | eqh1;
    const ph1 = mv1 | ~(xh1 | pv1);
    const mh1 = pv1 & xh1;
    const hp1 = ph1 >>> 31;
    const hm1 = mh1 >>> 31;
    const phs1 = (ph1 << 1) | hp0;
    const mhs1 = (mh1 << 1) | hm0;
    pv1 = mhs1 | ~(xv1 | phs1);
    mv1 = phs1 & xv1;

    const q2 = e2[c];
    const xv2 = q2 | mv2;
    const eqh2 = q2 | hm1;
    const xh2 = (((eqh2 & pv2) + pv2) ^ pv2) | eqh2;
    const ph2 = mv2 | ~(xh2 | pv2);
    const mh2 = pv2 & xh2;
    const hp2 = ph2 >>> 31;
    const hm2 = mh2 >>> 31;
    const phs2 = (ph2 << 1) | hp1;
    const mhs2 = (mh2 << 1) | hm1;
    pv2 = mhs2 | ~(xv2 | phs2);
    mv2 = phs2 & xv2;

    const q3 = e3[c];
    const xv3 = q3 | mv3;
    const eqh3 = q3 | hm2;
    const xh3 = (((eqh3 & pv3) + pv3) ^ pv3) | eqh3;
    const ph3 = mv3 | ~(xh3 | pv3);
    const mh3 = pv3 & xh3;
    const phs3 = (ph3 << 1) | hp2;
    const mhs3 = (mh3 << 1) | hm2;
    pv3 = mhs3 | ~(xv3 | phs3);
    mv3 = phs3 & xv3;
  }
  // Exit reads raw signed values (NOT truncated with |0) so zero-extension vs sign-extension is visible.
  let negMask = 0;
  if (pv0 < 0) negMask |= 1;
  if (mv0 < 0) negMask |= 2;
  if (pv1 < 0) negMask |= 4;
  if (mv1 < 0) negMask |= 8;
  if (pv2 < 0) negMask |= 16;
  if (mv2 < 0) negMask |= 32;
  if (pv3 < 0) negMask |= 64;
  if (mv3 < 0) negMask |= 128;
  return negMask * 1000003 + pv0 + mv0 + pv1 + mv1 + pv2 + mv2 + pv3 + mv3;
}

// Upper-bits preservation: `wide` exceeds 32-bit signed range while `bits` is 32-bit bitwise.
function upperBitsMustSurvive(n, step) {
  let wide = 0x70000000;
  let negWide = -0x70000000;
  let bits = -1;
  for (let i = 0; i < n; i++) {
    wide += step;
    negWide -= step;
    bits = ((bits << 1) ^ (i * 0x9e3779b1)) | 0;
    if (i === 19 && step === 0x20000001) {
      // Mid-loop exit to interpreter: both `wide` (>2^31) and `bits` (<0) must restore accurately.
      return wide + negWide * 3 + bits;
    }
  }
  return wide + negWide * 3 + bits;
}

const e0 = new Int32Array(64);
const e1 = new Int32Array(64);
const e2 = new Int32Array(64);
const e3 = new Int32Array(64);
for (let i = 0; i < 64; i++) {
  e0[i] = (0x80000001 ^ (i * 0x01010101)) | 0;
  e1[i] = (0xc0000003 ^ (i * 0x02040810)) | 0;
  e2[i] = (0x90000005 ^ (i * 0x10204080)) | 0;
  e3[i] = (0xa0000007 ^ (i * 0x050a1428)) | 0;
}
const idx = new Uint8Array(32);
for (let i = 0; i < idx.length; i++) idx[i] = (i * 7 + 3) & 63;

let rootTotal = 0;
// Warm up root trace (bailAt=99 never triggers inside loop, exits at loop end).
for (let r = 0; r < 20; r++) {
  rootTotal += bitwiseStrip(e0, e1, e2, e3, idx, 32, 99);
}
// Trigger side trace (bailAt matches idx[10]) repeatedly, plus side-trace exit when j === bailAt.
const idxSide = idx.slice();
idxSide[10] = 11;
let sideTotal = 0;
for (let r = 0; r < 20; r++) {
  sideTotal += bitwiseStrip(e0, e1, e2, e3, idxSide, 32, 11);
}
// Trigger interpreter bail inside side trace (j === bailAt === 10).
idxSide[10] = 10;
const sideExit = bitwiseStrip(e0, e1, e2, e3, idxSide, 32, 10);

let upperTotal = 0;
for (let r = 0; r < 20; r++) {
  upperTotal += upperBitsMustSurvive(25, 0x20000000);
}
const upperMid = upperBitsMustSurvive(25, 0x20000001);

console.log("root=" + rootTotal);
console.log("side=" + sideTotal + " sideExit=" + sideExit);
console.log("upper=" + upperTotal + " upperMid=" + upperMid);
