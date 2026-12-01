#!/usr/bin/env python3
"""Generates the AArch64 encoder goldens from the system assembler.

Every form the encoder in `crates/isa/src/arm64.rs` covers is written out as assembly
text for representative operands (every register class including the `sp`/`xzr` distinction,
immediates at each encoding boundary, negative offsets, maximum branch ranges), assembled with
`clang -c -target arm64-apple-macos`, and written to `crates/isa/tests/goldens/arm64/<group>.txt`
as `text => hex` lines, where `hex` is the instruction word (8 hex digits, as `objdump` prints
it). The Rust test `crates/jit/tests/emit_arm64.rs` parses those lines and encodes each one
through the encoder.

Usage: python3 crates/isa/tools/golden_arm64.py   (from anywhere; needs clang and objdump)
"""

import os
import re
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
OUT = os.path.join(ROOT, "tests", "goldens", "arm64")

CONDS = ["eq", "ne", "hs", "lo", "mi", "pl", "vs", "vc", "hi", "ls", "ge", "lt", "gt", "le"]
ALL_CONDS = CONDS + ["al", "nv"]


def x(n):
    return "x%d" % n


def w(n):
    return "w%d" % n


def reg(width, n):
    if n == "sp":
        return "sp" if width == "x" else "wsp"
    if n == "zr":
        return "xzr" if width == "x" else "wzr"
    return "%s%d" % (width, n)


def bits(width):
    return 64 if width == "x" else 32


# -- groups ------------------------------------------------------------------------------


def addsub_imm():
    out = []
    imms = ["#0", "#1", "#4095", "#1, lsl #12", "#4095, lsl #12", "#0, lsl #12"]
    for op in ["add", "adds", "sub", "subs"]:
        for wd in "xw":
            dests = [0, 17, 30] + ([] if op.endswith("s") else ["sp"])
            if op.endswith("s"):
                dests.append("zr")
            for rd in dests:
                for rn in [1, "sp", 30]:
                    for imm in imms:
                        out.append("%s %s, %s, %s" % (op, reg(wd, rd), reg(wd, rn), imm))
    for op in ["cmp", "cmn"]:
        for wd in "xw":
            for rn in [0, "sp", 30]:
                for imm in ["#0", "#4095", "#1, lsl #12"]:
                    out.append("%s %s, %s" % (op, reg(wd, rn), imm))
    for wd in "xw":
        out.append("mov %s, %s" % (reg(wd, "sp"), reg(wd, 3)))
        out.append("mov %s, %s" % (reg(wd, 3), reg(wd, "sp")))
        out.append("mov %s, %s" % (reg(wd, "sp"), reg(wd, "sp")))
    return out


def addsub_shifted():
    out = []
    for op in ["add", "adds", "sub", "subs"]:
        for wd in "xw":
            top = bits(wd) - 1
            for (rd, rn, rm) in [(0, 1, 2), (30, 29, 28), ("zr", "zr", "zr"), (5, "zr", 7)]:
                out.append("%s %s, %s, %s" % (op, reg(wd, rd), reg(wd, rn), reg(wd, rm)))
                for sh in ["lsl", "lsr", "asr"]:
                    for amt in [0, 1, top]:
                        out.append("%s %s, %s, %s, %s #%d" % (op, reg(wd, rd), reg(wd, rn), reg(wd, rm), sh, amt))
    for wd in "xw":
        top = bits(wd) - 1
        for op in ["neg", "negs"]:
            for (rd, rm) in [(0, 1), ("zr", 30)]:
                out.append("%s %s, %s" % (op, reg(wd, rd), reg(wd, rm)))
                for sh in ["lsl", "lsr", "asr"]:
                    out.append("%s %s, %s, %s #%d" % (op, reg(wd, rd), reg(wd, rm), sh, top))
        for op in ["cmp", "cmn"]:
            for (rn, rm) in [(0, 1), (30, "zr")]:
                out.append("%s %s, %s" % (op, reg(wd, rn), reg(wd, rm)))
                for sh in ["lsl", "lsr", "asr"]:
                    out.append("%s %s, %s, %s #3" % (op, reg(wd, rn), reg(wd, rm), sh))
    return out


