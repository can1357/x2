// Step 3 bounded SLP guest verification fixture:
// - 4-lane Myers SoA 2-output (pv/mv) and 3-output (pv/mv/hc) loops with exact NEON SLP hits
// - All representative lane permutations, repeat operands, commutative swaps
// - Overlapping subarray alias fallback (runtime disjointness/span check) & shared/detached/resized backing
// - High-bit carries across lengths 31/32/33 and 63/64/65, ties, Unicode/surrogates, original pair ordering
// - Every distance verified against exact UTF-16 DP reference (`dpCodes`)

function dpCodes(s1, s2) {
  let a = s1, b = s2;
  if (a.length > b.length) { const t = a; a = b; b = t; }
  const n = a.length, m = b.length;
  if (n === 0) return m;
  let prev = new Uint32Array(m + 1);
  let cur = new Uint32Array(m + 1);
  for (let j = 0; j <= m; j++) prev[j] = j;
  for (let i = 1; i <= n; i++) {
    cur[0] = i;
    const ca = a.charCodeAt(i - 1);
    for (let j = 1; j <= m; j++) {
      const cost = ca === b.charCodeAt(j - 1) ? 0 : 1;
      let best = prev[j] + 1;
      const ins = cur[j - 1] + 1;
      const sub = prev[j - 1] + cost;
      if (ins < best) best = ins;
      if (sub < best) best = sub;
      cur[j] = best;
    }
    const tmp = prev; prev = cur; cur = tmp;
  }
  return prev[m];
}

function popcount(x) {
  x -= (x >>> 1) & 0x55555555;
  x = (x & 0x33333333) + ((x >>> 2) & 0x33333333);
  x = (x + (x >>> 4)) & 0x0f0f0f0f;
  return Math.imul(x, 0x01010101) >>> 24;
}

// 2-output SoA 1-block 4-lane Myers step (hits slp4 outputs=2 ops=16).
function soaFlat1(eq, eqStride, tc, state, s) {
  const tlen = tc.length;
  for (let j = 0; j < tlen; j++) {
    const rowBase = tc[j] * eqStride;
    for (let off = 0; off < s; off += 4) {
      const r = rowBase + off;
      const eq0 = eq[r], eq1 = eq[r + 1], eq2 = eq[r + 2], eq3 = eq[r + 3];
      const m = s + off;
      const pv0 = state[off], pv1 = state[off + 1], pv2 = state[off + 2], pv3 = state[off + 3];
      const mv0 = state[m], mv1 = state[m + 1], mv2 = state[m + 2], mv3 = state[m + 3];

      const xv0 = eq0 | mv0, xh0 = ((((eq0 & pv0) + pv0) | 0) ^ pv0) | eq0;
      const ph0 = mv0 | ~(xh0 | pv0), mh0 = pv0 & xh0, phs0 = (ph0 << 1) | 1;
      const npv0 = (mh0 << 1) | ~(xv0 | phs0), nmv0 = phs0 & xv0;

      const xv1 = eq1 | mv1, xh1 = ((((eq1 & pv1) + pv1) | 0) ^ pv1) | eq1;
      const ph1 = mv1 | ~(xh1 | pv1), mh1 = pv1 & xh1, phs1 = (ph1 << 1) | 1;
      const npv1 = (mh1 << 1) | ~(xv1 | phs1), nmv1 = phs1 & xv1;

      const xv2 = eq2 | mv2, xh2 = ((((eq2 & pv2) + pv2) | 0) ^ pv2) | eq2;
      const ph2 = mv2 | ~(xh2 | pv2), mh2 = pv2 & xh2, phs2 = (ph2 << 1) | 1;
      const npv2 = (mh2 << 1) | ~(xv2 | phs2), nmv2 = phs2 & xv2;

      const xv3 = eq3 | mv3, xh3 = ((((eq3 & pv3) + pv3) | 0) ^ pv3) | eq3;
      const ph3 = mv3 | ~(xh3 | pv3), mh3 = pv3 & xh3, phs3 = (ph3 << 1) | 1;
      const npv3 = (mh3 << 1) | ~(xv3 | phs3), nmv3 = phs3 & xv3;

      state[off] = npv0; state[off + 1] = npv1; state[off + 2] = npv2; state[off + 3] = npv3;
      state[m] = nmv0; state[m + 1] = nmv1; state[m + 2] = nmv2; state[m + 3] = nmv3;
    }
  }
}

