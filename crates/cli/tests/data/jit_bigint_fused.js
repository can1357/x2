// RUN: --jit=off --baseline=off %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// RUN: --jit=on --baseline=on --jit-hotloop=3 %s

// Fused big-int regions (jit-ir.md §2.1) over JavaScript BigInts: chains of &, |, ^, +, -
// and constant << walked limb by limb, outputs reusing dead storage. The digests are Bun's.

function digest(x) {
  const s = x.toString(16);
  return `${s.length}:${s.slice(0, 8)}:${s.slice(-8)}`;
}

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

function myers(tbl, valid, row0, codes, keep) {
  let pv = valid;
  let mv = 0n;
  for (let i = 0; i < codes.length; i++) {
    const eq = tbl[codes[i]];
    const xv = eq | mv;
    const xh = (((eq & pv) + pv) ^ pv) | eq;
    const ph = ((mv | ((xh | pv) ^ valid)) << 1n) | row0;
    const mh = (pv & xh) << 1n;
    pv = (mh | ((xv | ph) ^ valid)) & valid;
    mv = ph & xv;
    if (keep) keep.push(xh, pv);
  }
  return [pv, mv];
}

const next = lcg(7n);
for (const n of [1, 63, 64, 65, 128, 129, 300, 1000, 4096, 16384, 20000]) {
  const valid = (1n << BigInt(n)) - 1n;
  const tbl = [0, 1, 2, 3].map(() => bits(next, n) & valid);
  const row0 = bits(next, n) & valid;
  const codes = Array.from({ length: 40 }, () => Number(next() % 4n));
  const keep = [];
  const [pv, mv] = myers(tbl, valid, row0, codes, keep);
  const again = [];
  myers(tbl, valid, row0, codes, again);
  const same = keep.length === again.length && keep.every((v, i) => v === again[i]);
  console.log(n, same, digest(pv), digest(mv));
}

// Negative values, ~x and differences below zero, in two's complement.
{
  let a = bits(next, 700) - (1n << 699n);
  let b = -bits(next, 260);
  for (let i = 0; i < 12; i++) {
    const c = (a & ~b) - (b << 3n) + (a ^ -1n);
    const d = (c | b) - a - (1n << 500n);
    const e = (d ^ (a - b)) & ~c;
    a = e - d;
    b = c ^ e;
  }
  console.log(digest(a), digest(b), a < 0n, b < 0n);
}

// The same value as both operands, and a previous value read after the new one exists.
{
  let x = bits(next, 900);
  const y = x;
  let w = 0n;
  for (let i = 0; i < 10; i++) {
    const z = (x | x) + (x & y) + (y ^ x);
    w = (z << 2n) | (z + z);
  }
  let o = bits(next, 3000);
  const k = bits(next, 2900);
  const m = (1n << 3000n) - 1n;
  let acc = 0n;
  for (let i = 0n; i < 12n; i++) {
    let old = o;
    o = ((k | i) + y) & m;
    const z = old ^ o;
    old = z;
    acc = acc ^ z;
  }
  console.log(digest(w), digest(acc), digest(o), x === y);
}