def addsub_extended():
    out = []
    for op in ["add", "adds", "sub", "subs"]:
        for wd in "xw":
            dests = [30] + ([] if op.endswith("s") else ["sp"])
            for rd in dests:
                for rn in [1, "sp"]:
                    exts = ["uxtb", "uxth", "uxtw", "uxtx", "sxtb", "sxth", "sxtw", "sxtx"]
                    for ext in exts:
                        rm_width = "x" if (wd == "x" and ext in ("uxtx", "sxtx")) else "w"
                        for amt in ["", " #4"]:
                            if wd == "w" and ext in ("uxtx", "sxtx"):
                                continue
                            out.append("%s %s, %s, %s, %s%s" % (op, reg(wd, rd), reg(wd, rn), reg(rm_width, 2), ext, amt))
    return out


LOGICAL_IMMS_X = [
    "0x1", "0x5555555555555555", "0xaaaaaaaaaaaaaaaa", "0x3333333333333333", "0xf0f0f0f0f0f0f0f0",
    "0xff00ff00ff00ff00", "0xffff0000ffff0000", "0xffffffff00000000", "0x7fffffffffffffff",
    "0x8000000000000000", "0xfffffffffffffffe", "0xff", "0x7ffff8", "0x1ffffffffffe0",
    "0x8000000000000001", "0xfff8000000000000", "0x7fff800000000000", "0x00007fffffffffff",
]
LOGICAL_IMMS_W = [
    "0x1", "0x55555555", "0xaaaaaaaa", "0x33333333", "0xf0f0f0f0", "0xff00ff00", "0xffff0000",
    "0x7fffffff", "0x80000000", "0xfffffffe", "0xff", "0x7ffff8", "0x80000001", "0x1fffe",
]


def logical_imm():
    out = []
    for op in ["and", "orr", "eor", "ands"]:
        for wd in "xw":
            imms = LOGICAL_IMMS_X if wd == "x" else LOGICAL_IMMS_W
            dests = [0, 30] + (["zr"] if op == "ands" else ["sp"])
            for rd in dests:
                for rn in [1, "zr"]:
                    for imm in imms:
                        out.append("%s %s, %s, #%s" % (op, reg(wd, rd), reg(wd, rn), imm))
    for wd in "xw":
        imms = LOGICAL_IMMS_X if wd == "x" else LOGICAL_IMMS_W
        for imm in imms:
            out.append("tst %s, #%s" % (reg(wd, 7), imm))
    return out


def logical_reg():
    out = []
    for op in ["and", "bic", "orr", "orn", "eor", "eon", "ands", "bics"]:
        for wd in "xw":
            top = bits(wd) - 1
            for (rd, rn, rm) in [(0, 1, 2), (30, "zr", 29), ("zr", 3, "zr")]:
                out.append("%s %s, %s, %s" % (op, reg(wd, rd), reg(wd, rn), reg(wd, rm)))
                for sh in ["lsl", "lsr", "asr", "ror"]:
                    for amt in [1, top]:
                        out.append("%s %s, %s, %s, %s #%d" % (op, reg(wd, rd), reg(wd, rn), reg(wd, rm), sh, amt))
    for wd in "xw":
        for (rd, rm) in [(0, 1), (30, "zr"), ("zr", 5)]:
            out.append("mov %s, %s" % (reg(wd, rd), reg(wd, rm)))
            out.append("mvn %s, %s" % (reg(wd, rd), reg(wd, rm)))
            out.append("mvn %s, %s, lsr #7" % (reg(wd, rd), reg(wd, rm)))
            out.append("tst %s, %s" % (reg(wd, rd), reg(wd, rm)))
            out.append("tst %s, %s, ror #9" % (reg(wd, rd), reg(wd, rm)))
    return out


def move_wide():
    out = []
    for op in ["movz", "movn", "movk"]:
        for wd in "xw":
            shifts = [0, 16, 32, 48] if wd == "x" else [0, 16]
            for rd in [0, 17, 30, "zr"]:
                for imm in ["0", "1", "0xffff", "0x1234", "0x8000"]:
                    for sh in shifts:
                        out.append("%s %s, #%s, lsl #%d" % (op, reg(wd, rd), imm, sh))
    return out