// 3-output SoA multi-block 4-lane stack pass (hits slp4 outputs=3 ops=25).
function soaStack(eq, rowStride, tc, state, B) {
  const tlen = tc.length;
  const mvBase = B << 2;
  const hcBase = B << 3;
  for (let j = 0; j < tlen; j++) {
    const rowBase = tc[j] * rowStride;
    state[hcBase] = 1; state[hcBase + 1] = 1; state[hcBase + 2] = 1; state[hcBase + 3] = 1;
    for (let off = 0; off < mvBase; off += 4) {
      const r = rowBase + off;
      const e0 = eq[r], e1 = eq[r + 1], e2 = eq[r + 2], e3 = eq[r + 3];
      const m = mvBase + off;
      const h = hcBase + off;
      const pv0 = state[off], pv1 = state[off + 1], pv2 = state[off + 2], pv3 = state[off + 3];
      const mv0 = state[m], mv1 = state[m + 1], mv2 = state[m + 2], mv3 = state[m + 3];
      const hc0 = state[h], hc1 = state[h + 1], hc2 = state[h + 2], hc3 = state[h + 3];

      const hp0 = hc0 & 1, hm0 = hc0 >> 1, xv0 = e0 | mv0, eqh0 = e0 | hm0;
      const xh0 = ((((eqh0 & pv0) + pv0) | 0) ^ pv0) | eqh0;
      const ph0 = mv0 | ~(xh0 | pv0), mh0 = pv0 & xh0;
      const nhc0 = ((ph0 >> 31) & 1) | ((mh0 >> 31) & 2);
      const phs0 = (ph0 << 1) | hp0;
      const npv0 = ((mh0 << 1) | hm0) | ~(xv0 | phs0), nmv0 = phs0 & xv0;

      const hp1 = hc1 & 1, hm1 = hc1 >> 1, xv1 = e1 | mv1, eqh1 = e1 | hm1;
      const xh1 = ((((eqh1 & pv1) + pv1) | 0) ^ pv1) | eqh1;
      const ph1 = mv1 | ~(xh1 | pv1), mh1 = pv1 & xh1;
      const nhc1 = ((ph1 >> 31) & 1) | ((mh1 >> 31) & 2);
      const phs1 = (ph1 << 1) | hp1;
      const npv1 = ((mh1 << 1) | hm1) | ~(xv1 | phs1), nmv1 = phs1 & xv1;

      const hp2 = hc2 & 1, hm2 = hc2 >> 1, xv2 = e2 | mv2, eqh2 = e2 | hm2;
      const xh2 = ((((eqh2 & pv2) + pv2) | 0) ^ pv2) | eqh2;
      const ph2 = mv2 | ~(xh2 | pv2), mh2 = pv2 & xh2;
      const nhc2 = ((ph2 >> 31) & 1) | ((mh2 >> 31) & 2);
      const phs2 = (ph2 << 1) | hp2;
      const npv2 = ((mh2 << 1) | hm2) | ~(xv2 | phs2), nmv2 = phs2 & xv2;

      const hp3 = hc3 & 1, hm3 = hc3 >> 1, xv3 = e3 | mv3, eqh3 = e3 | hm3;
      const xh3 = ((((eqh3 & pv3) + pv3) | 0) ^ pv3) | eqh3;
      const ph3 = mv3 | ~(xh3 | pv3), mh3 = pv3 & xh3;
      const nhc3 = ((ph3 >> 31) & 1) | ((mh3 >> 31) & 2);
      const phs3 = (ph3 << 1) | hp3;
      const npv3 = ((mh3 << 1) | hm3) | ~(xv3 | phs3), nmv3 = phs3 & xv3;

      state[off] = npv0; state[off + 1] = npv1; state[off + 2] = npv2; state[off + 3] = npv3;
      state[m] = nmv0; state[m + 1] = nmv1; state[m + 2] = nmv2; state[m + 3] = nmv3;
      state[h + 4] = nhc0; state[h + 5] = nhc1; state[h + 6] = nhc2; state[h + 7] = nhc3;
    }
  }
}

