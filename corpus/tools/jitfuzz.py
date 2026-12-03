"""Differentially fuzz x2's tracing JIT with seeded, terminating Python programs.

Examples::

    python3 corpus/tools/jitfuzz.py --count 10000 --seed 1
    python3 corpus/tools/jitfuzz.py --count 3000 --seed 2 --x64
    python3 corpus/tools/jitfuzz.py --count 3000 --seed 3 --remote --x2 target/frozen/w25-linux/x2
    python3 corpus/tools/jitfuzz.py --gen 1234              # print the program of one seed
    python3 corpus/tools/jitfuzz.py --retest                # rerun saved findings on --x2

Every program is small, deterministic and finishes in under 0.3 s under the oracle: loops over
int/float/big-int arithmetic, containers, strings and f-strings, classes with polymorphic call
sites, calls, closures, recursion, generators, exceptions, globals and classes mutated inside a
loop, type-unstable variables and deletion. It prints checkpoints and a final checksum of all
observable state. Every mode names both tiers (the defaults are ``--jit=on --baseline=on``).
A program is run under the oracle, ``x2 --jit=off --baseline=off``, ``--jit=on
--jit-hotloop=3 --baseline=off``, ``--jit=on --baseline=off`` with 0-199 extra environment
variables (``onenvN``: they move the collection points), the template tier alone (``--baseline=always``,
``--baseline=on --baseline-hotfunc=2`` and ``--baseline=on``, each with ``--jit=off``) and with
the JIT (``--baseline=on --jit=on --jit-hotloop=3``; ``--no-baseline`` skips these four),
``--gc-stress --jit=on --jit-hotloop=3 --baseline=off`` (``--no-gc-stress`` skips it), ``--jit=on
--jit-hotloop=3 --baseline=off --thread-stress=N`` (``--no-thread-stress``) and
``--jit-stress --baseline=off`` with ``--stress-seeds`` values of
``X2_JIT_STRESS_SEED`` (``PYTHONHASHSEED`` pinned by ``--hash-seed``). Programs the oracle
rejects (an exception, or slower than ``--budget``) are regenerated from a derived seed.

Findings: the interpreter alone differing from the oracle is an interpreter finding (``interp``); a JIT
mode differing from ``--jit=off`` is a JIT finding (``jit``). Stdout, exit status, timeout and
uncaught exception type are compared. Each finding is classified (crash with the panic location
or signal, timeout, exception, wrong output with the shape that printed the first wrong line),
minimised by delta debugging over the AST (statement and chunk deletion, unwrapping compound
statements, shrinking integer constants such as loop counts) and saved under
``target/scratch/Fuzz/findings/<id>.py`` with its replay command and both outputs as a comment
header, plus ``<id>.json`` (metadata, used by ``--retest``) and ``<id>.orig.py``. At most
``--per-signature`` findings per signature are minimised in one run (signatures already saved
for the same binary count); the rest are counted.

``--triage ID`` bisects one saved finding over ``target/x2-1912`` and ``x2-w1`` … ``x2-wN``
(``-x64`` builds for x64 findings) and over the JIT triage knobs (``X2_JIT_NOSINK`` …
``NOINLINE``, all eight set, ``=0`` as control) on the newest build that still fails.
``--retest`` reruns every saved finding on ``--x2`` and prints ``fixed``, ``still n/3`` or
``changed``. ``--weight SHAPE=W`` focuses a campaign on some shapes. ``--remote`` runs x2 and the
oracle on the Linux build box (``tools/remote.py --no-sync -q``, ``--batch`` programs per call sent
on stdin with ``REMOTE_DRIVER``; at most ``REMOTE_PROCS`` processes there, each under ``timeout``).
"""

import argparse
import ast
import base64
import json
import os
import random
import re
import subprocess
import sys
import threading
import time
import zlib
from concurrent.futures import ThreadPoolExecutor, as_completed
from dataclasses import dataclass
from pathlib import Path

import oracle

SCRATCH = oracle.ROOT / "target/scratch/Fuzz"
FINDINGS = SCRATCH / "findings"

# ---------------------------------------------------------------------------------------------
# Generator
# ---------------------------------------------------------------------------------------------

INTS = (0, 1, -1, 2, 3, 7, -7, 10, 100, 255, 2**31 - 1, 2**32, 2**46 - 1, 2**46, -2**46,
        2**46 + 3, 2**62, 2**63 - 1, 2**63, -2**63, -2**63 - 1, 2**64 + 1, 3**40, -2**70)
SMALL = (1, 2, 3, 5, 7, 11, 13)
FLOATS = ("0.0", "-0.0", "0.5", "1.25", "-2.75", "3.0", "1e10", "1e-05", "7.5", "100.125")
STRS = ('"abc"', '"h\\xe9\\u03bb"', '"a b c"', '"xyzzy"', '"banana"', '"Zz9"', '"\\u65e5\\u672c"',
        '"\\U0001f40dx"', '"a\\nb"', '"Mississippi"', '"r2d2"', '"AEIOU"', '""')
MASKS = ("0xFFFFFFFF", "0x3FFFFFFFFFFF", "0x7FFFFFFFFFFFFFFF", "0xFFFFFFFFFFFFFFFF", "((1 << 80) - 1)")
MODS = ("1000003", "1000000007", "((1 << 61) - 1)", "(2**64 + 13)")
COUNTS = (3, 4, 5, 6, 8, 9, 12, 13, 17, 20, 25, 33, 40, 50, 64, 80, 100, 128, 150, 200, 300, 500)
IOPS = ("+", "-", "*", "//", "%", "&", "|", "^", "<<", ">>", "abs", "neg", "min", "max", "if")

# Loop-count multiplier of every program (``--long``: 50, for bugs that need many collections).
LONG = 1

# Shape weights: higher for the shapes behind today's JIT bugs (exits inside inlined frames,
# generator bodies, str iteration exhaustion, exception elision, polymorphic loop headers and
# call sites, class mutation).
WEIGHTS = {
    "inline": 4, "gen": 4, "striter": 4, "exc": 4, "poly": 4, "classmut": 4, "polyiter": 3,
    "typeswitch": 3, "globals": 2, "arith": 2, "nested": 2, "cont": 2, "fstr": 2, "delete": 2,
    "calls": 1.5, "closure": 1, "rec": 1.5, "builtins": 1, "walrus": 1, "match": 1,
    "bound": 3, "with": 1.5, "attrs": 1.5, "sink": 3, "calleeloop": 3,
    "genrec": 4, "async": 3, "widesum": 5, "widerot": 4, "threads": 2, "defer": 5, "warn": 2, "visitor": 3,
    "astwalk": 4, "deeprec": 3, "agen": 4, "genexpr": 4, "fpow": 3, "fpair": 4, "alias": 4, "initmut": 4, "reimport": 2, "excuse": 5, "gencall": 8, "iteralias": 8, "stditer": 6, "ctxvar": 6, "ideq": 8, "cext": 6, "encoder": 6, "mapfilter": 6, "gcpress": 8, "nummeth": 5,
}

PRELUDE = '''\
_CK = 0
def _r(v, d=0):
    t = type(v)
    if v is None or t in (int, float, str, bool, bytes, complex):
        return repr(v)
    if d > 6:
        return '...'
    if t is list:
        return '[' + ','.join([_r(x, d + 1) for x in v]) + ']'
    if t is tuple:
        return '(' + ','.join([_r(x, d + 1) for x in v]) + ')'
    if t is dict:
        return '{' + ','.join([_r(k, d + 1) + ':' + _r(x, d + 1) for k, x in v.items()]) + '}'
    if t in (set, frozenset):
        return t.__name__ + '{' + ','.join(sorted([_r(x, d + 1) for x in v])) + '}'
    if isinstance(v, BaseException):
        return t.__name__ + _r(v.args, d + 1)
    if isinstance(v, (int, float, str)):
        return t.__name__ + ':' + repr(v)
    if isinstance(v, type) or callable(v):
        return '<' + getattr(v, '__name__', t.__name__) + '>'
    slots = [s for k in t.__mro__ for s in k.__dict__.get('__slots__', ())]
    if slots:
        return t.__name__ + _r([getattr(v, s, '?') for s in slots], d + 1)
    if hasattr(v, '__dict__'):
        return t.__name__ + _r(sorted(vars(v).items()), d + 1)
    return '<' + t.__name__ + '>'
def _cp(tag, v):
    global _CK
    s = _r(v)
    h = _CK
    for ch in s:
        h = (h * 1000003 + ord(ch)) & 0xFFFFFFFFFFFF
    _CK = h
    print(tag, s if len(s) <= 240 else s[:240] + '...')
LOG = []
'''

EPILOGUE = '''\
_cp('globals', {k: v for k, v in globals().items() if not k.startswith('_') and type(v) in (int, float, str, bool, list, tuple, dict)})
print('checksum', _CK)
'''


def ind(lines: list[str], n: int = 1) -> list[str]:
    """Indent every non-empty line by ``n`` levels."""
    pad = "    " * n
    return [pad + line if line else line for line in lines]