def bitfield():
    out = []
    for op in ["sbfm", "bfm", "ubfm"]:
        for wd in "xw":
            top = bits(wd) - 1
            for (rd, rn) in [(0, 1), (30, "zr")]:
                for (r, s) in [(0, 0), (0, top), (top, 0), (1, 7), (top, top), (5, 3)]:
                    out.append("%s %s, %s, #%d, #%d" % (op, reg(wd, rd), reg(wd, rn), r, s))
    for wd in "xw":
        top = bits(wd) - 1
        for (rd, rn) in [(0, 1), (30, 29)]:
            for amt in [1, 7, top]:
                for op in ["lsl", "lsr", "asr", "ror"]:
                    out.append("%s %s, %s, #%d" % (op, reg(wd, rd), reg(wd, rn), amt))
            out.append("ror %s, %s, #0" % (reg(wd, rd), reg(wd, rn)))
            out.append("lsr %s, %s, #0" % (reg(wd, rd), reg(wd, rn)))
            for (lsb, width) in [(0, 1), (0, top), (3, 5), (top, 1), (1, top)]:
                for op in ["ubfx", "sbfx", "ubfiz", "sbfiz", "bfi", "bfxil"]:
                    out.append("%s %s, %s, #%d, #%d" % (op, reg(wd, rd), reg(wd, rn), lsb, width))
        out.append("extr %s, %s, %s, #0" % (reg(wd, 0), reg(wd, 1), reg(wd, 2)))
        out.append("extr %s, %s, %s, #%d" % (reg(wd, 30), reg(wd, "zr"), reg(wd, 29), top))
        out.append("extr %s, %s, %s, #17" % (reg(wd, 3), reg(wd, 4), reg(wd, 5)))
    for (rd, rn) in [(0, 1), (30, 29)]:
        for op in ["sxtb", "sxth"]:
            out.append("%s %s, %s" % (op, x(rd), w(rn)))
            out.append("%s %s, %s" % (op, w(rd), w(rn)))
        out.append("sxtw %s, %s" % (x(rd), w(rn)))
        out.append("uxtb %s, %s" % (w(rd), w(rn)))
        out.append("uxth %s, %s" % (w(rd), w(rn)))
    return out


def data_reg():
    out = []
    for wd in "xw":
        for (rd, rn, rm) in [(0, 1, 2), (30, "zr", 29), ("zr", 3, "zr")]:
            for op in ["lsl", "lsr", "asr", "ror", "udiv", "sdiv", "mul", "mneg"]:
                out.append("%s %s, %s, %s" % (op, reg(wd, rd), reg(wd, rn), reg(wd, rm)))
            for op in ["madd", "msub"]:
                for ra in [4, "zr", 30]:
                    out.append("%s %s, %s, %s, %s" % (op, reg(wd, rd), reg(wd, rn), reg(wd, rm), reg(wd, ra)))
            for op in ["clz", "cls", "rbit", "rev"]:
                out.append("%s %s, %s" % (op, reg(wd, rd), reg(wd, rn)))
    for (rd, rn, rm) in [(0, 1, 2), (30, "zr", 29), ("zr", 3, "zr")]:
        for op in ["smulh", "umulh"]:
            out.append("%s %s, %s, %s" % (op, reg("x", rd), reg("x", rn), reg("x", rm)))
        for op in ["smull", "umull"]:
            out.append("%s %s, %s, %s" % (op, reg("x", rd), reg("w", rn), reg("w", rm)))
        for op in ["smaddl", "umaddl", "smsubl", "umsubl"]:
            for ra in [4, "zr"]:
                out.append("%s %s, %s, %s, %s" % (op, reg("x", rd), reg("w", rn), reg("w", rm), reg("x", ra)))
    return out


def cssc():
    out = []
    for op in ["smin", "smax"]:
        for wd in "xw":
            for rd, rn, rm in [(0, 1, 2), (30, 29, 28), (5, 5, 7), ("zr", 1, "zr"), (3, "zr", 2)]:
                out.append("%s %s, %s, %s" % (op, reg(wd, rd), reg(wd, rn), reg(wd, rm)))
    return out