// A loop whose body copy writes its outputs into the previous iteration's values, and the
// same loop storing its carried value (a Map, a Set, an array's front) before the next
// iteration, whose storage the body copy must then leave alone.
function carried(tbl, valid, codes) {
  let pv = valid;
  let mv = 0n;
  for (let i = 0; i < codes.length; i++) {
    const eq = tbl[codes[i]];
    const xv = eq | mv;
    const xh = (((eq & pv) + pv) ^ pv) | eq;
    const ph = (mv | ((xh | pv) ^ valid)) << 1n;
    const mh = (pv & xh) << 1n;
    pv = (mh | ((xv | ph) ^ valid)) & valid;
    mv = ph & xv;
  }
  return [pv, mv];
}
function keptInMap(tbl, valid, codes, map) {
  let pv = valid;
  let mv = 0n;
  for (let i = 0; i < codes.length; i++) {
    map.set(i, pv);
    const eq = tbl[codes[i]];
    const xv = eq | mv;
    const xh = (((eq & pv) + pv) ^ pv) | eq;
    const ph = (mv | ((xh | pv) ^ valid)) << 1n;
    const mh = (pv & xh) << 1n;
    pv = (mh | ((xv | ph) ^ valid)) & valid;
    mv = ph & xv;
  }
  return map;
}
function keptInSet(tbl, valid, codes, set) {
  let pv = valid;
  let mv = 0n;
  for (let i = 0; i < codes.length; i++) {
    set.add(pv);
    const eq = tbl[codes[i]];
    const xv = eq | mv;
    const xh = (((eq & pv) + pv) ^ pv) | eq;
    const ph = (mv | ((xh | pv) ^ valid)) << 1n;
    const mh = (pv & xh) << 1n;
    pv = (mh | ((xv | ph) ^ valid)) & valid;
    mv = ph & xv;
  }
  return set;
}
function keptInArray(tbl, valid, codes, arr) {
  let pv = valid;
  let mv = 0n;
  for (let i = 0; i < codes.length; i++) {
    arr.unshift(pv);
    const eq = tbl[codes[i]];
    const xv = eq | mv;
    const xh = (((eq & pv) + pv) ^ pv) | eq;
    const ph = (mv | ((xh | pv) ^ valid)) << 1n;
    const mh = (pv & xh) << 1n;
    pv = (mh | ((xv | ph) ^ valid)) & valid;
    mv = ph & xv;
  }
  return arr;
}
{
  const valid = (1n << 4000n) - 1n;
  const tbl = [0, 1, 2, 3].map(() => bits(next, 4000) & valid);
  const codes = Array.from({ length: 60 }, (_, k) => k % 4);
  const [pv, mv] = carried(tbl, valid, codes);
  console.log(digest(pv), digest(mv));
  const sum = (vs) => [...vs].reduce((s, v) => (s + (v % 1000003n)) % 1000000007n, 0n);
  const map = keptInMap(tbl, valid, codes, new Map());
  const set = keptInSet(tbl, valid, codes, new Set());
  const arr = keptInArray(tbl, valid, codes, []);
  console.log(map.size, sum(map.values()), set.size, [...set].filter((v) => set.has(v)).length, sum(set));
  console.log(arr.length, sum(arr), arr[59] === valid);
}

// A carried wide value whose next value is small while the operands stay wide.
function collapsing(masks, k) {
  let x = masks[0];
  let acc = 0n;
  for (let n = 0; n < 72; n++) {
    const m = masks[n % 10];
    const y = (x ^ k) & m;
    x = (y + (y << 1n) + 5n) ^ (k & m);
    acc = acc ^ (x << 3n);
  }
  return [x, acc];
}
{
  const wide = (1n << 3000n) - 1n;
  const masks = [wide, (1n << 127n) - 1n, wide, (1n << 128n) - 1n, wide, (1n << 62n) - 1n, wide, 0n, wide, (1n << 64n) - 1n];
  const [x, acc] = collapsing(masks, bits(next, 2990));
  console.log(digest(x), digest(acc), x === BigInt(x.toString()), typeof x);
}

// STDOUT: 1 true 1:0:0 1:0:0
// STDOUT: 63 true 2:19:19 16:77fffffa:ffffffe4
// STDOUT: 64 true 1:1:1 16:ffdfffff:fbf7fff8
// STDOUT: 65 true 1:4:4 17:1fffbff7:ff6ffffe
// STDOUT: 128 true 32:ffffffff:0000008b 32:ffe3ffe3:ffffdd7c
// STDOUT: 129 true 33:1fffffff:00000002 33:1fffffff:fffdfffc
// STDOUT: 300 true 75:ffffffff:00000000 75:ffdff9fe:fffafeff
// STDOUT: 1000 true 250:ffffffff:00000001 250:47ffffff:edfffffe
// STDOUT: 4096 true 1024:ffffffff:00000003 1024:fffffeff:fffbdfc4
// STDOUT: 16384 true 4096:ffffffff:00000003 4096:ffdfffbf:dfffff0c
// STDOUT: 20000 true 5000:ffffffff:00000000 5000:e3ffffff:fdffffbf
// STDOUT: 178:4f0c35d3:e2d8e78a 2:-2:-2 false true
// STDOUT: 226:7f71f867:b339bff8 749:92df00dc:20f71f14 725:11f10ad6:7d887c91 true
// STDOUT: 1000:ffffffff:566ae295 17:10266644:a9140102
// STDOUT: 60 29027885n 60 60 29027885n
// STDOUT: 60 29027885n true
// STDOUT: 33:12222010:e5353b7d 752:17ffffff:a879a5d0 true bigint