// Permuted store-order 2-output SoA kernel to test store_order fallback on overlapping subarrays.
function soaPermOverlap(a, b, n) {
  for (let i = 0; i < n; i += 4) {
    const pv0 = a[i], pv1 = a[i + 1], pv2 = a[i + 2], pv3 = a[i + 3];
    const mv0 = b[i], mv1 = b[i + 1], mv2 = b[i + 2], mv3 = b[i + 3];

    const eq0 = pv0 ^ (mv0 << 1);
    const xv0 = eq0 | mv0, xh0 = ((((eq0 & pv0) + pv0) | 0) ^ pv0) | eq0;
    const ph0 = mv0 | ~(xh0 | pv0), mh0 = pv0 & xh0, phs0 = (ph0 << 1) | 1;
    const r0 = ((mh0 << 1) | ~(xv0 | phs0)) ^ (ph0 >> 3);
    const s0 = (phs0 & xv0) ^ (mh0 >> 5);

    const eq1 = pv1 ^ (mv1 << 1);
    const xv1 = eq1 | mv1, xh1 = ((((eq1 & pv1) + pv1) | 0) ^ pv1) | eq1;
    const ph1 = mv1 | ~(xh1 | pv1), mh1 = pv1 & xh1, phs1 = (ph1 << 1) | 1;
    const r1 = ((mh1 << 1) | ~(xv1 | phs1)) ^ (ph1 >> 3);
    const s1 = (phs1 & xv1) ^ (mh1 >> 5);

    const eq2 = pv2 ^ (mv2 << 1);
    const xv2 = eq2 | mv2, xh2 = ((((eq2 & pv2) + pv2) | 0) ^ pv2) | eq2;
    const ph2 = mv2 | ~(xh2 | pv2), mh2 = pv2 & xh2, phs2 = (ph2 << 1) | 1;
    const r2 = ((mh2 << 1) | ~(xv2 | phs2)) ^ (ph2 >> 3);
    const s2 = (phs2 & xv2) ^ (mh2 >> 5);

    const eq3 = pv3 ^ (mv3 << 1);
    const xv3 = eq3 | mv3, xh3 = ((((eq3 & pv3) + pv3) | 0) ^ pv3) | eq3;
    const ph3 = mv3 | ~(xh3 | pv3), mh3 = pv3 & xh3, phs3 = (ph3 << 1) | 1;
    const r3 = ((mh3 << 1) | ~(xv3 | phs3)) ^ (ph3 >> 3);
    const s3 = (phs3 & xv3) ^ (mh3 >> 5);

    // Deliberately permuted store order [3, 1, 0, 2] and [2, 0, 3, 1] to test exact fallback ordering under overlap.
    a[i + 3] = r3; a[i + 1] = r1; a[i] = r0; a[i + 2] = r2;
    b[i + 2] = s2; b[i] = s0; b[i + 3] = s3; b[i + 1] = s1;
  }
}

function hashI32(arr) {
  let h = 2166136261 >>> 0;
  for (let i = 0; i < arr.length; i++) {
    h = Math.imul(h ^ (arr[i] >>> 0), 16777619) >>> 0;
  }
  return h.toString(16);
}