def cond_select():
    out = []
    for wd in "xw":
        for op in ["csel", "csinc", "csinv", "csneg"]:
            for cond in ALL_CONDS:
                out.append("%s %s, %s, %s, %s" % (op, reg(wd, 0), reg(wd, 1), reg(wd, 2), cond))
            out.append("%s %s, %s, %s, eq" % (op, reg(wd, 30), reg(wd, "zr"), reg(wd, 29)))
            out.append("%s %s, %s, %s, lt" % (op, reg(wd, "zr"), reg(wd, 3), reg(wd, "zr")))
        for cond in CONDS:
            out.append("cset %s, %s" % (reg(wd, 5), cond))
            out.append("csetm %s, %s" % (reg(wd, 6), cond))
            out.append("cinc %s, %s, %s" % (reg(wd, 7), reg(wd, 8), cond))
            out.append("cinv %s, %s, %s" % (reg(wd, 9), reg(wd, 10), cond))
            out.append("cneg %s, %s, %s" % (reg(wd, 11), reg(wd, 12), cond))
        for op in ["ccmp", "ccmn"]:
            for cond in ALL_CONDS:
                out.append("%s %s, %s, #0, %s" % (op, reg(wd, 1), reg(wd, 2), cond))
                out.append("%s %s, #31, #15, %s" % (op, reg(wd, 3), cond))
            for nzcv in [1, 2, 4, 8, 15]:
                out.append("%s %s, %s, #%d, ge" % (op, reg(wd, 30), reg(wd, "zr"), nzcv))
                out.append("%s %s, #0, #%d, ne" % (op, reg(wd, "zr"), nzcv))
    return out


# (mnemonic, register width, log2 size)
LOAD_STORE = [
    ("strb", "w", 0), ("ldrb", "w", 0), ("ldrsb", "x", 0), ("ldrsb", "w", 0),
    ("strh", "w", 1), ("ldrh", "w", 1), ("ldrsh", "x", 1), ("ldrsh", "w", 1),
    ("str", "w", 2), ("ldr", "w", 2), ("ldrsw", "x", 2),
    ("str", "x", 3), ("ldr", "x", 3), ("str", "d", 3), ("ldr", "d", 3),
]


def unscaled(mnemonic):
    return mnemonic.replace("ldr", "ldur", 1).replace("str", "stur", 1)


def load_store():
    out = []
    for (op, rw, scale) in LOAD_STORE:
        size = 1 << scale
        rts = [0, 31] if rw == "d" else [0, "zr"]
        for rt in rts:
            rtext = "d%d" % rt if rw == "d" else reg(rw, rt)
            for rn in [1, "sp"]:
                base = reg("x", rn)
                for off in [size, 4095 * size]:
                    out.append("%s %s, [%s, #%d]" % (op, rtext, base, off))
                out.append("%s %s, [%s]" % (op, rtext, base))
                for off in [-256, -1, 255]:
                    out.append("%s %s, [%s, #%d]" % (unscaled(op), rtext, base, off))
                if rt != rn or rw == "d":
                    for off in [-256, 255]:
                        out.append("%s %s, [%s, #%d]!" % (op, rtext, base, off))
                        out.append("%s %s, [%s], #%d" % (op, rtext, base, off))
                for (rm, ext) in [("x2", ""), ("x2", ", lsl #%d" % scale), ("w3", ", uxtw"),
                                  ("w3", ", uxtw #%d" % scale), ("w4", ", sxtw"),
                                  ("w4", ", sxtw #%d" % scale), ("x5", ", sxtx"),
                                  ("x5", ", sxtx #%d" % scale), ("xzr", "")]:
                    if ext == ", lsl #0":
                        continue
                    out.append("%s %s, [%s, %s%s]" % (op, rtext, base, rm, ext))
    for (op, rt) in [("ldr", "w0"), ("ldr", "x1"), ("ldrsw", "x2"), ("ldr", "d3"), ("ldr", "x30"), ("ldr", "d31")]:
        for off in [0, 4, -4, 1048572, -1048576, 4096]:
            out.append("%s %s, #%d" % (op, rt, off))
    return out


PAIRS = [("stp", "w", 2), ("ldp", "w", 2), ("ldpsw", "x", 2), ("stp", "x", 3), ("ldp", "x", 3), ("stp", "d", 3), ("ldp", "d", 3)]


def pairs():
    out = []
    for (op, rw, scale) in PAIRS:
        size = 1 << scale
        def r(n):
            return "d%d" % n if rw == "d" else reg(rw, n)
        for (rt, rt2) in [(0, 1), (30, 29)]:
            for rn in [2, "sp"]:
                base = reg("x", rn)
                for off in [-64 * size, -size, 63 * size]:
                    out.append("%s %s, %s, [%s, #%d]" % (op, r(rt), r(rt2), base, off))
                    out.append("%s %s, %s, [%s, #%d]!" % (op, r(rt), r(rt2), base, off))
                    out.append("%s %s, %s, [%s], #%d" % (op, r(rt), r(rt2), base, off))
                out.append("%s %s, %s, [%s]" % (op, r(rt), r(rt2), base))
    return out


