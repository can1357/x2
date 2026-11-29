# RUN: --jit=off --baseline=off %s
# RUN: --jit=on --baseline=off %s
# RUN: --jit=on --baseline=on %s
# RUN: --jit=on --baseline=on --jit-hotloop=3 %s
# STDOUT-FILE: bytes_identity_x2.out

"""x2's identity facts for no-op bytes operations: `op(x) is x` for an exact `bytes`
receiver, a `bytearray` and a `bytes`-subclass instance holding the same data, on every one
of a hot loop's passes. Object identity is implementation-defined, so this is x2's choice
rather than CPython's output; each operation leaves the value unchanged."""


class B(bytes):
    pass


IDENT = bytes(range(256))
ROT = bytes.maketrans(b"abc", b"bcd")

NOOPS = [
    ("strip()", b"abc", lambda x: x.strip()),
    ("strip(None)", b"a b", lambda x: x.strip(None)),
    ("strip(b'xy')", b"abc", lambda x: x.strip(b"xy")),
    ("strip(mv'xy')", b"abc", lambda x: x.strip(memoryview(b"xy"))),
    ("lstrip()", b"abc ", lambda x: x.lstrip()),
    ("lstrip(b'c')", b"abc", lambda x: x.lstrip(b"c")),
    ("rstrip()", b" abc", lambda x: x.rstrip()),
    ("rstrip(ba'a')", b"abc", lambda x: x.rstrip(bytearray(b"a"))),
    ("strip() of b''", b"", lambda x: x.strip()),
    ("replace(b'z', b'q')", b"abc", lambda x: x.replace(b"z", b"q")),
    ("replace(b'a', b'q', 0)", b"abc", lambda x: x.replace(b"a", b"q", 0)),
    ("replace(b'a', b'q', count=0)", b"abc", lambda x: x.replace(b"a", b"q", count=0)),
    ("replace(b'b', b'b')", b"abc", lambda x: x.replace(b"b", b"b")),
    ("replace(mv'b', ba'b')", b"abc", lambda x: x.replace(memoryview(b"b"), bytearray(b"b"))),
    ("replace(b'', b'')", b"abc", lambda x: x.replace(b"", b"")),
    ("replace(b'zz', b'') of b''", b"", lambda x: x.replace(b"zz", b"")),
    ("removeprefix(b'z')", b"abc", lambda x: x.removeprefix(b"z")),
    ("removeprefix(b'')", b"abc", lambda x: x.removeprefix(b"")),
    ("removesuffix(mv'z')", b"abc", lambda x: x.removesuffix(memoryview(b"z"))),
    ("removesuffix(b'')", b"abc", lambda x: x.removesuffix(b"")),
    ("ljust(-1)", b"abc", lambda x: x.ljust(-1)),
    ("ljust(3)", b"abc", lambda x: x.ljust(3)),
    ("rjust(2, b'*')", b"abc", lambda x: x.rjust(2, b"*")),
    ("center(3, ba'*')", b"abc", lambda x: x.center(3, bytearray(b"*"))),
    ("zfill(3)", b"-42", lambda x: x.zfill(3)),
    ("zfill(0)", b"42", lambda x: x.zfill(0)),
    ("expandtabs()", b"a\nb\rc", lambda x: x.expandtabs()),
    ("expandtabs(0)", b"abc", lambda x: x.expandtabs(0)),
    ("translate(None)", b"abc", lambda x: x.translate(None)),
    ("translate(IDENT)", b"abc", lambda x: x.translate(IDENT)),
    ("translate(ROT) without a, b, c", b"xyz", lambda x: x.translate(ROT)),
    ("translate(None, b'q')", b"abc", lambda x: x.translate(None, b"q")),
    ("translate(ROT, mv'q') without a, b, c", b"xyz", lambda x: x.translate(ROT, memoryview(b"q"))),
    ("lower()", b"abc1", lambda x: x.lower()),
    ("lower() of high bytes", b"\xff\xc9\xe9", lambda x: x.lower()),
    ("upper()", b"ABC1", lambda x: x.upper()),
    ("swapcase()", b"12 !", lambda x: x.swapcase()),
    ("title()", b"Hello World", lambda x: x.title()),
    ("capitalize()", b"Hello world", lambda x: x.capitalize()),
    ("capitalize() of b''", b"", lambda x: x.capitalize()),
    ("[:]", b"abc", lambda x: x[:]),
    ("[0:3]", b"abc", lambda x: x[0:3]),
    ("[-100:100]", b"abc", lambda x: x[-100:100]),
    ("[::1]", b"abc", lambda x: x[::1]),
    ("[slice(None)]", b"abc", lambda x: x[slice(None)]),
    ("+ b''", b"abc", lambda x: x + b""),
    ("+ ba''", b"abc", lambda x: x + bytearray()),
    ("+ mv''", b"abc", lambda x: x + memoryview(b"")),
    ("* 1", b"abc", lambda x: x * 1),
    ("bytes()", b"abc", lambda x: bytes(x)),
    ("split()[0]", b"abc", lambda x: x.split()[0]),
    ("split(b'|')[0]", b"abc", lambda x: x.split(b"|")[0]),
]


