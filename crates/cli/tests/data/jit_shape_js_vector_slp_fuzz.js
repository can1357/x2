// Fixed-seed SLP differential fuzzer covering interleaved multi-output 2-out/3-out stores,
// overlapping subarrays & single-view dynamic offsets (0, +/-1, +/-2, +/-3, +/-4),
// and module-level constant TypedArray views (`KGC` constants).

let rng = 0x51a7f3c9 >>> 0;
function nextU32() {
  rng = (Math.imul(rng, 1664525) + 1013904223) >>> 0;
  return rng;
}
function fillRand(arr) {
  for (let i = 0; i < arr.length; i++) arr[i] = nextU32() | 0;
}
function hashI32(arr) {
  let h = 2166136261 >>> 0;
  for (let i = 0; i < arr.length; i++) h = Math.imul(h ^ (arr[i] >>> 0), 16777619) >>> 0;
  return h;
}

// 1. Interleaved 2-output (order: a0,b0,b1,a1,a2,b2,b3,a3)
function k2_inter(a, b, n, k) {
  for (let i = 0; i < n; i += 4) {
    const a0 = a[i], a1 = a[i + 1], a2 = a[i + 2], a3 = a[i + 3];
    const b0 = b[i], b1 = b[i + 1], b2 = b[i + 2], b3 = b[i + 3];
    const t0 = (((a0 ^ k) + (a0 << 1)) | 0) ^ b0, u0 = ((~t0) ^ (b0 >> 3) ^ (a0 & b0)) | 0;
    const v0 = (((u0 + t0) | 0) ^ (b0 << 2) ^ (a0 >> 5)) | 0, w0 = ((((v0 ^ t0) + (u0 << 1)) | 0) ^ (a0 | b0)) | 0;
    const t1 = (((a1 ^ k) + (a1 << 1)) | 0) ^ b1, u1 = ((~t1) ^ (b1 >> 3) ^ (a1 & b1)) | 0;
    const v1 = (((u1 + t1) | 0) ^ (b1 << 2) ^ (a1 >> 5)) | 0, w1 = ((((v1 ^ t1) + (u1 << 1)) | 0) ^ (a1 | b1)) | 0;
    const t2 = (((a2 ^ k) + (a2 << 1)) | 0) ^ b2, u2 = ((~t2) ^ (b2 >> 3) ^ (a2 & b2)) | 0;
    const v2 = (((u2 + t2) | 0) ^ (b2 << 2) ^ (a2 >> 5)) | 0, w2 = ((((v2 ^ t2) + (u2 << 1)) | 0) ^ (a2 | b2)) | 0;
    const t3 = (((a3 ^ k) + (a3 << 1)) | 0) ^ b3, u3 = ((~t3) ^ (b3 >> 3) ^ (a3 & b3)) | 0;
    const v3 = (((u3 + t3) | 0) ^ (b3 << 2) ^ (a3 >> 5)) | 0, w3 = ((((v3 ^ t3) + (u3 << 1)) | 0) ^ (a3 | b3)) | 0;
    a[i] = v0; b[i] = w0;
    b[i + 1] = w1; a[i + 1] = v1;
    a[i + 2] = v2; b[i + 2] = w2;
    b[i + 3] = w3; a[i + 3] = v3;
  }
}