def branches():
    out = []
    for op in ["b", "bl"]:
        for off in [0, 4, -4, 1024, 134217724, -134217728, -8]:
            out.append("%s #%d" % (op, off))
    for cond in ALL_CONDS:
        for off in [0, 4, -4, 1048572, -1048576]:
            out.append("b.%s #%d" % (cond, off))
    for op in ["cbz", "cbnz"]:
        for rt in ["w0", "x0", "w30", "x30", "wzr", "xzr", "x17"]:
            for off in [0, 4, -4, 1048572, -1048576]:
                out.append("%s %s, #%d" % (op, rt, off))
    for op in ["tbz", "tbnz"]:
        for (rt, bit) in [("w0", 0), ("w5", 31), ("x5", 32), ("x30", 63), ("xzr", 40), ("w17", 9)]:
            for off in [0, 4, -4, 32764, -32768]:
                out.append("%s %s, #%d, #%d" % (op, rt, bit, off))
    for op in ["br", "blr", "ret"]:
        for rn in ["x0", "x16", "x17", "x30", "xzr"]:
            out.append("%s %s" % (op, rn))
    out.append("ret")
    for rd in ["x0", "x30", "xzr"]:
        for off in [0, 1, -1, 1048575, -1048576, 4096]:
            out.append("adr %s, #%d" % (rd, off))
        for off in [0, 4096, -4096, 4294963200, -4294967296]:
            out.append("adrp %s, #%d" % (rd, off))
    out.append("nop")
    for imm in [0, 1, 0xffff, 0x3c]:
        out.append("brk #%d" % imm)
    return out


FP_IMMS = ["2.0", "-2.0", "0.125", "-0.125", "1.0", "0.5", "31.0", "-31.0", "1.9375", "0.1328125",
           "16.0", "-1.25", "3.0", "0.25", "-15.5", "10.0"]


def fp():
    out = []
    regs3 = [(0, 1, 2), (31, 30, 29), (7, 7, 7)]
    for op in ["fadd", "fsub", "fmul", "fdiv", "fmax", "fmin", "fmaxnm", "fminnm", "fnmul"]:
        for (d, n, m) in regs3:
            out.append("%s d%d, d%d, d%d" % (op, d, n, m))
    for (d, n, m, a) in [(0, 1, 2, 3), (31, 30, 29, 28), (7, 7, 7, 7), (4, 9, 9, 4), (15, 0, 31, 16)]:
        out.append("fnmsub d%d, d%d, d%d, d%d" % (d, n, m, a))
    # The JIT splats a repeated packed-division operand once.
    out.append("dup v0.2d, v1.d[0]")
    for (d, n, m) in regs3 + [(16, 0, 31), (9, 21, 4)]:
        out.append("fsqrt v%d.2d, v%d.2d" % (d, n))
        out.append("fdiv v%d.2d, v%d.2d, v%d.2d" % (d, n, m))
        out.append("mov v%d.d[1], v%d.d[0]" % (d, n))
        out.append("mov d%d, v%d.d[1]" % (d, n))
    for op in ["fmov", "fabs", "fneg", "fsqrt", "frintn", "frintp", "frintm", "frintz", "frinta", "frintx", "frinti"]:
        for (d, n, _) in regs3:
            out.append("%s d%d, d%d" % (op, d, n))
    for op in ["fcmp", "fcmpe"]:
        for (n, m) in [(0, 1), (31, 30), (5, 5)]:
            out.append("%s d%d, d%d" % (op, n, m))
        for n in [0, 17, 31]:
            out.append("%s d%d, #0.0" % (op, n))
    for cond in ALL_CONDS:
        out.append("fcsel d0, d1, d2, %s" % cond)
    out.append("fcsel d31, d30, d29, gt")
    for imm in FP_IMMS:
        out.append("fmov d5, #%s" % imm)
    out.append("fmov d31, #1.0")
    for (dreg, xreg) in [("d0", "x1"), ("d31", "x30"), ("d7", "xzr")]:
        out.append("fmov %s, %s" % (dreg, xreg))
    for (xreg, dreg) in [("x1", "d0"), ("x30", "d31"), ("xzr", "d7")]:
        out.append("fmov %s, %s" % (xreg, dreg))
    for op in ["scvtf", "ucvtf"]:
        for rn in ["x1", "w1", "x30", "wzr", "xzr"]:
            for d in [0, 31]:
                out.append("%s d%d, %s" % (op, d, rn))
        for (d, rn, fbits) in [(0, "w1", 1), (31, "wzr", 32), (15, "x28", 17), (0, "x1", 64)]:
            out.append("%s d%d, %s, #%d" % (op, d, rn, fbits))
    for op in ["fcvtzs", "fcvtzu", "fcvtms", "fcvtmu", "fcvtps", "fcvtpu", "fcvtns", "fcvtnu", "fcvtas", "fcvtau"]:
        for rd in ["x1", "w1", "x30", "wzr"]:
            for d in [0, 31]:
                out.append("%s %s, d%d" % (op, rd, d))
    for imm in ["0", "0xff", "0xff00ff00ff00ff00", "0xffffffffffffffff", "0x00000000ffffffff", "0xff000000000000ff"]:
        for d in [0, 31]:
            out.append("movi d%d, #%s" % (d, imm))
    return out