class Gen:
    """One program's worth of random choices; every shape returns module-level source lines."""

    def __init__(self, seed: int):
        self.r = random.Random(seed)
        self.uid = 0
        self.kinds: list[str] = []

    # -- primitives ---------------------------------------------------------------------------
    def u(self) -> int:
        self.uid += 1
        return self.uid

    def pick(self, seq):
        return self.r.choice(seq)

    def coin(self, p: float = 0.5) -> bool:
        return self.r.random() < p

    def ri(self, lo: int, hi: int) -> int:
        return self.r.randint(lo, hi)

    def count(self, lo: int = 3, hi: int = 200) -> int:
        """A loop count; ``--long`` multiplies it by ``LONG``."""
        return self.pick([c for c in COUNTS if lo <= c <= hi]) * LONG

    def big(self) -> str:
        return repr(self.pick(INTS))

    def flt(self) -> str:
        return self.pick(FLOATS)

    def small(self) -> str:
        return str(self.pick(SMALL))

    def iexpr(self, names: list[str], depth: int = 2) -> str:
        """An int expression over ``names``; divisors are never zero."""
        if depth <= 0 or self.coin(0.3):
            x = self.r.random()
            if x < 0.6 and names:
                return self.pick(names)
            return self.small() if x < 0.8 else self.big()
        a = self.iexpr(names, depth - 1)
        op = self.pick(IOPS)
        if op in ("//", "%"):
            if self.coin(0.6):
                return f"({a} {op} {self.small()})"
            return f"({a} {op} ({self.iexpr(names, depth - 1)} | 1))"
        if op == "<<":
            return f"({a} << {self.ri(0, 20)})"
        if op == ">>":
            return f"({a} >> {self.ri(0, 50)})"
        if op == "abs":
            return f"abs({a})"
        if op == "neg":
            return f"(-{a})"
        if op in ("min", "max"):
            return f"{op}({a}, {self.iexpr(names, depth - 1)})"
        if op == "if":
            return f"({a} if {self.cond(names, 1)} else {self.iexpr(names, depth - 1)})"
        return f"({a} {op} {self.iexpr(names, depth - 1)})"

    def cond(self, names: list[str], depth: int = 2, fnames: tuple = ()) -> str:
        v = self.pick(names) if names else "0"
        k = self.ri(0, 8 if depth > 0 else 5)
        if k == 0:
            return f"{v} % {self.pick((2, 3, 4, 5, 7))} == {self.ri(0, 1)}"
        if k == 1:
            return f"{v} > {self.iexpr(names, 1)}"
        if k == 2:
            return f"{v} & {1 << self.ri(0, 5)}"
        if k == 3 and fnames:
            return f"{self.pick(fnames)} < {self.flt()}"
        if k == 4:
            return f"{self.ri(-2, 5)} < {v} <= {self.ri(5, 60)}"
        if k == 5:
            return f"{v} == {self.pick(names) if names else 0}"
        if k == 6:
            return f"not ({self.cond(names, depth - 1, fnames)})"
        if k == 7:
            return f"({self.cond(names, depth - 1, fnames)}) and ({self.cond(names, depth - 1, fnames)})"
        return f"({self.cond(names, depth - 1, fnames)}) or ({self.cond(names, depth - 1, fnames)})"

    def istmt(self, acc: str, names: list[str]) -> str:
        """An update of int accumulator ``acc`` that keeps it bounded."""
        e = self.iexpr(names)
        k = self.ri(0, 6)
        if k == 0:
            return f"{acc} = ({e}) & {self.pick(MASKS)}"
        if k == 1:
            return f"{acc} = ({acc} * {self.small()} + {e}) % {self.pick(MODS)}"
        if k == 2:
            return f"{acc} ^= ({e}) & {self.pick(MASKS)}"
        if k == 3:
            return f"{acc} = ({acc} + {e}) % {self.pick(MODS)}"
        if k == 4:
            return f"{acc} = ({acc} + (1 << 62) + ({e})) & 0xFFFFFFFFFFFFFFFF"
        if k == 5:
            return f"{acc} = ({acc} * {self.pick(('3', '1000003', '2**40 + 1'))} + {e}) & {self.pick(MASKS)}"
        return f"{acc} -= ({e}) % {self.small()}"

    def fstmt(self, f: str, names: list[str]) -> str:
        i = self.pick(names) if names else "1"
        k = self.ri(0, 5)
        if k == 0:
            return f"{f} = {f} * {self.pick(('0.5', '0.75', '1.0001'))} + {i} % 97"
        if k == 1:
            return f"{f} += ({self.iexpr(names, 1)}) % 1000 / {self.small()}"
        if k == 2:
            return f"{f} = ({f} + {self.flt()}) % {self.pick(('7.5', '10.0', '3.25'))}"
        if k == 3:
            return f"{f} = -{f} if {f} > {self.flt()} else {f} * 1.5 + 1"
        if k == 4:
            return f"{f} = max({f}, ({i} % 50) * 0.5) - 0.25"
        return f"{f} += float(({self.iexpr(names, 1)}) % 1000)"

    def loop(self, var: str, n: str) -> tuple[list[str], list[str]]:
        """A counted loop header over ``var`` in [0, n) (or a shifted range), and its pre-lines."""
        k = self.ri(0, 5)
        if k == 0:
            return [], [f"for {var} in range({n}):"]
        if k == 1:
            s = self.ri(-3, 5)
            return [], [f"for {var} in range({s}, {s} + {n}):"]
        if k == 2:
            return [], [f"for {var} in range({n} - 1, -1, -1):"]
        if k == 3:
            return [f"{var} = -1"], [f"while {var} < {n} - 1:", f"    {var} += 1"]
        if k == 4:
            return [], [f"for {var} in range(0, 2 * {n}, 2):"]
        return [], [f"for {var} in reversed(range({n})):"]

    def checkpoint(self, tag: str, expr: str, var: str = "i") -> list[str]:
        if self.coin(0.25):
            return [f"if {var} % {self.pick((3, 7, 16))} == 0:", f"    _cp('{tag}.{var}', {expr})"]
        return []

    def switch_points(self, n: int, k: int) -> list[int]:
        return sorted(self.r.sample(range(1, max(n, k + 2)), k))

    # -- shapes -------------------------------------------------------------------------------
    def s_arith(self) -> list[str]:
        u = self.u()
        f, tag, n = f"arith{u}", f"arith{u}", self.count()
        names = ["a", "b", "i", "c"]
        pre, head = self.loop("i", "n")
        body = [self.istmt(self.pick(("a", "b", "c")), names) for _ in range(self.ri(1, 4))]
        if self.coin(0.6):
            body.append(self.fstmt("x", names))
        if self.coin(0.7):
            body += [f"if {self.cond(names, fnames=('x',))}:", "    " + self.istmt("b", names)]
            if self.coin(0.5):
                body += [f"elif {self.cond(names)}:", "    " + self.fstmt("x", names)]
            if self.coin(0.5):
                body += ["else:", "    " + self.istmt("c", names)]
        if self.coin(0.3):
            body += [f"big = big * {self.pick(('3', '7', '2**33'))} + i"]
        if self.coin(0.3):
            body += [f"if a > {self.big()}:", "    hi += 1"]
        body += self.checkpoint(tag, "(a, b, c, x)")
        lines = [f"def {f}(n):", f"    a = {self.big()}", f"    b = {self.big()}", f"    c = {self.small()}",
                 f"    big = {self.big()}", f"    x = {self.flt()}", "    hi = 0"]
        lines += ind(pre) + ind(head) + ind(body, 2)
        lines += ["    return a, b, c, big % (2**89 - 1), x, hi", f"_cp('{tag}', {f}({n}))"]
        if self.coin(0.3):
            lines.append(f"_cp('{tag}b', {f}({self.count()}))")
        return lines

    def s_nested(self) -> list[str]:
        u = self.u()
        f, tag = f"nest{u}", f"nest{u}"
        n1, n2 = self.count(2, 30), self.count(2, 30)
        names = ["i", "j", "t", "s"]
        inner = self.pick((f"for j in range({n2}):", "for j in range(i % 7):", "for j in range(i, -1, -3):",
                           "for j in (1, 2, 3, i):", f"for j in range({n2} - i % 5):"))
        body2 = [self.istmt("t", names)]
        if self.coin(0.5):
            body2 = [f"if {self.cond(names)}:", "    continue"] + body2
        if self.coin(0.5):
            body2 += [f"if {self.cond(names)}:", "    brk += 1", "    break"]
        if self.coin(0.4):
            body2 += [f"for k in range(j % 4):", "    s += k * j - i"]
        lines = [f"def {f}():", "    t = 0", "    s = 0", "    brk = 0", "    nb = 0",
                 f"    for i in range({n1}):", f"        {inner}"] + ind(body2, 3)
        if self.coin(0.6):
            lines += ["        else:", "            nb += 1"]
        lines += ind([self.istmt("s", ["i", "t", "s"])], 2) + ind(self.checkpoint(tag, "(t, s)"), 2)
        if self.coin(0.4):
            lines += ["    w = 0", f"    while w < {n1}:", "        w += 1", "        v = w",
                      "        while v > 1:", "            v = v // 2 if v % 2 == 0 else 3 * v + 1",
                      "            s += 1"]
        lines += ["    return t, s, brk, nb", f"_cp('{tag}', {f}())"]
        return lines

    def s_cont(self) -> list[str]:
        u = self.u()
        f, tag, n = f"cont{u}", f"cont{u}", self.count(4, 150)
        ops = [
            ["lst.append(i * 3 % 7)"],
            ["if len(lst) > 8:", "    lst.pop(0)"],
            ["if len(lst) > 6:", "    del lst[i % len(lst)]"],
            ["d[i % 5] = d.get(i % 5, 0) + i"],
            ["st.add(i % 6)"],
            ["if (i % 4) in st:", "    hits += 1"],
            ["a, b, *rest = lst + [0, 0, 0]", "hits += a - b + len(rest)"],
            ["tp = tp[-3:] + (i,)"],
            ["sl = lst[1:-1:2]", "hits += len(sl)"],
            ["sq = [x * x for x in lst if x % 2]", "hits += sum(sq)"],
            ["dc = {k: v % 3 for k, v in d.items()}", "hits += len(dc)"],
            ["if i % 7 == 3 and (i % 5) in d:", "    del d[i % 5]"],
            ["lst.sort()"],
            ["lst.reverse()"],
            ["lst.insert(1, i)"],
            ["lst.extend(lst[:2])", "del lst[10:]"],
            ["if 3 in lst:", "    lst.remove(3)"],
            ["if 5 in lst:", "    hits += lst.index(5) + lst.count(5)"],
            ["if lst:", "    lst[0] = lst[-1] + i"],
            ["m[i % 3][i % 2] += i"],
            ["k, v = (i, -i) if i % 2 else (-i, i)", "hits += k * 2 + v"],
            ["for k, v in d.items():", "    hits += k * v"],
            ["for x, y in zip(lst, lst[1:]):", "    hits += x < y"],
            ["hits += sum(st) + max(lst, default=0) - min(tp, default=0)"],
            ["fs = frozenset(lst)", "hits += len(fs & st)"],
            ["hits += (i, 1) < (i, 2) and [i] == [i]"],
        ]
        body = [line for op in self.r.sample(ops, self.ri(3, 9)) for line in op]
        lines = [f"def {f}(n):", "    lst = []", "    d = {}", "    st = set()", "    tp = ()", "    hits = 0",
                 "    m = [[0, 0], [0, 0], [0, 0]]", "    for i in range(n):"] + ind(body, 2)
        lines += ind(self.checkpoint(tag, "(lst, hits)"), 2)
        lines += ["    return lst, d, sorted(st), tp, hits, m", f"_cp('{tag}', {f}({n}))"]
        return lines

    def s_striter(self) -> list[str]:
        u = self.u()
        f, tag = f"siter{u}", f"siter{u}"
        parts = [self.pick(STRS[:-1]) for _ in range(self.ri(1, 4))]
        s0 = " + ".join(f"{p} * {self.ri(1, 3)}" for p in parts)
        reps = self.count(1, 20)
        stop = self.pick(("'a'", "'z'", "'\\u03bb'", "'s'", "'9'", "' '", "'Q'"))
        blocks = [
            ["for ch in s:", "    if ch in 'aeiou\\u03bb\\xe9':", "        cnt += 1",
             "    elif ch.isdigit():", "        cnt += int(ch)",
             "    out += ch.upper() if cnt % 2 else ch", "out = out[-40:]"],
            ["it = iter(s)", "for ch in it:", f"    if ch == {stop}:", "        break", "    cnt += ord(ch) % 11",
             "rest = ''.join(it)", "tail = next(it, None)", "cnt += len(list(it))"],
            ["it = iter(s)", "for ch in it:", "    cnt += 1", "for ch in it:", "    cnt += 1000",
             "tail = next(it, 'done')"],
            ["j = 0", "while j < len(s):", "    cnt += ord(s[j]) % 7", "    j += 2"],
            ["for a, b in zip(s, s[1:]):", "    if a == b:", "        cnt += 1"],
            ["for k, ch in enumerate(reversed(s)):", "    if k % 3 == 0:", "        out += ch"],
            ["out = ''.join([c for c in s if c.isalpha()])[:30]"],
            ["for ch in s[::-1]:", "    cnt = (cnt * 31 + ord(ch)) % 1000003"],
            ["s = s[1:] + s[:1]"],
            ["s += str(rep % 10)", "s = s[-50:]"],
            ["cnt += sum(1 for ch in s if ch == 's')"],
            ["cnt += len(s.split()) + s.count('a') + s.find('b')", "out = s.replace('a', '4').strip()[:20]"],
            ["for ch in s:", "    if ch == ' ':", "        continue", "    if ch == 'Z':", "        break",
             "    cnt += 1", "else:", "    cnt += 7"],
            ["m = max(s, default='')", "n2 = min(s, default='')", "out = m + n2"],
        ]
        body = [line for b in self.r.sample(blocks, self.ri(2, 6)) for line in b]
        lines = [f"def {f}():", f"    s = {s0}", "    cnt = 0", "    out = ''", "    rest = ''", "    tail = None",
                 f"    for rep in range({reps}):"] + ind(body, 2)
        lines += ["    return cnt, out, rest, tail, s", f"_cp('{tag}', {f}())"]
        return lines

    def s_fstr(self) -> list[str]:
        u = self.u()
        f, tag, n = f"fstr{u}", f"fstr{u}", self.count(3, 100)
        specs = ["{i:>4}", "{x:8.3f}", "{x:+.2e}", "{i:05d}", "{i * 12345:,}", "{i:#x}", "{i:b}", "{name!r}",
                 "{name:^9}", "{x:.1%}", "{i * i:_}", "{x:g}", "{big:x}", "{-i:=+6}", "{name:*<7.3}",
                 "{x!s:>10}", "{chr(65 + i % 26)}", "{x:.0f}", "{big % 1000:o}",
                 "{name.upper()}", "{[i, x]}", "{i}{name}{i}"]
        chosen = self.r.sample(specs, self.ri(2, 6))
        fs = "|".join(chosen)
        alt = self.pick(('"%5.2f %s %d" % (x, name, i)', '"{:>6}|{:<4}".format(i, name)', 'str(x) + repr(name)',
                         'format(x, ".3f") + format(i, "04")', 'name.center(11, "-")', 'name.zfill(6) + name.title()'))
        lines = [f"def {f}(n):", "    out = []", "    h = 0", f"    name = {self.pick(STRS)}",
                 f"    big = {abs(self.pick(INTS))}", f"    x = {self.flt()}", "    for i in range(n):",
                 "        x = x * 0.75 + i * 1.37 - 5", f"        s = f\"{fs}\"", f"        s2 = {alt}",
                 "        h = (h * 31 + len(s) + len(s2)) % 1000003"]
        if self.coin(0.5):
            lines += ["        out.append(s)"]
        else:
            lines += ["        if i % 5 == 0:", "            out.append(s + s2)"]
        if self.coin(0.4):
            lines += ["        if i == n // 2:", f"            name = {self.pick(STRS)}"]
        lines += ["    return h, out[-6:]", f"_cp('{tag}', {f}({n}))"]
        return lines

    def poly_classes(self, u: int, k: int, slots_ok: bool = True) -> tuple[list[str], list[str], list[str]]:
        """Base ``P<u>`` and ``k`` receiver classes implementing the same operations."""
        ops = self.r.sample(["m", "p", "add", "len", "lt", "get", "call"], self.ri(2, 5))
        if "m" not in ops:
            ops.append("m")
        bodies = {
            "m": ["self.v + i", "self.v * 2 - i", "(self.v ^ i) & 255", "i // (self.v | 1)", "self.k + i",
                  "float(self.v) / (i + 1)", "self.v - i if i % 2 else i", "len(str(self.v)) + i"],
            "p": ["self.v * 3", "self.k - self.v", "self.v % 7", "-self.v"],
            "add": ["self.v + other", "self.v - other", "other * 2", "self.k + other"],
            "len": ["abs(self.v) % 5", "self.k % 3", "1"],
            "lt": ["self.v < other.v", "self.v > other.v", "(self.v % 3, self.v) < (other.v % 3, other.v)"],
            "get": ["self.v + j", "j * self.k", "(self.v, j)[j % 2]"],
            "call": ["self.v + x", "x - self.k"],
        }

        def method(op: str, base: bool) -> list[str]:
            b = self.pick(bodies[op])
            if op == "m":
                if not base and self.coin(0.25):
                    b = f"super().m(i) + {self.small()}"
                return ["def m(self, i):", f"    return {b}"]
            if op == "p":
                return ["@property", "def p(self):", f"    return {b}"]
            if op == "add":
                return ["def __add__(self, other):", f"    return {b}"]
            if op == "len":
                return ["def __len__(self):", f"    return {b}"]
            if op == "lt":
                return ["def __lt__(self, other):", f"    return {b}"]
            if op == "get":
                return ["def __getitem__(self, j):", f"    return {b}"]
            return ["def __call__(self, x):", f"    return {b}"]

        lines = [f"class P{u}:", f"    k = {self.ri(-5, 50)}", "    def __init__(self, v):", "        self.v = v"]
        for op in ops:
            lines += ind(method(op, True))
        names = []
        for c in range(k):
            name = f"C{u}_{c}"
            names.append(name)
            slots = slots_ok and self.coin(0.3)
            lines.append(f"class {name}(P{u}):")
            if slots:
                lines.append("    __slots__ = ('w',)")
            if self.coin(0.3):
                lines.append(f"    k = {self.ri(-5, 50)}")
            if self.coin(0.3):
                lines += ["    def __init__(self, v):", "        super().__init__(v)", f"        self.v = v + {self.ri(0, 5)}"]
            # __lt__ stays the base's: an inconsistent order would only test list.sort's comparison order (finding E).
            body = [line for op in ops if op != "lt" and self.coin(0.6) for line in method(op, False)]
            lines += ind(body) if body else ["    pass"]
        return lines, names, ops

    def poly_uses(self, ops: list[str], o: str) -> list[str]:
        uses = {"m": f"t += {o}.m(i)", "p": f"t += {o}.p", "add": f"t += {o} + i", "len": f"t += len({o})",
                "lt": f"t += {o} < objs[0]", "get": f"t += {o}[i]", "call": f"t += {o}(i)"}
        return [uses[op] for op in ops]

    def objs_expr(self, names: list[str], n: int) -> str:
        cls = "(" + ", ".join(names) + ",)"
        k = len(names)
        pattern = self.ri(0, 3)
        if pattern == 0:
            return f"[{cls}[j % {k}](j) for j in range({n})]"
        if pattern == 1:
            return f"[{cls}[min(j * {k} // {n}, {k - 1})](j) for j in range({n})]"
        if pattern == 2:
            seq = [self.ri(0, k - 1) for _ in range(min(n, 12))]
            return f"[{cls}[c](j) for j, c in enumerate({seq!r} * {max(1, n // 12)})]"
        return f"[{names[0]}(j) for j in range({n} - 1)] + [{names[-1]}(-1)]"

    def s_poly(self) -> list[str]:
        u = self.u()
        k = self.ri(2, 4)
        lines, names, ops = self.poly_classes(u, k)
        n = self.count(4, 120)
        f, tag = f"poly{u}", f"poly{u}"
        body = self.poly_uses(ops, "o")
        if self.coin(0.4):
            body.append("o.v = o.v + 1")
        if self.coin(0.3):
            body.append("t = t % 1000003")
        lines += [f"def {f}(objs, n):", "    t = 0", "    for r in range(n):", "        for i, o in enumerate(objs):"]
        lines += ind(body, 3) + ind(self.checkpoint(tag, "t"), 3)
        lines += ["    return t", f"objs{u} = {self.objs_expr(names, n)}",
                  f"_cp('{tag}', {f}(objs{u}, {self.pick((1, 2, 3))}))"]
        if "lt" in ops and self.coin(0.5):
            lines.append(f"_cp('{tag}s', [o.v for o in sorted(objs{u})])")
        if self.coin(0.4):
            lines.append(f"_cp('{tag}b', {f}(objs{u}[::-1], 1))")
        return lines

    def s_classmut(self) -> list[str]:
        u = self.u()
        n = self.count(8, 150)
        f, tag = f"cmut{u}", f"cmut{u}"
        pts = self.switch_points(n, 6)
        lines = [f"class KB{u}:", "    a = 1", "    def m(self, i):", "        return i - self.a",
                 f"class K{u}(KB{u}):", f"    a = {self.ri(2, 9)}", "    def m(self, i):", "        return i + self.a",
                 f"class KS{u}(K{u}):", "    pass",
                 f"class KO{u}:", "    a = 100", "    def m(self, i):", "        return -i",
                 f"def km{u}(self, i):", "    return i * 2 - self.a",
                 f"objs{u} = [K{u}(), KS{u}(), K{u}()]",
                 f"tab{u} = {{'x': 1, 'y': 2, 'z': 3}}"]
        muts = [
            [f"K{u}.m = km{u}"],
            [f"K{u}.a = i"],
            ["o.a = 7"],
            [f"if 'm' in K{u}.__dict__:", f"    del K{u}.m"],
            [f"objs{u}[0].__class__ = KO{u}"],
            [f"KB{u}.m = lambda self, i: i * 3"],
            [f"tab{u}['x'] = 1000"],
            [f"tab{u}.pop('y', None)"],
            [f"objs{u}.append(KS{u}())"],
            [f"KS{u}.a = 0.5"],
            [f"setattr(KS{u}, 'm', lambda self, i: i % 5)"],
            [f"if 'a' in vars(o):", "    del o.a"],
        ]
        body = ["o = objs" + str(u) + "[i % len(objs" + str(u) + ")]", "t += o.m(i) + o.a",
                f"t += tab{u}.get('x', 0) + tab{u}.get('y', -1)"]
        if self.coin(0.4):
            body.append("t = t % 1000003")
        for p, mut in zip(pts, self.r.sample(muts, len(pts))):
            body += [f"if i == {p}:"] + ind(mut)
        lines += [f"def {f}(n):", "    t = 0", "    for i in range(n):"] + ind(body, 2) + ind(self.checkpoint(tag, "t"), 2)
        lines += ["    return t", f"_cp('{tag}', {f}({n}))"]
        if self.coin(0.5):
            lines.append(f"_cp('{tag}b', {f}({self.count(3, 60)}))")
        lines.append(f"_cp('{tag}c', [type(o).__name__ for o in objs{u}])")
        return lines

    def s_typeswitch(self) -> list[str]:
        u = self.u()
        n = self.count(6, 150)
        f, tag = f"tsw{u}", f"tsw{u}"
        fam = self.ri(0, 3)
        if fam == 0:
            vals = ["3", self.big(), self.flt(), "True", "-7", "2**70 + 1", "0.5", "False"]
            body = ["acc = (acc + x * 3) % 1000003", "if x > 2:", "    acc += 1", "acc += abs(x) % 97",
                    "y = -x", "acc += y // 2 % 13"]
        elif fam == 1:
            vals = ["'abc'", "[1, 2, 3]", "(4, 5)", "'h\\xe9\\u03bb'", "b'xy'", "[0]", "'\\U0001f40d'", "(9,)"]
            body = ["acc += len(x)", "acc += len(x * 2)", "for e in x:", "    cnt += 1",
                    "acc += (x[0] == x[-1])", "y = x[1:]", "acc += len(y)"]
        elif fam == 2:
            vals = ["5", "'s'", "None", "[1]", "2.5", "(1, 2)", "2**64", "True"]
            body = ["acc += len(str(x))", "tn = type(x).__name__", "acc += len(tn)",
                    "if isinstance(x, int):", "    acc += x % 7", "elif x is None:", "    acc += 100",
                    "else:", "    acc += 1"]
        else:
            lines0, names, ops = self.poly_classes(u, self.ri(2, 3))
            vals = [f"{c}({self.ri(0, 9)})" for c in names]
            body = [line.replace("t +=", "acc +=") for line in self.poly_uses(ops, "x") if "objs" not in line]
        how = self.ri(0, 2)
        lines = lines0 if fam == 3 else []
        lines += [f"def {f}(n):", "    acc = 0", "    cnt = 0", f"    x = {vals[0]}"]
        loop = ["    for i in range(n):"]
        if how == 0:
            pts = self.switch_points(n, self.ri(1, 3))
            for p in pts:
                loop += [f"        if i == {p}:", f"            x = {self.pick(vals[1:])}"]
        elif how == 1:
            seq = self.r.sample(vals, self.ri(2, min(4, len(vals))))
            lines.append(f"    vals = [{', '.join(seq)}]")
            loop += [f"        x = vals[i % {len(seq)}]" if self.coin() else f"        x = vals[(i // {self.ri(2, 9)}) % {len(seq)}]"]
        else:
            k = self.ri(1, n - 1)
            lines.append(f"    vals = [{vals[0]}] * {k} + [{self.pick(vals[1:])}] * {n - k}")
            loop = ["    for x in vals:", "        i = cnt"]
        lines += loop + ind(body, 2) + ["        cnt += 1"] + ind(self.checkpoint(tag, "acc"), 2)
        lines += ["    return acc, cnt", f"_cp('{tag}', {f}({n}))"]
        return lines

    def s_polyiter(self) -> list[str]:
        u = self.u()
        n = self.count(3, 60)
        f, tag = f"piter{u}", f"piter{u}"
        if self.coin(0.6):
            conv = "x"
            makers = [f"list(range({n}))", f"tuple(range({n}))", f"range({n})", f"(j * 2 for j in range({n}))",
                      f"sorted({{j % 9 for j in range({n})}})", f"{{j: 0 for j in range({n})}}", f"map(abs, range(-{n}, 0))",
                      f"filter(None, range({n}))", f"iter([{self.big()}, 1, 2])", f"[{self.flt()}, 2.5]",
                      f"[True, False, 3]", f"bytes(range({min(n, 50)}))", f"reversed(range({n}))"]
            step = "t = (t * 31 + int(x)) % 1000003"
        else:
            conv = "ord(x)"
            s = self.pick(STRS[:-1])
            makers = [s, f"list({s})", f"tuple({s})", f"(c for c in {s})", f"iter({s})", f"reversed({s})",
                      f"{s} * 3", f"{s}[::-1]", f"''.join(sorted({s}))", f"[c.upper() for c in {s}]"]
            step = f"t = (t * 31 + {conv}) % 1000003"
        chosen = self.r.sample(makers, self.ri(2, min(6, len(makers))))
        body = [step, "c += 1"]
        if self.coin(0.3):
            body += ["if c > 40:", "    break"]
        lines = [f"def {f}(seq):", "    t = 0", "    c = 0", "    for x in seq:"] + ind(body, 2)
        lines += ["    return t, c",
                  f"for r{u} in range({self.ri(1, 4)}):",
                  f"    for mk{u} in ({', '.join('lambda: ' + m for m in chosen)},):",
                  f"        _cp('{tag}', {f}(mk{u}()))"]
        return lines

    def s_inline(self) -> list[str]:
        u = self.u()
        n = self.count(6, 200)
        f, tag = f"inl{u}", f"inl{u}"
        depth = self.ri(1, 4)
        kk = self.ri(1, n - 1)
        exits = [
            [f"if i > {kk}:", "    return x * 1.5"],
            [f"if i > {kk}:", "    return x + 2**64"],
            [f"if i % {self.pick((2, 3, 5, 7))} == 0:", "    x = -x"],
            [f"if i == {kk}:", f"    raise ValueError(i)"],
            [f"if i % {self.pick((4, 9))} == {self.ri(0, 3)}:", f"    raise KeyError('k' + str(i))"],
            [f"if i >= {kk}:", "    x = str(x)[:3]", "    return len(x)"],
            [f"if i > {kk}:", f"    return h{u}_side(x, i)"],
            [f"if i == {kk}:", "    x = None", "if x is None:", "    return 0"],
            ["x = x // (i % 4)"],
        ]
        lines = [f"def h{u}_side(x, i):", "    return (x ^ i) & 1023"]
        for d in range(depth, 0, -1):
            name = f"h{u}_{d}"
            body = []
            if self.coin(0.7):
                body += self.pick(exits)
            nxt = f"h{u}_{d + 1}(x + 1, i)" if d < depth else self.pick(("x + i", "x * 2 - i", "(x << 1) & 0xFFFF"))
            if self.coin(0.3) and d < depth:
                nxt = f"h{u}_{d + 1}(i=i, x=x - 1)"
            body.append(f"return {nxt}")
            lines += [f"def {name}(x, i):"] + ind(body)
        call = f"h{u}_1(t % 1000, i)"
        handled = self.coin(0.6)
        loop = ["    for i in range(n):"]
        if handled:
            loop += ["        try:", f"            t = (t + {call}) % 1000003", "        except (ValueError, KeyError, ZeroDivisionError, TypeError) as e:",
                     "            errs += 1", "            last = type(e).__name__" if self.coin() else "            pass"]
        else:
            loop += [f"        v = {call}", "        if isinstance(v, (int, float)):", "            t = (t + v) % 1000003",
                     "        else:", "            t += 1"]
        lines += [f"def {f}(n):", "    t = 0", "    errs = 0", "    last = ''"] + loop
        lines += ind(self.checkpoint(tag, "(t, errs)"), 2)
        lines += ["    return t, errs, last"]
        if handled:
            lines += [f"_cp('{tag}', {f}({n}))"]
        else:
            lines += ["try:", f"    _cp('{tag}', {f}({n}))", "except Exception as e:", f"    _cp('{tag}e', type(e).__name__)"]
        return lines

    def s_gen(self) -> list[str]:
        u = self.u()
        n = self.count(4, 120)
        kk = self.ri(1, n)
        tag = f"gen{u}"
        lines = [f"def g{u}a(n):", "    tot = 0", "    for i in range(n):", f"        if {self.cond(['i', 'tot'])}:",
                 f"            yield {self.iexpr(['i'], 1)}", "        tot += i", "    return tot",
                 f"def g{u}b(it, k):", "    for x in it:",
                 self.pick(("        yield x * k", "        yield x + k", "        if x % 2:\n            yield x\n        else:\n            yield -x",
                            "        for j in range(x % 3):\n            yield j + k")),
                 f"def g{u}c(n):", f"    r = yield from g{u}a(n)", "    yield r", f"    yield from (j * j for j in range(n % 5))",
                 f"def g{u}acc():", "    total = 0", "    while True:", "        x = yield total", "        if x is None:",
                 "            break", "        total += x", "    return total",
                 f"def g{u}f(n):", "    try:", "        for i in range(n):", "            yield i", "    finally:",
                 f"        LOG.append('g{u}f closed')",
                 f"def g{u}t():", "    n = 0", "    while True:", "        try:", "            yield n", "        except ValueError:",
                 "            n += 100", "        n += 1"]
        uses = [
            [f"for v in g{u}b(g{u}a(n), {self.small()}):", "    t = (t + v) % 1000003"],
            [f"for v in g{u}c(n):", "    t += v"],
            [f"g = g{u}f(n)", "for v in g:", f"    if v > {kk}:", "        break", "    t += v", "g.close()"],
            [f"a = g{u}acc()", "next(a)", "r = 0", "for i in range(n):", "    r = a.send(i)", "t += r", "try:", "    a.send(None)",
             "except StopIteration as e:", "    t += e.value"],
            [f"t += sum(x * x for x in g{u}a(n))", f"t += max(g{u}a(n), default=-1)", f"t += len(sorted(g{u}b(g{u}a(n), 2)))"],
            [f"t += any(v > {kk} for v in g{u}a(n)) + all(v >= 0 for v in g{u}a(n))"],
            [f"it = g{u}a(n)", "a1 = list(it)", "a2 = list(it)", "t += len(a1) - len(a2)", "t += next(it, -5)"],
            [f"g = g{u}t()", "next(g)", "for i in range(n):", "    if i % 3 == 0:", "        v = g.throw(ValueError('x'))",
             "    else:", "        v = next(g)", "    t += v"],
            [f"t += len(list(zip(g{u}a(n), g{u}a(n + 1))))"],
            [f"for i, v in enumerate(g{u}c(n)):", "    if i == 3:", "        continue", "    t += i * v"],
            [f"pipe = (x + 1 for x in (y * 2 for y in range(n)) if x % 3)", "for v in pipe:", "    t += v"],
            [f"g = g{u}a(n)", "while True:", "    try:", "        v = next(g)", "    except StopIteration as e:",
             "        t += e.value", "        break", "    t += v"],
        ]
        body = [line for use in self.r.sample(uses, self.ri(2, 5)) for line in use]
        lines += [f"def gen{u}(n):", "    t = 0"] + ind(body) + ["    return t", f"_cp('{tag}', gen{u}({n}))"]
        if self.coin(0.3):
            lines.append(f"_cp('{tag}b', [gen{u}(j) for j in range({self.ri(1, 6)})])")
        return lines

    def s_exc(self) -> list[str]:
        u = self.u()
        n = self.count(5, 150)
        f, tag = f"exc{u}", f"exc{u}"
        m = self.pick((2, 3, 4, 5, 7))
        lines = [f"class E{u}(Exception):", "    pass"]
        if self.coin(0.4):
            lines = [f"class E{u}(ValueError):", "    def __init__(self, code):", "        super().__init__(code)",
                     "        self.code = code"]
        depth = self.ri(1, 3)
        for d in range(depth, 0, -1):
            if d == depth:
                body = [f"if i % {m} == {self.ri(0, m - 1)}:", f"    raise E{u}(i)", f"return i + {d}"]
            else:
                body = [f"return r{u}_{d + 1}(i) + {d}"]
            lines += [f"def r{u}_{d}(i):"] + ind(body)
        risky = self.pick([
            f"v = 10 // (i % {m})",
            f"v = dct[i % {m + 2}]",
            f"v = lst[i % {m + 3}]",
            f"v = int(strs[i % 4])",
            f"v = r{u}_1(i)",
            f"if i % {m} == 1:\n    raise E{u}(i)\nv = i",
            f"v = getattr(obj, names[i % 3])",
            f"assert i % {m}, 'mult'\nv = i",
            f"v = (1, 2)[i % 3]",
        ])
        excs = {"10 //": "ZeroDivisionError", "dct[": "KeyError", "lst[": "IndexError", "int(": "ValueError",
                "r{u}": f"E{u}", "raise": f"E{u}", "getattr": "AttributeError", "assert": "AssertionError",
                "(1, 2)": "IndexError"}
        exc = next(v for k, v in excs.items() if k.replace("{u}", str(u)) in risky)
        catch = self.pick((exc, "Exception", f"({exc}, TypeError)", "LookupError" if exc in ("KeyError", "IndexError") else exc,
                           "ArithmeticError" if exc == "ZeroDivisionError" else exc))
        use_e = self.ri(0, 3)
        handler = ["caught += 1"]
        if use_e == 1:
            handler += ["log.append(type(e).__name__ + str(e.args[0] if e.args else ''))"]
        elif use_e == 2:
            handler += ["tb = e.__traceback__", "while tb is not None:", "    depth += 1", "    tb = tb.tb_next"]
        elif use_e == 3:
            handler += ["last = e"]
        as_e = " as e" if use_e or self.coin(0.3) else ""
        form = self.ri(0, 3)
        risky_lines = risky.split("\n")
        if form == 0:
            body = ["try:"] + ind(risky_lines) + [f"except {catch}{as_e}:"] + ind(handler)
            if self.coin(0.5):
                body += ["else:", "    ok += v if isinstance(v, int) else 1"]
            if self.coin(0.5):
                body += ["finally:", "    fin += 1"]
        elif form == 1:
            inner = ["try:"] + ind(risky_lines) + [f"except {catch}{as_e}:", "    inner += 1",
                                                   "    if i % 2:", "        raise"]
            if self.coin(0.5):
                inner += [f"    raise RuntimeError(i) from {'e' if as_e else 'None'}"]
            inner += ["finally:", "    fin += 1"]
            flat = catch.strip("()")
            body = ["try:"] + ind(inner) + [f"except ({flat}, RuntimeError) as e2:", "    caught += 1",
                                           "    log.append(e2.__cause__ is not None)"]
        elif form == 2:
            body = ["try:"] + ind(risky_lines) + [f"except {catch}{as_e}:"] + ind(handler) + ["    continue",
                    "ok += 1"]
        else:
            body = ["try:", "    try:"] + ind(risky_lines, 2) + ["    finally:", "        fin += 1",
                    f"except {catch}{as_e}:"] + ind(handler)
        lines += [f"def {f}(n):", "    caught = 0", "    fin = 0", "    ok = 0", "    inner = 0", "    depth = 0",
                  "    last = None", "    log = []", "    v = 0", f"    dct = {{j: j * j for j in range({m})}}",
                  f"    lst = list(range({m + 1}))", "    strs = ['1', '22', 'x', '-4']", "    names = ['real', 'imag', 'nope']",
                  "    obj = 5", "    for i in range(n):"] + ind(body, 2)
        lines += ind(self.checkpoint(tag, "(caught, fin)"), 2)
        lines += ["    return caught, fin, ok, inner, depth, log[-5:], last", f"_cp('{tag}', {f}({n}))"]
        return lines

    def s_globals(self) -> list[str]:
        u = self.u()
        n = self.count(6, 150)
        f, tag = f"glob{u}", f"glob{u}"
        pts = self.switch_points(n, 4)
        lines = [f"G{u} = {self.small()}", f"def gh{u}a(x):", "    return x + 1", f"def gh{u}b(x):", "    return x * 2 % 1009",
                 f"H{u} = gh{u}a", f"def {f}(n):", f"    global G{u}, H{u}", "    for i in range(n):",
                 f"        G{u} = (G{u} + H{u}(i)) % 1000003"]
        muts = [
            [f"H{u} = gh{u}b"],
            [f"G{u} = float(G{u})"],
            ["globals()['abs'] = lambda x: -x"],
            ["globals().pop('abs', None)"],
            [f"globals()['NEW{u}'] = i"],
            [f"G{u} = G{u} + 2**64"],
            [f"H{u} = lambda x: x - 3"],
        ]
        for p, mut in zip(pts, self.r.sample(muts, len(pts))):
            lines += [f"        if i == {p}:"] + ind(mut, 3)
        lines += [f"        G{u} += abs(i - {n // 2})", f"        G{u} = G{u} % 1000003"]
        lines += ind(self.checkpoint(tag, f"G{u}"), 2)
        lines += ["    globals().pop('abs', None)", f"    return G{u}", f"_cp('{tag}', {f}({n}))"]
        if self.coin(0.6):
            m = self.count(4, 100)
            lines += [f"M{u} = 0", f"for i{u} in range({m}):", f"    M{u} = (M{u} * 3 + i{u}) % 1000003",
                      f"    if i{u} == {m // 2}:", f"        M{u} = str(M{u})", f"        M{u} = len(M{u})",
                      f"    L{u} = [M{u}] * 2", f"_cp('{tag}m', (M{u}, L{u}))"]
        return lines

    def s_delete(self) -> list[str]:
        u = self.u()
        n = self.count(6, 120)
        f, tag = f"del{u}", f"del{u}"
        kk = self.ri(1, n - 1)
        lines = [f"class DO{u}:", "    a = 3", f"def {f}(n):", "    t = 0", "    lst = list(range(20))",
                 "    d = {j: j for j in range(10)}", f"    o = DO{u}()", "    o.a = 10", "    for i in range(n):"]
        ops = [
            ["x = i * 2", f"if i % {self.pick((2, 3))} == 0:", "    del x", "try:", "    t += x",
             "except UnboundLocalError:", "    t += 1000"],
            ["if lst and i % 4 == 1:", "    del lst[i % len(lst)]"],
            [f"if i == {kk}:", "    del o.a", "t += o.a"],
            [f"if i == {kk + 1}:", "    o.a = 5"],
            ["if i % 5 == 2:", "    d.pop(i % 7, None)", "t += len(d)"],
            ["y = i", "del y", "y = 'r' * (i % 3)", "t += len(y)"],
            ["if i % 6 == 0:", "    del lst[:2]", "t += sum(lst)"],
            ["z = [i]", "z = z[0]", "t += z"],
            [f"if i % 4 == 0 and 'q' in vars(o):", "    del o.q", "else:", "    o.q = i", "t += getattr(o, 'q', -1)"],
        ]
        body = [line for op in self.r.sample(ops, self.ri(2, 5)) for line in op]
        lines += ind(body, 2) + ind(self.checkpoint(tag, "t"), 2)
        lines += ["    return t, lst, d, vars(o)", f"_cp('{tag}', {f}({n}))"]
        return lines

    def s_calls(self) -> list[str]:
        u = self.u()
        n = self.count(4, 150)
        f, tag = f"call{u}", f"call{u}"
        lines = [f"def k{u}(a, b=2, *args, c=3, d=None, **kw):",
                 "    s = a + b + c + len(args) + sum(args) + len(kw) + sum(kw.values())",
                 "    if d is not None:", "        s += d", "    return s",
                 f"def p{u}(x, y=1, /, z=2):", "    return x * y - z",
                 f"class M{u}:", "    def __init__(self):", "        self.n = 0",
                 "    def bump(self, by=1, *, scale=1):", "        self.n += by * scale", "        return self.n"]
        calls = ["k{u}(i)", "k{u}(i, 5)", "k{u}(i, c=i)", "k{u}(*(i, 1, 2))", "k{u}(i, **{{'c': 1, 'z': i}})",
                 "k{u}(b=i, a=1, d=3)", "k{u}(i, 1, 2, 3, x=4)", "k{u}(*tp, **kw)", "p{u}(i)", "p{u}(i, 2, z=i)",
                 "m.bump()", "m.bump(i, scale=2)", "bm(2)", "(lambda q, r=3: q * r)(i)", "k{u}(*[i] * 3)",
                 "max(i, 3, key=lambda v: -v)", "sum([i, 1], start=10)", "divmod(i + 7, 3)[0]"]
        chosen = self.r.sample(calls, self.ri(2, 6))
        body = [f"t = (t + {c.format(u=u)}) % 1000003" for c in chosen]
        lines += [f"def {f}(n):", "    t = 0", f"    m = M{u}()", "    bm = m.bump", "    tp = (1, 2)",
                  "    kw = {'c': 4}", "    for i in range(n):"] + ind(body, 2)
        lines += ind(self.checkpoint(tag, "t"), 2)
        lines += ["    return t, m.n", f"_cp('{tag}', {f}({n}))"]
        return lines

    def s_closure(self) -> list[str]:
        u = self.u()
        n = self.count(4, 150)
        tag = f"clo{u}"
        lines = [f"def mk{u}(k):", "    c = 0", "    def inc(x):", "        nonlocal c", "        c += x + k",
                 "        return c", "    return inc",
                 f"def clo{u}(n):", f"    fs = [mk{u}(j) for j in range(3)]", "    lam = [lambda x, j=j: x * j for j in range(4)]",
                 "    late = [lambda: j for j in range(3)]", "    t = 0", "    cell = 0", "    def bump():",
                 "        nonlocal cell", "        cell += 1", "        return cell", "    for i in range(n):"]
        body = self.r.sample(["t += fs[i % 3](i)", "t += lam[i % 4](i)", "t += bump()",
                              "t += (lambda: i * 2)()", "t = t % 1000003", "t += sum(g() for g in late)",
                              "fs.append(mk" + str(u) + "(i)) if i % 10 == 0 else None"], self.ri(2, 5))
        lines += ind(body, 2) + ["    return t, cell, [g() for g in late]", f"_cp('{tag}', clo{u}({n}))"]
        return lines

    def s_rec(self) -> list[str]:
        u = self.u()
        n = self.count(3, 40)
        tag = f"rec{u}"
        lines = [f"def fib{u}(n):", "    return n if n < 2 else fib" + str(u) + "(n - 1) + fib" + str(u) + "(n - 2)",
                 f"def ev{u}(n):", f"    return True if n == 0 else od{u}(n - 1)",
                 f"def od{u}(n):", f"    return False if n == 0 else ev{u}(n - 1)",
                 f"def walk{u}(t):", "    if isinstance(t, list):", f"        return sum(walk{u}(x) for x in t)", "    return t",
                 f"def tw{u}(t):", "    if isinstance(t, list):", "        for x in t:", f"            yield from tw{u}(x)",
                 "    else:", "        yield t",
                 f"def down{u}(n):", "    if n == 0:", "        raise LookupError('bottom')", f"    return down{u}(n - 1) + 1",
                 f"tree{u} = [1, [2, [3, [4, 5]], 6], [[7]], 8]",
                 f"def rec{u}(n):", "    t = 0", "    for i in range(n):"]
        body = self.r.sample([f"t += fib{u}(i % {self.ri(5, 12)})", f"t += ev{u}(i % 25)", f"t += walk{u}(tree{u}) * i",
                              f"t += sum(tw{u}(tree{u}))", "try:\n    t += down" + str(u) + "(i % 20)\nexcept LookupError:\n    t -= 1"],
                             self.ri(1, 3))
        lines += ind([ln for b in body for ln in b.split("\n")], 2) + ["    return t", f"_cp('{tag}', rec{u}({n}))"]
        return lines

    def s_builtins(self) -> list[str]:
        u = self.u()
        n = self.count(4, 100)
        tag = f"bi{u}"
        exprs = ["sum(range(i))", "max(range(i + 1), key=lambda v: v % 7)", "min([i, 3, 9], default=0)",
                 "len(sorted(range(i, 0, -2), reverse=True))", "sum(x for _, x in enumerate(range(i), 1))",
                 "sum(a * b for a, b in zip(range(i), range(i, 0, -1)))", "len(list(reversed(range(i))))",
                 "sum(map(lambda v: v * 2, range(i)))", "len(list(filter(None, range(-3, i))))",
                 "any(v > 5 for v in range(i)) + all(v < 50 for v in range(i))", "divmod(i * 7 + 1, 5)[1]",
                 "pow(i + 2, 11, 1009)", "abs(i - 20)", "int(round(i / 3, 1) * 10)", "int(str(i) * 2)",
                 "len(hex(i) + oct(i) + bin(i))", "ord(chr(i + 945))", "int(isinstance(i, int)) + bool(i)",
                 "(i * 2**61).bit_length()", "sum(sorted([i, -i, i // 2], key=abs))", "hash(i) % 97",
                 "int(float(i) ** 0.5)", "len(range(0, i, 3))", "[1, 2, 3][i % 3]", "int.from_bytes((i % 256).to_bytes(2, 'big'), 'little')"]
        body = [f"t = (t + {e}) % 1000003" for e in self.r.sample(exprs, self.ri(2, 6))]
        lines = [f"def bi{u}(n):", "    t = 0", "    for i in range(n):"] + ind(body, 2)
        lines += ["    return t", f"_cp('{tag}', bi{u}({n}))"]
        return lines

    def s_walrus(self) -> list[str]:
        u = self.u()
        tag = f"wal{u}"
        start = self.ri(2, 300)
        lines = [f"def wal{u}(n):", "    steps = 0", "    while (n := (n // 2 if n % 2 == 0 else 3 * n + 1)) != 1:",
                 "        steps += 1", "    k = 0", "    while True:", "        k += 1", f"        if k * k > {self.ri(10, 400)}:",
                 "            break", "        if k % 3 == 0:", "            continue", "        steps += k", "    else:",
                 "        steps = -1", f"    data = [y for x in range({self.ri(3, 40)}) if (y := x * x % 7) > 2]",
                 "    return steps, k, data", f"_cp('{tag}', [wal{u}(j) for j in range({start}, {start + self.ri(1, 30)})])"]
        return lines

    def s_bound(self) -> list[str]:
        """A loop-carried int walking across 2**46, 2**62/2**63 or 2**64 under every int operation."""
        u = self.u()
        n = self.count(4, 80)
        tag = f"bnd{u}"
        edge = self.pick(("2**46", "-2**46", "2**62", "2**63", "-2**63", "2**64", "2**31", "2**45"))
        start = f"{edge} - {self.ri(0, 6) if self.coin() else n // 2}"
        step = self.pick(("a + 1", "a - 1", "a + i", "a * 2 if i % 8 == 0 else a + 1", "a + (1 << 40)",
                          "a + a // 64 + 1", "-a if i == 3 else a + 1"))
        exprs = ["a + a", "a - i", "a * 3", "-a", "abs(a)", "max(a, i)", "min(a, -i)", "max(a, a)", "a << 1",
                 "a >> 1", "a // 3", "a % 1000", "a & 0xFFFFFFFFFFFF", "a | 1", "a ^ i", "int(a == " + edge + ")",
                 "int(a < " + edge + ")", "a * a % 1000003", "(a + 1) * (a - 1) % 97", "divmod(a, 7)[1]", "a + 2**46",
                 "~a", "a.bit_length()", "a - " + edge, "1 if a > 0 else -1"]
        chosen = self.r.sample(exprs, self.ri(2, 6))
        lines = [f"def bnd{u}(n):", f"    a = {start}", "    out = []", "    t = 0", "    for i in range(n):",
                 f"        a = {step}"]
        for k, e in enumerate(chosen):
            lines.append(f"        v{k} = {e}")
        lines += [f"        t = (t + {' + '.join(f'v{k}' for k in range(len(chosen)))}) % 1000000007",
                  f"        out.append(v{self.ri(0, len(chosen) - 1)})"]
        lines += ["    return a, t, out[-3:]", f"_cp('{tag}', bnd{u}({n}))"]
        return lines

    def s_sink(self) -> list[str]:
        """Allocations in a loop (instances, tuples, lists, floats) that escape only on some exits."""
        u = self.u()
        n = self.count(6, 200)
        tag = f"sink{u}"
        k1, k2 = self.ri(2, 9), self.ri(1, n)
        slots = "    __slots__ = ('x', 'y')" if self.coin(0.4) else "    pass"
        lines = [f"class V{u}:", slots if slots != "    pass" else "    z = 0", "    def __init__(self, x, y):",
                 "        self.x = x", "        self.y = y"]
        if self.coin(0.5):
            lines += ["    def __add__(self, o):", f"        return V{u}(self.x + o.x, self.y + o.y)"]
            step = f"q = p + V{u}(i, {self.pick(('1', '-1', '0.5', 'i % 3'))})"
        else:
            step = f"q = V{u}(p.x + i, p.y {self.pick(('- 1', '* 0.5', '+ i % 3'))})"
        body = [step, self.pick(("t = (q.x, q.y, i)", "t = [q.x, q.y]", "t = (q, (i, q.y))", "t = (q.x * 1.5, -q.y)"))]
        escapes = [
            [f"if i % {k1} == 0:", "    keep.append(t)"],
            [f"if i == {k2}:", "    keep.append(q)"],
            [f"if q.x > {self.ri(10, 5000)}:", "    hits += 1", "    keep.append((q.x, hits))"],
            [f"if i == {k2}:", "    raise_at = i", f"    try:", f"        raise ValueError(t)", "    except ValueError as e:",
             "        keep.append(e.args[0])"],
            [f"if i % {k1} == 1:", f"    q = V{u}(q.y, q.x)"],
            [f"g = (lambda a: a.x)(q)", "hits += g % 7"],
            [f"if i == {k2}:", "    p.y = 2**64"],
        ]
        for e in self.r.sample(escapes, self.ri(1, 3)):
            body += e
        body += ["p = q"]
        lines += [f"def sink{u}(n):", f"    p = V{u}(0, 0)", "    keep = []", "    hits = 0", "    raise_at = -1",
                  "    for i in range(n):"] + ind(body, 2)
        lines += ["    return p.x, p.y, hits, raise_at, keep[-4:], len(keep)", f"_cp('{tag}', sink{u}({n}))"]
        return lines

    def s_calleeloop(self) -> list[str]:
        """A hot loop calling methods that run their own loops over linked objects (deltablue's shape)."""
        u = self.u()
        n = self.count(6, 150)
        tag = f"cl{u}"
        test, action = self.pick((("x.w > lim", "return x"), ("x.w == lim", "break"), ("x.w < 0", "continue")))
        lines = [f"class N{u}:", "    def __init__(self, w, kids):", "        self.w = w", "        self.kids = kids",
                 "    def best(self, lim):", "        x = None", "        for x in self.kids:"]
        lines += [f"            if {test}:", f"                {action}", "        return x",
                  "    def total(self):", "        t = self.w", "        for k in self.kids:", "            t += k.total()",
                  "        return t",
                  f"class L{u}(N{u}):", "    def best(self, lim):", "        return self",
                  "    def total(self):", f"        return self.w * {self.small()}",
                  f"class M{u}(N{u}):", "    def best(self, lim):", "        i = 0", "        while i < len(self.kids):",
                  "            if self.kids[i].w >= lim:", "                return self.kids[i]", "            i += 1",
                  "        return None"]
        lines += [f"def tree{u}(d, w):", "    if d == 0:", f"        return L{u}(w, [])",
                  f"    cls = (N{u}, M{u})[w % 2]",
                  f"    return cls(w, [tree{u}(d - 1, w * 3 + j) for j in range({self.ri(2, 3)})])",
                  f"def cl{u}(n):", f"    root = tree{u}({self.ri(2, 3)}, 1)", "    t = 0", "    for i in range(n):",
                  f"        b = root.best(i % {self.ri(5, 40)})", "        if b is not None:",
                  "            t += b.w + b.total() % 97"]
        if self.coin(0.4):
            lines += [f"        if i == n // 2:", f"            root.kids.append(L{u}(-i, []))"]
        if self.coin(0.4):
            lines += ["        for k in root.kids:", "            nb = k.best(i)", "            t += 0 if nb is None else nb.w % 5"]
        lines += ["    return t", f"_cp('{tag}', cl{u}({n}))"]
        return lines

    def s_genrec(self) -> list[str]:
        """Recursion through `yield from` on fresh generators; genexprs consumed by builtins."""
        u = self.u()
        n = self.count(4, 60)
        tag = f"grec{u}"
        tree = self.pick(("(1, (2, 3), [4, (5, 6)], 7)", "[[1, 2], [3, [4, [5]]]]", "(0, (1, (2, (3, (4,)))))",
                          "[(i, -i) for i in range(5)]"))
        lines = [f"def wk{u}(t):", "    if isinstance(t, (list, tuple)):", "        for x in t:",
                 f"            yield from wk{u}(x)", "    else:", "        yield t",
                 f"def cd{u}(n):", "    if n > 0:", "        yield n", f"        yield from cd{u}(n - 1)",
                 f"def dp{u}(n):", "    if n == 0:", "        return 0", f"    r = yield from dp{u}(n - 1)", "    yield r",
                 "    return r + 1",
                 f"TREE{u} = {tree}",
                 f"def grec{u}(n):", "    t = 0", "    for i in range(n):"]
        uses = [f"t += sum(wk{u}(TREE{u}))", f"t += sum(cd{u}(i % {self.ri(3, 12)}))",
                f"t += all(x > -100 for x in wk{u}(TREE{u})) + any(x == i for x in cd{u}(5))",
                f"t += min((x * i for x in wk{u}(TREE{u})), default=0) + max((x - i for x in cd{u}(i % 7)), default=-1)",
                f"t += len(','.join(str(x) for x in cd{u}(i % 6)))",
                f"t += len(''.join(c for c in 'abcab' if c != 'b'))",
                f"t += sum(dp{u}(i % {self.ri(2, 9)}))",
                f"g = dp{u}(i % 5)\n        while True:\n            try:\n                t += next(g)\n            except StopIteration as e:\n                t += e.value * 100\n                break",
                f"t += sum(x * y for x in cd{u}(3) for y in wk{u}(TREE{u}))",
                f"t += len(list(wk{u}([TREE{u}, [i, [i + 1]]])))"]
        for use in self.r.sample(uses, self.ri(2, 5)):
            lines += ["        " + ln if k == 0 else ln for k, ln in enumerate(use.split("\n"))]
        lines += ["        t = t % 1000003", "    return t", f"_cp('{tag}', grec{u}({n}))"]
        return lines

    def s_async(self) -> list[str]:
        """Coroutines, async generators, `async for`/`async with`, driven by a hand-written send loop."""
        u = self.u()
        n = self.count(3, 60)
        tag = f"as{u}"
        kk = self.ri(1, n)
        lines = [f"class Sl{u}:", "    def __init__(self, v):", "        self.v = v", "    def __await__(self):",
                 "        x = yield self.v", "        return x",
                 f"class Cm{u}:", "    def __init__(self):", "        self.n = 0",
                 "    async def __aenter__(self):", "        self.n += 1", f"        return await Sl{u}(self.n)",
                 "    async def __aexit__(self, et, ev, tb):", "        self.n -= 1", "        return et is ValueError",
                 f"async def leaf{u}(i):", f"    r = await Sl{u}(i)", "    if r % 7 == 3:", "        raise KeyError(r)",
                 "    return r * 2",
                 f"async def ag{u}(n):", "    for i in range(n):", f"        v = await Sl{u}(i)", "        yield v + 1",
                 f"async def body{u}(n):", "    t = 0", "    for i in range(n):"]
        uses = [
            ["try:", f"    t += await leaf{u}(i)", "except KeyError:", "    t -= 1"],
            [f"async for v in ag{u}(i % 5):", "    t += v"],
            [f"t += sum([v async for v in ag{u}(i % 4)])"],
            [f"async with Cm{u}() as d:", "    t += d", f"    if i == {kk}:", "        raise ValueError(i)"],
            [f"g = ag{u}(3)", "t += await g.__anext__()", "await g.aclose()"],
            [f"t += await Sl{u}(i * 3)"],
        ]
        for use in self.r.sample(uses, self.ri(2, 4)):
            lines += ind(use, 2)
        lines += ["        t = t % 1000003", "    return t",
                  f"def drive{u}(coro):", "    sent = None", "    steps = 0", "    try:", "        while True:",
                  "            y = coro.send(sent)", "            steps += 1",
                  f"            sent = {self.pick(('y', 'y + 1', 'steps', '-y'))}", "    except StopIteration as e:",
                  "        return e.value, steps",
                  f"_cp('{tag}', drive{u}(body{u}({n})))"]
        return lines

    def s_widesum(self) -> list[str]:
        """Sums in hot loops that cross 2**46 and 2**63 (and back) at known iterations."""
        u = self.u()
        n = self.count(20, 300)
        tag = f"ws{u}"
        step = self.pick(("2**40", "2**41 + 7", "2**58", "2**60 - 1", "-(2**40)", "3 * 2**39", "i * 2**38"))
        edge = self.pick(("2**46", "2**63", "-(2**46)", "-(2**63)", "2**64"))
        # Cross the edge about halfway, after the loop is compiled, so the exit sees a wide value.
        start = self.pick(("0", "2**46 - 2**41", "2**63 - 2**60", "-(2**46)", "2**62",
                           f"{edge} - ({step.replace('i', str(n // 2))}) * {n // 2}"))
        add = self.coin(0.4)
        upd = f"t = wa{u}(t, {step})" if add else f"t += {step}"
        lines = []
        if add:
            lines += [f"def wa{u}(a, b):", "    c = a + b", f"    if c > {edge}:", "        return c - 1", "    return c"]
        lines += [f"def ws{u}(n):", f"    t = {start}", "    lo = 0", "    hi = 0", "    data = []",
                  "    for i in range(n):", f"        {upd}", f"        if t > 2**46:", "            lo += 1"]
        extra = [["        data.append(t)"], ["        t -= i"], [f"        u = t * {self.pick(('3', '-1', '2'))}", "        lo ^= u & 1"],
                 ["        if i % 50 == 49:", f"            t = -t"], ["        lo += t >> 60"], ["        lo += (t + t) % 1000"],
                 [f"        if t > {edge}:", f"            hi += t - {edge}"], [f"        if t < {edge}:", "            continue",
                                                                           "        hi ^= t & 0xFFFF"],
                 ["        m = max(t, hi)", "        lo += m % 7"]]
        for e in self.r.sample(extra, self.ri(1, 4)):
            lines += e
        lines += ["    return t, lo, hi, sum(data) % (2**61 - 1), len(data)", f"_cp('{tag}', ws{u}({n}))",
                  f"_cp('{tag}b', sum([{step.replace('i', '3')}] * {n}) + sum(range({n})) * 2**45)"]
        return lines

    def s_widerot(self) -> list[str]:
        """Many ints carried around a loop into each other while their sums cross 2**46 and 2**63:
        more values live at the links between the int, wide and big-int traces than registers."""
        u = self.u()
        k = self.ri(3, 34)
        v = [f"q{j}" for j in range(k)]
        # The sums about double every k iterations: enough of them to cross both edges.
        n = k * self.ri(18, 40)
        start = self.pick(("1", "2**30", "2**44", "2**45 + 3", "-(2**44)", "2**61", "-(2**62)"))
        new = self.pick((f"{v[0]} + {v[1]}", f"{v[0]} + {v[-1]}", f"{v[0]} + {v[k // 2]} + 1",
                         f"{v[1]} - {v[0]} * 2", f"{v[0]} + {v[1]} + {v[-1]}", f"{v[0]} + i"))
        lines = [f"def wr{u}(n):", f"    {' = '.join(v)} = {start}", "    for i in range(n):",
                 f"        {', '.join(v)} = {', '.join(v[1:])}, {new}"]
        extra = [["        if i % 97 == 96:", f"            {v[0]} = -{v[0]}"],
                 [f"        if {v[-1]} > 2**63:", f"            {v[k // 2]} -= 1"],
                 [f"        {v[self.ri(0, k - 1)]} ^= i"],
                 [f"        if {v[0]} < -(2**46):", "            continue"]]
        for e in self.r.sample(extra, self.ri(0, 2)):
            lines += e
        lines += [f"    return [{', '.join(v)}]", f"_cp('wr{u}', wr{u}({n}))"]
        return lines

    def s_threads(self) -> list[str]:
        """Two to four threads running generated hot loops; each writes only its own slot."""
        u = self.u()
        k = self.ri(2, 4)
        n = self.count(50, 500)
        tag = f"thr{u}"
        names = ["a", "b", "i", "k"]
        body = [self.istmt(self.pick(("a", "b")), names) for _ in range(self.ri(1, 3))]
        if self.coin(0.5):
            body += [f"if {self.cond(names)}:", "    b = (b + k) % 1000003"]
        if self.coin(0.4):
            body += [f"a = (a + sum(x * k for x in range(i % 5))) % 1000003"]
        lines = ["import threading", f"def tw{u}(k, out, n):", "    a = k", "    b = 0", "    for i in range(n):"]
        lines += ind(body, 2) + ["    out[k] = (a, b)",
                                 f"out{u} = [None] * {k}",
                                 f"ths{u} = [threading.Thread(target=tw{u}, args=(j, out{u}, {n})) for j in range({k})]",
                                 f"for th in ths{u}:", "    th.start()", f"for th in ths{u}:", "    th.join()",
                                 f"del ths{u}, th", f"_cp('{tag}', out{u})"]
        return lines

    def s_defer(self) -> list[str]:
        """Range loops and attribute-store loops left early, by a raise, or resumed after an
        exception, whose loop variable, iterator and stored attributes are read afterwards."""
        u = self.u()
        n = self.count(4, 200)
        tag = f"df{u}"
        k1, k2 = self.ri(1, n), self.ri(1, n)
        big = self.pick(("2**40", "3", "2**61"))
        rng = self.pick((f"range(n)", f"range({self.ri(-3, 3)}, n, {self.ri(1, 3)})", "range(n - 1, -1, -1)",
                         f"range(0, n * {big}, {big})"))
        slots = self.coin(0.3)
        lines = [f"class DS{u}:"] + (["    __slots__ = ('a', 'b', 'c')"] if slots else []) + [
            "    def __init__(self):", "        self.a = 0", "        self.b = 0", "        self.c = None",
            f"def dh{u}(o, i):", "    o.c = i", f"    if i == {k2}:", "        raise KeyError(i)", "    return i & 7",
            f"def df{u}(n):", f"    o = DS{u}()", "    t = 0", "    res = []", "    i = -1",
            f"    for rep in range({self.ri(1, 4)}):", "        try:", f"            for i in {rng}:"]
        body = ["o.a = i", "o.b += i % 1000 * 2", "t += i % 1000"]
        exits = [[f"if i == {k1} + rep:", "    break"], [f"if i == {k2}:", "    raise ValueError(i)"],
                 [f"if i % {self.pick((3, 5))} == 1:", "    continue"], [f"t += dh{u}(o, i)"],
                 ["o.c = (i, t)"], [f"if t > {self.ri(100, 100000)}:", "    o.b = 2**64 + i", "    break"]]
        for e in self.r.sample(exits, self.ri(1, 4)):
            body += e
        lines += ind(body, 4)
        if self.coin(0.4):
            lines += ["            else:", "                res.append(('done', i))"]
        lines += ["        except (ValueError, KeyError) as e:", "            res.append((type(e).__name__, e.args[0], o.a, o.b, i))",
                  "        res.append((i, o.a, o.b, o.c))"]
        tails = [
            ["it = iter(range(n))", "for j in it:", f"    if j == {k1}:", "        break", "res.append((j, len(list(it))))"],
            ["try:", f"    res.append(sum(1 // (x - {k2}) for x in range(n)))", "except ZeroDivisionError as e:",
             "    res.append('zde')"],
            ["try:", f"    res.append(max(dh{u}(o, x) for x in range(n)))", "except KeyError as e:",
             "    res.append(('ke', e.args[0], o.c))"],
            ["w = 0", "while w < n:", "    o.a = w", "    w += 1", f"    if w == {k1}:", "        break", "res.append((w, o.a))"],
            ["g = (x * 2 for x in range(n))", "for v in g:", f"    if v >= {k1}:", "        break", "res.append((v, next(g, None)))"],
        ]
        for tail in self.r.sample(tails, self.ri(1, 3)):
            lines += ind(tail)
        lines += ["    return t, res[-6:], len(res), o.a, o.b", f"_cp('{tag}', df{u}({n}))"]
        return lines

    def s_visitor(self) -> list[str]:
        """`ast.NodeVisitor`'s shape: `visit` → `generic_visit`, whose loop iterates a generator
        (`iter_fields`) created per node, over 4+ node classes with different field tuples;
        a guard on the node class exits inside the inlined generator body (numpy's crash)."""
        u = self.u()
        size = self.pick((60, 150, 300, 600))
        kinds = [("Mod", "('body',)"), ("Call", "('func', 'args', 'keywords')"), ("Name", "('id', 'ctx')"),
                 ("Attr", "('value', 'attr', 'ctx')"), ("BinOp", "('left', 'op', 'right')"), ("Const", "('value', 'kind')"),
                 ("Tup", "('elts', 'ctx')")]
        lines = [f"class Nd{u}:", "    _fields = ()", "    def __init__(self, *args):",
                 "        for f, a in zip(self._fields, args):", "            setattr(self, f, a)"]
        for name, fields in kinds:
            lines += [f"class {name}{u}(Nd{u}):", f"    _fields = {fields}", f"    kname = '{name}'"]
        gen_extra = self.pick((["    n = 0", "    w = 0.5", "    tag = node.kname"], ["    n = 0", "    seen = ()"],
                               ["    n = 0"]))
        lines += [f"def iter_fields{u}(node):"] + gen_extra + [
            "    for field in node._fields:", "        n += 1", "        try:",
            "            yield field, getattr(node, field)", "        except AttributeError:", "            pass"]
        if "    w = 0.5" in gen_extra:
            lines += ["        w = w * 1.5 + n"]
        if "    seen = ()" in gen_extra:
            lines += ["        seen = seen + (field,)"]
        pressure = self.pick(("junk = [field] * 3", "junk = field + str(len(field))", "junk = (field, value)", "junk = None"))
        lines += [f"class V{u}:", "    def visit(self, node):", "        m = getattr(self, 'visit_' + node.kname, self.generic_visit)",
                  "        return m(node)", "    def generic_visit(self, node):",
                  f"        for field, value in iter_fields{u}(node):", f"            {pressure}",
                  "            if isinstance(value, list):", "                for item in value:",
                  f"                    if isinstance(item, Nd{u}):", "                        self.visit(item)",
                  f"            elif isinstance(value, Nd{u}):", "                self.visit(value)",
                  f"class Names{u}(V{u}):", "    def __init__(self):", "        self.n = 0",
                  "    def visit_Name(self, node):", "        self.n += 1", "    def visit_Attr(self, node):",
                  f"        V{u}.generic_visit(self, node)", "        self.n += 1",
                  f"class Calls{u}(V{u}):", "    def __init__(self):", "        self.n = 0", "        self.calls = 0",
                  "    def visit_Call(self, node):", f"        names = Names{u}()", "        names.visit(node.func)",
                  f"        V{u}.generic_visit(self, node)", "        self.n += names.n", "        self.calls += 1",
                  # A deterministic random tree: the generator's state is a local LCG.
                  f"def tree{u}(seed, budget):", "    s = [seed]", "    left = [budget]",
                  "    def rnd(k):", "        s[0] = (s[0] * 1103515245 + 12345) & 0x7FFFFFFF", "        return s[0] % k",
                  "    def node(depth):", "        left[0] -= 1", "        r = rnd(7) if depth < 6 and left[0] > 0 else 2 + rnd(2) * 3",
                  f"        if r == 0:", f"            return Call{u}(node(depth + 1), [node(depth + 1) for _ in range(rnd(3))], [])",
                  f"        if r == 1:", f"            return Attr{u}(node(depth + 1), 'a' + str(rnd(5)), None)",
                  f"        if r == 2:", f"            return Name{u}('n' + str(rnd(9)), None)",
                  f"        if r == 3:", f"            return BinOp{u}(node(depth + 1), '+', node(depth + 1))",
                  f"        if r == 4:", f"            return Tup{u}([node(depth + 1) for _ in range(rnd(4))])",
                  f"        if r == 5:", f"            return Const{u}(rnd(100))",
                  f"        return Const{u}('s', None)",
                  f"    return Mod{u}([node(0) for _ in range({self.ri(3, 8)})])",
                  f"def visit{u}(rounds):", "    out = []", "    for r in range(rounds):", f"        t = tree{u}(r + {self.ri(1, 99)}, {size})",
                  f"        c = Calls{u}()", "        c.visit(t)", "        out.append((c.n, c.calls))", "    return out",
                  f"_cp('vis{u}', visit{u}({self.ri(2, 6)}))"]
        return lines

    def s_astwalk(self) -> list[str]:
        """`ast.NodeVisitor` over real stdlib sources (the same files under the oracle and x2):
        the `iter_fields` generator per node, polymorphic over dozens of node classes."""
        u = self.u()
        pool = ["__future__.py", "_aix_support.py", "_android_support.py", "_apple_support.py",
                "_collections_abc.py", "_colorize.py", "_compat_pickle.py", "_ios_support.py", "_markupbase.py",
                "_osx_support.py", "_py_abc.py", "_sitebuiltins.py", "_threading_local.py", "_weakrefset.py",
                "abc.py", "bisect.py", "cmd.py", "code.py", "codeop.py", "colorsys.py", "contextvars.py", "copy.py",
                "copyreg.py", "filecmp.py", "fnmatch.py", "genericpath.py", "getopt.py", "getpass.py", "glob.py",
                "graphlib.py", "heapq.py", "hmac.py", "keyword.py", "linecache.py", "netrc.py", "opcode.py",
                "operator.py", "queue.py", "reprlib.py", "sched.py", "shlex.py", "stat.py", "stringprep.py",
                "symtable.py", "textwrap.py", "this.py", "timeit.py", "token.py", "tty.py", "types.py", "warnings.py"]
        mods = self.r.sample(pool, self.ri(4, 14))
        record = self.pick(("self.n += 1", "self.seen.append(node.id)", "self.seen.append(len(node.id))"))
        lines = ["import ast", "import os",
                 f"class Nm{u}(ast.NodeVisitor):", "    def __init__(self):", "        self.n = 0", "        self.seen = []",
                 "    def visit_Name(self, node):", f"        {record}",
                 "    def visit_Attribute(self, node):", "        ast.NodeVisitor.generic_visit(self, node)",
                 "        self.n += 1"]
        if self.coin(0.4):
            lines += ["    def visit_Constant(self, node):", "        self.n += isinstance(node.value, str)"]
        lines += [f"class Cl{u}(ast.NodeVisitor):", "    def __init__(self):", "        self.n = 0", "        self.calls = 0",
                  "    def visit_Call(self, node):", f"        nm = Nm{u}()", "        nm.visit(node.func)",
                  "        ast.NodeVisitor.generic_visit(self, node)", "        self.n += nm.n + len(nm.seen)",
                  "        self.calls += 1"]
        if self.coin(0.4):
            lines += ["    def visit_FunctionDef(self, node):", "        self.n += len(node.args.args)",
                      "        ast.NodeVisitor.generic_visit(self, node)"]
        lines += [f"def astw{u}():", "    lib = os.path.dirname(os.__file__)", "    out = []", f"    for m in {mods!r}:",
                  "        p = os.path.join(lib, m)", "        if not os.path.exists(p):", "            continue",
                  "        with open(p, encoding='utf-8') as f:", "            tree = ast.parse(f.read())",
                  f"        v = Cl{u}()", "        v.visit(tree)", "        out.append((m, v.n, v.calls))"]
        if self.coin(0.4):
            lines += ["        out.append(sum(1 for node in ast.walk(tree) for _ in ast.iter_fields(node)))"]
        lines += ["    return out", f"_cp('astw{u}', astw{u}())"]
        return lines

    def s_deeprec(self) -> list[str]:
        """Recursion close to the recursion limit, then a hot function whose tail falls into a
        loop with inlined callees (runtime loop-tail links must cover the deep stack)."""
        u = self.u()
        n = self.count(5, 120)
        margins = sorted(self.r.sample(range(12, 90), self.ri(2, 4)))
        inner = self.pick(("x * 2 + 1", "(x ^ 5) & 1023", "x - 3 if x > 3 else x + 7"))
        lines = ["import sys",
                 f"def in{u}(x):", f"    return {inner}",
                 f"def hp{u}(v, k=2):", f"    return in{u}(v) - v * k",
                 f"def hot{u}(n, s):", f"    t = s % 11", "    q = [t]",
                 "    for i in range(n):", f"        t = (t + hp{u}(i) + in{u}(t % 7)) % 1000003"]
        if self.coin(0.5):
            lines += [f"        if i % {self.pick((4, 9))} == 0:", "            q.append(t)"]
        lines += ["    return t + len(q)",
                  f"def dn{u}(d, n):", "    if d == 0:", f"        return sum(hot{u}(n, j) for j in range({self.ri(1, 4)}))",
                  f"    return dn{u}(d - 1, n) + (d & 1)",
                  f"def deep{u}():", "    lim = sys.getrecursionlimit()", "    out = []",
                  f"    for m in {margins!r}:", f"        out.append(dn{u}(lim - m, {n}))",
                  "    try:", f"        dn{u}(lim + 5, 1)", "    except RecursionError:", "        out.append('deep')",
                  f"    out.append(dn{u}(5, {n}))", "    return out",
                  f"_cp('deep{u}', deep{u}())"]
        return lines

    def s_warn(self) -> list[str]:
        """`warnings.warn` in hot loops under `catch_warnings(record=True)`, filters changed mid-loop."""
        u = self.u()
        n = self.count(6, 150)
        tag = f"wn{u}"
        k1, k2 = self.ri(1, n), self.ri(1, n)
        cat = self.pick(("UserWarning", "DeprecationWarning", "RuntimeWarning", f"W{u}"))
        lines = ["import warnings", f"class W{u}(UserWarning):", "    pass",
                 f"def wf{u}(i):", f"    if i % {self.pick((2, 3, 5))} == 0:",
                 f"        warnings.warn('w' + str(i % 4), {cat}, stacklevel={self.ri(1, 2)})", "    return i * 2",
                 f"def wn{u}(n):", "    t = 0", "    errs = 0", "    with warnings.catch_warnings(record=True) as log:",
                 f"        warnings.simplefilter('{self.pick(('always', 'default', 'once'))}')", "        for i in range(n):",
                 "            try:", f"                t += wf{u}(i)", "            except Warning as e:",
                 "                errs += 1", f"            if i == {k1}:", f"                warnings.simplefilter('error', {cat})",
                 f"            if i == {k2}:", f"                warnings.simplefilter('ignore')"]
        if self.coin(0.4):
            lines += [f"            if i == {k2} + 1:", f"                warnings.filterwarnings('always', message='w1')"]
        lines += ["    return t, errs, len(log), [(str(w.message), w.category.__name__) for w in log[-5:]]",
                  f"_cp('{tag}', wn{u}({n}))"]
        return lines

    def s_with(self) -> list[str]:
        u = self.u()
        n = self.count(4, 120)
        tag = f"with{u}"
        m = self.pick((2, 3, 5))
        lines = [f"class CM{u}:", "    def __init__(self):", "        self.depth = 0", "        self.log = []",
                 "    def __enter__(self):", "        self.depth += 1", "        return self.depth",
                 "    def __exit__(self, et, ev, tb):", "        self.depth -= 1",
                 "        if et is not None:", "            self.log.append(et.__name__)",
                 f"        return et is KeyError",
                 f"def with{u}(n):", f"    cm = CM{u}()", "    t = 0", "    for i in range(n):",
                 "        with cm as d:", "            t += d + i",
                 f"            if i % {m} == 0:", "                raise KeyError(i)",
                 "            t += 1"]
        if self.coin(0.5):
            lines += ["        try:", "            with cm:", f"                if i % {m + 2} == 1:",
                      "                    raise ValueError(i)", "        except ValueError:", "            t -= 1"]
        if self.coin(0.5):
            lines += ["        with cm as d1, cm as d2:", "            t += d1 * d2"]
        lines += ["    return t, cm.depth, cm.log[-4:], len(cm.log)", f"_cp('{tag}', with{u}({n}))"]
        return lines

    def s_attrs(self) -> list[str]:
        """Instances whose attribute sets grow and shrink inside a loop (shape transitions)."""
        u = self.u()
        n = self.count(6, 150)
        tag = f"attr{u}"
        k = self.ri(2, 9)
        lines = [f"class AT{u}:", "    pass", f"class AS{u}(AT{u}):", "    z = 5",
                 f"def attr{u}(n):", f"    objs = [AT{u}() if j % 2 else AS{u}() for j in range({self.ri(1, 4)})]", "    t = 0",
                 "    for i in range(n):", "        o = objs[i % len(objs)]",
                 f"        setattr(o, 'a' + str(i % {k}), i)", "        o.b = getattr(o, 'b', 0) + 1",
                 f"        t += o.b + getattr(o, 'a' + str((i + 1) % {k}), -1) + getattr(o, 'z', 0)"]
        if self.coin(0.5):
            lines += [f"        if i % {k + 1} == 0 and hasattr(o, 'a0'):", "            del o.a0"]
        if self.coin(0.4):
            lines += [f"        if i == n // 2:", f"            AT{u}.z = -1"]
        if self.coin(0.4):
            lines += [f"        o.__dict__['c'] = i", "        t += o.c"]
        lines += ["    return t, [sorted(vars(o).items()) for o in objs]", f"_cp('{tag}', attr{u}({n}))"]
        return lines

    def s_match(self) -> list[str]:
        u = self.u()
        n = self.count(4, 100)
        tag = f"mt{u}"
        lines = [f"class Pt{u}:", "    __match_args__ = ('x', 'y')", "    def __init__(self, x, y):", "        self.x = x",
                 "        self.y = y",
                 f"def mt{u}(n):", "    t = 0",
                 f"    items = [(1, 2), [3], {{'k': 4}}, Pt{u}(5, 6), 'str', 7.5, None, (8, 9, 10)]",
                 "    for i in range(n):", "        v = items[i % len(items)] if i % 5 else i",
                 "        match v:", "            case (a, b):", "                t += a * b",
                 "            case [a]:", "                t += a", "            case {'k': kv}:", "                t += kv",
                 f"            case Pt{u}(x, y) if x < y:", "                t += x + y", "            case str() as s:",
                 "                t += len(s)", "            case int(q) if q % 2:", "                t += q",
                 "            case float():", "                t += 1", "            case (a, *rest):", "                t += len(rest)",
                 "            case _:", "                t -= 1", "    return t", f"_cp('{tag}', mt{u}({n}))"]
        return lines

    def s_agen(self) -> list[str]:
        """Async generators and awaits of completed (or failed, cancelled) futures in hot loops,
        under a real event loop or a hand-written send loop."""
        u = self.u()
        n = self.count(8, 120)
        tag = f"ag{u}"
        k1, k2 = self.ri(1, n - 1), self.ri(1, n - 1)
        lines = ["import asyncio", f"lp{u} = asyncio.new_event_loop()",
                 f"def done{u}(v, how=0):", f"    f = lp{u}.create_future()", "    if how == 1:",
                 "        f.set_exception(KeyError(v))", "    elif how == 2:", "        f.cancel()", "    else:",
                 "        f.set_result(v)", "    return f",
                 f"async def src{u}(n, f):", "    for j in range(n):", "        v = await f", "        if j % 3 == 2:",
                 "            await asyncio.sleep(0)" if self.coin(0.5) else "            v += 1",
                 "        try:", "            got = yield v + j", "        except ValueError as e:", "            yield -len(e.args)",
                 "        if got is not None:", "            yield got * 2",
                 f"async def body{u}(n):", "    t = 0", f"    shared = done{u}(5)", "    log = []",
                 "    for i in range(n):"]
        uses = [
            [f"t += await done{u}(i)"],
            ["t += await shared"],
            ["try:", f"    t += await done{u}(i, i % 3)", "except KeyError as e:", "    t -= e.args[0]",
             "except asyncio.CancelledError:", "    t += 1000"],
            [f"async for v in src{u}(i % 5, shared):", "    t += v"],
            [f"t += sum([v async for v in src{u}(i % 4, done{u}(i))])"],
            [f"g = src{u}(3, shared)", "t += await g.__anext__()", "t += await g.asend(i)", "await g.aclose()"],
            [f"g = src{u}(4, done{u}(i))", "t += await anext(g)", "t += await g.athrow(ValueError(i, i))", "await g.aclose()"],
            [f"t += await anext(src{u}(i % 3, shared), -7)"],
            [f"if i == {k1}:", f"    shared = done{u}(-i)"],
            [f"if i % 7 == {k2 % 7}:", f"    t += await asyncio.ensure_future(src{u}(2, shared).__anext__())"],
            [f"t += max([v async for v in src{u}(3, done{u}(i)) if v % 2], default=0)"],
            ["log.append(t % 97)"],
        ]
        for use in self.r.sample(uses, self.ri(3, 6)):
            lines += ind(use, 2)
        lines += ["        t = t % 1000003", "    return t, log[-5:]"]
        if self.coin(0.5):
            lines += [f"_cp('{tag}', lp{u}.run_until_complete(body{u}({n})))"]
        else:
            # Without a running loop: only awaits that never suspend (completed futures).
            lines += [f"async def plain{u}(n):", "    t = 0", f"    fs = [done{u}(j) for j in range(5)]",
                      "    for i in range(n):", "        t += await fs[i % 5]", f"        f = done{u}(i, i % 2)",
                      "        try:", "            t += await f", "        except KeyError:", "            t -= 3",
                      f"        if i == {k1}:", f"            fs[0] = done{u}(100)",
                      "    return t",
                      f"def drive{u}(coro):", "    try:", "        coro.send(None)", "    except StopIteration as e:",
                      "        return e.value", "    coro.close()", "    return 'suspended'",
                      f"_cp('{tag}', drive{u}(plain{u}({n})))",
                      f"_cp('{tag}b', lp{u}.run_until_complete(body{u}({self.count(3, 40)})))"]
        lines.append(f"lp{u}.close()")
        return lines

    def s_genexpr(self) -> list[str]:
        """`sorted`/`min`/`max`/`sum`/`any`/`all`/`set`/`dict`/`tuple` over generator expressions and
        nested `join(<genexpr>)` in hot loops; short-circuits leave generators suspended."""
        u = self.u()
        n = self.count(6, 150)
        tag = f"gx{u}"
        k = self.ri(1, n - 1)
        exprs = [
            "sum(x * x for x in range(i % 13))",
            "sum(x for x in (y * 2 for y in range(i % 9)) if x % 3)",
            "max((x % 11 for x in data), default=-1)",
            "min((x for x in data if x > i % 7), default=99)",
            "min((x for x in data), key=lambda v: (v % 5, -v))",
            "max(x - i for x in data)",
            "len(sorted((x % 17 for x in data), reverse=True))",
            "sorted(x * w for x in data)[len(data) // 2]",
            "any(x > i for x in data)",
            "all(x != i % 10 for x in data) * 2",
            "any(x % 2 for x in (y for y in data if y > 3))",
            "len(set(x % 6 for x in data))",
            "sum(dict((x % 5, x) for x in data).values())",
            "len({x: str(x) for x in data if x % 2})",
            "len(','.join(str(x) for x in data))",
            "len(''.join(''.join(c for c in s if c != 'a') for s in words))",
            "len('-'.join(w[: i % 4] for w in words))",
            "len(' '.join(f'{x}:{w}' for x, w in zip(data, words)))",
            "sum(tuple(x for x in range(i % 6)))",
            "sum(len(s) for s in (w * (i % 3) for w in words))",
            "sum(x for row in grid for x in row if x % 3 == 0)",
            "next((x for x in data if x > 7), -5)",
            "sum(1 for c in str(i * 2**61) if c in '13579')",
            "int(sum(x / 4 for x in data))",
            "max((len(w), w) for w in words)[0]",
        ]
        body = []
        for e in self.r.sample(exprs, self.ri(3, 7)):
            body.append(f"t = (t + {e}) % 1000003")
        if self.coin(0.4):
            body = ["try:", f"    t += sum(10 // (x - {self.ri(0, 9)}) for x in data)", "except ZeroDivisionError:",
                    "    t -= 1"] + body
        muts = [["data.append(i % 23)"], ["w = -w"], ["words.append(words.pop(0) + 'a')"],
                ["data[i % len(data)] = i"], ["grid[i % 3].append(i)"], [f"data = list(range(i % 12, -3, -1))"],
                ["words.reverse()"], ["w = 2.5"]]
        for mut in self.r.sample(muts, self.ri(1, 3)):
            body += [f"if i % {self.pick((3, 5, 7))} == {self.ri(0, 2)} or i == {k}:"] + ind(mut)
        lines = [f"def gx{u}(n):", "    t = 0", "    w = 3", f"    data = [{', '.join(str(self.ri(-5, 30)) for _ in range(self.ri(1, 7)))}]",
                 f"    words = [{', '.join(self.r.sample(STRS, self.ri(1, 5)))}]",
                 "    grid = [[1, 2], [3], [4, 5, 6]]", "    for i in range(n):"]
        lines += ind(body, 2) + ind(self.checkpoint(tag, "t"), 2)
        lines += ["    return t, len(data), len(words)", f"_cp('{tag}', gx{u}({n}))"]
        return lines

    def s_fpow(self) -> list[str]:
        """Float `**` with constant exponents (negative bases, NaN, inf, overflow, 0 ** -1) and
        `range` iteration with huge or negative steps. Powers are observed to 13 significant
        digits: a half-integer power is correctly rounded in x2 and the C library's in the
        oracle, one unit in the last place apart about once in a thousand (ADR 0160)."""
        u = self.u()
        n = self.count(6, 120)
        tag = f"fp{u}"
        exps = ("2", "3", "0.5", "-1", "-2", "0", "1", "2.0", "-0.5", "1.5", "3.0", "-3", "0.0", "10", "(1/3)", "-1.0", "4")
        bases = ("x", "-x", "x - 3.5", "x * 1e150", "x / 1e160", "float(i)", "-float(i)", "x * 0.0",
                 "nan", "inf", "-inf", "(i % 3 - 1) * 1e308", "i", "i - 4", "2**63 * x")
        fns = ("{b} ** {e}", "pow({b}, {e})", "math.pow({b}, {e})", "({b}) ** {e} if i % 2 else ({b}) ** 2")
        body = []
        for _ in range(self.ri(2, 5)):
            expr = self.pick(fns).format(b=f"({self.pick(bases)})", e=self.pick(exps))
            body += ["try:", f"    v = {expr}", "    if type(v) is complex:", "        acc.append(('c', round(v.real, 6), round(v.imag, 6)))",
                     "    elif v != v:", "        acc.append('nan')", "    else:", "        acc.append(v if type(v) is int else float('%.13g' % v))",
                     "except (ZeroDivisionError, OverflowError, ValueError) as e:",
                     "    acc.append(type(e).__name__)"]
        if self.coin(0.5):
            body += [f"if i == {self.ri(1, n - 1)}:", f"    x = {self.pick(('nan', 'inf', '-0.0', '1e300', '-2.5', '3'))}"]
        body += ["x = x * 1.25 + 0.5 if x == x and abs(x) < 1e6 else 1.5"]
        rng = self.pick(("range(0, 2**70, 2**66)", "range(2**63 - 5, 2**63 + 5)", "range(-2**63, -2**63 + 7)",
                         "range(10, -10, -3)", "range(2**62, -2**62, -2**61)", "range(0, -2**64, -2**62)",
                         "range(-5, 2**64, 2**63 + 1)", "range(i, -1, -7)", "range(2**46 - 3, 2**46 + 3)",
                         "range(1, i * 2**60, 2**61)", "range(i % 5, 40, -1)", "range(-i, i, i % 4 + 1)"))
        rbody = [f"r = {rng}", "for j in r:", "    s = (s + j) % (2**89 - 1)", "    c += 1",
                 "if len(r):", "    s ^= (r[-1] + r[0]) & 0xFFFFFFFFFFFFFFFF", "    c += (r[0] in r) + (r[-1] + 1 in r)",
                 "for j in reversed(r):", "    s = (s * 3 + j) % (2**61 - 1)", "    break"]
        if self.coin(0.4):
            rbody += ["try:", "    c += len(range(-2**63, 2**63, i % 3 + 1))", "except OverflowError:", "    c -= 1"]
        lines = ["import math", "nan = float('nan')", "inf = float('inf')",
                 f"def fp{u}(n):", "    acc = []", "    s = c = 0", f"    x = {self.flt()}", "    for i in range(n):"]
        lines += ind(body, 2) + ind(rbody, 2) + ind(self.checkpoint(tag, "acc[-3:]"), 2)
        lines += ["    return acc[-12:], len(acc), s, c", f"_cp('{tag}', fp{u}({n}))"]
        return lines

    def s_fpair(self) -> list[str]:
        """Independent `math.sqrt` calls and float divisions in one loop body, their operands
        computed first: a trace packs them two at a time (ADR 0171). The operands turn
        negative, zero, NaN, infinite, subnormal or huge after the loop is compiled, so the
        root's and the divisor's guards fail behind an operation that already ran. Square root
        and division are correctly rounded everywhere: results are observed exactly."""
        u = self.u()
        n = self.count(8, 200)
        tag = f"fq{u}"
        vals = ("x", "y", "x + y", "x * y", "y - x", "float(i)", "x * 1e-300", "y * 1e300", "abs(x) + 0.5",
                "i * 0.25 + 1.0", "x * x + y * y", "-y")
        k = self.ri(2, 5)
        body = [f"v{j} = {self.pick(vals)}" for j in range(k)]
        results = []
        for j in range(k):
            other = self.ri(0, k - 1)
            form = self.pick(("math.sqrt(v{j})", "v{o} / v{j}", "{c} / v{j}", "math.sqrt(v{j}) / v{o}",
                              "{c} / (v{j} * math.sqrt(v{j}))", "math.sqrt(v{j} * v{j} + v{o} * v{o})"))
            body.append(f"r{j} = " + form.format(j=j, o=other, c=self.pick(("1.0", "0.01", "-2.5", "x"))))
            results.append(f"r{j}")
        if self.coin(0.5):
            body.append(f"t += {' + '.join(results)}")
        loop = ["try:"] + ind(body) + [f"    acc.append(({', '.join(results)},))",
                                      "except (ZeroDivisionError, ValueError, OverflowError) as e:",
                                      "    acc.append(type(e).__name__)"]
        specials = ("-1.0", "0.0", "-0.0", "nan", "inf", "-inf", "5e-324", "1e308", "-1e-310", "2.0")
        for _ in range(self.ri(1, 3)):
            loop += [f"if i == {self.ri(1, n - 1)}:", f"    {self.pick(('x', 'y'))} = {self.pick(specials)}"]
        loop += ["x = x + 0.5 if x == x and abs(x) < 1e6 else 1.5", "y = y * 1.5 - 0.25 if y == y and abs(y) < 1e6 else 0.75"]
        lines = ["import math", "nan = float('nan')", "inf = float('inf')",
                 f"def fq{u}(n):", "    acc = []", "    t = 0.0", f"    x = {self.flt()}", f"    y = {self.flt()}",
                 "    for i in range(n):"]
        lines += ind(loop, 2) + ind(self.checkpoint(tag, "acc[-3:]"), 2)
        lines += ["    return acc[-12:], len(acc), t", f"_cp('{tag}', fq{u}({n}))"]
        return lines

    def s_alias(self) -> list[str]:
        """Stores through two names that start as distinct objects and become the same object
        after the loop is compiled (`a is b` true at run time), and row-aliased nested lists."""
        u = self.u()
        n = self.count(8, 150)
        tag = f"al{u}"
        k = self.ri(2, n - 1)
        lines = [f"class AO{u}:", "    def __init__(self, v):", "        self.x = v", "        self.y = -v",
                 f"class AS{u}:", "    __slots__ = ('x', 'y')", "    def __init__(self, v):", "        self.x = v",
                 "        self.y = -v"]
        kinds = [
            (f"AO{u}(1)", f"AO{u}(2)", ["a.x = i", "b.x = -i", "t += a.x * 3 + b.x", "a.y += 1", "t += b.y"]),
            (f"AS{u}(1)", f"AS{u}(2)", ["a.x = i", "b.x = i * 2", "t += a.x - b.x", "b.y = a.x", "t += a.y"]),
            ("[0, 0, 0]", "[0, 0, 0]", ["a[0] = i", "b[0] = -i", "t += a[0] * 5 + b[0]", "a.append(i)", "t += len(b)",
                                        "if len(b) > 3:\n    del b[-1]", "a[1] += b[0]", "t += a[1]"]),
            ("{'k': 0}", "{'k': 0}", ["a['k'] = i", "b['k'] = i * 7", "t += a['k']", "b['z'] = i", "t += len(a)",
                                      "a.pop('z', None)", "t += b.get('k', 0)"]),
            ("bytearray(4)", "bytearray(4)", ["a[0] = i % 256", "b[0] = (i * 3) % 256", "t += a[0] + b[0]"]),
        ]
        mk_a, mk_b, ops = self.pick(kinds)
        how = self.pick((f"b = a if i >= {k} else other", f"if i == {k}:\n    b = a",
                         f"a, b = (b, b) if i == {k} else (a, b)", f"b = pair[i >= {k}]"))
        body = [line for op in [how] + ops[: self.ri(2, len(ops))] for line in op.split("\n")]
        body += ["t += (a is b) * 1000", "t %= 1000003"]
        if self.coin(0.5):
            body += [f"if i % {self.pick((5, 9))} == 0:", "    b = other"]
        if self.coin(0.4):
            body += ["h = helper(a, b, i)", "t += h"]
        lines += [f"def al{u}(n):", "    t = 0", f"    a = {mk_a}", f"    other = {mk_b}", "    b = other",
                  "    pair = (other, a)",
                  "    def get(p):",
                  "        return p.x if hasattr(p, 'x') else p['k'] if type(p) is dict else p[0]",
                  "    def helper(p, q, i):",
                  "        p0 = get(p)",
                  "        if hasattr(q, 'x'):", "            q.x = p0 + 1", "        elif type(q) is dict:", "            q['k'] = p0 + 1",
                  "        else:", "            q[0] = (p0 + 1) % 256",
                  "        return get(p) - p0 if i % 2 else 0",
                  "    for i in range(n):"]
        lines += ind(body, 2) + ind(self.checkpoint(tag, "t"), 2)
        lines += ["    return t, a, b, a is b", f"_cp('{tag}', al{u}({n}))"]
        rows = self.ri(2, 4)
        lines += [f"def ar{u}(n):", f"    m = [[0] * 3] * {rows}", f"    q = [[0] * 3 for _ in range({rows})]", "    t = 0",
                  "    for i in range(n):", f"        m[i % {rows}][i % 3] += i", f"        q[i % {rows}][i % 3] += i",
                  f"        t += m[(i + 1) % {rows}][i % 3] - q[(i + 1) % {rows}][i % 3]",
                  f"        if i == {k}:", "            m[0] = q[1]", "    return t, m, q", f"_cp('{tag}r', ar{u}({n}))"]
        return lines

    def s_initmut(self) -> list[str]:
        """Instantiation in a hot loop while `__init__`/`__new__` are replaced or deleted and
        builtins are shadowed (module globals and the `builtins` module) mid-loop."""
        u = self.u()
        n = self.count(8, 150)
        tag = f"im{u}"
        pts = self.switch_points(n, 4)
        lines = ["import builtins",
                 f"class IB{u}:", "    def __init__(self, v, w=1):", "        self.v = v + w",
                 f"class IC{u}(IB{u}):", "    def __init__(self, v, w=2):", "        super().__init__(v * 2, w)",
                 "        self.k = 1",
                 f"class ID{u}(IC{u}):", "    __slots__ = ()" if self.coin(0.3) else "    z = 3",
                 f"def init2{u}(self, v, w=3):", "    self.v = -v", "    self.k = w",
                 f"def init3{u}(self, v, w=4):", "    if v % 11 == 5:", "        raise KeyError(v)", "    self.v = v * w",
                 f"def new2{u}(cls, *a, **kw):", "    o = object.__new__(cls)", "    o.n = len(a)", "    return o",
                 f"def mylen{u}(x):", "    return 1000 + x.__len__()",
                 f"def myabs{u}(x):", "    return -x if x > 0 else x"]
        muts = [
            [f"IC{u}.__init__ = init2{u}"],
            [f"IC{u}.__init__ = init3{u}"],
            [f"if '__init__' in IC{u}.__dict__:", f"    del IC{u}.__init__"],
            [f"IB{u}.__init__ = init2{u}"],
            [f"IC{u}.__new__ = new2{u}"],
            [f"cls = ID{u}"],
            [f"cls = IB{u}"],
            [f"globals()['len'] = mylen{u}"],
            ["globals().pop('len', None)"],
            [f"builtins.abs = myabs{u}"],
            ["builtins.abs = _abs0"],
            [f"globals()['isinstance'] = lambda o, c: type(o).__name__ == 'IC{u}'"],
            ["globals().pop('isinstance', None)"],
        ]
        body = ["try:", "    o = cls(i)", "except KeyError:", "    t -= 1", "    continue",
                "t += getattr(o, 'v', 0) + getattr(o, 'k', 0) + getattr(o, 'n', 0)",
                "t += len([i, i]) + abs(i - 50) + isinstance(o, IB" + str(u) + ")", "t %= 1000003"]
        for p, mut in zip(pts, self.r.sample(muts, len(pts))):
            body += [f"if i == {p}:"] + ind(mut)
        lines += [f"def im{u}(n):", "    t = 0", f"    cls = IC{u}", "    for i in range(n):"]
        lines += ind(body, 2) + ind(self.checkpoint(tag, "t"), 2)
        lines += ["    return t, type(o).__name__",
                  "_abs0 = builtins.abs",
                  "try:", f"    _cp('{tag}', im{u}({n}))", "finally:", "    builtins.abs = _abs0",
                  "    globals().pop('len', None)", "    globals().pop('isinstance', None)"]
        if self.coin(0.5):
            lines += [f"_cp('{tag}b', im{u}({self.count(3, 40)}))", "builtins.abs = _abs0",
                      "globals().pop('len', None)", "globals().pop('isinstance', None)"]
        return lines

    def s_reimport(self) -> list[str]:
        """Native (and Python) modules deleted from `sys.modules` and imported again, or reloaded,
        in the middle of a hot loop that keeps calling through the old and the new module."""
        u = self.u()
        n = self.count(8, 120)
        tag = f"ri{u}"
        mods = [("math", "m.isqrt(i * 7 + 1) + int(m.floor(m.sqrt(i)))"),
                ("_struct", "m.unpack('<q', m.pack('<q', i * 2**40))[0] % 1000003"),
                ("_bisect", "m.bisect_left(L, i % 40)"),
                ("_heapq", "(m.heappush(L, i) or m.heappop(L)) % 1000"),
                ("zlib", "m.crc32(b'abc' * (i % 5)) % 1000003"),
                ("binascii", "m.crc_hqx(b'xy' * (i % 4), i)"),
                ("array", "sum(m.array('q', [i, i * 2, -i]).tolist())"),
                ("_random", "int(m.Random(i).random() * 1000)"),
                ("unicodedata", "len(m.category(chr(i % 500 + 32)))"),
                ("_json", "len(m.encode_basestring_ascii('x\\u00e9%d' % i))"),
                ("_decimal", "len(str(m.Decimal(i) / m.Decimal(7)))"),
                ("itertools", "sum(m.islice(m.count(i), 4))"),
                ("_operator", "m.add(i, 3) * m.index(2)"),
                ("_collections", "len(m.deque(range(i % 9), 4))")]
        picks = self.r.sample(mods, self.ri(1, 3))
        k = self.ri(2, n - 1)
        lines = ["import sys", "import importlib", "import bisect as _bis" + str(u)]
        for j, (name, _) in enumerate(picks):
            lines.append(f"rm{u}_{j} = importlib.import_module('{name}')")
        lines += [f"def ri{u}(n):", "    t = 0", "    L = list(range(0, 40, 3))", f"    old = [{', '.join(f'rm{u}_{j}' for j in range(len(picks)))}]",
                  "    cur = list(old)", "    for i in range(n):"]
        body = []
        for j, (name, expr) in enumerate(picks):
            body += [f"m = cur[{j}]", f"t += {expr}", f"m = old[{j}]", f"t += {expr}"]
            body += [f"if i == {self.pick((k, self.ri(2, n - 1)))}:", f"    sys.modules.pop('{name}', None)",
                     f"    cur[{j}] = importlib.import_module('{name}')"]
        if self.coin(0.4):
            body += [f"t += _bis{u}.bisect_right(L, i % 50)", f"if i == {self.ri(2, n - 1)}:", f"    importlib.reload(_bis{u})"]
        body += ["t %= 1000003"]
        lines += ind(body, 2) + ind(self.checkpoint(tag, "t"), 2)
        lines += ["    return t", f"_cp('{tag}', ri{u}({n}))"]
        return lines

    def s_iteralias(self) -> list[str]:
        """One iterator, list, dict or object reached through two arguments or names: `zip(it, it)`,
        `map(f, it, it)`, `chain(it, it)`, nested loops and `next(it)` inside a loop over the same
        iterator, `a = b = []`, `f(x, x)` mutating through one parameter and reading the other, and
        lists and dicts iterated while written through an alias; run from a hot outer loop."""
        u = self.u()
        n = self.count(8, 120)
        tag = f"ia{u}"
        m = self.ri(3, 11)
        seqs = (f"tuple(range(i % {m} + {self.ri(0, 3)}))", f"[str(j) for j in range(i % {m} + 1)]",
                f"'abcdefghij'[: i % {m} + 2]", f"range(i % {m}, i % {m} + {self.ri(2, 9)})",
                f"list(dict.fromkeys(range(i % {m} + 3)))", f"gsrc{u}(i % {m} + 2)",
                f"('-a', i, '-b', i + 1, '-c', '{self.ri(0, 9)}')")
        uses = [
            ["it = iter(seq)", "for a, b in zip(it, it):", "    t += len(repr((a, b)))"],
            ["it = iter(seq)", "d = dict(zip(it, it))", "t += len(d) + len(str(sorted(d.items(), key=repr)))"],
            ["it = iter(seq)", "t += len(list(zip(it, it, it)))"],
            ["it = iter(seq)", "t += sum(1 for _ in map(lambda x, y: (x, y), it, it))"],
            ["it = iter(seq)", "for x in itertools.chain(it, it):", "    t += len(str(x))"],
            ["it = iter(seq)", "for x in it:", "    for y in it:", "        t += len(str(y))", "        break",
             "    t += len(str(x))"],
            ["it = iter(seq)", "for x in it:", "    t += len(str(next(it, '')))"],
            ["it = iter(seq)", "for k, x in enumerate(it):", "    if k % 2:", "        next(it, None)", "    t += k"],
            ["it = iter(seq)", "t += len(sorted(zip(it, it), key=repr))"],
            ["a = b = []", "a.append(i)", "b.append(-i)", "t += len(a) + sum(b) + (a is b)"],
            ["lst = list(range(i % 7 + 2))", f"t += mut{u}(lst, lst)"],
            ["lst = [0] * (i % 5 + 2)", "al = lst", "for k, x in enumerate(lst):", "    al[(k + 1) % len(al)] = x + k",
             "    t += x"],
            ["lst = list(range(i % 4 + 1))", "al = lst", "for x in lst:", "    if len(al) < 9:", "        al.append(x + 1)",
             "    t += x"],
            ["d = dict.fromkeys(range(i % 6 + 1), 0)", "dd = d", "for k in d:", "    dd[k] = k * 2", "    t += d[k]"],
            [f"o = Ob{u}()", f"t += omut{u}(o, o)"],
            ["it = iter(seq)", "t += len(list(itertools.islice(zip(it, it), 2)))", "t += sum(1 for _ in it)"],
            ["it = iter(seq)", "for a, r, b in zip(it, range(i % 9 + 1), it):", "    t += len(repr((a, b))) + r"],
            ["it = iter(seq)", "for a, b, c in zip(it, iter(seq), it):", "    t += len(repr((a, b, c)))"],
            # the same helper first with distinct iterators, then (after the switch point) with one
            ["p = iter(seq)", f"q = p if i > {self.ri(2, n - 1)} else iter(seq)", f"t += zz{u}(p, q)"],
            [f"if i % 2:", f"    t += zz{u}(iter(seq), iter(seq))", "else:", "    it = iter(seq)",
             f"    t += zz{u}(it, it)"],
            [f"x = pa{u} if i % 3 else pb{u}", f"y = pa{u} if i % {self.pick((2, 4, 5))} else pa{u}[:]",
             "x[i % len(x)] = y[(i + 1) % len(y)] + 1", "t += x[i % len(x)] + y[i % len(y)]"],
            [f"d1 = dd{u}", f"d2 = dd{u} if i % 2 else dict(dd{u})", "k = i % 5", "d1[k] = d2.get(k, 0) + 1",
             "t += d1[k] + d2.get(k, 0)"],
            [f"s1 = ss{u}", f"s2 = ss{u} if i % 3 != 1 else set(ss{u})", "s1.add(i % 7)", "s2.discard((i + 3) % 7)",
             "t += (i % 7 in s2) + (i % 7 in s1) * 2 + len(s1) - len(s2)"],
        ]
        lines = ["import itertools",
                 f"def gsrc{u}(k):", "    for j in range(k):", "        yield j * 3",
                 f"def mut{u}(p, q):", "    p.append(len(q))", "    q[0] += 1", "    return p[0] + len(q) + p[-1]",
                 f"class Ob{u}:", "    def __init__(self):", "        self.x = 1", "        self.y = 2",
                 f"def omut{u}(p, q):", "    p.x += 1", "    q.y = p.x * 2", "    return q.x + p.y",
                 f"def zz{u}(p, q):", "    s = 0", "    for a, b in zip(p, q):", "        s += len(repr((a, b)))",
                 "    return s",
                 f"pa{u} = [0, 1, 2, 3]", f"pb{u} = [5, 6, 7]", f"dd{u} = {{0: 1}}", f"ss{u} = {{1, 2}}",
                 f"def one{u}(i, seq):", "    t = 0"]
        for use in self.r.sample(uses, self.ri(2, 5)):
            lines += ind(use)
        lines += ["    return t",
                  f"def ia{u}(n):", "    t = 0", "    for i in range(n):", f"        seq = {self.pick(seqs)}",
                  f"        t = (t + one{u}(i, seq)) % 1000003"]
        lines += ind(self.checkpoint(tag, "t"), 2)
        lines += ["    return t", f"_cp('{tag}', ia{u}({n}))"]
        return lines

    def s_stditer(self) -> list[str]:
        """Iterator and container idioms of the stdlib (tkinter/ttk option pairs and layout
        tuples, asyncio's ready deque, `io` readers): `iter(callable, sentinel)`, the grouper
        `zip(*[it] * k)`, `map(next, [it] * k)`, `zip_longest`/`groupby`/`tee`/`pairwise`/`batched`
        over a shared iterator, `while True: next(it)` parsers, deques drained while appended to,
        containers mutated during iteration through an alias (copied, or raising RuntimeError), and
        generators closed, thrown into or sent to from inside the loop that consumes them."""
        u = self.u()
        n = self.count(8, 120)
        tag = f"si{u}"
        m = self.ri(3, 9)
        uses = [
            [f"src = iter(range(i % {m} + 2))", "for x in iter(lambda: next(src, None), None):", "    t += x"],
            [f"f = io.StringIO(''.join(f'l{{j}}\\n' for j in range(i % {m} + 1)))", "for line in iter(f.readline, ''):",
             "    t += len(line)"],
            [f"b = io.BytesIO(bytes(range(i % {m} * 3 + 1)))", "for chunk in iter(functools.partial(b.read, 4), b''):",
             "    t += sum(chunk) + len(chunk)"],
            ["it = iter(seq)", "for grp in zip(*[it] * 3):", "    t += len(repr(grp))"],
            ["it = iter(seq)", "for a, b in itertools.zip_longest(it, it, fillvalue='-'):", "    t += len(repr((a, b)))"],
            ["it = iter(seq)", "t += len(repr(list(map(next, [it] * 2, [None] * 2))))"],
            ["it = iter(seq)", "for k, g in itertools.groupby(it, key=lambda v: len(repr(v)) % 2):",
             "    t += k + len(list(itertools.islice(g, 2)))", "    next(it, None)"],
            ["a, b = itertools.tee(iter(seq))", "next(b, None)", "for x, y in zip(a, b):", "    t += len(repr(x)) - len(repr(y))"],
            ["it = iter(seq)", "for x, y in itertools.pairwise(it):", "    t += len(repr(y))", "    next(it, None)"],
            ["for grp in itertools.batched(seq, 2):", "    t += len(grp)"],
            # ttk's layout parsers: a flat tuple walked with next() in a while loop
            ["it = iter(seq)", "while True:", "    try:", "        name = next(it)", "    except StopIteration:",
             "        break", "    opts = next(it, ())", "    t += len(repr(name)) + len(repr(opts))"],
            # tkinter's option dicts: flatten pairs, merge cnf and kw through an alias
            ["opts = []", "for k, v in sorted(kw.items()):", "    opts.extend((f'-{k}', v))", "cnf = kw",
             "cnf['n'] = i", "t += len(opts) + len(dict(zip(opts[::2], opts[1::2])))"],
            # asyncio's _run_once: drain what is ready now, handles may append more
            ["q = collections.deque(range(i % 5 + 1))", "ntodo = len(q)", "for _ in range(ntodo):", "    h = q.popleft()",
             "    if h % 2:", "        q.append(h + 10)", "    t += h", "t += len(q)"],
            ["q = collections.deque([i])", "while q:", "    h = q.popleft()", "    t += h", "    if h > 3:",
             "        q.append(h // 2)", "        q.appendleft(h // 3)"],
            ["d = dict.fromkeys(range(i % 6 + 2), i)", "al = d", "for k in list(d):", "    if k % 2:", "        del al[k]",
             "t += len(d) + sum(d)"],
            ["d = dict.fromkeys(range(i % 4 + 1), 0)", "al = d", "try:", "    for k in d:", "        al[k + 100] = 1",
             "except RuntimeError as e:", "    t += len(str(e))"],
            ["s = set(range(i % 5 + 1))", "al = s", "try:", "    for x in s:", "        al.add(x + 50)",
             "except RuntimeError as e:", "    t += len(str(e))"],
            ["lst = list(range(i % 7 + 1))", "al = lst", "for x in lst[:]:", "    if x % 2:", "        al.remove(x)",
             "t += len(lst) + sum(lst)"],
            [f"g = gen{u}(i % {m} + 3)", "for x in g:", "    t += x", "    if x > 4:", "        g.close()"],
            [f"g = gen{u}(i % {m} + 3)", "for x in g:", "    t += x", "    if x == 2:", "        t += g.throw(KeyError(x))"],
            [f"g = gen{u}(i % {m} + 3)", "for x in g:", "    t += x", "    if x % 3 == 1:", "        t += g.send(x * 10)"],
            ["h = []", "for x in seq:", "    heapq.heappush(h, len(repr(x)))", "    if len(h) > 3:",
             "        t += heapq.heappop(h)"],
        ]
        seq = self.pick((f"tuple(range(i % {m} + 1))", f"['-text', i, '-width', 3, '-x', 'y'][: i % 7]",
                         f"[str(j) * (j % 3) for j in range(i % {m} + 2)]", f"range(i % {m} + 1, -1, -1)"))
        lines = ["import collections, functools, heapq, io, itertools",
                 f"def gen{u}(k):", "    j = 0", "    while j < k:", "        try:", "            got = yield j",
                 "        except KeyError as e:", "            got = yield -e.args[0]", "        if got is not None:",
                 "            j += 1", "            yield got", "        j += 1",
                 f"def one{u}(i, seq, kw):", "    t = 0"]
        for use in self.r.sample(uses, self.ri(2, 5)):
            lines += ind(use)
        lines += ["    return t",
                  f"def si{u}(n):", "    t = 0", "    kw = {'a': 1, 'b': 'x'}", "    for i in range(n):", f"        seq = {seq}",
                  f"        t = (t + one{u}(i, seq, kw)) % 1000003"]
        lines += ind(self.checkpoint(tag, "t"), 2)
        lines += ["    return t, sorted(kw.items())", f"_cp('{tag}', si{u}({n}))"]
        return lines

    def s_nummeth(self) -> list[str]:
        """Methods and attributes of immediate int/float receivers in hot loops (`to_bytes`,
        `bit_length`, `is_integer`, `as_integer_ratio`, `real`/`imag`, `__add__` …), with the
        receiver's type switching between int, bool, float, big int and subclasses mid-loop."""
        u = self.u()
        n = self.count(8, 150)
        tag = f"nm{u}"
        k = self.ri(2, n - 1)
        exprs = ["x.bit_length()", "x.bit_count()", "len(x.to_bytes(16, 'little', signed=True))",
                 "int.from_bytes(x.to_bytes(16, 'big', signed=True), 'big', signed=True) % 97",
                 "x.conjugate() % 89", "x.real % 83", "x.imag", "x.numerator % 79", "x.denominator",
                 "x.__add__(3) % 73", "x.__mul__(2) % 71", "(-x).__abs__() % 67", "x.__index__() % 61",
                 "y.is_integer()", "int(y.as_integer_ratio()[1] % 59)", "int(y.__round__(1) * 10) % 53",
                 "int(y.real * 4) % 47", "int(y.hex()[-2:], 16)", "int(y.__floor__()) % 43", "int(y.__trunc__()) % 41",
                 "y.__abs__() > 3", "int(y.__mod__(7.5))", "int(y.fromhex(y.hex()) * 2) % 37"]
        kinds = (f"i", f"i * 2**61 + 1", f"-i", f"I{u}(i)", f"i % 2 == 0", f"(i, i * 2**70)[i % 2]")
        fkinds = (f"i / 4", f"float(i)", f"F{u}(i * 0.5)", f"-i * 1.5", f"i + 0.0", f"1e300 * (i % 3 + 1)")
        body = [f"x = {self.pick(kinds)} if i < {k} else {self.pick(kinds)}",
                f"y = {self.pick(fkinds)} if i % {self.pick((3, 5, 7))} else {self.pick(fkinds)}"]
        body += [f"t = (t + int({e})) % 1000003" for e in self.r.sample(exprs, self.ri(3, 7))]
        lines = [f"class I{u}(int):", "    def bit_length(self):", "        return -1",
                 f"class F{u}(float):", "    def is_integer(self):", "        return 'no' == 'no'",
                 f"def nm{u}(n):", "    t = 0", "    for i in range(n):"] + ind(body, 2)
        lines += ind(self.checkpoint(tag, "t"), 2)
        lines += ["    return t", f"_cp('{tag}', nm{u}({n}))"]
        return lines

    def s_gcpress(self) -> list[str]:
        """Allocation pressure inside JIT-compiled loops so minor and major collections interleave
        with trace code: strings grown with `+`/`+=` and `join` over generators (append buffers),
        bytes/bytearray growth, large temporaries (0.5-4 MiB) allocated and dropped, containers
        of fresh objects stored into long-lived ones, all read back and checksummed."""
        u = self.u()
        n = self.count(40, 300)
        tag = f"gp{u}"
        big = self.pick((1 << 19, 1 << 20, 3 << 19, 1 << 21, 1 << 22))
        every = self.pick((7, 13, 25, 50))
        uses = [
            ["s = ''", f"for j in range(i % {self.ri(20, 200)}):", "    s += chr(97 + j % 26)", "acc.append(s)",
             "t += len(s) + (ord(s[-1]) if s else 0)"],
            ["s = 'x'", "for j in range(i % 40):", "    s = s + str(j)", "t += len(s) + ord(s[-1])"],
            ["s = ''.join(str(j * i) for j in range(i % 60))", "t += len(s)", "keep[i % 8] = s"],
            ["s = ','.join([chr(65 + j % 26) * (j % 5) for j in range(i % 50)])", "t += len(s) + s.count(',')"],
            ["b = bytearray()", "for j in range(i % 80):", "    b += bytes([j % 256]) * (j % 7)", "t += len(b) + sum(b[-3:])"],
            ["b = b''", "for j in range(i % 30):", "    b = b + bytes(j % 9)", "t += len(b)"],
            [f"if i % {every} == 0:", f"    tmp = bytearray({big})", "    tmp[-1] = i % 256", "    t += tmp[-1] + len(tmp) // 1024",
             "    del tmp"],
            [f"if i % {every} == 1:", f"    tmp = [None] * ({big} // 8)", "    tmp[i % len(tmp)] = i", "    t += len(tmp) % 1000",
             "    tmp = None"],
            [f"if i % {every} == 2:", f"    tmp = 'q' * {big}", "    t += len(tmp) % 997 + ord(tmp[i % len(tmp)])"],
            ["row = [str(i), (i, i * 2), {'k': i}, [i] * 3]", "old[i % len(old)] = row", "t += len(old[(i * 7) % len(old)])"],
            ["d = {str(j): [j] * (j % 4) for j in range(i % 30)}", "keep[(i + 3) % 8] = d", "t += sum(len(v) for v in d.values())"],
            ["acc.append(str(i) * (i % 20))", "if len(acc) > 200:", "    del acc[:100]", "t += len(acc[-1])"],
            # a string grown in place across the whole loop to large-object sizes (its append
            # buffer outlives many collections), read back at every step
            [f"buf += chr(97 + i % 26) * {self.pick((64, 512, 4096))}", "t += len(buf) + ord(buf[i % len(buf)])",
             "if len(buf) > 1 << 21:", "    buf = buf[-4096:]"],
            [f"parts.append(str(i) * {self.pick((8, 100, 1000))})", "if i % 16 == 15:", "    out = ''.join(parts)",
             "    t += len(out) + ord(out[-1])", "    buf2 += out[: 4096]", "    parts.clear()",
             "    if len(buf2) > 1 << 21:", "        buf2 = buf2[-4096:]", "t += len(buf2)"],
            [f"bb += bytes([i % 256]) * {self.pick((64, 1024, 8192))}", "t += len(bb) + bb[i % len(bb)]",
             "if len(bb) > 1 << 21:", "    del bb[:-4096]"],
        ]
        lines = [f"old{u} = [[0]] * 64", f"keep{u} = [None] * 8",
                 f"def gp{u}(n):", "    t = 0", "    acc = []", "    parts = []", "    buf = buf2 = ''", "    bb = bytearray()",
                 f"    old = old{u}", f"    keep = keep{u}", "    for i in range(n):"]
        for use in self.r.sample(uses, self.ri(2, 6)):
            lines += ind(use, 2)
        lines += ["        t %= 1000003"]
        lines += ind(self.checkpoint(tag, "t"), 2)
        lines += [f"    return t, len(acc), sum(len(repr(x)) for x in keep) % 100003, sum(map(len, old)) % 1000,"
                  " sum(map(ord, buf[::997])), len(buf2), sum(bb[::991])",
                  f"for r{u} in range({self.ri(1, 3)}):", f"    _cp('{tag}', gp{u}({n}))"]
        return lines

    def s_mapfilter(self) -> list[str]:
        """`for x in map(f, it)` / `filter(f, it)` loops with Python callables that are reassigned,
        get their `__code__` swapped, raise (StopIteration too), return ints/strs/None/objects with
        `__bool__`, over list/tuple/range/dict-view/set iterators, nested map(filter(...)), loop
        variables read after the loop; plus `except C` with `C.__bases__` reassigned mid-loop,
        a factory swapped between `range` and other callables, slice keys passed to a Python
        `__getitem__`, `sum(d.values())` with changing value kinds, and `asend(v)` on fresh async
        generators."""
        u = self.u()
        n = self.count(8, 120)
        tag = f"mf{u}"
        k = self.ri(2, n - 1)
        srcs = ("list(range(i % 9))", "tuple(range(i % 7, -1, -1))", "range(i % 11)", "d.keys()", "d.values()",
                "d.items()", "set(range(i % 6))", "'abcdef'[: i % 7]", "iter([i, i + 1, None, 0])")
        fns = (f"f{u}", f"g{u}", "lambda v: v", f"lambda v: v if not isinstance(v, int) else v * 2", f"B{u}", "bool", "str")
        uses = [
            [f"for x in map({self.pick(fns)}, {self.pick(srcs)}):", "    t += len(repr(x))", "t += len(repr(x)) if 'x' in dir() else 0"],
            [f"for x in filter({self.pick(fns)}, {self.pick(srcs)}):", "    t += len(repr(x))"],
            [f"for x in filter(None, {self.pick(srcs)}):", "    t += len(repr(x))"],
            [f"for x in map(f{u}, filter(p{u}, {self.pick(srcs)})):", "    t += len(repr(x))"],
            ["try:", f"    for x in map(r{u}, {self.pick(srcs)}):", "        t += len(repr(x))",
             "except (KeyError, RuntimeError) as e:", "    t += 7"],
            [f"t += sum(1 for _ in map(f{u}, range(i % 5)))"],
            [f"if i == {k}:", f"    f{u}.__code__ = g{u}.__code__"],
            [f"if i == {self.ri(2, n - 1)}:", f"    f{u} = lambda v: (v, v)"],
            ["try:", "    raise ExcC(i)" if self.coin() else f"    raise KeyError(i)", "except ExcC:", "    t += 2", "except Exception:",
             "    t += 3", f"if i == {k}:", "    ExcC.__bases__ = (KeyError,) if ExcC.__bases__ == (ValueError,) else (ValueError,)"],
            [f"for x in fac(i % 6):", "    t += len(repr(x))", f"if i % {self.pick((3, 5))} == 0:",
             "    fac = range if fac is not range else (lambda m: [m] * m)"],
            ["t += len(repr(gi[i % 3: i % 7]))", "t += len(repr(gi[::2]))"],
            ["dv[i % 4] = (i, 'x' * (i % 3), i * 0.5, None)[i % 4]", "try:", "    t += int(sum(v for v in dv.values() if v is not None and not isinstance(v, str)))",
             "except TypeError:", "    t -= 1"],
            [f"t += drive{u}(i)"],
        ]
        lines = ["import asyncio",
                 f"def f{u}(v):", "    return v", f"def g{u}(v):", "    return len(repr(v))",
                 f"def p{u}(v):", f"    return (0, 'x', None, [], B{u}(v))[len(repr(v)) % 5]",
                 f"def r{u}(v):", "    if len(repr(v)) % 4 == 3:", "        raise StopIteration(v)" if self.coin() else "        raise KeyError(v)",
                 "    return v",
                 f"class B{u}:", "    def __init__(self, v):", "        self.v = v", "    def __bool__(self):",
                 "        return len(repr(self.v)) % 2 == 0", "    def __repr__(self):", "        return 'B'",
                 "class ExcC(ValueError):", "    pass",
                 "class GI:", "    def __getitem__(self, key):", "        return (type(key).__name__, key.start, key.stop, key.step)",
                 f"async def ag{u}(k):", "    total = 0", "    for j in range(k):", "        v = yield total",
                 "        total += j if v is None else len(repr(v))",
                 f"def drive{u}(i):", f"    g = ag{u}(i % 4 + 1)", "    c = g.asend(None)", "    try:", "        c.send(None)",
                 "    except StopIteration as e:", "        first = e.value", "    c = g.asend(i)", "    try:", "        c.send(None)",
                 "    except StopIteration as e:", "        return first + (e.value or 0)", "    except StopAsyncIteration:",
                 "        return first", "    return -1",
                 f"def mf{u}(n):", f"    global f{u}", "    t = 0", "    d = {'a': 1, 'b': 'x', 3: None}", "    dv = {}",
                 "    fac = range", "    gi = GI()", "    for i in range(n):"]
        for use in self.r.sample(uses, self.ri(2, 5)):
            lines += ind(use, 2)
        lines += ["        t %= 1000003"]
        lines += ind(self.checkpoint(tag, "t"), 2)
        lines += ["    return t", f"_cp('{tag}', mf{u}({n}))"]
        return lines

    def s_encoder(self) -> list[str]:
        """A recursive serialiser (json/repr/pickle-like): per-character escaping that appends to
        a parts list joined at the end, `isinstance` dispatch, `join` over generator expressions
        of recursive calls, dict `items()`, run thousands of times over a long-lived document
        that the loop mutates (stores of fresh objects into old containers)."""
        u = self.u()
        n = self.pick((200, 500, 1000, 2000) if LONG == 1 else (4000, 8000, 16000, 24000))
        tag = f"en{u}"
        q = self.pick(('"', "'", "|"))
        esc = [f"    if ch == {q!r}:", f"        parts.append({('\\' + q)!r})",
               "    elif ch == '\\\\':", "        parts.append('\\\\\\\\')",
               f"    elif ord(ch) < {self.pick((32, 48, 97))}:", f"        parts.append({self.pick(('%04x', '\\\\u%04x', '<%d>'))!r} % ord(ch))",
               "    else:", "        parts.append(ch)"]
        if self.coin(0.4):
            esc = ["    if ch.isalnum():", "        parts.append(ch)", "        continue"] + esc
        lines = [f"def quote{u}(s):", f"    parts = [{q!r}]", "    for ch in s:"] + ind(esc) + [
            f"    parts.append({q!r})", "    return ''.join(parts)",
            f"def enc{u}(v):", "    if v is None:", "        return 'null'", "    if isinstance(v, bool):",
            "        return 'true' if v else 'false'", "    if isinstance(v, str):", f"        return quote{u}(v)",
            "    if isinstance(v, (int, float)):", "        return str(v)", "    if isinstance(v, (list, tuple)):",
            f"        return '[' + ','.join(enc{u}(x) for x in v) + ']'", "    if isinstance(v, dict):",
            f"        return '{{' + ','.join(quote{u}(k) + ':' + enc{u}(x) for k, x in v.items()) + '}}'",
            "    return repr(type(v).__name__)"]
        rows = self.ri(2, 14)
        doc = (f"{{'title': 'a \"b\"\\\\\\n\\t{self.ri(0, 9)}', 'on': True, 'none': None, "
               f"'rows': [{{'name': 'row' + str(j), 'count': j, 'ratio': j / 8, "
               f"'vals': [j, False, None, 'tab\\tend', [j + 1, (j, 'x')]]}} for j in range({rows})]}}")
        muts = ["d['rows'][0]['count'] = i % 100", "d['rows'][i % len(d['rows'])]['name'] = 'n' + str(i % 7)",
                "d['title'] = d['title'][1:] + d['title'][:1]", "d['rows'][-1]['vals'][0] = i * 0.5",
                "d['extra'] = [i] * (i % 3)", "d['rows'].append(d['rows'].pop(0))"]
        lines += [f"doc{u} = {doc}", f"def en{u}(n):", f"    d = doc{u}", "    ck = 0", "    for i in range(n):"]
        for mut in self.r.sample(muts, self.ri(1, 3)):
            lines.append("        " + mut)
        lines += [f"        r = enc{u}(d)", "        ck = (ck + len(r) + ord(r[17 % len(r)]) + ord(r[-2])) % 1000003",
                  "    return ck, len(r), r[:30], r[-20:]", f"_cp('{tag}', en{u}({n}))"]
        return lines

    def s_cext(self) -> list[str]:
        """Hot loops calling functions and methods of C extensions (`_decimal`, `_zoneinfo`,
        `_elementtree`, `xxsubtype`: real C-API modules in x2) with 0–3 arguments, interleaved
        with reads of lists, attributes and globals that the call or a Python callback it makes
        (`__index__`, `__eq__`, `__hash__`, key functions) mutates, and calls that raise every N-th
        iteration."""
        u = self.u()
        n = self.pick((300, 600, 1200, 2000) if LONG == 1 else (6000, 12000, 20000))
        tag = f"cx{u}"
        m = self.pick((3, 5, 7, 11))
        uses = [
            ["d = D(i) / D(7)", "t += int(d.quantize(D('0.01')) * 100)"],
            ["t += int(ctx.multiply(D(i), D('1.5')))", "t += ctx.compare(D(i), D(50)).adjusted()"],
            ["t += int(D(i).sqrt(ctx) * 10) + int(D(i).ln(ctx) * 0) if i else 0"],
            ["d = D(i) if i % 2 else D(-i)", "t += int(abs(d)) + int(d.copy_sign(D(1))) + d.is_signed()"],
            ["try:", f"    t += int(D(i) / D(i % {m}))", "except decimal.DivisionByZero:", "    t -= 1",
             "except decimal.InvalidOperation:", "    t -= 2"],
            ["t += int(D(i).to_integral_value()) + len(str(D(i).normalize()))"],
            ["t += len(ctx.create_decimal_from_float(i / 8).as_tuple().digits)"],
            ["dt = datetime.datetime(2026, 1 + i % 12, 1 + i % 28, i % 24)",
             "t += int(tz.utcoffset(dt).total_seconds()) // 60 + len(tz.tzname(dt))"],
            ["e = ET.Element('n', {'k': str(i)})", "ET.SubElement(e, 'c').text = str(i % 9)",
             "t += len(e) + len(e.get('k')) + len(e.find('c').text)"],
            ["root.append(ET.Element('x' + str(i % 4)))", "t += len(root.findall('x1'))",
             f"if len(root) > {m * 3}:", "    del root[0]"],
            ["t += xxsubtype.spamlist([i, i + 1]).getstate() + len(xxsubtype.spamlist(range(i % 5)))"],
            ["sl = xxsubtype.spamlist()", "sl.setstate(i)", "sl.append(i)", "t += sl.getstate() + sl[0]"],
            ["x = Idx(i)", "t += int(D(x.__index__())) + box[0]"],
            ["t += int(max(dl, key=keyf))", "t += box[0]"],
            ["t += dl.count(Eq(i % 4)) + box[0]"],
            ["t += len({D(i % 6), D(i % 6 + 0.0), D(i % 3)}) + int(D(i % 6) in dl)"],
        ]
        lines = ["import decimal, datetime, zoneinfo, xxsubtype", "import xml.etree.ElementTree as ET",
                 "D = decimal.Decimal", "ctx = decimal.Context(prec=12)", "tz = zoneinfo.ZoneInfo('Europe/Berlin')",
                 "root = ET.Element('root')", "box = [0]", "dl = [D(1), D(2), D(3)]",
                 "class Idx:", "    def __init__(self, v):", "        self.v = v", "    def __index__(self):",
                 "        box[0] += 1", "        return self.v",
                 "def keyf(d):", "    box[0] ^= 1", "    return -d",
                 "class Eq:", "    def __init__(self, v):", "        self.v = v", "    def __eq__(self, other):",
                 "        box[0] += 1", "        dl.append(D(self.v)) if len(dl) < 8 else dl.pop()",
                 "        return other == self.v", "    __hash__ = None",
                 f"def cx{u}(n):", "    t = 0", "    for i in range(n):"]
        for use in self.r.sample(uses, self.ri(2, 5)):
            lines += ind(use, 2)
        lines += ["        t %= 1000003"]
        lines += [f"    return t, box[0], len(dl), len(root)", f"for r{u} in range({self.ri(1, 3)}):",
                  f"    _cp('{tag}', cx{u}({n}))"]
        return lines

    def s_ideq(self) -> list[str]:
        """Identity-based equality in hot short-circuit conditions: `==`/`!=`/`in` between
        functions, classes, bound methods (equal when `__self__` and `__func__` are), modules,
        builtins and objects without `__eq__`, mixed with None and ints, in `and`/`or`/`not`
        chains whose operand types change mid-loop."""
        u = self.u()
        n = self.count(8, 150)
        tag = f"ie{u}"
        k = self.ri(2, n - 1)
        lines = ["import math, itertools",
                 f"def f0_{u}(x):", "    return False", f"def f1_{u}(x):", "    return x % 3 == 0",
                 f"def f2_{u}(x):", "    return x % 5 == 1", f"def f3_{u}(x):", "    return x == 3",
                 f"class A{u}:", "    def m(self):", "        return 1", f"class B{u}(A{u}):", "    pass",
                 f"a{u} = A{u}()", f"b{u} = A{u}()",
                 f"pool{u} = [f0_{u}, f1_{u}, f2_{u}, f3_{u}, A{u}, B{u}, a{u}.m, b{u}.m, math, len, a{u}, b{u}, None, 3]",
                 f"preds{u} = [f0_{u}, f1_{u}, f2_{u}, f3_{u}]"]
        conds = [
            f"(p == f0_{u} or p == f1_{u}) and q == f3_{u}",
            f"p != q and (q == A{u} or q == B{u})",
            f"not (p == a{u}.m) and q == b{u}.m",
            f"p == q or q is None",
            f"p in preds{u} and q not in preds{u}",
            f"(p == math or p == len) or (q == 3 and p != None)",
            f"p == a{u} and not (q != b{u})",
            f"q in (A{u}, B{u}, math) or p == q",
            f"p == f2_{u} and q == f3_{u}",
            f"(p != f0_{u}) == (q != f1_{u})",
        ]
        body = ["p = pool[i % len(pool)]", "q = pool[(i * 7 + 3) % len(pool)]"]
        for c in self.r.sample(conds, self.ri(2, 4)):
            body += [f"if {c}:", f"    t += {self.ri(1, 9)}", "else:", "    t -= 1"]
        if self.coin(0.6):
            body += [f"for other in preds{u}:", "    if other is p:", "        continue",
                     f"    if (p == f0_{u} or p == f1_{u}) and other == f3_{u}:", "        continue",
                     f"    if p == f2_{u} and other == f3_{u}:", "        pass", "    elif other(i):", "        t += 2"]
        body += [f"if i == {k}:", self.pick(("    pool.reverse()", f"    pool[0] = B{u}", "    pool.append(i)",
                                             f"    pool[:4] = [None, 0, a{u}.m, A{u}]", "    pool = pool[1:] + pool[:1]"))]
        lines += [f"def ie{u}(n):", "    t = 0", f"    pool = list(pool{u})", "    for i in range(n):"]
        lines += ind(body, 2) + ind(self.checkpoint(tag, "t"), 2)
        lines += ["    return t", f"_cp('{tag}', ie{u}({n}))"]
        return lines

    def s_ctxvar(self) -> list[str]:
        """`contextvars` in hot loops: `Context.run` of functions that set, reset and read
        ContextVars, nested and re-entered contexts (RuntimeError), tokens reset in the wrong
        context (ValueError), generators and exceptions inside `run`, and asyncio tasks created
        with a copied context."""
        u = self.u()
        n = self.count(8, 120)
        tag = f"cv{u}"
        k = self.ri(2, n - 1)
        uses = [
            ["ctx = contextvars.copy_context()", f"t += ctx.run(bump{u}, i)", f"t += cva{u}.get()"],
            [f"t += shared{u}.run(bump{u}, i % 7)", f"t += shared{u}.get(cva{u}, -1)"],
            [f"tok = cvb{u}.set(i)", f"t += cvb{u}.get() + shared{u}.run(lambda: cvb{u}.get('none') == 'none')",
             f"cvb{u}.reset(tok)"],
            ["ctx = contextvars.copy_context()", f"t += ctx.run(nest{u}, i)"],
            ["try:", f"    shared{u}.run(shared{u}.run, bump{u}, i)", "except RuntimeError as e:", "    t += ('already entered' in str(e)) + 1"],
            [f"tok = shared{u}.run(cva{u}.set, i)", "try:", f"    cva{u}.reset(tok)", "except ValueError:", "    t += 3",
             f"shared{u}.run(cva{u}.reset, tok)"],
            ["ctx = contextvars.copy_context()", f"g = ctx.run(gen{u}, i % 5 + 1)", "for v in g:", "    t += v",
             f"t += cva{u}.get()"],
            ["try:", f"    contextvars.copy_context().run(boom{u}, i)", "except KeyError as e:", "    t += e.args[0]"],
            [f"t += (cva{u} in shared{u}) + (cvb{u} in shared{u}) + len(shared{u})"],
            [f"if i == {k}:", f"    shared{u} = contextvars.copy_context()"],
            ["ctx = contextvars.copy_context()",
             f"t += lp{u}.run_until_complete(lp{u}.create_task(co{u}(i), context=ctx))", f"t += ctx[cva{u}] if cva{u} in ctx else 0"],
        ]
        lines = ["import asyncio, contextvars",
                 f"cva{u} = contextvars.ContextVar('cva{u}', default=0)", f"cvb{u} = contextvars.ContextVar('cvb{u}')",
                 f"shared{u} = contextvars.copy_context()", f"lp{u} = asyncio.new_event_loop()",
                 f"def bump{u}(i):", f"    cva{u}.set(cva{u}.get() + i)", f"    return cva{u}.get()",
                 f"def nest{u}(i):", f"    tok = cvb{u}.set(i * 2)", "    try:",
                 f"        inner = contextvars.copy_context()", f"        return inner.run(bump{u}, cvb{u}.get()) + cvb{u}.get()",
                 "    finally:", f"        cvb{u}.reset(tok)",
                 f"def gen{u}(k):", "    for j in range(k):", f"        cva{u}.set(j)", f"        yield cva{u}.get() + j",
                 f"def boom{u}(i):", f"    cva{u}.set(i)", "    raise KeyError(i)",
                 f"async def co{u}(i):", f"    cva{u}.set(cva{u}.get() + i)", "    await asyncio.sleep(0)", f"    return cva{u}.get()",
                 f"def cv{u}(n):", f"    global shared{u}", "    t = 0", "    for i in range(n):"]
        for use in self.r.sample(uses, self.ri(2, 5)):
            lines += ind(use, 2)
        lines += ["        t %= 1000003"]
        lines += ind(self.checkpoint(tag, "t"), 2)
        lines += [f"    return t, cva{u}.get()", f"_cp('{tag}', cv{u}({n}))", f"lp{u}.close()"]
        return lines

    def s_gencall(self) -> list[str]:
        """Generator and coroutine bodies (also behind `yield from` and `await`) that call Python
        helpers which change result types mid-run, raise (caught in the body, in the consumer or
        not at all), call further helpers and touch the running generator (`gi_running`,
        `gi_frame`, re-entering `next(g)` must raise ValueError)."""
        u = self.u()
        n = self.count(8, 150)
        tag = f"gc{u}"
        k1, k2 = self.ri(2, n - 1), self.ri(2, n - 1)
        m = self.pick((3, 4, 5, 7))
        ret = self.pick(("x + 1", "x * 3 - i", "(x << 3) ^ i"))
        late = self.pick(("x * 1.5", "x + 2**63", "-x * 2**62", "float(x) / 3", "x // 2 + 0.25"))
        lines = [f"G{u} = [None]", f"CNT{u} = [0]",
                 f"def h1{u}(x, i):", f"    if i > {k1}:", f"        return {late}", f"    return {ret}",
                 f"def h2{u}(x, i):", f"    if i % {m} == {self.ri(0, m - 1)}:", "        raise KeyError(i)",
                 f"    return h1{u}(x, i) * 2",
                 f"def h1alt{u}(x, i):", "    return -x",
                 f"def peek{u}(i):", f"    g = G{u}[0]", "    if g is None:", "        return 0",
                 "    r = int(g.gi_running) * 10 + (g.gi_frame is not None)", "    try:", "        next(g)",
                 "    except ValueError:", f"        CNT{u}[0] += 1", "    return r"]
        body = []
        mode = self.ri(0, 2)
        if mode == 0:  # caught in the body
            body += ["    try:", f"        v = h2{u}(i, i)", "    except KeyError as e:", "        v = -e.args[0]"]
        elif mode == 1:  # caught by the consumer
            body += [f"    v = h2{u}(i, i)"]
        else:  # raised only after the switch point, escaping everything up to the caller of the run
            body += [f"    v = h1{u}(i, i)", f"    if i == {k2}:", "        raise KeyError(i)"]
        if self.coin(0.6):
            body += [f"    v += peek{u}(i)"]
        if self.coin(0.4):
            body += [f"    if i == {k2}:", f"        h1{u}.__code__ = h1alt{u}.__code__" if self.coin(0.3) else "        v = str(v)"]
        lines += [f"def gen{u}(n, s):", "    for i in range(s, n):"] + ind(body, 1) + ["        yield v"]
        lines += [f"def outer{u}(n, s):", f"    r = yield from gen{u}(n, s)", "    return r"]
        lines += [f"async def co{u}(i):", f"    return h2{u}(i, i) + h1{u}(i, 0)",
                  f"async def cbody{u}(n):", "    t = 0", "    for i in range(n):", "        try:",
                  f"            t += await co{u}(i)", "        except KeyError:", "            t -= 1",
                  "        except TypeError:", "            t += 7", "    return t"]
        src = self.pick((f"gen{u}", f"outer{u}"))
        lines += [f"def gc{u}(n):", "    t = 0", f"    g = {src}(n, 0)"]
        lines += [f"    G{u}[0] = g if {self.coin(0.6)} else None", "    while True:", "        try:", "            v = next(g)",
                  "        except StopIteration:", "            break", "        except KeyError as e:",
                  "            t -= e.args[0]", f"            g = {src}(n, e.args[0] + 1)", f"            G{u}[0] = None",
                  "            continue", "        try:", "            t += v", "        except TypeError:",
                  "            t += len(v)", "    return t if type(t) is int else round(t, 6)",
                  f"def run{u}(n):", "    try:", f"        return gc{u}(n), CNT{u}[0]", "    except Exception as e:",
                  "        return type(e).__name__, e.args",
                  f"def drive{u}(coro):", "    try:", "        coro.send(None)", "    except StopIteration as e:",
                  "        return e.value", "    return 'suspended'",
                  f"_cp('{tag}', run{u}({n}))"]
        if self.coin(0.5):
            lines.append(f"_cp('{tag}c', drive{u}(cbody{u}({self.count(4, 80)})))")
        return lines

    def s_excuse(self) -> list[str]:
        """`raise E(args)` caught in a hot loop where the handler reads only `.args`, plus variants
        that observe more (traceback, frames, context, cause, notes, `sys.exc_info`, `traceback`,
        storing, re-raising, escaping): every observable use must keep what raise elision drops."""
        u = self.u()
        n = self.count(8, 150)
        tag = f"eu{u}"
        k = self.ri(2, n - 1)
        exc = self.pick(("ValueError", "KeyError", f"EU{u}", f"EV{u}"))
        raises = [f"raise {exc}(i, 'x')", f"th{u}(i)", f"th2{u}(i)",
                  f"try:\n    raise IndexError(i)\nexcept IndexError:\n    raise {exc}(i, 'ctx')",
                  f"try:\n    th{u}(i)\nexcept {exc} as inner:\n    raise {exc}(i + 1) from inner"]
        uses = [
            ["t += e.args[0] * 3 + len(e.args)"],
            ["t += len(e.args)"],
            ["saved.append(e)"],
            ["tb = e.__traceback__", "while tb is not None:", "    t += tb.tb_lineno", "    tb = tb.tb_next"],
            ["t += (e.__context__ is None) * 2 + (e.__cause__ is None) * 5 + e.__suppress_context__"],
            ["c = e.__context__ or e.__cause__", "t += len(type(c).__name__) if c is not None else 0"],
            ["ty, va, tb = sys.exc_info()", "t += len(ty.__name__) + (va is e) + (tb.tb_lineno if tb else -1)"],
            ["t += sum(f.lineno + len(f.name) for f in traceback.extract_tb(e.__traceback__))"],
            ["t += len(''.join(traceback.format_exception_only(e)))"],
            ["t += len(str(e)) + len(repr(e))"],
            ["names = []", "tb = e.__traceback__", "while tb is not None:", "    names.append(tb.tb_frame.f_code.co_name)",
             "    tb = tb.tb_next", "t += len(names) * 10 + (len(names[-1]) if names else -1)"],
            ["e.add_note(f'n{i}')", "saved.append(e)"],
            [f"if i % {self.pick((3, 5, 7))} == 0:", "    raise"],
            ["e2 = e.with_traceback(None)", "t += (e2.__traceback__ is None) + (e2 is e)"],
            [f"if i == {k}:", "    escaped = e", "    break"],
        ]
        lines = ["import sys", "import traceback",
                 f"class EU{u}(Exception):", "    pass",
                 f"class EV{u}(ValueError):", "    def __init__(self, *a):", "        super().__init__(*a)",
                 "        self.extra = len(a)",
                 f"def th{u}(i):", f"    raise {exc}(i, 'th')",
                 f"def th2{u}(i):", f"    return th{u}(i * 2)",
                 f"def eu{u}(n):", "    t = 0", "    saved = []", "    escaped = None", "    for i in range(n):",
                 "        try:", "            t += i"]
        lines += ind([f"if i % {self.pick((2, 3, 4))} == {self.ri(0, 1)}:"] + ind(self.pick(raises).split("\n")), 3)
        lines += [f"        except {exc} as e:"]
        handler = []
        for use in self.r.sample(uses, self.ri(1, 4)):
            handler += use
        lines += ind(handler, 3)
        if self.coin(0.4):
            lines += ["        try:", "            e", "        except NameError:", "            t += 1"]
        lines += ["        t %= 1000003"]
        lines += ind(self.checkpoint(tag, "t"), 2)
        lines += ["    out = [t, len(saved)]", "    for s in saved[-3:]:",
                  "        out.append((type(s).__name__, s.args, getattr(s, '__notes__', None),"
                  " s.__traceback__.tb_lineno if s.__traceback__ else None))",
                  "    if escaped is not None:", "        out.append(len(traceback.extract_tb(escaped.__traceback__)))",
                  "    return out",
                  "def run" + str(u) + "(n):", "    try:", f"        return eu{u}(n)", f"    except {exc} as e:",
                  "        return ['escaped', e.args, [f.name for f in traceback.extract_tb(e.__traceback__)]]",
                  f"_cp('{tag}', run{u}({n}))"]
        if self.coin(0.4):
            lines.append(f"_cp('{tag}b', run{u}({self.count(3, 40)}))")
        return lines

    def program(self) -> str:
        kinds = list(WEIGHTS)
        weights = [WEIGHTS[k] for k in kinds]
        chosen = self.r.choices(kinds, weights, k=self.ri(2, 5))
        out = PRELUDE.splitlines()
        # Garbage of random volume first: it moves every later --gc-stress collection point.
        out.append(f"_PAD = [str(j) * {self.ri(1, 40)} for j in range({self.ri(0, 300)})]")
        for kind in chosen:
            self.kinds.append(kind)
            out += getattr(self, "s_" + kind)()
        out += EPILOGUE.splitlines()
        return "\n".join(out) + "\n"


