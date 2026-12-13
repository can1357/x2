// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s

// BigInt text in every radix: `toString(radix)` writes power-of-two radixes straight from the
// limbs (sixteen digits per vector block, the rest eight per word), and `BigInt(text)` packs
// `0x`/`0o`/`0b` digits straight into limbs. The method load and the call trace (the load
// starts at `BigInt.prototype` for a BigInt receiver). Digests are node's.

function lcg(seed) {
  return () => {
    seed = (seed * 6364136223846793005n + 1442695040888963407n) & 0xffffffffffffffffn;
    return seed;
  };
}

function bits(next, n) {
  let x = 0n;
  for (let i = 0; i < Math.ceil(n / 64); i++) x = (x << 64n) | next();
  return x >> BigInt((64 - (n % 64)) % 64);
}

function hash(text) {
  let h = 0;
  for (let i = 0; i < text.length; i++) h = (h * 31 + text.charCodeAt(i)) | 0;
  return h;
}

// Every radix of values from zero through two limbs to 12,000 bits, both signs.
function radixes(values) {
  let h = 0;
  let total = 0;
  for (const x of values) {
    for (let r = 2; r <= 36; r++) {
      const text = x.toString(r);
      h = (h * 33 + hash(text)) | 0;
      total += text.length;
    }
  }
  return `${total} ${h}`;
}

const next = lcg(7n);
const values = [0n, 1n, -1n, 31n, -32n, 2n ** 64n - 1n, -(2n ** 64n), 2n ** 127n, -(2n ** 128n)];
for (const n of [65, 100, 127, 129, 640, 1000, 1023, 1024, 1025, 4097, 12000]) {
  const x = bits(next, n);
  values.push(x, -x, x >> 1n, (1n << BigInt(n)) - 1n);
}
console.log(radixes(values));

// The digits round-trip through `BigInt(prefix + digits)`, in either case and with leading
// zeros and JavaScript white space around them.
function roundTrip(values) {
  let ok = 0;
  const prefix = { 2: "0b", 8: "0o", 16: "0x" };
  const spaces = ["", " ", "\t\n", "\u00a0", "\ufeff", "\u2028 "];
  let k = 0;
  for (const x of values) {
    const m = x < 0n ? -x : x;
    for (const r of [2, 8, 16]) {
      let text = m.toString(r);
      if (k % 3 === 1) text = text.toUpperCase();
      if (k % 4 === 2) text = "000" + text;
      const p = k % 5 === 4 ? prefix[r].toUpperCase() : prefix[r];
      const s = spaces[k % spaces.length];
      if (BigInt(s + p + text + s) === m) ok++;
      k++;
    }
    if (BigInt(String(x)) === x) ok++;
  }
  return ok;
}
console.log(roundTrip(values), values.length * 4);

// Strings that are no BigInt literal throw a SyntaxError; empty text and white space are 0n.
function parses(texts) {
  const out = [];
  for (const t of texts) {
    try {
      out.push(BigInt(t).toString(16));
    } catch (e) {
      out.push(e.constructor.name);
    }
  }
  return out.join(",");
}
const texts = ["", "  ", "0x", "0b", "0o", "0x0", "0xg", "0b102", "0o78", "-0x1", "+0x1", "0x_1",
  "0x1 1", "0xF\u00e9", "1e3", "-12", "+12", "0X1f", "0B101", "0O17", "\u30000x10\u3000", "0x" + "f".repeat(70)];
for (let i = 0; i < 4; i++) console.log(parses(texts));

// A radix outside 2..36 is a RangeError; a radix that is no number converts (`valueOf`).
function badRadix(x) {
  const out = [];
  for (const r of [1, 37, 0, -2, NaN, 2.9, 36.9, "16", { valueOf: () => 8 }]) {
    try {
      out.push(x.toString(r));
    } catch (e) {
      out.push(e.constructor.name);
    }
  }
  return out.join(",");
}
for (let i = 0; i < 4; i++) console.log(badRadix(255n), badRadix(-(2n ** 70n)));