ELEMS = ["b", "h", "s", "d"]
ARRANGEMENTS = {"b": "16b", "h": "8h", "s": "4s", "d": "2d"}


def simd():
    out = []
    for (t, n) in [(0, 1), (31, 30), (7, "sp")]:
        base = x(n) if n != "sp" else "sp"
        for op in ["ldr", "str"]:
            for off in ["", ", #16", ", #65520"]:
                out.append("%s q%d, [%s%s]" % (op, t, base, off))
            for off in ["#-256", "#255", "#-16"]:
                out.append("%s q%d, [%s, %s]" % ("ldur" if op == "ldr" else "stur", t, base, off))
            out.append("%s q%d, [%s, #-32]!" % (op, t, base))
            out.append("%s q%d, [%s], #48" % (op, t, base))
            out.append("%s q%d, [%s, x2]" % (op, t, base))
            out.append("%s q%d, [%s, w3, uxtw]" % (op, t, base))
            out.append("%s q%d, [%s, x4, lsl #4]" % (op, t, base))
    for off in ["#0", "#16", "#-1048576", "#1048572"]:
        out.append("ldr q9, %s" % off)
    for (d, n) in [(0, 1), (31, 30), (16, 16)]:
        out.append("mov v%d.16b, v%d.16b" % (d, n))
    for imm in ["0", "0xff", "0xff00ff00ff00ff00", "0xffffffffffffffff"]:
        for d in [0, 31]:
            out.append("movi v%d.2d, #%s" % (d, imm))
    for imm in ["0x0", "0x1", "0x80", "0xff", "0x5a"]:
        out.append("movi v12.16b, #%s" % imm)
    for e in ELEMS:
        arr = ARRANGEMENTS[e]
        lanes = 16 // (1 << ELEMS.index(e))
        gp = "x" if e == "d" else "w"
        for (d, n) in [(0, 1), (31, 30)]:
            out.append("dup v%d.%s, %s%d" % (d, arr, gp, n))
            out.append("dup v%d.%s, %szr" % (d, arr, gp))
            for i in [0, lanes - 1]:
                out.append("dup v%d.%s, v%d.%s[%d]" % (d, arr, n, e, i))
                out.append("mov %s%d, v%d.%s[%d]" % (e, d, n, e, i))
                out.append("mov v%d.%s[%d], %s%d" % (d, e, i, gp, n))
                out.append("mov v%d.%s[%d], v%d.%s[%d]" % (d, e, i, n, e, lanes - 1 - i))
                umov = "mov" if e in "sd" else "umov"
                out.append("%s %s%d, v%d.%s[%d]" % (umov, gp, d % 31, n, e, i))
                if e != "d":
                    out.append("smov x%d, v%d.%s[%d]" % (d % 31, n, e, i))
                if e in "bh":
                    out.append("smov w%d, v%d.%s[%d]" % (d % 31, n, e, i))
        for (t, n) in [(0, "x1"), (31, "sp"), (5, "x30")]:
            out.append("ld1r { v%d.%s }, [%s]" % (t, arr, n))
            for i in [0, 1, lanes - 1]:
                out.append("ld1 { v%d.%s }[%d], [%s]" % (t, e, i, n))
                out.append("st1 { v%d.%s }[%d], [%s]" % (t, e, i, n))
    for (src, dst) in [("8b", "8h"), ("4h", "4s"), ("2s", "2d")]:
        for (d, n) in [(0, 1), (31, 30)]:
            out.append("sxtl v%d.%s, v%d.%s" % (d, dst, n, src))
            out.append("uxtl v%d.%s, v%d.%s" % (d, dst, n, src))
    return out


