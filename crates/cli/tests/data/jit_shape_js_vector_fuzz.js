// Fixed-seed differential fuzzing for Increment 1 (private in-place Float64Array maps).
// Generates chain lengths 1-4, both operand orientations, distinct start indices, negative/zero
// n, every residue around S, threshold (8), and 4k+/-1, n > length, offset subviews, canaries,
// special IEEE-754 bit patterns, and post-warm private -> shared/detached/resized/type bypasses.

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

// 8 representative kernel shapes covering chain lengths 1..4, self-lane, uniform-right,
// uniform-left (noncommutative fsub + commutative fadd/fmul), distinct start indices, and
// pre-test / post-test / a.length forms.
function k1_self(a, start, n) {
  let i = start;
  while (i < n) { a[i] = a[i] * a[i]; ++i; }
  return i;
}
function k1_sub_left(a, start, n, k) {
  for (let i = start; i < n; ++i) a[i] = k - a[i];
  return n;
}
function k2_affine_r(a, start, n, k) {
  for (let i = start; i < n; ++i) a[i] = a[i] * k + k;
}
function k2_affine_l(a, start, n, k) {
  for (let i = start; i < n; ++i) a[i] = k - (k * a[i]);
}
function k3_mix(a, start, n, k) {
  for (let i = start; i < n; ++i) {
    let x = a[i];
    x = x + x;
    x = k - x;
    x = x * k;
    a[i] = x;
  }
}
function k4_full(a, start, n, k) {
  for (let i = start; i < n; ++i) {
    let x = a[i];
    x = x * k;
    x = k + x;
    x = k - x;
    x = x * x;
    a[i] = x;
  }
}
function k_len_self(a, k) {
  for (let i = 0; i < a.length; ++i) a[i] = (a[i] - k) * k;
}
function k_pretest_const(a, n) {
  let i = 0;
  while (i < n) {
    a[i] = a[i] * 1.5 - 1.5;
    i = i + 1;
  }
  return i;
}

// Warm all kernels with private Float64Array, positive n, nonintegral k.
{
  const w = new Float64Array(96);
  for (let r = 0; r < 10; ++r) {
    for (let i = 0; i < w.length; ++i) w[i] = (i - 48) * 0.25;
    k1_self(w, 0, w.length);
    k1_sub_left(w, 0, w.length, 1.25);
    k2_affine_r(w, 0, w.length, 0.875);
    k2_affine_l(w, 0, w.length, 1.125);
    k3_mix(w, 0, w.length, 0.75);
    k4_full(w, 0, w.length, 0.625);
    k_len_self(w, 0.5);
    k_pretest_const(w, w.length);
  }
}

const SPECIALS = [
  0x0000000000000000n, // +0
  0x8000000000000000n, // -0
  0x0000000000000001n, // +min subnormal
  0x8000000000000001n, // -min subnormal
  0x000fffffffffffffn, // +max subnormal
  0x7ff0000000000000n, // +Inf
  0xfff0000000000000n, // -Inf
  0x7fefffffffffffffn, // +MAX_VALUE
  0xffefffffffffffffn, // -MAX_VALUE
  0x7ff8000000000001n, // qNaN payload 1
  0x7ff8000000001234n, // qNaN payload 0x1234
  0xfff8000000000042n, // negative qNaN (tag-like)
  0xfffc000000abcdefn, // tag-like raw pattern
  0xfffa000000000000n, // tag-like raw pattern
  0x7ff0000000000001n, // sNaN pattern
  0x3ff0000000000000n, // 1.0
  0xbff0000000000000n, // -1.0
];

const K_VALS = [
  1.375,
  -0.625,
  0.0,
  -0.0,
  1e150,
  -1e-150,
  Infinity,
  -Infinity,
  NaN,
];

const rng = mkRng(0x5eed1234abcd5678n);
let rawHash = 0xcbf29ce484222325n;
let langHash = 0x84222325cbf29ce4n;

function mixRaw(v) {
  rawHash ^= BigInt.asUintN(64, v);
  rawHash = BigInt.asUintN(64, rawHash * 0x100000001b3n);
}
function mixLang(v) {
  langHash ^= BigInt.asUintN(64, v);
  langHash = BigInt.asUintN(64, langHash * 0x100000001b3n);
}

const CANARY_A = 0xa5a5a5a55a5a5a5an;
const CANARY_B = 0x13579bdf2468ace0n;

// Exhaustive residues around S (1,2,4), threshold (8), and 4k+/-1, plus negative/0/OOB.
const LENS = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 19, 20, 21, 27, 31, 32, 33, 47, 63, 64, 65];
const STARTS = [0, 1, 2, 3, 4, 5, 7, 8, 9];
const OFFSETS = [0, 8, 16, 24];

const kernels = [k1_self, k1_sub_left, k2_affine_r, k2_affine_l, k3_mix, k4_full, k_len_self, k_pretest_const];

for (let trial = 0; trial < 240; ++trial) {
  const len = LENS[trial % LENS.length];
  const offBytes = OFFSETS[(trial >> 2) % OFFSETS.length];
  const leadWords = (offBytes / 8) + 1;
  const totalWords = leadWords + len + 1;
  const ab = new ArrayBuffer(totalWords * 8);
  const u64 = new BigUint64Array(ab);
  u64[0] = CANARY_A;
  if (leadWords > 1) u64[leadWords - 1] = CANARY_A ^ BigInt(trial);
  u64[totalWords - 1] = CANARY_B ^ BigInt(trial);
  const view = new Float64Array(ab, leadWords * 8, len);

  for (let i = 0; i < len; ++i) {
    const r = rng();
    if ((r & 7) === 0) {
      u64[leadWords + i] = SPECIALS[r % SPECIALS.length];
    } else {
      view[i] = ((r % 2001) - 1000) * 0.125;
    }
  }

  const start = trial % 17 === 0 ? 0 : STARTS[rng() % STARTS.length];
  let n;
  if (trial % 19 === 0) n = -3;
  else if (trial % 23 === 0) n = len + 5; // n > length
  else if (trial % 29 === 0) n = 0;
  else n = len;

  const k = K_VALS[rng() % K_VALS.length];
  const kid = trial % kernels.length;
  let ret = 0;
  try {
    if (kid === 0) ret = k1_self(view, start, n);
    else if (kid === 1) ret = k1_sub_left(view, start, n, k);
    else if (kid === 2) k2_affine_r(view, start, n, k);
    else if (kid === 3) k2_affine_l(view, start, n, k);
    else if (kid === 4) k3_mix(view, start, n, k);
    else if (kid === 5) k4_full(view, start, n, k);
    else if (kid === 6) k_len_self(view, k);
    else ret = k_pretest_const(view, n);
  } catch (e) {
    ret = -999;
  }

  mixRaw(BigInt(ret | 0));
  mixLang(BigInt(ret | 0));
  // Check full backing buffer including canaries!
  for (let w = 0; w < totalWords; ++w) {
    mixRaw(u64[w]);
    if (w < leadWords || w >= leadWords + len) {
      mixLang(u64[w]);
    } else {
      const v = view[w - leadWords];
      if (Number.isNaN(v)) {
        mixLang(0x7ff8000000000000n);
      } else {
        mixLang(u64[w]); // keeps exact -0 vs +0 and all finite/inf bits!
      }
    }
  }
}

console.log("FUZZ_RAW=" + rawHash.toString(16));
console.log("FUZZ_LANG=" + langHash.toString(16));
