# RUN: --jit=off --baseline=off %s
# RUN: --jit=on --baseline=off --jit-hotloop=3 %s
# RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
# RUN: --jit=on --baseline=on --jit-hotloop=3 %s
# STDOUT: after 0 2627424943
# STDOUT: region 0 2505394342
# STDOUT: traceback 0 1315580087
# STDOUT: introspect 0 1192937324
# STDOUT: traced 0 3106229069 1637508490
# STDOUT: gen 0 2376644161
# STDOUT: side 0 1333143590
# STDOUT: history 0 1374877674
# STDOUT: narrow 0 585695121 3992548253
# STDOUT: tiny 0 1986041919
# STDOUT: bool 0 250727937
# STDOUT: after 1 4163802060
# STDOUT: region 1 3324401490
# STDOUT: traceback 1 2681710703
# STDOUT: introspect 1 741518288
# STDOUT: traced 1 3106229069 2127056792
# STDOUT: gen 1 2824286427
# STDOUT: side 1 1333143590
# STDOUT: history 1 3168253089
# STDOUT: narrow 1 1300993411 1739464398
# STDOUT: tiny 1 3187200756
# STDOUT: bool 1 250727937
# STDOUT: after 2 1966628919
# STDOUT: region 2 1588069269
# STDOUT: traceback 2 1563770581
# STDOUT: introspect 2 2259546851
# STDOUT: traced 2 3106229069 194252630
# STDOUT: gen 2 770311428
# STDOUT: side 2 1333143590
# STDOUT: history 2 1246268645
# STDOUT: narrow 2 1078913316 2709889818
# STDOUT: tiny 2 1640026458
# STDOUT: bool 2 250727937
# STDOUT: after 3 3815864657
# STDOUT: region 3 680070986
# STDOUT: traceback 3 269602181
# STDOUT: introspect 3 3726296033
# STDOUT: traced 3 3106229069 1264397025
# STDOUT: gen 3 1156551054
# STDOUT: side 3 1333143590
# STDOUT: history 3 1356915825
# STDOUT: narrow 3 2677617952 2734152876
# STDOUT: tiny 3 4034496558
# STDOUT: bool 3 3369547292
# Fused big-int regions whose results only snapshots read (`xv`, `xh`, `ph`, `mh` below) are
# left to exits, which compute them again from the region's inputs; the loop-carried `pv` and
# `mv` are written in place of the values two iterations back. Every way the interpreter can
# see the frame mid-loop must show exactly the values of the iteration it stopped in.
import sys
import zlib

W = 700
VM = (1 << W) - 1
R0 = 1