def simd_ops():
    """The three- and two-register forms, immediate shifts and `tbl` of the vector backend."""
    return [
        "add v0.16b, v1.16b, v2.16b",
        "add v3.8h, v4.8h, v5.8h",
        "sub v6.4s, v7.4s, v16.4s",
        "sub v17.2d, v18.2d, v19.2d",
        "mul v0.8h, v1.8h, v2.8h",
        "mul v0.4s, v1.4s, v2.4s",
        "mla v0.4s, v1.4s, v2.4s",
        "and v0.16b, v1.16b, v2.16b",
        "bic v0.16b, v1.16b, v2.16b",
        "orr v0.16b, v1.16b, v2.16b",
        "eor v0.16b, v1.16b, v2.16b",
        "bsl v0.16b, v1.16b, v2.16b",
        "cmgt v0.16b, v1.16b, v2.16b",
        "cmgt v0.4s, v1.4s, v2.4s",
        "cmge v0.2d, v1.2d, v2.2d",
        "cmeq v0.8h, v1.8h, v2.8h",
        "cmhi v0.4s, v1.4s, v2.4s",
        "cmhs v0.16b, v1.16b, v2.16b",
        "sqadd v0.8h, v1.8h, v2.8h",
        "uqadd v0.16b, v1.16b, v2.16b",
        "sqsub v0.4s, v1.4s, v2.4s",
        "uqsub v0.8h, v1.8h, v2.8h",
        "smax v0.4s, v1.4s, v2.4s",
        "smin v0.16b, v1.16b, v2.16b",
        "umax v0.8h, v1.8h, v2.8h",
        "umin v0.4s, v1.4s, v2.4s",
        "urhadd v0.16b, v1.16b, v2.16b",
        "sqrdmulh v0.8h, v1.8h, v2.8h",
        "sshl v0.8h, v1.8h, v2.8h",
        "ushl v0.4s, v1.4s, v2.4s",
        "addp v0.4s, v1.4s, v2.4s",
        "addp v0.16b, v1.16b, v2.16b",
        "uzp1 v0.4s, v1.4s, v2.4s",
        "uzp2 v0.2d, v1.2d, v2.2d",
        "fadd v0.4s, v1.4s, v2.4s",
        "fadd v0.2d, v1.2d, v2.2d",
        "fsub v0.4s, v1.4s, v2.4s",
        "fmul v0.2d, v1.2d, v2.2d",
        "fdiv v0.4s, v1.4s, v2.4s",
        "fmax v0.2d, v1.2d, v2.2d",
        "fmin v0.4s, v1.4s, v2.4s",
        "fcmgt v0.4s, v1.4s, v2.4s",
        "fcmge v0.2d, v1.2d, v2.2d",
        "fcmeq v0.4s, v1.4s, v2.4s",
        "smull v0.8h, v1.8b, v2.8b",
        "smull2 v0.8h, v1.16b, v2.16b",
        "smull v0.4s, v1.4h, v2.4h",
        "umull v0.2d, v1.2s, v2.2s",
        "umull2 v0.4s, v1.8h, v2.8h",
        "abs v0.16b, v1.16b",
        "abs v0.2d, v1.2d",
        "abs v0.8h, v1.8h",
        "neg v0.4s, v1.4s",
        "not v0.16b, v1.16b",
        "cnt v0.16b, v1.16b",
        "saddlp v0.8h, v1.16b",
        "saddlp v0.4s, v1.8h",
        "uaddlp v0.4s, v1.8h",
        "sqxtn v0.8b, v1.8h",
        "sqxtn2 v0.16b, v1.8h",
        "sqxtn v0.4h, v1.4s",
        "uqxtn v0.4h, v1.4s",
        "sqxtun v0.8b, v1.8h",
        "sqxtun2 v0.8h, v1.4s",
        "uqxtn2 v0.8h, v1.4s",
        "cmeq v0.16b, v1.16b, #0",
        "cmeq v0.2d, v1.2d, #0",
        "cmeq v0.4s, v1.4s, #0",
        "fabs v0.4s, v1.4s",
        "fabs v0.2d, v1.2d",
        "fneg v0.4s, v1.4s",
        "fsqrt v0.2d, v1.2d",
        "frintn v0.4s, v1.4s",
        "frintp v0.2d, v1.2d",
        "frintm v0.4s, v1.4s",
        "frintz v0.2d, v1.2d",
        "fcvtzs v0.4s, v1.4s",
        "fcvtzs v0.2d, v1.2d",
        "fcvtzu v0.4s, v1.4s",
        "scvtf v0.2d, v1.2d",
        "scvtf v0.4s, v1.4s",
        "ucvtf v0.2d, v1.2d",
        "fcvtn v0.2s, v1.2d",
        "fcvtl v0.2d, v1.2s",
        "addv h0, v1.8h",
        "addv s0, v1.4s",
        "umaxv b0, v1.16b",
        "uminv h0, v1.8h",
        "uminv s0, v1.4s",
        "ushr v0.16b, v1.16b, #7",
        "ushr v0.8h, v1.8h, #15",
        "ushr v0.4s, v1.4s, #31",
        "ushr v0.2d, v1.2d, #63",
        "sshr v0.4s, v1.4s, #3",
        "shl v0.2d, v1.2d, #32",
        "tbl v0.16b, {v1.16b}, v2.16b",
        "tbl v0.16b, {v1.16b, v2.16b}, v3.16b",
        "sxtl2 v0.8h, v1.16b",
        "sxtl2 v0.4s, v1.8h",
        "sxtl2 v0.2d, v1.4s",
        "uxtl2 v0.8h, v1.16b",
        "uxtl2 v0.4s, v1.8h",
        "uxtl2 v0.2d, v1.4s",
    ]


