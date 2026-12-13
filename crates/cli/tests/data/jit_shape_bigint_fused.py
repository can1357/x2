# The Myers step of a packed bit-parallel edit distance: one fused big-int region per
# iteration whose loop-body copy writes its outputs into the previous iteration's values.
def myers(tbl, valid, row0, codes):
    pv = valid
    mv = 0
    for c in codes:
        eq = tbl[c]
        xv = eq | mv
        xh = (((eq & pv) + pv) ^ pv) | eq
        ph = ((mv | ((xh | pv) ^ valid)) << 1) | row0
        mh = (pv & xh) << 1
        pv = (mh | ((xv | ph) ^ valid)) & valid
        mv = ph & xv
    return pv, mv


valid = (1 << 4000) - 1
tbl = [(0x9E3779B97F4A7C15 * (k + 1)) ** 70 & valid for k in range(4)]
row0 = int("1" * 1000, 2) & valid
codes = bytes((k * 7 + k // 3) % 4 for k in range(300))
pv, mv = myers(tbl, valid, row0, codes)
print(pv.bit_length(), mv.bit_length(), pv % 1000003, mv % 1000003)