def generate(seed: int) -> str:
    return f"# jitfuzz seed={seed}\n" + Gen(seed).program()


# ---------------------------------------------------------------------------------------------
# Running
# ---------------------------------------------------------------------------------------------

@dataclass(frozen=True)
class Mode:
    name: str
    flags: tuple[str, ...]
    env: tuple[tuple[str, str], ...] = ()
    aslr_off: bool = False  # run with address-space randomisation disabled (``no_aslr_prefix``)


OFF = Mode("off", ("--jit=off", "--baseline=off"))  # the interpreter alone: the reference for every x2 mode


def modes_for(args: argparse.Namespace, pseed: int) -> list[Mode]:
    # Every mode names both tiers: the defaults are `--jit=on --baseline=on`.
    modes = [OFF, Mode("on", ("--jit=on", "--jit-hotloop=3", "--baseline=off"))]
    if not args.no_baseline:
        modes.append(Mode("baseline", ("--baseline=always", "--jit=off")))
        modes.append(Mode("baselinehot", ("--baseline=on", "--baseline-hotfunc=2", "--jit=off")))
        modes.append(Mode("baselineon", ("--baseline=on", "--jit=off")))
        modes.append(Mode("tierjit", ("--baseline=on", "--jit=on", "--jit-hotloop=3")))
    # The JIT with 0-160 extra environment variables (`tools/envscan.py`'s recipe): the size of
    # the environment block shifts the stack and the collector's schedule, which the fixed
    # environment of the other modes never varies (the Nov 18 collector bug crashed only at a
    # few sizes).
    pad = pseed % 33 * 5
    modes.append(Mode(f"onenv{pad}", ("--jit=on", "--baseline=off"),
                      (("X2_CODE_CACHE", "0"), *((f"D{j}", f"xxxxxxxxxxxxxxxx{j}") for j in range(pad)))))
    if not args.no_thread_stress:
        modes.append(Mode("threadstress", ("--jit=on", "--jit-hotloop=3", "--baseline=off",
                                           f"--thread-stress={pseed % 15 + 1}")))
    if not args.no_gc_stress:
        modes.append(Mode("gcstress", ("--gc-stress", "--jit=on", "--jit-hotloop=3", "--baseline=off")))
    for k in range(args.stress_seeds):
        s = (pseed * 2654435761 + k * 40503) % 100000
        modes.append(Mode(f"stress{s}", ("--jit-stress", "--baseline=off"), (("X2_JIT_STRESS_SEED", str(s)),)))
    for extra in args.also:
        flags = tuple(extra.split())
        modes.append(Mode("also:" + extra.replace(" ", ""), flags))
    return modes


