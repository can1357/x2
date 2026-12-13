// Fixed-seed differential fuzzing for Increment 2: randomized 32-bit word DAGs, 2-read/1-write
// Float64Array & Int32Array/Uint32Array streams, overlaps (+/-1, +/-VF, identical), shifts
// (0, 1, 5, 13, 31, 32, 63), high-bit signed vs unsigned, partial tails, and red-zone canaries.

function mkRng(seed) {
  let s = BigInt(seed) & 0xffffffffffffffffn;
  return function next() {
    s ^= s << 13n;
    s &= 0xffffffffffffffffn;
    s ^= s >> 7n;
    s ^= s << 17n;
    s &= 0xffffffffffffffffn;
    return Number(s & 0xffffffffn);
  };
}

// Word DAG kernels (1-read in-place, 2-read disjoint/overlapping, signed/unsigned, ramp).
function w_dag1(a, start, n, k1, k2) {
  for (let i = start; i < n; ++i) {
    let x = a[i];
    let t1 = (x ^ k1) + (x << 1);
    a[i] = (~t1) ^ (t1 >>> 13) ^ k2;
  }
}
function w_dag2(a, b, c, start, n, k) {
  for (let i = start; i < n; ++i) {
    let x = a[i];
    let y = b[i];
    let t = (x & y) ^ (x | k);
    c[i] = (Math.imul(t, k) + (y >> 31)) | 0;
  }
}
function w_dag3_u32(a, b, c, start, n, k) {
  for (let i = start; i < n; ++i) {
    let x = a[i];
    let y = b[i];
    c[i] = (Math.imul((x >> 63) ^ (y >>> 63), y) ^ k) >>> 0;
  }
}
function w_ramp_mix(a, r, start, n, k) {
  for (let i = start; i < n; ++i) {
    r[i] = ((a[i] ^ i) + (i << 1) ^ k) | 0;
  }
}
function f_axpy_full(x, y, z, start, n, a) {
  for (let i = start; i < n; ++i) z[i] = a * x[i] + y[i];
}

// Warm all kernels on private disjoint arrays.
{
  const iA = new Int32Array(96), iB = new Int32Array(96), iC = new Int32Array(96);
  const uA = new Uint32Array(96), uB = new Uint32Array(96), uC = new Uint32Array(96);
  const fA = new Float64Array(96), fB = new Float64Array(96), fC = new Float64Array(96);
  for (let i = 0; i < 96; ++i) {
    iA[i] = (i * 0x1010101) | 0; iB[i] = (i * 3 - 50) | 0;
    uA[i] = (i * 0x04040405) >>> 0; uB[i] = (i * 0x9e3779b1) >>> 0;
    fA[i] = i * 0.25 - 10; fB[i] = i * 0.5 + 1;
  }
  for (let r = 0; r < 10; ++r) {
    w_dag1(iA, 0, 96, 0x5a5a5a5a, 0x12345678);
    w_dag2(iA, iB, iC, 0, 96, 0x27d4eb2d);
    w_dag3_u32(uA, uB, uC, 0, 96, 0x85ebca6b);
    w_ramp_mix(iA, iC, 0, 96, 0x33333333);
    f_axpy_full(fA, fB, fC, 0, 96, 1.375);
  }
}

const EDGE_W32 = [
  0x00000000, 0x00000001, 0x7fffffff, 0x80000000,
  0x80000001, 0xffffffff, 0xfffffffe, 0x55555555,
  0xaaaaaaaa, 0xdeadbeef, 0x00008000, 0xffff8000,
];

const rng = mkRng(0xcafe12345678beefn);
let hash = 0xcbf29ce484222325n;
function mixBytes(buf) {
  const u8 = new Uint8Array(buf);
  for (let i = 0; i < u8.length; ++i) {
    hash ^= BigInt(u8[i]);
    hash = BigInt.asUintN(64, hash * 0x100000001b3n);
  }
}

const LENS = [0, 1, 2, 3, 4, 5, 7, 8, 9, 12, 13, 15, 16, 17, 19, 20, 21, 27, 31, 32, 33, 45, 63, 64];
const DELTAS = [-5, -4, -1, 0, 1, 4, 5];

