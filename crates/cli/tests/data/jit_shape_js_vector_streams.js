// Increment 2 guest fixture: bounded affine streams (up to 2 reads, 1 write) and 4x32 integer
// maps, covering positive hits (add, XOR/mix, AXPY, imul/xor, shifts, ramp) plus every Step 2
// risk case (overlap +/-1 & +/-VF, distinct views over identical bytes, mixed widths, detached/
// shrunk/short views, high-bit signed vs unsigned, shift counts 0/31/32/63, partial tails, canaries).

function f64_add(a, b, c, n) {
  for (let i = 0; i < n; ++i) c[i] = a[i] + b[i];
}
function f64_axpy(x, y, a, n) {
  for (let i = 0; i < n; ++i) y[i] = a * x[i] + y[i];
}
function f64_axpy3(x, y, z, a, n) {
  for (let i = 0; i < n; ++i) z[i] = a * x[i] + y[i];
}
function i32_add(a, b, c, n) {
  for (let i = 0; i < n; ++i) c[i] = (a[i] + b[i]) | 0;
}
function i32_xor_mix(a, n, k) {
  for (let i = 0; i < n; ++i) {
    let x = a[i];
    x = (x ^ k) + (x << 3);
    x = x ^ (x >>> 5);
    a[i] = x;
  }
}
function u32_imul_xor(a, b, c, n, k) {
  for (let i = 0; i < n; ++i) c[i] = Math.imul(a[i], k) ^ b[i];
}
function u32_shifts_all(a, n) {
  for (let i = 0; i < n; ++i) {
    let x = a[i];
    const s0 = (x << 0) ^ (x >> 0) ^ (x >>> 0);
    const s31 = (x << 31) ^ (x >> 31) ^ (x >>> 31);
    const s32 = (x << 32) ^ (x >> 32) ^ (x >>> 32);
    const s63 = (x << 63) ^ (x >> 63) ^ (x >>> 63);
    a[i] = (s0 ^ s31 ^ s32 ^ s63) >>> 0;
  }
}
function i32_ramp(r, n) {
  for (let i = 0; i < n; ++i) r[i] = i;
}
// Negative control: mixed widths (Float64Array write from Int32Array read) must stay scalar.
function mixed_width_copy(dstF64, srcI32, n) {
  for (let i = 0; i < n; ++i) dstF64[i] = srcI32[i] + 0.5;
}

function hashBytes(buf) {
  const u8 = new Uint8Array(buf);
  let h = 0xcbf29ce484222325n;
  for (let i = 0; i < u8.length; ++i) {
    h ^= BigInt(u8[i]);
    h = BigInt.asUintN(64, h * 0x100000001b3n);
  }
  return h.toString(16);
}

// Warm all kernels on private disjoint arrays.
{
  const fA = new Float64Array(128), fB = new Float64Array(128), fC = new Float64Array(128);
  const iA = new Int32Array(128), iB = new Int32Array(128), iC = new Int32Array(128);
  const uA = new Uint32Array(128), uB = new Uint32Array(128), uC = new Uint32Array(128);
  for (let i = 0; i < 128; ++i) {
    fA[i] = (i - 64) * 0.25; fB[i] = i * 0.125 + 1.0; fC[i] = 0.5;
    iA[i] = (i * 0x1000003) | 0; iB[i] = (i * 7 - 100) | 0;
    uA[i] = (i * 0x04000001) >>> 0; uB[i] = (i * 0x9e3779b1) >>> 0;
  }
  for (let r = 0; r < 10; ++r) {
    f64_add(fA, fB, fC, 128);
    f64_axpy(fA, fB, 0.75, 128);
    f64_axpy3(fA, fB, fC, 1.125, 128);
    i32_add(iA, iB, iC, 128);
    i32_xor_mix(iA, 128, 0x5a5a5a5a);
    u32_imul_xor(uA, uB, uC, 128, 0x27d4eb2d);
    u32_shifts_all(uA, 128);
    i32_ramp(iC, 128);
    mixed_width_copy(fC, iA, 128);
  }
}

const out = [];

// 1. Overlapping same-buffer subarrays at +/-1, +/-2, +/-4 (+/-VF), +/-8 for F64 & W32.
for (const delta of [-8, -4, -2, -1, 0, 1, 2, 4, 8]) {
  const fBuf = new ArrayBuffer((64 + 16) * 8);
  const fFull = new Float64Array(fBuf);
  for (let i = 0; i < fFull.length; ++i) fFull[i] = (i + 1) * 0.5;
  const baseOff = 8;
  const x = new Float64Array(fBuf, (baseOff + delta) * 8, 40);
  const y = new Float64Array(fBuf, baseOff * 8, 40);
  f64_axpy(x, y, 1.5, 40);
  out.push("ovf:" + delta + ":" + hashBytes(fBuf));

  const iBuf = new ArrayBuffer((64 + 16) * 4);
  const iFull = new Int32Array(iBuf);
  for (let i = 0; i < iFull.length; ++i) iFull[i] = ((i * 17) ^ 0x80000005) | 0;
  const a = new Int32Array(iBuf, (baseOff + delta) * 4, 40);
  const b = new Int32Array(iBuf, (baseOff + (delta >= 0 ? 0 : delta)) * 4, 40);
  const c = new Int32Array(iBuf, baseOff * 4, 40);
  i32_add(a, b, c, 40);
  out.push("ovi:" + delta + ":" + hashBytes(iBuf));
}

