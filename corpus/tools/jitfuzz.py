"""Differentially fuzz x2's tracing JIT with seeded, terminating Python programs.

Examples::

    python3 corpus/tools/jitfuzz.py --count 10000 --seed 1
    python3 corpus/tools/jitfuzz.py --count 3000 --seed 2 --x64
    python3 corpus/tools/jitfuzz.py --gen 1234              # print the program of one seed
    python3 corpus/tools/jitfuzz.py --retest                # rerun saved findings on --x2

Every program is small, deterministic and finishes in under 0.3 s under the oracle: loops over
int/float/big-int arithmetic, containers, strings and f-strings, classes with polymorphic call
sites, calls, closures, recursion, generators, exceptions, globals and classes mutated inside a
loop, type-unstable variables and deletion. It prints checkpoints and a final checksum of all
observable state. A program is run under the oracle, ``x2 --jit=off``, ``x2 --jit=on
--jit-hotloop=3``, ``x2 --baseline=always``, ``--baseline=on --baseline-hotfunc=2`` and
``--baseline=on`` (the template tier; ``--no-baseline`` skips them),
``x2 --gc-stress --jit=on --jit-hotloop=3`` (``--no-gc-stress`` skips it), ``x2 --jit=on
--jit-hotloop=3 --thread-stress=N`` (``--no-thread-stress``) and
``x2 --jit-stress`` with ``--stress-seeds`` values of
``X2_JIT_STRESS_SEED`` (``PYTHONHASHSEED`` pinned by ``--hash-seed``). Programs the oracle
rejects (an exception, or slower than ``--budget``) are regenerated from a derived seed.

Findings: ``--jit=off`` differing from the oracle is an interpreter finding (``interp``); a JIT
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
``changed``. ``--weight SHAPE=W`` focuses a campaign on some shapes.
"""

import argparse
import ast
import json
import os
import random
import re
import sys
import threading
import time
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