def canonical_env(hash_seed: str, env_extra: tuple = ()) -> dict[str, str]:
    """The whole environment of every run. It is fixed because the environment moves allocation
    volume (``os.environ``) and with it ``--gc-stress`` collection points, so a finding replays
    only with the same variables (``env -i`` in the replay line). Programs start with ``_PAD``,
    garbage of random volume, to vary those points instead."""
    env = {"PATH": "/usr/bin:/bin", "HOME": os.environ.get("HOME", "/"), "PYTHONHASHSEED": hash_seed,
           "PYTHONUTF8": "1", "PYTHONDONTWRITEBYTECODE": "1", "PYTHONNOUSERSITE": "1"}
    env.update(dict(env_extra))
    return env


def env_line(hash_seed: str, env_extra: tuple = ()) -> str:
    return "env -i " + " ".join(f"{k}={v}" for k, v in canonical_env(hash_seed, env_extra).items())


def run(cmd: list[str], path: Path, env_extra: tuple = (), hash_seed: str = "0", timeout: float = 10.0,
        inherit: bool = False) -> oracle.Outcome:
    """Run ``cmd path``; ``inherit`` uses the caller's environment as early findings did."""
    if inherit:
        env = oracle.child_env(hash_seed)
        env.update(dict(env_extra))
    else:
        env = canonical_env(hash_seed, env_extra)
    return oracle.run_program([*cmd, oracle.rel(path)], env, timeout)