// 2. Distinct views over identical bytes (including Int32Array + Uint32Array alias).
{
  const fBuf = new ArrayBuffer(42 * 8);
  const fU64 = new BigUint64Array(fBuf);
  fU64[0] = 0xdeadbeef12345678n; fU64[41] = 0xfeedface87654321n;
  const v1 = new Float64Array(fBuf, 8, 40);
  const v2 = new Float64Array(fBuf, 8, 40);
  const v3 = new Float64Array(fBuf, 8, 40);
  for (let i = 0; i < 40; ++i) v1[i] = i * 0.75 - 10;
  f64_add(v1, v2, v3, 40);
  out.push("idf:" + hashBytes(fBuf));

  const wBuf = new ArrayBuffer(42 * 4);
  const wU32 = new Uint32Array(wBuf);
  wU32[0] = 0xdeadbeef; wU32[41] = 0xcafebabe;
  const i1 = new Int32Array(wBuf, 4, 40);
  const i2 = new Int32Array(wBuf, 4, 40);
  const i3 = new Int32Array(wBuf, 4, 40);
  for (let i = 0; i < 40; ++i) i1[i] = (i * 0x11111111) | 0;
  i32_add(i1, i2, i3, 40);
  out.push("idi:" + hashBytes(wBuf));

  const u1 = new Uint32Array(wBuf, 4, 40);
  const u2 = new Uint32Array(wBuf, 4, 40);
  const u3 = new Uint32Array(wBuf, 4, 40);
  u32_imul_xor(u1, u2, u3, 40, 0x9e3779b1);
  out.push("idu:" + hashBytes(wBuf));
}

// 3. High-bit signed vs unsigned + shift counts 0/31/32/63 + unaligned offset red zones.
{
  const buf = new ArrayBuffer((32 + 2) * 4);
  const full = new Uint32Array(buf);
  full[0] = 0xa5a55a5a;
  full[33] = 0x13579bdf;
  const u = new Uint32Array(buf, 4, 32);
  const edge = [
    0x00000000, 0x00000001, 0x7fffffff, 0x80000000,
    0x80000001, 0xffffffff, 0xfffffffe, 0x55555555,
    0xaaaaaaaa, 0xdeadbeef, 0x00010000, 0xffff0000,
  ];
  for (let i = 0; i < 32; ++i) u[i] = i < edge.length ? edge[i] : ((i * 0x12345679) >>> 0);
  u32_shifts_all(u, 32);
  out.push("shf:" + hashBytes(buf));

  const iv = new Int32Array(buf, 4, 32);
  i32_xor_mix(iv, 32, 0x80000001 | 0);
  out.push("xor:" + hashBytes(buf));
}

// 4. Ramp + partial tails around 0..37 with red zones.
{
  const buf = new ArrayBuffer(40 * 4);
  const full = new Uint32Array(buf);
  for (const n of [0, 1, 2, 3, 4, 5, 7, 8, 9, 15, 16, 17, 19, 20, 21, 31, 32, 33, 37]) {
    full.fill(0x77777777);
    const r = new Int32Array(buf, 4, 38);
    i32_ramp(r, n);
    out.push("rmp" + n + ":" + hashBytes(buf));
  }
}

// 5. Detached, shrunk, short subview (avoiding over-read), and mixed-width bypasses.
{
  // Short read view (len 12) vs longer write view (len 32) with n = 24: must bypass and follow JS OOB!
  const bA = new ArrayBuffer(14 * 4);
  const bB = new ArrayBuffer(34 * 4);
  const bC = new ArrayBuffer(34 * 4);
  new Uint32Array(bA).fill(0x11111111);
  new Uint32Array(bB).fill(0x22222222);
  new Uint32Array(bC).fill(0x33333333);
  const aShort = new Int32Array(bA, 4, 12);
  const bLong = new Int32Array(bB, 4, 32);
  const cLong = new Int32Array(bC, 4, 32);
  i32_add(aShort, bLong, cLong, 24);
  out.push("short:" + hashBytes(bA) + ":" + hashBytes(bC));

  // Shrunk resizable buffer on one stream.
  const rab = new ArrayBuffer(32 * 4, { maxByteLength: 64 * 4 });
  const rRead = new Int32Array(rab, 0, 24);
  const other = new Int32Array(32);
  const dst = new Int32Array(32);
  for (let i = 0; i < 24; ++i) { rRead[i] = i + 1; other[i] = i + 2; }
  rab.resize(8 * 4); // rRead is now OOB (byte_end > byte_len)
  i32_add(rRead, other, dst, 24);
  out.push("shrunk:" + dst[0] + ":" + dst[23]);

  // Detached read buffer.
  const dab = new ArrayBuffer(32 * 4);
  const dRead = new Int32Array(dab);
  dRead.fill(5);
  dab.transfer();
  i32_add(dRead, other, dst, 24);
  out.push("det:" + dst[0] + ":" + dst[23]);

  // Mixed widths: Int32Array + Float64Array.
  const fDst = new Float64Array(32);
  const iSrc = new Int32Array(32);
  for (let i = 0; i < 32; ++i) iSrc[i] = i - 16;
  mixed_width_copy(fDst, iSrc, 32);
  out.push("mix:" + fDst[0] + ":" + fDst[31]);
}

console.log("STREAMS=" + out.join("|"));