// 2. Interleaved 3-output (all 3 outputs take turns writing last across lanes 0..3)
function k3_inter(a, b, c, n, k) {
  for (let i = 0; i < n; i += 4) {
    const a0 = a[i], a1 = a[i + 1], a2 = a[i + 2], a3 = a[i + 3];
    const b0 = b[i], b1 = b[i + 1], b2 = b[i + 2], b3 = b[i + 3];
    const c0 = c[i], c1 = c[i + 1], c2 = c[i + 2], c3 = c[i + 3];
    const p0 = (((a0 ^ k) + (c0 << 1)) | 0) ^ b0, q0 = ((~p0) ^ (a0 >> 2) ^ (b0 & c0)) | 0;
    const x0 = (((q0 + p0) | 0) ^ (c0 << 3) ^ (b0 >> 5)) | 0, y0 = ((((x0 ^ p0) + (q0 << 1)) | 0) ^ (a0 | b0)) | 0;
    const z0 = ((~x0) ^ (y0 >> 3) ^ ((p0 + c0) | 0)) | 0, w0 = (((x0 + z0) | 0) ^ (q0 << 2) ^ (y0 >> 1)) | 0;
    const p1 = (((a1 ^ k) + (c1 << 1)) | 0) ^ b1, q1 = ((~p1) ^ (a1 >> 2) ^ (b1 & c1)) | 0;
    const x1 = (((q1 + p1) | 0) ^ (c1 << 3) ^ (b1 >> 5)) | 0, y1 = ((((x1 ^ p1) + (q1 << 1)) | 0) ^ (a1 | b1)) | 0;
    const z1 = ((~x1) ^ (y1 >> 3) ^ ((p1 + c1) | 0)) | 0, w1 = (((x1 + z1) | 0) ^ (q1 << 2) ^ (y1 >> 1)) | 0;
    const p2 = (((a2 ^ k) + (c2 << 1)) | 0) ^ b2, q2 = ((~p2) ^ (a2 >> 2) ^ (b2 & c2)) | 0;
    const x2 = (((q2 + p2) | 0) ^ (c2 << 3) ^ (b2 >> 5)) | 0, y2 = ((((x2 ^ p2) + (q2 << 1)) | 0) ^ (a2 | b2)) | 0;
    const z2 = ((~x2) ^ (y2 >> 3) ^ ((p2 + c2) | 0)) | 0, w2 = (((x2 + z2) | 0) ^ (q2 << 2) ^ (y2 >> 1)) | 0;
    const p3 = (((a3 ^ k) + (c3 << 1)) | 0) ^ b3, q3 = ((~p3) ^ (a3 >> 2) ^ (b3 & c3)) | 0;
    const x3 = (((q3 + p3) | 0) ^ (c3 << 3) ^ (b3 >> 5)) | 0, y3 = ((((x3 ^ p3) + (q3 << 1)) | 0) ^ (a3 | b3)) | 0;
    const z3 = ((~x3) ^ (y3 >> 3) ^ ((p3 + c3) | 0)) | 0, w3 = (((x3 + z3) | 0) ^ (q3 << 2) ^ (y3 >> 1)) | 0;
    c[i + 3] = w3; a[i] = y0; b[i + 2] = z2;
    b[i] = z0; c[i + 1] = w1; a[i + 3] = y3;
    c[i] = w0; a[i + 1] = y1; b[i + 3] = z3;
    b[i + 1] = z1; c[i + 2] = w2; a[i + 2] = y2;
  }
}

// 3. Single-view dynamic-offset interleaved 2-output
function k2_single_dyn(s, oA, oB, n, k) {
  for (let i = 0; i < n; i += 4) {
    const a = oA + i, b = oB + i;
    const a0 = s[a], a1 = s[a + 1], a2 = s[a + 2], a3 = s[a + 3];
    const b0 = s[b], b1 = s[b + 1], b2 = s[b + 2], b3 = s[b + 3];
    const t0 = (((a0 ^ k) + (a0 << 1)) | 0) ^ b0, u0 = ((~t0) ^ (b0 >> 2) ^ (a0 & b0)) | 0;
    const v0 = (((u0 + t0) | 0) ^ (b0 << 3) ^ (a0 >> 5)) | 0, w0 = ((((v0 ^ t0) + (u0 << 1)) | 0) ^ (a0 | b0)) | 0;
    const t1 = (((a1 ^ k) + (a1 << 1)) | 0) ^ b1, u1 = ((~t1) ^ (b1 >> 2) ^ (a1 & b1)) | 0;
    const v1 = (((u1 + t1) | 0) ^ (b1 << 3) ^ (a1 >> 5)) | 0, w1 = ((((v1 ^ t1) + (u1 << 1)) | 0) ^ (a1 | b1)) | 0;
    const t2 = (((a2 ^ k) + (a2 << 1)) | 0) ^ b2, u2 = ((~t2) ^ (b2 >> 2) ^ (a2 & b2)) | 0;
    const v2 = (((u2 + t2) | 0) ^ (b2 << 3) ^ (a2 >> 5)) | 0, w2 = ((((v2 ^ t2) + (u2 << 1)) | 0) ^ (a2 | b2)) | 0;
    const t3 = (((a3 ^ k) + (a3 << 1)) | 0) ^ b3, u3 = ((~t3) ^ (b3 >> 2) ^ (a3 & b3)) | 0;
    const v3 = (((u3 + t3) | 0) ^ (b3 << 3) ^ (a3 >> 5)) | 0, w3 = ((((v3 ^ t3) + (u3 << 1)) | 0) ^ (a3 | b3)) | 0;
    s[a] = v0; s[b] = w0; s[b + 1] = w1; s[a + 1] = v1;
    s[a + 2] = v2; s[b + 2] = w2; s[a + 3] = v3; s[b + 3] = w3;
  }
}