def same(a: oracle.Outcome, b: oracle.Outcome) -> bool:
    return (a.timed_out, a.stdout, a.exit, a.exception) == (b.timed_out, b.stdout, b.exit, b.exception)


PANIC = re.compile(r"panicked at ([^\s:]+:\d+)")
# The determinism runs disable address-space randomisation: programs (and the stdlib they import)
# iterate sets of objects hashed by address and finalise abandoned async generators in address
# order, so with ASLR their execution, and with it the JIT's input, legitimately differs between
# runs. The work directory is shared: files created between the two runs can change a directory
# listing and shift the collection schedule. Clock reads, polls and thread scheduling are other
# sources of variation; programs with threads are exempt (the OS orders GIL hand-overs).
ORDER_DEPENDENT = re.compile(r"import threading")
JITLOG = Mode("determinism", ("--jit=on", "--jit-hotloop=3", "--baseline=off", "--jit-dump=trace"), aslr_off=True)
NO_ASLR_C = r"""
#include <spawn.h>
#include <stdio.h>
#include <sys/wait.h>
#ifndef _POSIX_SPAWN_DISABLE_ASLR
#define _POSIX_SPAWN_DISABLE_ASLR 0x0100
#endif
extern char **environ;
int main(int argc, char **argv) {
    if (argc < 2) { fprintf(stderr, "usage: noaslr CMD [ARG]...\n"); return 2; }
    posix_spawnattr_t attr;
    posix_spawnattr_init(&attr);
    posix_spawnattr_setflags(&attr, _POSIX_SPAWN_DISABLE_ASLR);
    pid_t pid;
    int rc = posix_spawnp(&pid, argv[1], NULL, &attr, argv + 1, environ);
    if (rc != 0) { fprintf(stderr, "noaslr: cannot spawn %s\n", argv[1]); return 127; }
    int st;
    if (waitpid(pid, &st, 0) < 0) return 127;
    if (WIFSIGNALED(st)) return 128 + WTERMSIG(st);
    return WEXITSTATUS(st);
}
"""
NO_ASLR = SCRATCH / "noaslr"
_no_aslr_lock = threading.Lock()