for (let t = 0; t < 180; ++t) {
  const len = LENS[t % LENS.length];
  const start = (t % 7 === 0) ? 0 : (rng() % 6);
  const k1 = EDGE_W32[rng() % EDGE_W32.length] | 0;
  const k2 = (rng() | 0);
  const kind = t % 5;

  if (kind === 0) {
    // 1-read in-place with unaligned offset & red zones
    const lead = 1 + (t & 3);
    const ab = new ArrayBuffer((lead + len + 2) * 4);
    const full = new Uint32Array(ab);
    full.fill(0xa5a55a5a ^ t);
    const a = new Int32Array(ab, lead * 4, len);
    for (let i = 0; i < len; ++i) a[i] = (i & 3) === 0 ? (EDGE_W32[rng() % EDGE_W32.length] | 0) : (rng() | 0);
    w_dag1(a, start, len, k1, k2);
    mixBytes(ab);
  } else if (kind === 1 || kind === 2) {
    // 2-read + 1-write: alternate disjoint buffers vs overlapping same-buffer subarrays (+/-1, +/-4, 0)
    const overlap = (t % 3) === 0 && len > 0;
    if (overlap) {
      const pad = 8;
      const ab = new ArrayBuffer((len + pad * 2) * 4);
      const full = new Uint32Array(ab);
      for (let i = 0; i < full.length; ++i) full[i] = (i & 3) === 0 ? EDGE_W32[rng() % EDGE_W32.length] : rng();
      const d = DELTAS[t % DELTAS.length];
      if (kind === 1) {
        const a = new Int32Array(ab, (pad + d) * 4, len);
        const b = new Int32Array(ab, pad * 4, len);
        const c = new Int32Array(ab, pad * 4, len);
        w_dag2(a, b, c, start, len, k1);
      } else {
        const a = new Uint32Array(ab, (pad + d) * 4, len);
        const b = new Uint32Array(ab, pad * 4, len);
        const c = new Uint32Array(ab, pad * 4, len);
        w_dag3_u32(a, b, c, start, len, k1 >>> 0);
      }
      mixBytes(ab);
    } else {
      const lead = 1 + (t & 3);
      const abA = new ArrayBuffer((lead + len + 1) * 4);
      const abB = new ArrayBuffer((lead + len + 1) * 4);
      const abC = new ArrayBuffer((lead + len + 1) * 4);
      new Uint32Array(abA).fill(0x11223344 ^ t);
      new Uint32Array(abB).fill(0x55667788 ^ t);
      new Uint32Array(abC).fill(0x99aabbcc ^ t);
      if (kind === 1) {
        const a = new Int32Array(abA, lead * 4, len);
        const b = new Int32Array(abB, lead * 4, len);
        const c = new Int32Array(abC, lead * 4, len);
        for (let i = 0; i < len; ++i) { a[i] = rng() | 0; b[i] = EDGE_W32[rng() % EDGE_W32.length] | 0; }
        w_dag2(a, b, c, start, len, k1);
      } else {
        const a = new Uint32Array(abA, lead * 4, len);
        const b = new Uint32Array(abB, lead * 4, len);
        const c = new Uint32Array(abC, lead * 4, len);
        for (let i = 0; i < len; ++i) { a[i] = rng() >>> 0; b[i] = EDGE_W32[rng() % EDGE_W32.length] >>> 0; }
        w_dag3_u32(a, b, c, start, len, k1 >>> 0);
      }
      mixBytes(abA); mixBytes(abB); mixBytes(abC);
    }
  } else if (kind === 3) {
    // Ramp + read stream with red zones
    const lead = 1 + (t & 3);
    const abA = new ArrayBuffer((lead + len + 1) * 4);
    const abR = new ArrayBuffer((lead + len + 1) * 4);
    new Uint32Array(abA).fill(0xdead0000 ^ t);
    new Uint32Array(abR).fill(0xbeef0000 ^ t);
    const a = new Int32Array(abA, lead * 4, len);
    const r = new Int32Array(abR, lead * 4, len);
    for (let i = 0; i < len; ++i) a[i] = rng() | 0;
    w_ramp_mix(a, r, start, len, k1);
    mixBytes(abA); mixBytes(abR);
  } else {
    // F64 3-view AXPY: alternate disjoint vs overlapping subarrays
    const pad = 8;
    const ab = new ArrayBuffer((len + pad * 2) * 8);
    const full = new Float64Array(ab);
    for (let i = 0; i < full.length; ++i) full[i] = ((rng() % 2001) - 1000) * 0.125;
    const d = DELTAS[t % DELTAS.length];
    const x = new Float64Array(ab, (pad + d) * 8, len);
    const y = new Float64Array(ab, pad * 8, len);
    const z = new Float64Array(ab, pad * 8, len);
    f_axpy_full(x, y, z, start, len, ((rng() % 17) - 8) * 0.25);
    mixBytes(ab);
  }
}

console.log("W32_FUZZ=" + hash.toString(16));