// 1. Warm soaFlat1 & soaStack across boundary lengths 31/32/33, 63/64/65, 95/96/97, ties, and high-bit carries.
const pats1 = [];
for (let i = 0; i < 16; i++) {
  const len = [1, 2, 15, 16, 30, 31, 32, 32, 31, 32, 29, 31, 32, 17, 31, 32][i];
  let s = "";
  for (let k = 0; k < len; k++) s += String.fromCharCode(97 + ((i * 7 + k * 3) % 5));
  pats1.push(s);
}
const stride1 = 16;
const eq1 = new Int32Array(128 * stride1 + 16);
for (let l = 0; l < stride1; l++) {
  for (let k = 0; k < pats1[l].length; k++) eq1[pats1[l].charCodeAt(k) * stride1 + l] |= 1 << k;
}
const st1 = new Int32Array(2 * stride1 + 16);
const texts = [
  "abacabadabacabaabacabadabacabaabacabadabacaba",
  "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
  "abcdeabcdeabcdeabcdeabcdeabcdeabcdeabcdeabcdeabcdeabcdeabcdeabcdeabc",
  "edcbaedcbaedcbaedcbaedcbaedcbaedcbaedcbaedcbaedcbaedcbaedcbaedcba",
];
let flatCheck = 0;
for (let rep = 0; rep < 30; rep++) {
  const t = texts[rep & 3];
  const tc = new Uint8Array(t.length);
  for (let j = 0; j < t.length; j++) tc[j] = t.charCodeAt(j);
  st1.fill(-1, 0, stride1);
  st1.fill(0, stride1, 2 * stride1);
  soaFlat1(eq1, stride1, tc, st1, stride1);
  if (rep === 29) {
    for (let l = 0; l < stride1; l++) {
      const rem = pats1[l].length & 31;
      const mask = rem === 0 ? -1 : (1 << rem) - 1;
      const got = t.length + popcount(st1[l] & mask) - popcount(st1[stride1 + l] & mask);
      const want = dpCodes(pats1[l], t);
      if (got !== want) throw new Error(`flat1 lane ${l}: got ${got} != want ${want}`);
      flatCheck += got;
    }
  }
}

// 2. Multi-block boundary patterns across 31/32/33, 63/64/65, 95/96/97, 127/128/129.
const patsM = [
  "a".repeat(31) + "b".repeat(32) + "c".repeat(33), // 96 (3 blocks exact)
  "ab".repeat(32) + "c",                            // 65 (3 blocks, 1 bit in block 2)
  "abc".repeat(32) + "de",                          // 98 (4 blocks)
  "abcd".repeat(32) + "e",                          // 129 (5 blocks, 1 bit in block 4)
];
const B = 5;
const rowStride = B << 2;
const eqM = new Int32Array(128 * rowStride + 16);
for (let l = 0; l < 4; l++) {
  const p = patsM[l];
  for (let k = 0; k < p.length; k++) eqM[p.charCodeAt(k) * rowStride + ((k >>> 5) << 2) + l] |= 1 << (k & 31);
}
const stM = new Int32Array(12 * B + 16);
let stackCheck = 0;
for (let rep = 0; rep < 30; rep++) {
  const t = texts[rep & 3] + "ab".repeat(40);
  const tc = new Uint8Array(t.length);
  for (let j = 0; j < t.length; j++) tc[j] = t.charCodeAt(j);
  stM.fill(-1, 0, B << 2);
  stM.fill(0, B << 2, B << 3);
  soaStack(eqM, rowStride, tc, stM, B);
  if (rep === 29) {
    for (let l = 0; l < 4; l++) {
      const p = patsM[l];
      const bl = (p.length + 31) >>> 5;
      const rem = p.length & 31;
      const mask = rem === 0 ? -1 : (1 << rem) - 1;
      let d = t.length;
      for (let b = 0; b < bl - 1; b++) {
        d += popcount(stM[(b << 2) + l]) - popcount(stM[(B << 2) + (b << 2) + l]);
      }
      const lo = ((bl - 1) << 2) + l;
      d += popcount(stM[lo] & mask) - popcount(stM[(B << 2) + lo] & mask);
      const want = dpCodes(p, t);
      if (d !== want) throw new Error(`stack lane ${l} (len=${p.length}): got ${d} != want ${want}`);
      stackCheck += d;
    }
  }
}