// The method load guards the receiver's type: a site that sees BigInts, then Numbers and
// wrapper objects, gives each its own `toString`; `BigInt.prototype.toString` rejects them.
function mixed(items) {
  const out = [];
  for (const x of items) out.push(x.toString(16));
  return out.join(",");
}
const items = [];
for (let i = 0; i < 12; i++) items.push(BigInt(i) << 70n);
items.push(255, 1.5, Object(-255n), "s", 3n);
console.log(mixed(items));
for (const v of [1, Object(1), "1n", null]) {
  try {
    console.log(BigInt.prototype.toString.call(v, 2));
  } catch (e) {
    console.log(e.constructor.name);
  }
}
console.log(Object(-37n).toString(32), BigInt.prototype.toString.call(Object(5n)));

// Non-negative magnitudes of different lengths combine limb by limb; an `&` that clears every
// limb gives 0n, negative operands take two's complement.
function bitwise(a, b) {
  let h = 0;
  for (let i = 0; i < 40; i++) {
    const x = a >> BigInt(i * 13), y = b >> BigInt(i * 7);
    for (const z of [x & y, x | y, x ^ y, y & x, (x << 64n) & x, x & -y, -x | y, x ^ x]) {
      h = (h * 31 + hash(z.toString(36))) | 0;
    }
  }
  return h;
}
console.log(bitwise(bits(next, 900), bits(next, 1500)), bitwise(bits(next, 300), bits(next, 129)));

// STDOUT: 866321 -1158182794
// STDOUT: 212 212
// STDOUT: 0,0,SyntaxError,SyntaxError,SyntaxError,0,SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,-c,c,1f,5,f,10,ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff
// STDOUT: 0,0,SyntaxError,SyntaxError,SyntaxError,0,SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,-c,c,1f,5,f,10,ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff
// STDOUT: 0,0,SyntaxError,SyntaxError,SyntaxError,0,SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,-c,c,1f,5,f,10,ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff
// STDOUT: 0,0,SyntaxError,SyntaxError,SyntaxError,0,SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,SyntaxError,-c,c,1f,5,f,10,ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff
// STDOUT: RangeError,RangeError,RangeError,RangeError,RangeError,11111111,73,ff,377 RangeError,RangeError,RangeError,RangeError,RangeError,-10000000000000000000000000000000000000000000000000000000000000000000000,-6x5kxtvuwilukg,-400000000000000000,-200000000000000000000000
// STDOUT: RangeError,RangeError,RangeError,RangeError,RangeError,11111111,73,ff,377 RangeError,RangeError,RangeError,RangeError,RangeError,-10000000000000000000000000000000000000000000000000000000000000000000000,-6x5kxtvuwilukg,-400000000000000000,-200000000000000000000000
// STDOUT: RangeError,RangeError,RangeError,RangeError,RangeError,11111111,73,ff,377 RangeError,RangeError,RangeError,RangeError,RangeError,-10000000000000000000000000000000000000000000000000000000000000000000000,-6x5kxtvuwilukg,-400000000000000000,-200000000000000000000000
// STDOUT: RangeError,RangeError,RangeError,RangeError,RangeError,11111111,73,ff,377 RangeError,RangeError,RangeError,RangeError,RangeError,-10000000000000000000000000000000000000000000000000000000000000000000000,-6x5kxtvuwilukg,-400000000000000000,-200000000000000000000000
// STDOUT: 0,400000000000000000,800000000000000000,c00000000000000000,1000000000000000000,1400000000000000000,1800000000000000000,1c00000000000000000,2000000000000000000,2400000000000000000,2800000000000000000,2c00000000000000000,ff,1.8,-ff,s,3
// STDOUT: TypeError
// STDOUT: TypeError
// STDOUT: TypeError
// STDOUT: TypeError
// STDOUT: -15 5
// STDOUT: -1535155797 -1219420029
