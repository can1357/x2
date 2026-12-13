// The Myers step of a packed bit-parallel edit distance on BigInts: the loop body's copy of
// the fused region writes its outputs into the previous iteration's values.
function myers(tbl, valid, row0, codes) {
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
  }
  return [pv, mv];
}

const valid = (1n << 4000n) - 1n;
const tbl = [0n, 1n, 2n, 3n].map((k) => ((0x9e3779b97f4a7c15n * (k + 1n)) ** 70n) & valid);
const row0 = BigInt("0b" + "1".repeat(1000)) & valid;
const codes = Array.from({ length: 300 }, (_, k) => (k * 7 + Math.floor(k / 3)) % 4);
const [pv, mv] = myers(tbl, valid, row0, codes);
console.log(pv.toString(2).length, mv.toString(2).length, pv % 1000003n, mv % 1000003n);