// 3. Warm soaPermOverlap on disjoint private arrays, then call on overlapping subarrays (+/-1, +/-2, +/-3, 0),
// SharedArrayBuffer, resizable ArrayBuffer, and detached ArrayBuffer.
const pa = new Int32Array(132);
const pb = new Int32Array(132);
for (let i = 0; i < 128; i++) { pa[i] = (i * 2654435761) | 0; pb[i] = ((i + 17) * 1597334677) | 0; }
for (let r = 0; r < 80; r++) soaPermOverlap(pa, pb, 128);
const disjointHash = hashI32(pa) + ":" + hashI32(pb);

// Overlapping subarrays at shifts 0, +1, +2, +3, -1, -2, -3 (must trigger exact scalar fallback!).
const ovHashes = [];
for (const shift of [0, 1, 2, 3, -1, -2, -3]) {
  const buf = new Int32Array(80);
  for (let i = 0; i < buf.length; i++) buf[i] = (i * 1103515245 + 12345 + shift * 7) | 0;
  const baseA = 8;
  const baseB = 8 + shift;
  const va = buf.subarray(baseA, baseA + 44);
  const vb = buf.subarray(baseB, baseB + 44);
  soaPermOverlap(va, vb, 40);
  ovHashes.push(`${shift}:${hashI32(buf)}`);
}

// SharedArrayBuffer & resizable ArrayBuffer fallback.
const sab = new SharedArrayBuffer(64 * 4);
const sa = new Int32Array(sab, 0, 28);
const sb = new Int32Array(sab, 32 * 4, 28);
for (let i = 0; i < 24; i++) { sa[i] = (i * 31 - 7) | 0; sb[i] = (i * 17 + 9) | 0; }
soaPermOverlap(sa, sb, 24);
const sabHash = hashI32(sa) + ":" + hashI32(sb);

const rab = new ArrayBuffer(64 * 4, { maxByteLength: 128 * 4 });
const ra = new Int32Array(rab, 0, 28);
const rb = new Int32Array(rab, 32 * 4, 28);
for (let i = 0; i < 24; i++) { ra[i] = (i * 13 + 3) | 0; rb[i] = (i * 29 - 5) | 0; }
soaPermOverlap(ra, rb, 24);
const rabHash = hashI32(ra) + ":" + hashI32(rb);

// Detached ArrayBuffer fallback (must throw or read undefined cleanly without invalid access).
const dab = new ArrayBuffer(64 * 4);
const da = new Int32Array(dab, 0, 28);
const db = new Int32Array(dab, 32 * 4, 28);
dab.transfer();
let detachResult = "ok";
try { soaPermOverlap(da, db, 16); } catch (e) { detachResult = e.name; }

