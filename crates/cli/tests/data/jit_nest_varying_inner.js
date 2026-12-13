// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 --deopt-stress %s
// STDOUT: nest_varying=1839202757
// STDOUT: bit31=-10461184

// Outer loop over string code units with an inner Int32Array loop whose trip count
// starts short (3 blocks, unrolled into the outer trace while baseline runs the inner
// loop as a numeric region) and later grows to 4..24 blocks.
function blockedMix(eqs, blocks, text, pv, mv) {
  pv.fill(-1, 0, blocks);
  mv.fill(0, 0, blocks);
  for (let j = 0; j < text.length; j++) {
    const c = text.charCodeAt(j);
    const base = (c & 127) * blocks;
    let hp = 1;
    let hm = 0;
    for (let b = 0; b < blocks; b++) {
      const eq = c < 128 ? eqs[base + b] : 0;
      const pvb = pv[b];
      const mvb = mv[b];
      const xv = eq | mvb;
      const eqh = eq | hm;
      const xh = (((eqh & pvb) + pvb) ^ pvb) | eqh;
      const ph = mvb | ~(xh | pvb);
      const mh = pvb & xh;
      const phs = (ph << 1) | hp;
      const mhs = (mh << 1) | hm;
      hp = ph >>> 31;
      hm = mh >>> 31;
      pv[b] = mhs | ~(xv | phs);
      mv[b] = phs & xv;
    }
  }
  let acc = 0;
  for (let b = 0; b < blocks; b++) {
    acc = (acc ^ Math.imul(pv[b], 31) ^ mv[b]) | 0;
  }
  return acc;
}

const pv = new Int32Array(32);
const mv = new Int32Array(32);
const eqs = new Int32Array(128 * 32);
for (let i = 0; i < eqs.length; i++) {
  eqs[i] = Math.imul(i + 1, 0x9e3779b1) ^ (i << 7);
}
const text = "abracadabra0123456789xyzzyABCDEFGHIJKLMNOPQRSTUVWXYZ";
let total = 0;
for (let r = 0; r < 25; r++) {
  total = (total + blockedMix(eqs, 3, text, pv, mv)) | 0;
}
for (let r = 0; r < 8; r++) {
  for (const blocks of [4, 5, 8, 9, 24]) {
    total = (total + blockedMix(eqs, blocks, text, pv, mv)) | 0;
  }
}
console.log("nest_varying=" + total);

// Bit-parallel loop returning signed 32-bit `pv` directly without masking, verifying
// upper 32 bits remain sign-extended when carried in an i64 PHI and restored at exit.
function bit31Sign(eqs, text) {
  let pv = -1;
  let mv = 0;
  for (let j = 0; j < text.length; j++) {
    const c = text.charCodeAt(j);
    const eq = c < 128 ? eqs[c] : 0;
    const xv = eq | mv;
    const xh = (((eq & pv) + pv) ^ pv) | eq;
    const ph = ((mv | ~(xh | pv)) << 1) | 1;
    pv = ((pv & xh) << 1) | ~(xv | ph);
    mv = ph & xv;
  }
  return pv;
}

const eq1 = new Int32Array(128);
for (let i = 0; i < 128; i++) eq1[i] = (0xaaaaaaaa ^ (i * 0x01010101)) | 0;
let last = 0;
for (let r = 0; r < 20; r++) {
  last = bit31Sign(eq1, "abracadabra0123");
}
console.log("bit31=" + last);
