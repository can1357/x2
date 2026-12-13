// Positive Float64Array in-place maps, short-tail side promotion, special IEEE-754 bits,
// offset subviews with canaries, and private -> shared/detached/resized/type-changed bypasses.

function square(a, n) {
  let i = 0;
  while (i < n) {
    const x = a[i];
    a[i] = x * x;
    ++i;
  }
  return i;
}

function affine(a, n, k) {
  for (let i = 0; i < n; ++i) {
    a[i] = a[i] * k + k;
  }
}

function affineLen(a, k) {
  for (let i = 0; i < a.length; ++i) {
    a[i] = a[i] * k + k;
  }
}

function scale(a, n, k) {
  for (let i = 0; i < n; ++i) {
    a[i] = a[i] * k;
  }
}

function chain4(a, n, k) {
  for (let i = 0; i < n; ++i) {
    let x = a[i];
    x = k - x;
    x = x * k + k;
    x = x + x;
    a[i] = x;
  }
}

// Warm all five kernels with private Float64Arrays, positive integer n, nonintegral k.
const warm = new Float64Array(128);
for (let i = 0; i < warm.length; ++i) warm[i] = (i - 64) * 0.125;
for (let r = 0; r < 8; ++r) {
  square(warm, warm.length);
  for (let i = 0; i < warm.length; ++i) warm[i] = (i - 64) * 0.125;
  affine(warm, warm.length, 1.0625);
  affineLen(warm, 0.9375);
  scale(warm, warm.length, 1.03125);
  chain4(warm, warm.length, 0.75);
}

// Exercise short final strips repeatedly to trigger side/fast-exit promotion on tails.
const tailBuf = new Float64Array(40);
let tailRet = 0;
for (let r = 0; r < 60; ++r) {
  for (let n of [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 15, 16, 17, 25, 31, 32, 33]) {
    for (let i = 0; i < tailBuf.length; ++i) tailBuf[i] = (i + 1) * 0.5;
    tailRet += square(tailBuf, n);
    affine(tailBuf, n, 1.125);
    scale(tailBuf, n, 0.875);
    chain4(tailBuf, n, 1.25);
  }
}

// Offset subview (8-byte offset -> unaligned to 16 bytes) with leading/trailing canary words
// and special IEEE-754 values (+0, -0, subnormal, +/-Inf, MAX_VALUE, qNaN/sNaN/tag-like bits).
const CANARY_LO = 0xdeadbeef12345678n;
const CANARY_HI = 0xfeedface87654321n;
const rawBuf = new ArrayBuffer((32 + 2) * 8);
const rawU64 = new BigUint64Array(rawBuf);
const sub = new Float64Array(rawBuf, 8, 32);

function seedSpecial() {
  rawU64[0] = CANARY_LO;
  rawU64[33] = CANARY_HI;
  const specials = [
    0x0000000000000000n, // +0.0
    0x8000000000000000n, // -0.0
    0x0000000000000001n, // smallest subnormal
    0x8000000000000001n, // negative subnormal
    0x7ff0000000000000n, // +Inf
    0xfff0000000000000n, // -Inf
    0x7fefffffffffffffn, // MAX_VALUE
    0x7ff8000000000042n, // quiet NaN with payload
    0xfff8000000000001n, // tag-like quiet NaN (negative)
    0xfffc000012345678n, // tag-like raw pattern
    0xfffa000000000007n, // tag-like raw pattern
    0x7ff0000000000001n, // signaling NaN pattern
  ];
  for (let i = 0; i < 32; ++i) {
    if (i < specials.length) {
      rawU64[1 + i] = specials[i];
    } else {
      sub[i] = (i - 16) * 0.375;
    }
  }
}

function hashU64(arr) {
  let h = 0xcbf29ce484222325n;
  for (let i = 0; i < arr.length; ++i) {
    h ^= arr[i];
    h = BigInt.asUintN(64, h * 0x100000001b3n);
  }
  return h.toString(16);
}

// Language-level summary (canonicalizes NaN payloads for interpreter comparison).
function langDigest(f64, u64) {
  let parts = [u64[0].toString(16), u64[u64.length - 1].toString(16)];
  for (let i = 0; i < f64.length; ++i) {
    const v = f64[i];
    if (Number.isNaN(v)) {
      parts.push("NaN");
    } else if (Object.is(v, -0)) {
      parts.push("-0");
    } else {
      parts.push(String(v));
    }
  }
  return parts.join(",");
}