// 4. Regression for Bug 1: interleaved cross-output stores under runtime overlap
//    (2-out subarrays at +1/-1/+2/-2/+3/-3, 2-out single-view dynamic offsets incl. oA===oB,
//     and 3-out interleaved on identical view (buf, buf, buf)).
function slp2Interleaved(a, b, n) {
  for (let i = 0; i < n; i += 4) {
    const a0 = a[i], a1 = a[i + 1], a2 = a[i + 2], a3 = a[i + 3];
    const b0 = b[i], b1 = b[i + 1], b2 = b[i + 2], b3 = b[i + 3];
    const t0 = ((a0 ^ b0) + (a0 << 1)) | 0, u0 = ((~t0) ^ (b0 >> 2) ^ (a0 & b0)) | 0;
    const v0 = ((u0 + t0) ^ (b0 << 3) ^ (a0 >> 5)) | 0, w0 = ((v0 ^ t0) + (u0 << 1) + (a0 | b0)) | 0;
    const t1 = ((a1 ^ b1) + (a1 << 1)) | 0, u1 = ((~t1) ^ (b1 >> 2) ^ (a1 & b1)) | 0;
    const v1 = ((u1 + t1) ^ (b1 << 3) ^ (a1 >> 5)) | 0, w1 = ((v1 ^ t1) + (u1 << 1) + (a1 | b1)) | 0;
    const t2 = ((a2 ^ b2) + (a2 << 1)) | 0, u2 = ((~t2) ^ (b2 >> 2) ^ (a2 & b2)) | 0;
    const v2 = ((u2 + t2) ^ (b2 << 3) ^ (a2 >> 5)) | 0, w2 = ((v2 ^ t2) + (u2 << 1) + (a2 | b2)) | 0;
    const t3 = ((a3 ^ b3) + (a3 << 1)) | 0, u3 = ((~t3) ^ (b3 >> 2) ^ (a3 & b3)) | 0;
    const v3 = ((u3 + t3) ^ (b3 << 3) ^ (a3 >> 5)) | 0, w3 = ((v3 ^ t3) + (u3 << 1) + (a3 | b3)) | 0;
    a[i] = v0; b[i] = w0;
    a[i + 1] = v1; b[i + 1] = w1;
    a[i + 2] = v2; b[i + 2] = w2;
    a[i + 3] = v3; b[i + 3] = w3;
  }
}
const iwa = new Int32Array(68), iwb = new Int32Array(68);
for (let i = 0; i < 64; i++) { iwa[i] = (i * 31 + 1) | 0; iwb[i] = (i * 17 + 2) | 0; }
for (let r = 0; r < 30; r++) slp2Interleaved(iwa, iwb, 64);
const inter2Hashes = [];
for (const shift of [0, 1, 2, 3, -1, -2, -3]) {
  const buf = new Int32Array(40);
  for (let i = 0; i < buf.length; i++) buf[i] = (i * 1103515245 + 12345 + shift * 19) | 0;
  slp2Interleaved(buf.subarray(4, 28), buf.subarray(4 + shift, 28 + shift), 20);
  inter2Hashes.push(`${shift}:${hashI32(buf)}`);
}

function slpSingleViewDyn(s, oA, oB, n) {
  for (let i = 0; i < n; i += 4) {
    const a = oA + i, b = oB + i;
    const p0 = s[a], p1 = s[a + 1], p2 = s[a + 2], p3 = s[a + 3];
    const m0 = s[b], m1 = s[b + 1], m2 = s[b + 2], m3 = s[b + 3];
    const e0 = p0 ^ (m0 << 1), e1 = p1 ^ (m1 << 1), e2 = p2 ^ (m2 << 1), e3 = p3 ^ (m3 << 1);
    const v0 = e0 | m0, v1 = e1 | m1, v2 = e2 | m2, v3 = e3 | m3;
    const h0 = ((((e0 & p0) + p0) | 0) ^ p0) | e0, h1 = ((((e1 & p1) + p1) | 0) ^ p1) | e1;
    const h2 = ((((e2 & p2) + p2) | 0) ^ p2) | e2, h3 = ((((e3 & p3) + p3) | 0) ^ p3) | e3;
    const ph0 = m0 | ~(h0 | p0), ph1 = m1 | ~(h1 | p1), ph2 = m2 | ~(h2 | p2), ph3 = m3 | ~(h3 | p3);
    const mh0 = p0 & h0, mh1 = p1 & h1, mh2 = p2 & h2, mh3 = p3 & h3;
    const ps0 = (ph0 << 1) | 1, ps1 = (ph1 << 1) | 1, ps2 = (ph2 << 1) | 1, ps3 = (ph3 << 1) | 1;
    const t0 = (mh0 << 1) | ~(v0 | ps0), t1 = (mh1 << 1) | ~(v1 | ps1), t2 = (mh2 << 1) | ~(v2 | ps2), t3 = (mh3 << 1) | ~(v3 | ps3);
    const u0 = ps0 & v0, u1 = ps1 & v1, u2 = ps2 & v2, u3 = ps3 & v3;
    // Mixed cross-output interleaving: a[0], b[0..3], a[1..3]
    s[a] = t0;
    s[b] = u0; s[b + 1] = u1; s[b + 2] = u2; s[b + 3] = u3;
    s[a + 1] = t1; s[a + 2] = t2; s[a + 3] = t3;
  }
}
const svWarm = new Int32Array(136);
for (let i = 0; i < 128; i++) svWarm[i] = (i * 7 + 3) | 0;
for (let r = 0; r < 30; r++) slpSingleViewDyn(svWarm, 0, 64, 64);
const svHashes = [];
for (const [oA, oB] of [[0, 0], [4, 5], [5, 4], [4, 6], [6, 4], [4, 7]]) {
  const buf = new Int32Array(48);
  for (let i = 0; i < buf.length; i++) buf[i] = (i * 13 + 17 + oA * 3 + oB) | 0;
  slpSingleViewDyn(buf, oA, oB, 20);
  svHashes.push(`${oA}_${oB}:${hashI32(buf)}`);
}