GROUPS = [
    ("addsub_imm", addsub_imm),
    ("addsub_shifted", addsub_shifted),
    ("addsub_extended", addsub_extended),
    ("logical_imm", logical_imm),
    ("logical_reg", logical_reg),
    ("move_wide", move_wide),
    ("bitfield", bitfield),
    ("data_reg", data_reg),
    ("cssc", cssc),
    ("cond_select", cond_select),
    ("load_store", load_store),
    ("pairs", pairs),
    ("branches", branches),
    ("fp", fp),
    ("simd", simd),
    ("simd_ops", simd_ops),
]

WORD = re.compile(r"^\s*([0-9a-f]+):\s+([0-9a-f]{8})\s")


def assemble(lines, flags):
    with tempfile.TemporaryDirectory() as tmp:
        source = os.path.join(tmp, "g.s")
        obj = os.path.join(tmp, "g.o")
        with open(source, "w") as f:
            f.write(".text\n")
            for line in lines:
                f.write(line + "\n")
        result = subprocess.run(["clang", "-c", "-target", "arm64-apple-macos", *flags, source, "-o", obj],
                                capture_output=True, text=True)
        if result.returncode != 0:
            sys.exit(result.stderr)
        dump = subprocess.run(["objdump", "-d", "--section=__text", obj], capture_output=True,
                              text=True, check=True).stdout
    words = [m.group(2) for m in map(WORD.match, dump.splitlines()) if m]
    if len(words) != len(lines):
        sys.exit("expected %d words, got %d" % (len(lines), len(words)))
    return words


def main():
    os.makedirs(OUT, exist_ok=True)
    total = 0
    for (name, generate) in GROUPS:
        lines = generate()
        seen = set()
        unique = [l for l in lines if not (l in seen or seen.add(l))]
        flags = ["-march=armv8-a+cssc"] if name == "cssc" else []
        words = assemble(unique, flags)
        with open(os.path.join(OUT, name + ".txt"), "w") as f:
            target = " ".join(["arm64-apple-macos", *flags])
            f.write("# Generated by crates/isa/tools/golden_arm64.py from clang -target %s.\n" % target)
            for (line, word) in zip(unique, words):
                f.write("%s => %s\n" % (line, word))
        total += len(unique)
        print("%-16s %5d" % (name, len(unique)))
    print("%-16s %5d" % ("total", total))


if __name__ == "__main__":
    main()