def same(op, x):
    """Whether `op(x) is x` on every one of 40 passes: `mixed` when the passes disagree."""
    hits = 0
    for _ in range(40):
        result = op(x)
        if result != x:
            return "not a no-op"
        if result is x:
            hits += 1
    return {0: "False", 40: "True"}.get(hits, "mixed")


def concat_keeps(left, right, kept, inplace):
    """Whether `left + right` (and `left += right` when `inplace`) is `kept` on every one of
    40 passes."""
    hits = 0
    for _ in range(40):
        if left + right is kept:
            hits += 1
        if inplace:
            target = left
            target += right
            if target is kept:
                hits += 1
    return {0: "False", 80 if inplace else 40: "True"}.get(hits, "mixed")


def cut_add(x, i, j, s):
    """`x[i:j] + s` with the slice dying in the sum (the shape the JIT fuses)."""
    return x[i:j] + s


def slice_sum_keeps(x, i, j, s, kept):
    """Whether `x[i:j] + s` is `kept` on every one of 40 passes."""
    hits = 0
    for _ in range(40):
        if cut_add(x, i, j, s) is kept:
            hits += 1
    return {0: "False", 40: "True"}.get(hits, "mixed")


def main():
    for name, data, op in NOOPS:
        exact = bytes(bytearray(data))
        facts = [same(op, exact), same(op, bytearray(data)), same(op, B(data))]
        print(name, *facts)
    empty = bytes(bytearray())
    abc = bytes(bytearray(b"abc"))
    sub = B(b"abc")
    array = bytearray(b"abc")
    print("bytes + b''", concat_keeps(abc, empty, abc, True))
    print("b'' + bytes", concat_keeps(empty, abc, abc, True))
    print("b'' + B", concat_keeps(empty, sub, sub, True))
    print("B'' + bytes", concat_keeps(B(), abc, abc, True))
    print("B + b''", concat_keeps(sub, empty, sub, True))
    print("b'' + ba", concat_keeps(empty, array, array, False))
    print("ba + b''", concat_keeps(array, empty, array, False))
    print("ba'' + bytes", concat_keeps(bytearray(), abc, abc, False))
    tail = bytes(bytearray(b"xyz"))
    sub_tail = B(b"xyz")
    forms = [abc, array, sub]
    print("x[0:3] + b'' is x", *(slice_sum_keeps(x, 0, 3, empty, x) for x in forms))
    print("x[1:1] + s is s", *(slice_sum_keeps(x, 1, 1, tail, tail) for x in forms))
    print("x[1:1] + B is B", *(slice_sum_keeps(x, 1, 1, sub_tail, sub_tail) for x in forms))


main()