// 4. Module-level constant Int32Array view (`KGC` const) with 2 interleaved outputs
const MOD_BUF = new Int32Array(136);
const MOD_A = MOD_BUF.subarray(0, 68);
const MOD_B = MOD_BUF.subarray(68, 136);
function k2_const_views(n, k) {
  for (let i = 0; i < n; i += 4) {
    const a0 = MOD_A[i], a1 = MOD_A[i + 1], a2 = MOD_A[i + 2], a3 = MOD_A[i + 3];
    const b0 = MOD_B[i], b1 = MOD_B[i + 1], b2 = MOD_B[i + 2], b3 = MOD_B[i + 3];
    const t0 = ((a0 ^ k) + (b0 << 1)) | 0, u0 = ((~t0) ^ (a0 >> 3) ^ (b0 & k)) | 0;
    const v0 = ((u0 + t0) ^ (a0 << 2) ^ (b0 >>> 4)) | 0, w0 = ((v0 ^ t0) + (u0 << 1) + (a0 | b0)) | 0;
    const t1 = ((a1 ^ k) + (b1 << 1)) | 0, u1 = ((~t1) ^ (a1 >> 3) ^ (b1 & k)) | 0;
    const v1 = ((u1 + t1) ^ (a1 << 2) ^ (b1 >>> 4)) | 0, w1 = ((v1 ^ t1) + (u1 << 1) + (a1 | b1)) | 0;
    const t2 = ((a2 ^ k) + (b2 << 1)) | 0, u2 = ((~t2) ^ (a2 >> 3) ^ (b2 & k)) | 0;
    const v2 = ((u2 + t2) ^ (a2 << 2) ^ (b2 >>> 4)) | 0, w2 = ((v2 ^ t2) + (u2 << 1) + (a2 | b2)) | 0;
    const t3 = ((a3 ^ k) + (b3 << 1)) | 0, u3 = ((~t3) ^ (a3 >> 3) ^ (b3 & k)) | 0;
    const v3 = ((u3 + t3) ^ (a3 << 2) ^ (b3 >>> 4)) | 0, w3 = ((v3 ^ t3) + (u3 << 1) + (a3 | b3)) | 0;
    MOD_A[i] = v0; MOD_B[i] = w0;
    MOD_A[i + 1] = v1; MOD_B[i + 1] = w1;
    MOD_A[i + 2] = v2; MOD_B[i + 2] = w2;
    MOD_A[i + 3] = v3; MOD_B[i + 3] = w3;
  }
}

// Warm all four kernels on disjoint views so slp4 compiles on every arch.
const wa = new Int32Array(72), wb = new Int32Array(72), wc = new Int32Array(72);
const ws = new Int32Array(144);
fillRand(wa); fillRand(wb); fillRand(wc); fillRand(ws); fillRand(MOD_BUF);
for (let r = 0; r < 24; r++) {
  k2_inter(wa, wb, 64, r * 31 + 7);
  k3_inter(wa, wb, wc, 64, r * 19 + 3);
  k2_single_dyn(ws, 0, 68, 64, r * 23 + 5);
  k2_const_views(64, r * 29 + 11);
}

let acc = 0;
const shifts = [-4, -3, -2, -1, 0, 1, 2, 3, 4];
// 120 randomized overlap/alias trials across all 4 kernels with red zones preserved.
for (let t = 0; t < 120; t++) {
  const k = nextU32() | 0;
  const n = (1 + (nextU32() % 8)) * 4;
  const buf = new Int32Array(n + 24);
  fillRand(buf);
  const s1 = shifts[nextU32() % shifts.length];
  const s2 = shifts[nextU32() % shifts.length];
  const base = 8;
  const kind = t & 3;
  if (kind === 0) {
    k2_inter(buf.subarray(base, base + n + 4), buf.subarray(base + s1, base + s1 + n + 4), n, k);
    acc = (Math.imul(acc, 31) ^ hashI32(buf)) >>> 0;
  } else if (kind === 1) {
    k3_inter(
      buf.subarray(base, base + n + 4),
      buf.subarray(base + s1, base + s1 + n + 4),
      buf.subarray(base + s2, base + s2 + n + 4),
      n,
      k,
    );
    acc = (Math.imul(acc, 31) ^ hashI32(buf)) >>> 0;
  } else if (kind === 2) {
    k2_single_dyn(buf, base, base + s1, n, k);
    acc = (Math.imul(acc, 31) ^ hashI32(buf)) >>> 0;
  } else {
    k2_const_views(n, k);
    acc = (Math.imul(acc, 31) ^ hashI32(MOD_BUF)) >>> 0;
  }
}

console.log(`SLP_FUZZ=${acc.toString(16)}`);