const langOut = [];
const bitOut = [];

seedSpecial();
const rSq = square(sub, sub.length);
langOut.push("sq:" + rSq + ":" + langDigest(sub, rawU64));
bitOut.push("sq:" + hashU64(rawU64));

seedSpecial();
affine(sub, sub.length, 1.375);
langOut.push("af:" + langDigest(sub, rawU64));
bitOut.push("af:" + hashU64(rawU64));

seedSpecial();
affineLen(sub, -0.625);
langOut.push("al:" + langDigest(sub, rawU64));
bitOut.push("al:" + hashU64(rawU64));

seedSpecial();
chain4(sub, sub.length, 0.875);
langOut.push("c4:" + langDigest(sub, rawU64));
bitOut.push("c4:" + hashU64(rawU64));

// Bypass checks after warming with private views:
// 1. Negative n and zero n.
seedSpecial();
const rNeg = square(sub, -5);
const rZero = square(sub, 0);
langOut.push("neg:" + rNeg + ":" + rZero + ":" + langDigest(sub, rawU64));
bitOut.push("neg:" + hashU64(rawU64));

// 2. n > a.length (out-of-bounds keys must follow exact JS semantics without invalid access).
const shortAb = new ArrayBuffer(12 * 8);
const shortU64 = new BigUint64Array(shortAb);
shortU64[0] = CANARY_LO;
shortU64[11] = CANARY_HI;
const shortView = new Float64Array(shortAb, 8, 10);
for (let i = 0; i < 10; ++i) shortView[i] = i + 2;
const rOob = square(shortView, 16);
langOut.push("oob:" + rOob + ":" + langDigest(shortView, shortU64));
bitOut.push("oob:" + hashU64(shortU64));

// 3. SharedArrayBuffer backing (must bypass private vector path cleanly).
const sab = new SharedArrayBuffer(32 * 8);
const sabView = new Float64Array(sab);
for (let i = 0; i < 32; ++i) sabView[i] = i * 0.5 + 1;
const rSab = square(sabView, 32);
affine(sabView, 32, 0.5);
langOut.push("sab:" + rSab + ":" + sabView[0] + ":" + sabView[31]);

// 4. Resizable ArrayBuffer: length-tracking view, plus fixed-length view shrunk out of bounds.
const rab = new ArrayBuffer(32 * 8, { maxByteLength: 64 * 8 });
const tracking = new Float64Array(rab);
for (let i = 0; i < 32; ++i) tracking[i] = i + 1;
affine(tracking, tracking.length, 0.5);
langOut.push("trk:" + tracking[0] + ":" + tracking[31]);

const fixedOnRab = new Float64Array(rab, 0, 24);
rab.resize(12 * 8); // fixedOnRab is now out-of-bounds (byte_end > backing.byte_len)!
const rShrunk = square(fixedOnRab, 24);
langOut.push("shrunk:" + rShrunk + ":" + fixedOnRab.length);

// 5. Detached buffer (via ArrayBuffer.prototype.transfer).
const detAb = new ArrayBuffer(32 * 8);
const detView = new Float64Array(detAb);
for (let i = 0; i < 32; ++i) detView[i] = i + 1;
detAb.transfer();
const rDet = square(detView, 24);
langOut.push("det:" + rDet + ":" + detView.length);

// 6. Changed receiver types (Int32Array and plain JS Array).
const i32 = new Int32Array(24);
for (let i = 0; i < 24; ++i) i32[i] = i - 4;
const rI32 = square(i32, 24);
langOut.push("i32:" + rI32 + ":" + i32[0] + ":" + i32[10] + ":" + i32[23]);

const plain = [];
for (let i = 0; i < 24; ++i) plain.push(i + 0.5);
const rPlain = square(plain, 24);
langOut.push("arr:" + rPlain + ":" + plain[0] + ":" + plain[23]);

console.log("TAIL=" + tailRet);
console.log("LANG=" + langOut.join("|"));
if (typeof globalThis.__PRINT_BITS__ === "undefined" || globalThis.__PRINT_BITS__) {
  console.log("BITS=" + bitOut.join("|"));
}