# Shape weights: higher for the shapes behind today's JIT bugs (exits inside inlined frames,
# generator bodies, str iteration exhaustion, exception elision, polymorphic loop headers and
# call sites, class mutation).
WEIGHTS = {
    "inline": 4, "gen": 4, "striter": 4, "exc": 4, "poly": 4, "classmut": 4, "polyiter": 3,
    "typeswitch": 3, "globals": 2, "arith": 2, "nested": 2, "cont": 2, "fstr": 2, "delete": 2,
    "calls": 1.5, "closure": 1, "rec": 1.5, "builtins": 1, "walrus": 1, "match": 1,
    "bound": 3, "with": 1.5, "attrs": 1.5, "sink": 3, "calleeloop": 3,
    "genrec": 4, "async": 3, "widesum": 5, "threads": 2, "defer": 5, "warn": 2, "visitor": 3,
    "astwalk": 4, "deeprec": 3,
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
        return self.pick([c for c in COUNTS if lo <= c <= hi])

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


def modes_for(args: argparse.Namespace, pseed: int) -> list[Mode]:
    modes = [Mode("off", ("--jit=off",)), Mode("on", ("--jit=on", "--jit-hotloop=3"))]
    if not args.no_baseline:
        modes.append(Mode("baseline", ("--baseline=always",)))
        modes.append(Mode("baselinehot", ("--baseline=on", "--baseline-hotfunc=2")))
        modes.append(Mode("baselineon", ("--baseline=on",)))
    if not args.no_thread_stress:
        modes.append(Mode("threadstress", ("--jit=on", "--jit-hotloop=3", f"--thread-stress={pseed % 15 + 1}")))
    if not args.no_gc_stress:
        modes.append(Mode("gcstress", ("--gc-stress", "--jit=on", "--jit-hotloop=3")))
    for k in range(args.stress_seeds):
        s = (pseed * 2654435761 + k * 40503) % 100000
        modes.append(Mode(f"stress{s}", ("--jit-stress",), (("X2_JIT_STRESS_SEED", str(s)),)))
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
JITLOG = Mode("determinism", ("--jit=on", "--jit-hotloop=3", "--jit-dump=trace"))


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
        message = lines[-1].split(":", 1)[-1] if lines else ""
        message = re.sub(r"\d+", "N", message.strip())[:60]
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
        self.x2 = [str(args.x2)] if not args.x64 else ["arch", "-x86_64", str(args.x2)]
        self.oracle_cmd = [sys.executable]
        self.work = SCRATCH / "work" / f"{os.getpid()}"
        self.work.mkdir(parents=True, exist_ok=True)
        self.lock = threading.Lock()
        self.sigs: dict[str, int] = {}
        self.minimised: dict[str, int] = {}
        self.counter = 0
        index = FINDINGS / "index.jsonl"
        if index.exists():  # signatures already minimised on this binary count against --per-signature
            for line in index.read_text(encoding="utf-8").splitlines():
                meta = json.loads(line)
                if meta.get("binary") == oracle.rel(Path(args.x2)):
                    key = (meta["kind"], meta["sig"])
                    self.minimised[key] = self.minimised.get(key, 0) + 1

    def tmp(self, label: str) -> Path:
        with self.lock:
            self.counter += 1
            return self.work / f"{label}-{self.counter}.py"

    def oracle_ok(self, path: Path, budget: float | None = None) -> oracle.Outcome | None:
        out = run(self.oracle_cmd, path, (), self.args.hash_seed, timeout=2.0)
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

    def check(self, seed: int) -> tuple[int, list[Finding]]:
        pseed, src, ref, discarded = self.valid_program(seed)
        path = self.tmp("run")
        path.write_text(src, encoding="utf-8")
        found = []
        try:
            outs = {}
            for mode in modes_for(self.args, pseed):
                outs[mode.name] = got = run(self.x2 + list(mode.flags), path, mode.env, self.args.hash_seed, self.args.timeout)
                if mode.name == "off":
                    if not same(ref, got):
                        cls, sig = classify(ref, got)
                        found.append(Finding("interp", mode, cls, sig, pseed, ref, got, src))
                    base = got
                elif not same(base, got):
                    cls, sig = classify(base, got)
                    found.append(Finding("jit", mode, cls, sig, pseed, base, got, src))
            if not self.args.no_determinism and "import threading" not in src:
                # The JIT's decisions must not depend on the clock or addresses: two runs, same log
                # (programs with threads are exempt: the GIL hand-over order is the OS's).
                first, second = (run(self.x2 + list(JITLOG.flags), path, (), self.args.hash_seed, self.args.timeout)
                                 for _ in range(2))
                diff = jit_diff(first, second)
                if diff is not None:
                    found.append(Finding("nondet", JITLOG, "jitlog", "nondet@" + diff, pseed, first, second, src))
        finally:
            path.unlink(missing_ok=True)
        return discarded, found

    # -- minimisation -------------------------------------------------------------------------
    def predicate(self, f: Finding):
        off_mode = Mode("off", ("--jit=off",))
        cache: dict[str, bool] = {}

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
                if ref is not None and f.kind == "nondet":
                    first, second = (run(self.x2 + list(f.mode.flags), path, (), self.args.hash_seed, self.args.timeout)
                                     for _ in range(2))
                    result = jit_diff(first, second) is not None
                elif ref is not None:
                    off = run(self.x2 + list(off_mode.flags), path, (), self.args.hash_seed, self.args.timeout)
                    if f.kind == "interp":
                        result = not same(ref, off) and classify(ref, off)[0] == f.cls
                    elif same(ref, off):
                        got = run(self.x2 + list(f.mode.flags), path, f.mode.env, self.args.hash_seed, self.args.timeout)
                        result = not same(off, got) and classify(off, got)[0] == f.cls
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
        binname = Path(self.args.x2).name
        fid = f"{f.kind[0]}-{binname}-{f.seed}-{f.mode.name}"
        path = FINDINGS / f"{fid}.py"
        path.with_suffix(".orig.py").write_text(f.src, encoding="utf-8")
        # Re-run the minimised program for the saved outputs and reproduction rate.
        tmp = self.tmp("final")
        tmp.write_text(small, encoding="utf-8")
        ref = self.oracle_ok(tmp) or f.ref
        off = run(self.x2 + ["--jit=off"], tmp, (), self.args.hash_seed, self.args.timeout)
        base = ref if f.kind == "interp" else off
        hits, got = 0, None
        for _ in range(3):
            g = run(self.x2 + list(f.mode.flags), tmp, f.mode.env, self.args.hash_seed, self.args.timeout)
            if f.kind == "nondet":
                g2 = run(self.x2 + list(f.mode.flags), tmp, f.mode.env, self.args.hash_seed, self.args.timeout)
                if jit_diff(g, g2) is not None:
                    hits += 1
                    base, got = g, g2
            elif not same(base, g):
                hits += 1
                got = g
        tmp.unlink(missing_ok=True)
        if got is None:
            base, got = (f.ref, f.got) if f.kind == "nondet" else (base, f.got)
        now = ("nondet@" + (jit_diff(base, got) or "?")) if f.kind == "nondet" else classify(base, got)[1]
        env = " ".join(f"{k}={v}" for k, v in f.mode.env)
        x2_rel = oracle.rel(Path(self.args.x2))
        arch = "arch -x86_64 " if self.args.x64 else ""
        replay = (f"cd {oracle.ROOT} && {env_line(self.args.hash_seed, f.mode.env)} "
                  f"{arch}{x2_rel} {' '.join(f.mode.flags)} {oracle.rel(path)} </dev/null >/tmp/jf.out 2>/tmp/jf.err")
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
            fails = sum(not same(f.ref, run(self.x2 + plain, path.with_suffix(".orig.py"), (), self.args.hash_seed,
                                           self.args.timeout)) for _ in range(5))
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
            again = run(self.x2 + list(f.mode.flags), path, f.mode.env, self.args.hash_seed, self.args.timeout)
            if same(base, again):
                path.with_suffix(".txt").write_text("\n".join(header) + "\n", encoding="utf-8")
                path.write_text(small, encoding="utf-8")
        meta = {"id": fid, "kind": f.kind, "cls": f.cls, "sig": f.sig, "seed": f.seed, "mode": f.mode.name,
                "flags": list(f.mode.flags), "env": dict(f.mode.env), "hash_seed": self.args.hash_seed,
                "binary": x2_rel, "x64": self.args.x64, "sig_min": now, "canonical_env": True, "replay": replay, "repro": f"{hits}/3",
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
        hits, sig = 0, ""
        for _ in range(tries):
            if meta["kind"] == "nondet":
                a, b = (run(prefix + [str(binary), *meta["flags"]], path, env, meta["hash_seed"], args.timeout, inherit)
                        for _ in range(2))
                diff = jit_diff(a, b)
                if diff is not None:
                    hits, sig = hits + 1, "nondet@" + diff
                continue
            off = run(prefix + [str(binary), "--jit=off"], path, env, meta["hash_seed"], args.timeout, inherit)
            if meta["kind"] == "interp":
                got, base = off, ref
            else:
                base = off
                got = run(prefix + [str(binary), *meta["flags"]], path, env, meta["hash_seed"], args.timeout, inherit)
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
    x2 = [str(args.x2)] if not args.x64 else ["arch", "-x86_64", str(args.x2)]
    rows = []
    for meta_path in sorted(FINDINGS.glob("*.json")):
        meta = json.loads(meta_path.read_text(encoding="utf-8"))
        if meta.get("x64", False) != args.x64:
            continue
        path = meta_path.with_suffix(".py")
        inherit = not meta.get("canonical_env", False)
        ref = run([sys.executable], path, (), meta["hash_seed"], 5.0, inherit)
        off = run(x2 + ["--jit=off"], path, (), meta["hash_seed"], args.timeout, inherit)
        base = ref if meta["kind"] == "interp" else off
        env = tuple(meta["env"].items())
        hits = 0
        cls = ""
        tries = 1 if meta["kind"] == "interp" else 3
        for _ in range(tries):
            if meta["kind"] == "nondet":
                a, b = (run(x2 + meta["flags"], path, env, meta["hash_seed"], args.timeout, inherit) for _ in range(2))
                diff = jit_diff(a, b)
                if diff is not None:
                    hits += 1
                    cls = "nondet@" + diff
                continue
            got = off if meta["kind"] == "interp" else run(x2 + meta["flags"], path, env, meta["hash_seed"], args.timeout,
                                                           inherit)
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
    print(f"retest {Path(args.x2).name}: {len(rows)} findings, {fixed} fixed, {len(rows) - fixed} not fixed")
    return 0


def main() -> int:
    oracle.ensure()
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--seed", type=int, default=0, help="master seed (program seeds derive from it)")
    p.add_argument("--count", type=int, default=100, help="valid programs to run")
    p.add_argument("--x2", type=Path, help="x2 binary (default: newest target/x2-wN, -x64 with --x64)")
    p.add_argument("--jobs", type=int, default=4)
    p.add_argument("--x64", action="store_true", help="run the binary under `arch -x86_64`")
    p.add_argument("--keep", action="store_true", help="keep every failing original under findings/raw/")
    p.add_argument("--stress-seeds", type=int, default=3, help="--jit-stress runs per program")
    p.add_argument("--hash-seed", default="0", help="PYTHONHASHSEED for every run")
    p.add_argument("--no-baseline", action="store_true",
                   help="skip the `--baseline=always`, `--baseline=on --baseline-hotfunc=2` and `--baseline=on` modes")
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
    for item in args.weight:
        name, _, value = item.partition("=")
        if name not in WEIGHTS:
            oracle.die(f"unknown shape {name!r}")
        WEIGHTS[name] = float(value)
    if args.gen is not None:
        sys.stdout.write(generate(args.gen))
        return 0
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
    print(f"jitfuzz seed={args.seed} count={args.count} x2={oracle.rel(args.x2)}{' (x64)' if args.x64 else ''}"
          f" modes={[m.name for m in modes_for(args, 0)]}", flush=True)

    def task(seed: int):
        disc, found = fz.check(seed)
        entries = []
        for f in found:
            if args.keep:
                raw.mkdir(parents=True, exist_ok=True)
                (raw / f"{f.seed}-{f.mode.name}.py").write_text(f.src, encoding="utf-8")
            entries.append(fz.record(f))
        return disc, entries

    with ThreadPoolExecutor(max_workers=args.jobs) as pool:
        futures = [pool.submit(task, s) for s in seeds]
        for fut in as_completed(futures):
            try:
                disc, entries = fut.result()
            except Exception as error:  # noqa: BLE001 - one broken case must not stop the campaign
                errors += 1
                print(f"ERROR {error}", flush=True)
                continue
            done += 1
            discarded += disc
            for e in entries:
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
    return int(bool(jit or interp or gc or nondet or errors))


if __name__ == "__main__":
    sys.exit(main())