def no_aslr_prefix() -> list[str]:
    """The macOS launcher that spawns its command with ASLR disabled, built with ``cc`` on first use."""
    with _no_aslr_lock:
        if not NO_ASLR.exists():
            source = NO_ASLR.with_suffix(".c")
            source.write_text(NO_ASLR_C, encoding="utf-8")
            subprocess.run(["cc", "-O2", "-o", str(NO_ASLR), str(source)], check=True)
    return [oracle.rel(NO_ASLR)]
ORACLE = Mode("oracle", ())  # a run of the oracle (in run lists of a Runner)
ORACLE_TIMEOUT = 5.0
REMOTE_PROCS = 4  # processes at once on the build box (the shared-box rule)
REMOTE_RSS = 2 << 30  # a box run above this resident size is killed (it reads as signal 9)
REMOTE_PROGRAM = "p.py"  # a box program is <mktemp -d /tmp/jf.XXXXXXXX>/<index:04d>/p.py (replays use index 0)

# Runs a batch on the build box: `python3 -` reads this source plus a `main(<blob>)` line on stdin.
# The blob (base64 zlib JSON) holds the programs and the runs; the answer is one `JFREMOTE <blob>`
# line. Every run is `timeout -s KILL`-wrapped in its own session, without core dumps, watched for
# its wall time and resident size; at most `procs` run at once.
REMOTE_DRIVER = r'''
import base64, json, os, resource, shutil, signal, subprocess, sys, tempfile, time, zlib
from concurrent.futures import ThreadPoolExecutor

PAGE = os.sysconf("SC_PAGE_SIZE")


def rss(pid):
    total, todo = 0, [pid]
    while todo:
        p = todo.pop()
        try:
            with open(f"/proc/{p}/statm") as f:
                total += int(f.read().split()[1]) * PAGE
            with open(f"/proc/{p}/task/{p}/children") as f:
                todo += [int(c) for c in f.read().split()]
        except (OSError, ValueError, IndexError):
            pass
    return total


def b64(data):
    return base64.b64encode(data).decode()


def main(blob):
    req = json.loads(zlib.decompress(base64.b64decode(blob)))
    resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
    py = os.path.expanduser("~/.local/bin/python3.15")
    if not os.path.exists(py):
        py = shutil.which("python3.15") or sys.exit("jitfuzz driver: no python3.15 on this host")
    tout = shutil.which("timeout") or sys.exit("jitfuzz driver: no timeout(1) on this host")
    x2 = os.path.join(req["root"], req["x2"])
    if not os.access(x2, os.X_OK):
        sys.exit(f"jitfuzz driver: {x2} is not an executable")
    work = tempfile.mkdtemp(prefix="jf.", dir="/tmp")
    try:
        paths = []
        for k, src in enumerate(req["progs"]):
            d = os.path.join(work, f"{k:04d}")
            os.mkdir(d)
            paths.append(os.path.join(d, req["name"]))
            with open(paths[-1], "w", encoding="utf-8") as f:
                f.write(src)

        def one(job):
            k, kind, flags, env_extra, hash_seed, limit = job
            env = {"PATH": "/usr/bin:/bin", "HOME": os.environ.get("HOME", "/"), "PYTHONHASHSEED": hash_seed,
                   "PYTHONUTF8": "1", "PYTHONDONTWRITEBYTECODE": "1", "PYTHONNOUSERSITE": "1", **env_extra}
            if kind != "oracle":
                # Every closed recording's IR is verified before its install (release builds skip it).
                env["X2_JIT_VERIFY"] = "1"
            exe = [py] if kind == "oracle" else [req["x2"], *flags]
            if kind == "x2-noaslr":
                exe = ["setarch", os.uname().machine, "-R", *exe]
            cmd = [tout, "-s", "KILL", str(int(limit) + 5), *exe, paths[k]]
            with tempfile.TemporaryFile(dir=work) as out, tempfile.TemporaryFile(dir=work) as err:
                start = time.perf_counter()
                proc = subprocess.Popen(cmd, cwd=req["root"], env=env, stdin=subprocess.DEVNULL, stdout=out,
                                        stderr=err, start_new_session=True)
                timed_out, note = False, b""
                while True:
                    try:
                        proc.wait(timeout=0.05)
                        break
                    except subprocess.TimeoutExpired:
                        pass
                    if time.perf_counter() - start > limit:
                        timed_out = True
                    elif rss(proc.pid) > req["rss"]:
                        note = b"\n[jitfuzz: killed above %d MB resident]\n" % (req["rss"] >> 20)
                    else:
                        continue
                    os.killpg(proc.pid, signal.SIGKILL)
                    proc.wait()
                    break
                seconds = time.perf_counter() - start
                out.seek(0)
                err.seek(0)
                stdout, stderr = out.read(), err.read()
            if "--jit-dump=trace" in flags:
                lines = stderr.splitlines()
                stderr = b"\n".join([x for x in lines if x.startswith(b"[jit]")] + lines[-50:])
            stderr = stderr[-(4 << 20):] + note
            code = -9 if note else -1 if timed_out else proc.returncode
            return [b64(stdout), b64(stderr), code, seconds, timed_out]

        with ThreadPoolExecutor(max_workers=req["procs"]) as pool:
            rows = list(pool.map(one, req["jobs"]))
    finally:
        shutil.rmtree(work, ignore_errors=True)
    print("JFREMOTE " + b64(zlib.compress(json.dumps(rows).encode(), 6)), flush=True)
'''