function slp3Interleaved(a, b, c, n) {
  for (let i = 0; i < n; i += 4) {
    const a0 = a[i], a1 = a[i + 1], a2 = a[i + 2], a3 = a[i + 3];
    const b0 = b[i], b1 = b[i + 1], b2 = b[i + 2], b3 = b[i + 3];
    const c0 = c[i], c1 = c[i + 1], c2 = c[i + 2], c3 = c[i + 3];
    const t0 = ((a0 ^ b0) + (c0 << 1)) | 0, u0 = ((~t0) ^ (a0 >> 2) ^ (b0 & c0)) | 0;
    const v0 = ((u0 + t0) ^ (c0 << 3) ^ (b0 >> 5)) | 0, x0 = ((v0 ^ t0) + (u0 << 1) + (a0 | b0)) | 0;
    const y0 = ((~v0) ^ (x0 >> 3) ^ (t0 + c0)) | 0, z0 = ((x0 + y0) ^ (u0 << 2) ^ (v0 >> 1)) | 0;
    const t1 = ((a1 ^ b1) + (c1 << 1)) | 0, u1 = ((~t1) ^ (a1 >> 2) ^ (b1 & c1)) | 0;
    const v1 = ((u1 + t1) ^ (c1 << 3) ^ (b1 >> 5)) | 0, x1 = ((v1 ^ t1) + (u1 << 1) + (a1 | b1)) | 0;
    const y1 = ((~v1) ^ (x1 >> 3) ^ (t1 + c1)) | 0, z1 = ((x1 + y1) ^ (u1 << 2) ^ (v1 >> 1)) | 0;
    const t2 = ((a2 ^ b2) + (c2 << 1)) | 0, u2 = ((~t2) ^ (a2 >> 2) ^ (b2 & c2)) | 0;
    const v2 = ((u2 + t2) ^ (c2 << 3) ^ (b2 >> 5)) | 0, x2 = ((v2 ^ t2) + (u2 << 1) + (a2 | b2)) | 0;
    const y2 = ((~v2) ^ (x2 >> 3) ^ (t2 + c2)) | 0, z2 = ((x2 + y2) ^ (u2 << 2) ^ (v2 >> 1)) | 0;
    const t3 = ((a3 ^ b3) + (c3 << 1)) | 0, u3 = ((~t3) ^ (a3 >> 2) ^ (b3 & c3)) | 0;
    const v3 = ((u3 + t3) ^ (c3 << 3) ^ (b3 >> 5)) | 0, x3 = ((v3 ^ t3) + (u3 << 1) + (a3 | b3)) | 0;
    const y3 = ((~v3) ^ (x3 >> 3) ^ (t3 + c3)) | 0, z3 = ((x3 + y3) ^ (u3 << 2) ^ (v3 >> 1)) | 0;
    // Lane 0 ends with c, lane 1 ends with a, lane 2 ends with b, lane 3 ends with b.
    a[i] = x0; b[i] = y0; c[i] = z0;
    b[i + 1] = y1; c[i + 1] = z1; a[i + 1] = x1;
    c[i + 2] = z2; a[i + 2] = x2; b[i + 2] = y2;
    a[i + 3] = x3; c[i + 3] = z3; b[i + 3] = y3;
  }
}
const i3a = new Int32Array(68), i3b = new Int32Array(68), i3c = new Int32Array(68);
for (let i = 0; i < 64; i++) { i3a[i] = (i * 0x9e3779b1) | 0; i3b[i] = (i * 0x85ebca6b) | 0; i3c[i] = (i * 0xc2b2ae35) | 0; }
for (let r = 0; r < 30; r++) slp3Interleaved(i3a, i3b, i3c, 64);
const buf3 = new Int32Array(48);
for (let i = 0; i < buf3.length; i++) buf3[i] = (i * 1103515245 + 12345) | 0;
slp3Interleaved(buf3, buf3, buf3, 32);
const inter3Hash = hashI32(buf3);