def table(seed):
    x = seed
    out = []
    for _ in range(64):
        x = (x * 6364136223846793005 + 1442695040888963407) % (1 << 64)
        v = 0
        for _ in range(W // 64 + 1):
            x = (x * 6364136223846793005 + 1442695040888963407) % (1 << 64)
            v = (v << 64) | x
        out.append(v & VM)
    return out


TBL = table(1)
CODES = bytes((i * 37 + 11) % 64 for i in range(300))


def h(*values):
    c = 0
    for v in values:
        c = zlib.crc32(str(v).encode(), c)
    return c


def step_names(frame_locals):
    return h(*(frame_locals.get(k) for k in ("eq", "xv", "xh", "ph", "mh", "pv", "mv")))


# The dead locals after the loop: the loop's last exit restores them.
def after_loop(tbl, codes):
    pv = VM
    mv = 0
    for c in codes:
        eq = tbl[c]
        xv = eq | mv
        xh = (((eq & pv) + pv) ^ pv) | eq
        ph = ((mv | ((xh | pv) ^ VM)) << 1) | R0
        mh = (pv & xh) << 1
        pv = (mh | ((xv | ph) ^ VM)) & VM
        mv = ph & xv
    return h(pv, mv, xv, xh, ph, mh)


# A guard right after the region exits with the region's fresh outputs.
def exit_after_region(tbl, codes, stop):
    pv = VM
    mv = 0
    seen = 0
    for c in codes:
        eq = tbl[c]
        xv = eq | mv
        xh = (((eq & pv) + pv) ^ pv) | eq
        ph = ((mv | ((xh | pv) ^ VM)) << 1) | R0
        mh = (pv & xh) << 1
        pv = (mh | ((xv | ph) ^ VM)) & VM
        mv = ph & xv
        if c == stop:
            seen = h(seen, xv, xh, ph, mh)
    return h(seen, pv, mv)


# A guard before the region (the table index) fails: the traceback's frame shows the
# previous iteration's values.
def raise_mid_loop(tbl, codes):
    pv = VM
    mv = 0
    for c in codes:
        eq = tbl[c]
        xv = eq | mv
        xh = (((eq & pv) + pv) ^ pv) | eq
        ph = ((mv | ((xh | pv) ^ VM)) << 1) | R0
        mh = (pv & xh) << 1
        pv = (mh | ((xv | ph) ^ VM)) & VM
        mv = ph & xv
    return pv


def traceback_locals(n):
    codes = CODES[:n] + bytes([200]) + CODES[n:]
    try:
        raise_mid_loop(TBL, codes)
    except IndexError as e:
        tb = e.__traceback__
        while tb.tb_next is not None:
            tb = tb.tb_next
        return step_names(tb.tb_frame.f_locals)
    return None


# sys._getframe(1).f_locals (from a callee) and locals() mid-loop.
SNAPS = []


def snap(names):
    SNAPS.append(dict(sys._getframe(1).f_locals))
    SNAPS.append(dict(names))


def introspect(tbl, codes, every):
    pv = VM
    mv = 0
    i = -1
    for c in codes:
        i += 1
        eq = tbl[c]
        if i % every == every - 1:
            snap(locals())
        xv = eq | mv
        xh = (((eq & pv) + pv) ^ pv) | eq
        ph = ((mv | ((xh | pv) ^ VM)) << 1) | R0
        mh = (pv & xh) << 1
        pv = (mh | ((xv | ph) ^ VM)) & VM
        mv = ph & xv
    return h(pv, mv)


def introspected(every):
    SNAPS.clear()
    result = introspect(TBL, CODES, every)
    return h(result, *(step_names(names) for names in SNAPS))


# A tracer installed mid-loop sees every line's locals.
LINES = []


def tracer(frame, event, arg):
    if frame.f_code.co_name == "traced":
        line = (event, frame.f_lineno - frame.f_code.co_firstlineno, step_names(frame.f_locals))
        # (A repeated event changes nothing the test looks at.)
        if not LINES or LINES[-1] != line:
            LINES.append(line)
    return tracer


def start_tracing():
    sys.settrace(tracer)
    sys._getframe(1).f_trace = tracer


def traced(tbl, codes, at):
    pv = VM
    mv = 0
    i = -1
    for c in codes:
        i += 1
        eq = tbl[c]
        xv = eq | mv
        xh = (((eq & pv) + pv) ^ pv) | eq
        ph = ((mv | ((xh | pv) ^ VM)) << 1) | R0
        mh = (pv & xh) << 1
        pv = (mh | ((xv | ph) ^ VM)) & VM
        mv = ph & xv
        if i == at:
            start_tracing()
    sys.settrace(None)
    return h(pv, mv)


# A generator's frame, inspected by its consumer between steps.
def gen(tbl, codes, every):
    pv = VM
    mv = 0
    i = -1
    for c in codes:
        i += 1
        eq = tbl[c]
        xv = eq | mv
        xh = (((eq & pv) + pv) ^ pv) | eq
        ph = ((mv | ((xh | pv) ^ VM)) << 1) | R0
        mh = (pv & xh) << 1
        pv = (mh | ((xv | ph) ^ VM)) & VM
        mv = ph & xv
        if i % every == every - 1:
            yield i


def gen_frames(every):
    g = gen(TBL, CODES, every)
    seen = [(i, dict(g.gi_frame.f_locals)) for i in g]
    return h(*(h(i, step_names(names)) for i, names in seen))


# A side trace that reads the left-to-exits names.
def side_reads(tbl, codes):
    pv = VM
    mv = 0
    acc = 0
    for c in codes:
        eq = tbl[c]
        xv = eq | mv
        xh = (((eq & pv) + pv) ^ pv) | eq
        ph = ((mv | ((xh | pv) ^ VM)) << 1) | R0
        mh = (pv & xh) << 1
        pv = (mh | ((xv | ph) ^ VM)) & VM
        mv = ph & xv
        if c % 5 == 0:
            acc ^= (xv + 3 * xh + 5 * ph + 7 * mh) & 0xFFFFFFFF
    return h(acc, pv, mv)


# A local holding the value two iterations back: the region's storage of that value is not
# free while an exit after the region still restores it.
def history(tbl, codes, stop):
    pv = VM
    mv = 0
    old = pv
    older = pv
    seen = 0
    for c in codes:
        older = old
        old = pv
        eq = tbl[c]
        xv = eq | mv
        xh = (((eq & pv) + pv) ^ pv) | eq
        ph = ((mv | ((xh | pv) ^ VM)) << 1) | R0
        mh = (pv & xh) << 1
        pv = (mh | ((xv | ph) ^ VM)) & VM
        mv = ph & xv
        if c == stop:
            seen = h(seen, older, old)
    return h(seen, pv, mv, old, older)


# Outputs that end up immediate ints (the exit's object is no heap object), next to a wide
# one, with the region's guard exiting mid-loop on a type change.
def narrow(tbl, codes, vm):
    pv = vm
    mv = 0
    out = []
    for c in codes:
        eq = tbl[c]
        xv = eq | mv
        xh = (((eq & pv) + pv) ^ pv) | eq
        ph = ((mv | ((xh | pv) ^ vm)) << 1) | R0
        mh = (pv & xh) << 1
        pv = (mh | ((xv | ph) ^ vm)) & vm
        mv = ph & xv
        if c == 3:
            out.append((xv & 0xFF, mh & 0xFF))
    return h(pv, mv, xv, xh, ph, mh, out)


# Wide operands whose sunk result is an immediate int: `z` differs from one iteration's `o`
# to the next only in the low bits.
def tiny(k, y, m, n):
    o = k
    z = 0
    acc = 0
    for i in bytes(range(n)):
        old = o
        o = ((k | i) + y) & m
        z = old ^ o
        old = z
        acc = acc ^ z
    return h(acc, o, z, old)


SMALL = [t & 0xFFFFF for t in TBL]
MIXED = [t & 0xFFFFF if k % 2 else t for k, t in enumerate(TBL)]


for rep in range(4):
    print("after", rep, after_loop(TBL, CODES[: 100 + 50 * rep]))
    print("region", rep, exit_after_region(TBL, CODES, 11 + rep))
    print("traceback", rep, traceback_locals(40 + 60 * rep))
    print("introspect", rep, introspected(37 + rep))
    LINES.clear()
    print("traced", rep, traced(TBL, CODES, 150 + rep), h(*LINES))
    print("gen", rep, gen_frames(41 + rep))
    print("side", rep, side_reads(TBL, CODES))
    print("history", rep, history(TBL, CODES, 20 + rep))
    print("narrow", rep, narrow(SMALL, CODES[: 120 + rep], 0xFFFFF), narrow(MIXED, CODES[: 120 + rep], VM))
    print("tiny", rep, tiny(TBL[1], TBL[2] >> 100, VM, 12 + rep))
    print("bool", rep, narrow([True, False] * 32 if rep == 3 else SMALL, CODES[:90], 0xFFFFF))