def remote_replay(x2_rel: str, flags: str, hash_seed: str, env_extra: tuple, finding: str, oracle_run: bool = False,
                  aslr_off: bool = False) -> str:
    """The command that replays a saved finding on the build box (the program goes on stdin)."""
    env = " ".join(f"{k}={v}" for k, v in canonical_env(hash_seed, env_extra).items() if k != "HOME")
    exe = "$HOME/.local/bin/python3.15" if oracle_run else f"{x2_rel} {flags}"
    if aslr_off:
        exe = f"setarch $(uname -m) -R {exe}"
    script = (f"ulimit -c 0; d=$(mktemp -d /tmp/jf.XXXXXXXX) && mkdir $d/0000 && cat > $d/0000/{REMOTE_PROGRAM} && "
              f"cd {oracle.ROOT} && env -i {env} HOME=$HOME timeout -s KILL 300 {exe} $d/0000/{REMOTE_PROGRAM} </dev/null; "
              f'echo "exit $?"; rm -rf $d')
    return f"cd {oracle.ROOT} && python3 tools/remote.py --no-sync -q '{script}' < {finding}"


class Runner:
    """Runs programs under the oracle and x2 modes: locally (``arch -x86_64`` with ``--x64``) or,
    with ``--remote``, on the build box, one ``tools/remote.py --no-sync -q`` call per batch with
    the programs and runs on stdin (at most ``REMOTE_PROCS`` processes there, one batch at a time)."""

    def __init__(self, args: argparse.Namespace):
        self.args = args
        self.x2 = [str(args.x2)] if not args.x64 else ["arch", "-x86_64", str(args.x2)]
        self.work = SCRATCH / "work" / f"{os.getpid()}"
        self.work.mkdir(parents=True, exist_ok=True)
        self.lock = threading.Lock()
        self.box = threading.Lock()
        self.counter = 0

    def tmp(self, label: str) -> Path:
        with self.lock:
            self.counter += 1
            return self.work / f"{label}-{self.counter}.py"

    def runs(self, items: list[tuple[str | Path, list[Mode]]], hash_seed: str,
             inherit: bool = False) -> list[list[oracle.Outcome]]:
        """For each (program source or file, run list), the outcome of every run, in order."""
        if self.args.remote:
            return self.remote(items, hash_seed)
        result = []
        for prog, specs in items:
            path = prog if isinstance(prog, Path) else self.tmp("run")
            if not isinstance(prog, Path):
                path.write_text(prog, encoding="utf-8")
            try:
                result.append([run([sys.executable], path, (), hash_seed, ORACLE_TIMEOUT, inherit) if m is ORACLE
                               else run((no_aslr_prefix() if m.aslr_off else []) + self.x2 + list(m.flags), path,
                                        m.env, hash_seed, self.args.timeout, inherit)
                               for m in specs])
            finally:
                if not isinstance(prog, Path):
                    path.unlink(missing_ok=True)
        return result

    def remote(self, items: list[tuple[str | Path, list[Mode]]], hash_seed: str) -> list[list[oracle.Outcome]]:
        progs = [prog.read_text(encoding="utf-8") if isinstance(prog, Path) else prog for prog, _ in items]
        jobs = [[k, "oracle" if m is ORACLE else "x2-noaslr" if m.aslr_off else "x2", list(m.flags), dict(m.env),
                 hash_seed, ORACLE_TIMEOUT if m is ORACLE else self.args.timeout]
                for k, (_, specs) in enumerate(items) for m in specs]
        req = {"root": str(oracle.ROOT), "x2": oracle.rel(Path(self.args.x2)), "progs": progs, "jobs": jobs,
               "name": REMOTE_PROGRAM, "procs": REMOTE_PROCS, "rss": REMOTE_RSS}
        blob = base64.b64encode(zlib.compress(json.dumps(req).encode(), 6)).decode()
        limit = 120 + sum(job[5] + 5 for job in jobs) / REMOTE_PROCS
        with self.box:
            # ssh (exit 255) refuses connections while many sessions start on the shared box: retry.
            for attempt in range(6):
                done = subprocess.run([sys.executable, str(oracle.ROOT / "tools/remote.py"), "--no-sync", "-q",
                                       "python3 -"], input=(REMOTE_DRIVER + f"main({blob!r})\n").encode(),
                                      capture_output=True, timeout=limit, check=False)
                if done.returncode != 255:
                    break
                time.sleep(5 * (attempt + 1))
        line = next((x for x in done.stdout.splitlines() if x.startswith(b"JFREMOTE ")), None)
        if line is None:
            tail = done.stderr.decode("utf-8", "replace").strip()[-400:]
            raise RuntimeError(f"remote batch failed (exit {done.returncode}): {tail}")
        rows = json.loads(zlib.decompress(base64.b64decode(line[len(b"JFREMOTE "):])))
        outs = [oracle.Outcome(base64.b64decode(o), base64.b64decode(e), code, seconds, timed_out=timed_out)
                for o, e, code, seconds, timed_out in rows]
        result, pos = [], 0
        for _, specs in items:
            result.append(outs[pos:pos + len(specs)])
            pos += len(specs)
        return result


def jit_lines(out: oracle.Outcome) -> list[str]:
    """The `[jit]` event lines of a `--jit-dump=trace` run (the JIT's decisions). Machine-code
    sizes are masked: 64-bit immediates of heap addresses encode in a varying number of
    instructions, so sizes change with ASLR while every decision stays the same."""
    return [re.sub(r"\b\d+ bytes\b", "N bytes", line)
            for line in out.stderr.decode("utf-8", "replace").splitlines() if line.startswith("[jit]")]


def jit_diff(a: oracle.Outcome, b: oracle.Outcome) -> str | None:
    """The first differing `[jit]` line of two runs, digits normalised, or None if identical."""
    la, lb = jit_lines(a), jit_lines(b)
    if la == lb:
        return None
    for x, y in zip(la + [""], lb + [""]):
        if x != y:
            return re.sub(r"\d+", "N", x or y)[:70]
    return "?"


def first_diff_tag(ref: bytes, got: bytes) -> str:
    rl, gl = ref.splitlines(), got.splitlines()
    for k in range(max(len(rl), len(gl))):
        a = rl[k] if k < len(rl) else b""
        b = gl[k] if k < len(gl) else b""
        if a != b:
            line = (a or b).decode("utf-8", "replace")
            tag = line.split(" ", 1)[0]
            return re.sub(r"\d+", "", tag.split(".")[0]) or "?"
    return "?"


def classify(ref: oracle.Outcome, got: oracle.Outcome) -> tuple[str, str]:
    """(class, signature) of a divergence of ``got`` from ``ref``."""
    if got.timed_out:
        return "timeout", "timeout"
    err = got.stderr.decode("utf-8", "replace")
    panic = PANIC.search(err)
    if panic:
        return "crash", "panic@" + panic.group(1)
    where = first_diff_tag(ref.stdout, got.stdout)
    if got.exit < 0:
        return "crash", f"signal{-got.exit}@{where}"
    if got.exit not in (0, 1) and got.exception is None:
        return "crash", f"exit{got.exit}@{where}"
    if got.exception != ref.exception:
        lines = err.strip().splitlines()
        # The exception's own line: warnings printed at exit (unawaited coroutines) may follow it.
        own = [line for line in lines if got.exception and line.startswith(got.exception + ":")]
        message = (own or lines or [""])[-1].split(":", 1)[-1]
        message = re.sub(r"\d+", "N", re.sub(r"0x[0-9a-fA-F]+", "0x", message.strip()))[:60]
        return "exc", f"exc:{got.exception}:{message}@{where}"
    return "stdout", "stdout@" + first_diff_tag(ref.stdout, got.stdout)


@dataclass
class Finding:
    kind: str           # "jit" or "interp"
    mode: Mode
    cls: str
    sig: str
    seed: int
    ref: oracle.Outcome
    got: oracle.Outcome
    src: str