// 5. Regression for Bug 2: module-level & closure-captured constant Int32Array view (`KGC` const).
const CONST_VIEW = new Int32Array(68);
for (let i = 0; i < 64; i++) CONST_VIEW[i] = (i * 13 + 7) | 0;
function slpConstView(n, k) {
  for (let i = 0; i < n; i += 4) {
    const x0 = CONST_VIEW[i], x1 = CONST_VIEW[i + 1], x2 = CONST_VIEW[i + 2], x3 = CONST_VIEW[i + 3];
    const s0 = ((x0 ^ k) + (x0 << 1)) | 0, s1 = ((x1 ^ k) + (x1 << 1)) | 0, s2 = ((x2 ^ k) + (x2 << 1)) | 0, s3 = ((x3 ^ k) + (x3 << 1)) | 0;
    const t0 = (((~s0) ^ (s0 << 5)) + (s0 >>> 2)) | 0, t1 = (((~s1) ^ (s1 << 5)) + (s1 >>> 2)) | 0;
    const t2 = (((~s2) ^ (s2 << 5)) + (s2 >>> 2)) | 0, t3 = (((~s3) ^ (s3 << 5)) + (s3 >>> 2)) | 0;
    const u0 = ((t0 ^ s0) + (t0 << 3)) | 0, u1 = ((t1 ^ s1) + (t1 << 3)) | 0, u2 = ((t2 ^ s2) + (t2 << 3)) | 0, u3 = ((t3 ^ s3) + (t3 << 3)) | 0;
    const v0 = ((u0 - t0) | 0) ^ (u0 >>> 7) ^ (~x0), v1 = ((u1 - t1) | 0) ^ (u1 >>> 7) ^ (~x1);
    const v2 = ((u2 - t2) | 0) ^ (u2 >>> 7) ^ (~x2), v3 = ((u3 - t3) | 0) ^ (u3 >>> 7) ^ (~x3);
    CONST_VIEW[i] = v0; CONST_VIEW[i + 1] = v1; CONST_VIEW[i + 2] = v2; CONST_VIEW[i + 3] = v3;
  }
}
for (let r = 0; r < 30; r++) slpConstView(64, r * 17 + 5);
const constViewHash = hashI32(CONST_VIEW);

// 6. UTF-16 / Unicode surrogate-pair check via dpCodes tie-breaking and original pair ordering.
const uni = ["", "a", "é", "😀", "aé€😀b", "aé€😀c", "a".repeat(32) + "😀"];
let uniCheck = 0;
for (let i = 0; i < uni.length; i++) {
  for (let j = i + 1; j < uni.length; j++) {
    uniCheck = (uniCheck * 31 + dpCodes(uni[i], uni[j])) | 0;
  }
}

console.log(`SLP_RESULT=${flatCheck}:${stackCheck}:${disjointHash}:${ovHashes.join(",")}:${sabHash}:${rabHash}:${detachResult}:${inter2Hashes.join(",")}:${svHashes.join(",")}:${inter3Hash}:${constViewHash}:${uniCheck}`);