class Fuzzer:
    def __init__(self, args: argparse.Namespace):
        self.args = args
        self.runner = Runner(args)
        self.oracle_cmd = [sys.executable]
        self.lock = threading.Lock()
        self.sigs: dict[str, int] = {}
        self.minimised: dict[str, int] = {}
        index = FINDINGS / "index.jsonl"
        if index.exists():  # signatures already minimised on this binary count against --per-signature
            for line in index.read_text(encoding="utf-8").splitlines():
                meta = json.loads(line)
                if meta.get("binary") == oracle.rel(Path(args.x2)):
                    key = (meta["kind"], meta["sig"])
                    self.minimised[key] = self.minimised.get(key, 0) + 1

    def tmp(self, label: str) -> Path:
        return self.runner.tmp(label)

    def oracle_ok(self, path: Path, budget: float | None = None) -> oracle.Outcome | None:
        out = run(self.oracle_cmd, path, (), self.args.hash_seed, timeout=max(2.0, 2 * self.args.budget))
        if out.timed_out or out.exit != 0:
            return None
        if budget is not None and out.seconds > budget:
            return None
        return out

    def valid_program(self, seed: int) -> tuple[int, str, oracle.Outcome, int]:
        rng = random.Random(seed)
        path = self.tmp("case")
        for attempt in range(50):
            pseed = seed if attempt == 0 else rng.getrandbits(48)
            src = generate(pseed)
            path.write_text(src, encoding="utf-8")
            ref = self.oracle_ok(path, self.args.budget)
            if ref is not None:
                path.unlink()
                return pseed, src, ref, attempt
        path.unlink()
        raise RuntimeError(f"no valid program from seed {seed}")

    def specs(self, pseed: int, src: str) -> list[Mode]:
        """The runs of one program: the modes, then two `--jit-dump=trace` runs whose `[jit]` lines
        must be equal with ASLR off (the JIT's decisions must not depend on the clock, polls or
        thread timing; programs with threads are exempt). On the build box the box's oracle runs
        first and is the reference."""
        specs = modes_for(self.args, pseed)
        if not self.args.no_determinism and not ORDER_DEPENDENT.search(src):
            specs += [JITLOG, JITLOG]
        return [ORACLE] + specs if self.args.remote else specs

    def judge(self, pseed: int, src: str, ref: oracle.Outcome, specs: list[Mode],
              outs: list[oracle.Outcome]) -> list[Finding] | None:
        """The findings of one program's runs; None when the box's oracle rejects the program."""
        if specs[0] is ORACLE:
            ref, specs, outs = outs[0], specs[1:], outs[1:]
            if ref.timed_out or ref.exit != 0:
                return None
        found, logs, base = [], [], ref
        for mode, got in zip(specs, outs):
            if mode is JITLOG:
                logs.append(got)
            elif mode.name == "off":
                if not same(ref, got):
                    cls, sig = classify(ref, got)
                    found.append(Finding("interp", mode, cls, sig, pseed, ref, got, src))
                base = got
            elif not same(base, got):
                cls, sig = classify(base, got)
                found.append(Finding("jit", mode, cls, sig, pseed, base, got, src))
        if len(logs) == 2:
            diff = jit_diff(*logs)
            if diff is not None:
                found.append(Finding("nondet", JITLOG, "jitlog", "nondet@" + diff, pseed, logs[0], logs[1], src))
        return found

    def check(self, seed: int) -> tuple[int, list[Finding]]:
        pseed, src, ref, discarded = self.valid_program(seed)
        specs = self.specs(pseed, src)
        [outs] = self.runner.runs([(src, specs)], self.args.hash_seed)
        found = self.judge(pseed, src, ref, specs, outs)
        return (discarded + 1, []) if found is None else (discarded, found)

    # -- minimisation -------------------------------------------------------------------------
    def predicate(self, f: Finding):
        cache: dict[str, bool] = {}
        if f.kind == "nondet":
            specs = [f.mode, f.mode]
        else:
            specs = [OFF] if f.kind == "interp" else [OFF, f.mode]
        if self.args.remote:
            specs = [ORACLE] + specs

        def test(src: str) -> bool:
            if src in cache:
                return cache[src]
            try:
                compile(src, "<cand>", "exec")
            except (SyntaxError, ValueError):
                cache[src] = False
                return False
            path = self.tmp("min")
            path.write_text(src, encoding="utf-8")
            try:
                ref = self.oracle_ok(path)
                result = False
                if ref is not None:
                    [outs] = self.runner.runs([(path, specs)], self.args.hash_seed)
                    if self.args.remote:
                        ref, outs = outs[0], outs[1:]
                    if ref.timed_out or ref.exit != 0:
                        result = False
                    elif f.kind == "nondet":
                        result = jit_diff(outs[0], outs[1]) is not None
                    elif f.kind == "interp":
                        result = not same(ref, outs[0]) and classify(ref, outs[0])[0] == f.cls
                    else:
                        off, got = outs
                        result = same(ref, off) and not same(off, got) and classify(off, got)[0] == f.cls
            finally:
                path.unlink(missing_ok=True)
            cache[src] = result
            return result
        return test

    def minimise(self, f: Finding) -> str:
        test = self.predicate(f)
        if not test(f.src):
            return f.src  # flaky: keep the original
        return reduce_source(f.src, test, self.args.min_budget)

    def record(self, f: Finding) -> dict:
        with self.lock:
            key = f"{f.kind}:{f.sig}"
            self.sigs[key] = self.sigs.get(key, 0) + 1
            do_min = self.minimised.get((f.kind, f.sig), 0) < self.args.per_signature
            if do_min:
                self.minimised[(f.kind, f.sig)] = self.minimised.get((f.kind, f.sig), 0) + 1
        entry = {"kind": f.kind, "mode": f.mode.name, "cls": f.cls, "sig": f.sig, "seed": f.seed}
        if not do_min:
            entry["dup"] = True
            return entry
        small = self.minimise(f)
        FINDINGS.mkdir(parents=True, exist_ok=True)
        binname = Path(self.args.x2).parent.name if self.args.remote else Path(self.args.x2).name
        fid = f"{f.kind[0]}-{binname}-{f.seed}-{f.mode.name}"
        path = FINDINGS / f"{fid}.py"
        path.with_suffix(".orig.py").write_text(f.src, encoding="utf-8")
        # Re-run the minimised program for the saved outputs and reproduction rate.
        tmp = self.tmp("final")
        tmp.write_text(small, encoding="utf-8")
        ref = self.oracle_ok(tmp) or f.ref
        specs = [OFF] + [f.mode] * (6 if f.kind == "nondet" else 3)
        [outs] = self.runner.runs([(tmp, [ORACLE] + specs if self.args.remote else specs)], self.args.hash_seed)
        if self.args.remote:
            box_ref, outs = outs[0], outs[1:]
            ref = box_ref if box_ref.exit == 0 and not box_ref.timed_out else f.ref
        off, tries = outs[0], outs[1:]
        base = ref if f.kind == "interp" else off
        hits, got = 0, None
        for j in range(3):
            if f.kind == "nondet":
                g, g2 = tries[2 * j], tries[2 * j + 1]
                if jit_diff(g, g2) is not None:
                    hits += 1
                    base, got = g, g2
            elif not same(base, g := tries[j]):
                hits += 1
                got = g
        tmp.unlink(missing_ok=True)
        if got is None:
            base, got = (f.ref, f.got) if f.kind == "nondet" else (base, f.got)
        now = ("nondet@" + (jit_diff(base, got) or "?")) if f.kind == "nondet" else classify(base, got)[1]
        env = " ".join(f"{k}={v}" for k, v in f.mode.env)
        x2_rel = oracle.rel(Path(self.args.x2))
        arch = "arch -x86_64 " if self.args.x64 else ""
        if self.args.remote:
            replay = remote_replay(x2_rel, " ".join(f.mode.flags), self.args.hash_seed, f.mode.env, oracle.rel(path),
                                   aslr_off=f.mode.aslr_off)
            oracle_replay = remote_replay(x2_rel, "", self.args.hash_seed, (), oracle.rel(path), oracle_run=True)
        else:
            prefix = " ".join(no_aslr_prefix()) + " " if f.mode.aslr_off else ""
            replay = (f"cd {oracle.ROOT} && {env_line(self.args.hash_seed, f.mode.env)} "
                      f"{prefix}{arch}{x2_rel} {' '.join(f.mode.flags)} {oracle.rel(path)} </dev/null >/tmp/jf.out 2>/tmp/jf.err")
            oracle_replay = f"cd {oracle.ROOT} && {env_line(self.args.hash_seed)} {sys.executable} {oracle.rel(path)}"

        def block(title: str, data: bytes, limit: int = 40) -> list[str]:
            text = data.decode("utf-8", "replace").splitlines()
            if len(text) > limit:
                text = text[:limit // 2] + [f"... {len(text) - limit} lines ..."] + text[-limit // 2:]
            return [f"# --- {title} ---"] + ["#   " + line for line in text]

        gc_note = ""
        if "--gc-stress" in f.mode.flags:
            # Attribute a --gc-stress divergence: does it also happen with the JIT off?
            plain = [flag for flag in f.mode.flags if not flag.startswith("--jit")] + ["--jit=off"]
            [outs] = self.runner.runs([(path.with_suffix(".orig.py"), [Mode("plain", tuple(plain))] * 5)],
                                      self.args.hash_seed)
            fails = sum(not same(f.ref, out) for out in outs)
            gc_note = f"; original under x2 {' '.join(plain)}: {fails}/5 differ"
        header = [f"# jitfuzz finding {fid}: {f.kind} {f.cls} [{f.sig}] under x2 {' '.join(f.mode.flags)} {env}".rstrip(),
                  f"# binary {x2_rel}; program seed {f.seed} (`jitfuzz.py --gen {f.seed}` prints the original);"
                  f" reproduced {hits}/3 after minimising, now [{now}]{gc_note}",
                  f"# replay: {replay}", f"# oracle: {oracle_replay}"]
        if f.kind == "nondet":
            la, lb = jit_lines(base), jit_lines(got)
            k = next((j for j, (x, y) in enumerate(zip(la + [""], lb + [""])) if x != y), 0)
            header += block("first run: [jit] lines from the first difference", "\n".join(la[k:k + 15]).encode())
            header += block("second run: [jit] lines from the first difference", "\n".join(lb[k:k + 15]).encode())
        else:
            header += block(f"{'oracle' if f.kind == 'interp' else 'x2 --jit=off'} stdout (exit {base.exit})", base.stdout)
            header += block(f"x2 {' '.join(f.mode.flags)} stdout (exit {got.exit}{', timed out' if got.timed_out else ''})",
                            got.stdout)
            header += block("its stderr (tail)", b"\n".join(got.stderr.splitlines()[-12:]), 12)
        path.write_text("\n".join(header) + "\n" + small, encoding="utf-8")
        if hits and f.kind != "nondet":
            # Comments move allocation volume (the tokenizer) and so `--gc-stress` collection
            # points: keep the header only if the file still reproduces with it.
            [[again]] = self.runner.runs([(path, [f.mode])], self.args.hash_seed)
            if same(base, again):
                path.with_suffix(".txt").write_text("\n".join(header) + "\n", encoding="utf-8")
                path.write_text(small, encoding="utf-8")
        meta = {"id": fid, "kind": f.kind, "cls": f.cls, "sig": f.sig, "seed": f.seed, "mode": f.mode.name,
                "flags": list(f.mode.flags), "env": dict(f.mode.env), "hash_seed": self.args.hash_seed,
                "binary": x2_rel, "x64": self.args.x64, "remote": self.args.remote, "aslr_off": f.mode.aslr_off, "sig_min": now, "canonical_env": True, "replay": replay, "repro": f"{hits}/3",
                "lines": len(small.splitlines()), "found": time.strftime("%Y-%m-%d %H:%M:%S")}
        path.with_suffix(".json").write_text(json.dumps(meta, indent=2) + "\n", encoding="utf-8")
        with (FINDINGS / "index.jsonl").open("a", encoding="utf-8") as index:
            index.write(json.dumps(meta) + "\n")
        entry.update(meta)
        entry["path"] = oracle.rel(path)
        return entry


# ---------------------------------------------------------------------------------------------
# AST delta debugging
# ---------------------------------------------------------------------------------------------

LIST_FIELDS = ("body", "orelse", "finalbody", "handlers", "cases")


def stmt_lists(tree: ast.AST):
    for node in ast.walk(tree):
        for name in LIST_FIELDS:
            value = getattr(node, name, None)
            if isinstance(value, list) and value:
                yield node, name


def reduce_source(src: str, test, budget: int) -> str:
    """Shrink ``src`` while ``test`` holds: delete statement chunks, unwrap blocks, shrink ints."""
    tree = ast.parse(src)
    tries = [0]
    current = [ast.unparse(tree) + "\n"]

    def ok() -> bool:
        text = ast.unparse(tree) + "\n"
        if text == current[0]:
            return False  # the edit touched a node no longer in the tree
        tries[0] += 1
        if test(text):
            current[0] = text
            return True
        return False

    changed = True
    while changed and tries[0] < budget:
        changed = False
        # 1. delete chunks of every statement list, largest chunks first
        for node, name in list(stmt_lists(tree)):
            lst = getattr(node, name)
            chunk = max(1, len(lst) // 2)
            while chunk >= 1 and tries[0] < budget:
                k = 0
                while k < len(lst) and tries[0] < budget:
                    cand = lst[:k] + lst[k + chunk:]
                    if not cand and name in ("body", "cases"):
                        cand = [ast.Pass()] if name == "body" else cand
                    if cand == lst or (not cand and name == "cases"):
                        k += chunk
                        continue
                    setattr(node, name, cand)
                    if ok():
                        lst = cand
                        changed = True
                    else:
                        setattr(node, name, lst)
                        k += chunk
                chunk //= 2
        # 2. unwrap compound statements into their parent list
        for node, name in list(stmt_lists(tree)):
            if name in ("handlers", "cases"):
                continue
            lst = getattr(node, name)
            k = 0
            while k < len(lst) and tries[0] < budget:
                s = lst[k]
                options = []
                for sub in ("body", "orelse", "finalbody"):
                    inner = getattr(s, sub, None)
                    if isinstance(inner, list) and inner and not isinstance(s, (ast.FunctionDef, ast.ClassDef, ast.AsyncFunctionDef)):
                        options.append(inner)
                for h in getattr(s, "handlers", []) or []:
                    options.append(h.body)
                done = False
                for inner in options:
                    cand = lst[:k] + inner + lst[k + 1:]
                    setattr(node, name, cand)
                    if ok():
                        lst = cand
                        changed = done = True
                        break
                    setattr(node, name, lst)
                if not done:
                    k += 1
        # 3. shrink integer constants (loop counts, switch points)
        for c in [n for n in ast.walk(tree) if isinstance(n, ast.Constant) and type(n.value) is int and abs(n.value) > 2]:
            if tries[0] >= budget:
                break
            old = c.value
            for v in (1, 2, old // 2) if abs(old) < 10**6 else (0, 1, old // 2):
                if v == old:
                    continue
                c.value = v
                if ok():
                    changed = True
                    break
                c.value = old
    return current[0]


# ---------------------------------------------------------------------------------------------
# CLI
# ---------------------------------------------------------------------------------------------

def newest(x64: bool) -> Path:
    best, path = -1, None
    for p in (oracle.ROOT / "target").glob("x2-w*"):
        m = re.fullmatch(r"x2-w(\d+)(-x64)?", p.name)
        if m and bool(m.group(2)) == x64 and int(m.group(1)) > best:
            best, path = int(m.group(1)), p
    if path is None:
        oracle.die("no target/x2-wN binary; pass --x2")
    return path


def newest_remote() -> str:
    """The build box's newest frozen Linux build, ``target/frozen/wN-linux/x2``."""
    done = subprocess.run([sys.executable, str(oracle.ROOT / "tools/remote.py"), "--no-sync", "-q", "ls target/frozen"],
                          stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=120, check=False)
    builds = [(int(m.group(1)), name) for name in done.stdout.split() if (m := re.fullmatch(r"w(\d+)-linux", name))]
    if not builds:
        oracle.die(f"no target/frozen/wN-linux on the build box; pass --x2 ({done.stderr.strip()[-200:]})")
    return f"target/frozen/{max(builds)[1]}/x2"


KNOBS = ("X2_JIT_NOSINK", "X2_JIT_NOELIDE", "X2_JIT_NODEPS", "X2_JIT_NOSIDE", "X2_JIT_NOFAST",
         "X2_JIT_NOSTITCH", "X2_JIT_NORECLINK", "X2_JIT_NOINLINE")


def frozen_binaries(x64: bool) -> list[Path]:
    """``target/x2-1912`` then ``x2-w1`` … ``x2-wN`` (the ``-x64`` builds with ``x64``)."""
    suffix = "-x64" if x64 else ""
    found = []
    for p in (oracle.ROOT / "target").glob("x2-*"):
        m = re.fullmatch(r"x2-(1912|w(\d+))" + re.escape(suffix), p.name)
        if m:
            found.append((0 if m.group(2) is None else int(m.group(2)), p))
    return [p for _, p in sorted(found)]


def triage(args: argparse.Namespace) -> int:
    """For one finding: which frozen binaries fail, and which JIT triage knobs cure it."""
    meta_path = Path(args.triage)
    if not meta_path.exists():
        meta_path = FINDINGS / f"{args.triage}.json"
    meta = json.loads(meta_path.with_suffix(".json").read_text(encoding="utf-8"))
    path = meta_path.with_suffix(".py")
    tries = args.tries
    prefix = ["arch", "-x86_64"] if meta.get("x64") else []
    inherit = not meta.get("canonical_env", False)
    ref = run([sys.executable], path, (), meta["hash_seed"], 5.0, inherit)

    def failures(binary: Path, env: tuple) -> tuple[int, str]:
        # Builds that know `--baseline` get it named (the defaults flipped to tier on); older ones
        # reject the option and never had the tier.
        probe = oracle.run_program([*prefix, str(binary), "--baseline=off", "-c", "pass"], canonical_env("0"), 30.0)
        tier = ["--baseline=off"] if probe.exit == 0 else []
        flags = [*meta["flags"], *([] if any(f.startswith("--baseline") for f in meta["flags"]) else tier)]
        hits, sig = 0, ""
        for _ in range(tries):
            if meta["kind"] == "nondet":
                a, b = (run(prefix + [str(binary), *flags], path, env, meta["hash_seed"], args.timeout, inherit)
                        for _ in range(2))
                diff = jit_diff(a, b)
                if diff is not None:
                    hits, sig = hits + 1, "nondet@" + diff
                continue
            off = run(prefix + [str(binary), "--jit=off", *tier], path, env, meta["hash_seed"], args.timeout, inherit)
            if meta["kind"] == "interp":
                got, base = off, ref
            else:
                base = off
                got = run(prefix + [str(binary), *flags], path, env, meta["hash_seed"], args.timeout, inherit)
            if not same(base, got):
                hits += 1
                sig = classify(base, got)[1]
        return hits, sig

    mode_env = tuple(meta["env"].items())
    print(f"triage {meta['id']} [{meta['sig']}] flags={' '.join(meta['flags'])} {' '.join(f'{k}={v}' for k, v in mode_env)}")
    first_bad, last_bad, run_start = None, None, None
    for binary in frozen_binaries(bool(meta.get("x64"))):
        hits, sig = failures(binary, mode_env)
        print(f"  {binary.name:14} {hits}/{tries} {sig}", flush=True)
        if hits:
            run_start = run_start or binary.name
            first_bad, last_bad = run_start, binary
        else:
            run_start = None
    print(f"  first bad of the last failing run of builds: {first_bad}; last bad: {last_bad.name if last_bad else None}")
    # The knobs are tried on the newest build that still fails.
    x2 = last_bad or (args.x2 if args.x2.name.endswith("-x64") == bool(meta.get("x64")) else newest(bool(meta.get("x64"))))
    if meta["kind"] in ("jit", "nondet"):
        zero = tuple((k, "0") for k in KNOBS)
        hits, _ = failures(x2, mode_env + zero)
        print(f"  {x2.name} control (all knobs =0): {hits}/{tries}", flush=True)
        cures = []
        for knob in KNOBS:
            env = mode_env + tuple((k, "1" if k == knob else "0") for k in KNOBS)
            h, sig = failures(x2, env)
            print(f"  {knob}=1: {h}/{tries} {sig}", flush=True)
            if hits and not h:
                cures.append(knob)
        print(f"  cured by: {', '.join(cures) or 'none'}")
    return 0


def retest(args: argparse.Namespace) -> int:
    runner = Runner(args)
    rows = []
    for meta_path in sorted(FINDINGS.glob("*.json")):
        meta = json.loads(meta_path.read_text(encoding="utf-8"))
        if meta.get("x64", False) != args.x64 or meta.get("remote", False) != args.remote:
            continue
        path = meta_path.with_suffix(".py")
        inherit = not meta.get("canonical_env", False)
        # Findings saved before the defaults flip ran with the tier off unless they named it.
        flags = tuple(meta["flags"])
        if not any(flag.startswith("--baseline") for flag in flags):
            flags += ("--baseline=off",)
        mode = Mode(meta["mode"], flags, tuple(meta["env"].items()), meta.get("aslr_off", False))
        tries = 1 if meta["kind"] == "interp" else 3
        extra = {"interp": [], "nondet": [mode] * 6}.get(meta["kind"], [mode] * 3)
        [[ref, off, *outs]] = runner.runs([(path, [ORACLE, OFF, *extra])], meta["hash_seed"], inherit)
        base = ref if meta["kind"] == "interp" else off
        hits = 0
        cls = ""
        for j in range(tries):
            if meta["kind"] == "nondet":
                diff = jit_diff(outs[2 * j], outs[2 * j + 1])
                if diff is not None:
                    hits += 1
                    cls = "nondet@" + diff
                continue
            got = off if meta["kind"] == "interp" else outs[j]
            if not same(base, got):
                hits += 1
                cls = classify(base, got)[1]
        if meta["kind"] == "nondet" and hits:
            status = f"still {hits}/{tries}"
        elif meta["kind"] == "jit" and not same(ref, off):
            status = "interp-now-differs"
        elif hits == 0:
            status = "fixed"
        elif cls == meta["sig"]:
            status = f"still {hits}/{tries}"
        else:
            status = f"changed {hits}/{tries} {cls}"
        rows.append((meta["id"], meta["sig"], status))
        print(f"{status:24} {meta['id']}  [{meta['sig']}]", flush=True)
    fixed = sum(r[2] == "fixed" for r in rows)
    print(f"retest {oracle.rel(Path(args.x2))}: {len(rows)} findings, {fixed} fixed, {len(rows) - fixed} not fixed")
    return 0


def main() -> int:
    oracle.ensure()
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--seed", type=int, default=0, help="master seed (program seeds derive from it)")
    p.add_argument("--count", type=int, default=100, help="valid programs to run")
    p.add_argument("--x2", type=Path, help="x2 binary (default: newest target/x2-wN, -x64 with --x64)")
    p.add_argument("--jobs", type=int, default=4)
    p.add_argument("--x64", action="store_true", help="run the binary under `arch -x86_64`")
    p.add_argument("--remote", action="store_true",
                   help="run x2 and the oracle on the build box through `tools/remote.py --no-sync -q`; --x2 is the "
                        "box binary relative to the checkout (default: the newest target/frozen/wN-linux/x2 there)")
    p.add_argument("--long", action="store_true",
                   help="every loop count x50 (oracle budget 15 s, x2 timeout 120 s): fewer, longer programs for "
                        "bugs that need many collections")
    p.add_argument("--batch", type=int, default=16, help="programs per build-box call under --remote")
    p.add_argument("--keep", action="store_true", help="keep every failing original under findings/raw/")
    p.add_argument("--stress-seeds", type=int, default=3, help="--jit-stress runs per program")
    p.add_argument("--hash-seed", default="0", help="PYTHONHASHSEED for every run")
    p.add_argument("--no-baseline", action="store_true",
                   help="skip the four template-tier modes (`--baseline=always`, `--baseline=on --baseline-hotfunc=2`, "
                        "`--baseline=on`, each with `--jit=off`, and `--baseline=on --jit=on`)")
    p.add_argument("--no-thread-stress", action="store_true", help="skip the `--jit=on --thread-stress=N` mode")
    p.add_argument("--no-determinism", action="store_true",
                   help="skip the check that two `--jit-dump=trace` runs log the same `[jit]` lines")
    p.add_argument("--no-gc-stress", action="store_true", help="skip the `--gc-stress --jit=on` mode")
    p.add_argument("--also", action="append", default=[], help="extra x2 mode, e.g. '--baseline=always'")
    p.add_argument("--timeout", type=float, default=10.0, help="seconds per x2 run")
    p.add_argument("--budget", type=float, default=0.3, help="max oracle seconds per program")
    p.add_argument("--per-signature", type=int, default=2, help="findings minimised per signature per run")
    p.add_argument("--min-budget", type=int, default=600, help="max predicate runs per minimisation")
    p.add_argument("--weight", action="append", default=[], metavar="SHAPE=W",
                   help=f"override a shape weight (shapes: {', '.join(WEIGHTS)})")
    p.add_argument("--gen", type=int, metavar="SEED", help="print the program of one program seed and exit")
    p.add_argument("--retest", action="store_true", help="rerun saved findings on --x2 and report which are fixed")
    p.add_argument("--triage", metavar="ID", help="bisect one finding over target/x2-1912, x2-w1..wN and the JIT knobs")
    p.add_argument("--tries", type=int, default=3, help="runs per configuration under --triage")
    args = p.parse_args()
    if args.long:
        global LONG
        LONG = 50
        args.budget = max(args.budget, 15.0)
        args.timeout = max(args.timeout, 120.0)
    for item in args.weight:
        name, _, value = item.partition("=")
        if name not in WEIGHTS:
            oracle.die(f"unknown shape {name!r}")
        WEIGHTS[name] = float(value)
    if args.gen is not None:
        sys.stdout.write(generate(args.gen))
        return 0
    if args.remote:
        if args.x64 or args.triage:
            oracle.die("--remote takes neither --x64 nor --triage")
        args.x2 = oracle.ROOT / (args.x2 or newest_remote())
    else:
        args.x2 = (args.x2 if args.x2 else newest(args.x64)).resolve()
        if not os.access(args.x2, os.X_OK):
            oracle.die(f"{args.x2} is not an executable")
    if args.retest:
        return retest(args)
    if args.triage:
        return triage(args)
    fz = Fuzzer(args)
    rng = random.Random(args.seed)
    seeds = [rng.getrandbits(48) for _ in range(args.count)]
    start = time.perf_counter()
    done = discarded = 0
    jit = interp = gc = nondet = errors = 0
    raw = FINDINGS / "raw"
    where = " (x64)" if args.x64 else " (build box)" if args.remote else ""
    print(f"jitfuzz seed={args.seed} count={args.count} x2={oracle.rel(args.x2)}{where}"
          f" modes={[m.name for m in modes_for(args, 0)]}", flush=True)

    def record_all(found: list[Finding]) -> list[dict]:
        entries = []
        for f in found:
            if args.keep:
                raw.mkdir(parents=True, exist_ok=True)
                (raw / f"{f.seed}-{f.mode.name}.py").write_text(f.src, encoding="utf-8")
            entries.append(fz.record(f))
        return entries

    def task(seed: int):
        disc, found = fz.check(seed)
        return disc, record_all(found)

    def batch(chunk: list[int]) -> list[tuple[int, list[dict]]]:
        """Validate a chunk of programs here, run all their runs in one build-box call, then
        minimise and save the findings."""
        with ThreadPoolExecutor(max_workers=args.jobs) as pool:
            preps = list(pool.map(fz.valid_program, chunk))
        specs = [fz.specs(pseed, src) for pseed, src, _, _ in preps]
        outs = fz.runner.runs([(src, sp) for (_, src, _, _), sp in zip(preps, specs)], args.hash_seed)
        results = []
        for (pseed, src, ref, disc), sp, out in zip(preps, specs, outs):
            found = fz.judge(pseed, src, ref, sp, out)
            results.append((disc + 1, []) if found is None else (disc, record_all(found)))
        return results

    def outcomes():
        """(discarded, entries) per program, or the exception that lost a program (a batch remotely)."""
        if args.remote:
            for k in range(0, len(seeds), args.batch):
                try:
                    results = batch(seeds[k:k + args.batch])
                except Exception as error:  # noqa: BLE001 - one broken batch must not stop the campaign
                    yield error
                    continue
                yield from results
            return
        with ThreadPoolExecutor(max_workers=args.jobs) as pool:
            futures = [pool.submit(task, s) for s in seeds]
            for fut in as_completed(futures):
                try:
                    yield fut.result()
                except Exception as error:  # noqa: BLE001 - one broken case must not stop the campaign
                    yield error

    replays: dict[str, str] = {}
    x2_rel = oracle.rel(Path(args.x2))
    index = FINDINGS / "index.jsonl"
    if index.exists():
        for line in index.read_text(encoding="utf-8").splitlines():
            meta = json.loads(line)
            if meta.get("binary") == x2_rel:
                replays.setdefault(f"{meta['kind']}:{meta['sig']}", meta["replay"])

    def verdict(final: bool) -> None:
        """Rewrite this run's block of ``verdict-<build>.txt`` (other runs' blocks stay)."""
        owners_path = SCRATCH / "owners.json"
        owners = json.loads(owners_path.read_text(encoding="utf-8")) if owners_path.exists() else {}
        name = Path(args.x2).name
        build = Path(args.x2).parent.name if args.remote or not name.startswith("x2-") else name.removeprefix("x2-")
        head = f"## jitfuzz seed={args.seed} count={args.count}"
        block = [head, f"{build} programs={done}{'' if final else ' (running)'} findings: jit {jit}, gc-stress only {gc}, "
                       f"nondeterministic {nondet}, interp {interp}; errors {errors}"]
        for key, count in sorted(fz.sigs.items(), key=lambda kv: -kv[1]):
            block.append(f"  {key} x{count} owner: {owners.get(key, 'untriaged')}; replay: {replays.get(key, '-')}")
        path = SCRATCH / f"verdict-{build}.txt"
        old = path.read_text(encoding="utf-8").splitlines() if path.exists() else []
        kept, skip = [], False
        for line in old:
            if line.startswith("## "):
                skip = line == head
            if not skip:
                kept.append(line)
        path.write_text("\n".join(kept + block) + "\n", encoding="utf-8")

    for result in outcomes():
        if isinstance(result, Exception):
            errors += 1
            print(f"ERROR {result}", flush=True)
            continue
        disc, entries = result
        done += 1
        discarded += disc
        for e in entries:
            if not e.get("dup"):
                replays.setdefault(f"{e['kind']}:{e['sig']}", e["replay"])
            if e["kind"] == "nondet":
                nondet += 1
            elif e["mode"] == "gcstress":
                gc += 1
            elif e["kind"] == "jit":
                jit += 1
            else:
                interp += 1
            if e.get("dup"):
                print(f"FINDING {e['kind']} {e['mode']} [{e['sig']}] seed={e['seed']} (duplicate signature)", flush=True)
            else:
                print(f"FINDING {e['kind']} {e['mode']} [{e['sig']}] seed={e['seed']} -> {e['path']} "
                      f"({e['lines']} lines, repro {e['repro']})\n    replay: {e['replay']}", flush=True)
        if done == min(300, args.count) or done % 500 == 0:
            verdict(final=False)
        if done % 500 == 0:
            el = time.perf_counter() - start
            print(f"... {done}/{args.count} programs, {done / el:.1f}/s, jit {jit}, gc-stress {gc}, nondet {nondet}, "
                  f"interp {interp}", flush=True)
    el = time.perf_counter() - start
    sigs = ", ".join(f"{k}x{v}" for k, v in sorted(fz.sigs.items(), key=lambda kv: -kv[1]))
    print(f"jitfuzz summary: {done} programs in {el:.0f}s ({done / el:.1f} programs/s), {discarded} discarded, "
          f"{errors} errors; findings: jit {jit}, gc-stress only {gc}, nondeterministic jit log {nondet}, interp {interp}; "
          f"signatures: {sigs or 'none'}",
          flush=True)
    verdict(final=True)
    return int(bool(jit or interp or gc or nondet or errors))


if __name__ == "__main__":
    sys.exit(main())
