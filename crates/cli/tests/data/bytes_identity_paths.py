# RUN: --jit=off --baseline=off %s
# RUN: --jit=on --baseline=off %s
# RUN: --jit=on --baseline=on %s
# RUN: --jit=on --baseline=on --jit-hotloop=3 %s
# STDOUT-FILE: bytes_identity_paths.out

"""Bytes operations on both sides of their no-op boundaries: the value and the result type of
each, for exact `bytes`, `bytearray` and `bytes`-subclass receivers, with `bytes`, `bytearray`,
subclass and `memoryview` arguments. The battery runs in a hot loop; every pass must print
the same lines as the first."""


class B(bytes):
    pass


DATA = [
    b"",
    b"a",
    b"abc",
    b"Hello World",
    b"hello world",
    b" \tab c\n ",
    b"x\ty\r\n\tz\t",
    b"-42",
    b"\xff\xe9aB1",
    b"xyabcyx",
]

IDENT = bytes(range(256))
ROT = bytes.maketrans(b"abc", b"bcd")


def iadd(x, y):
    if isinstance(x, bytearray):
        # `+=` extends a bytearray in place: keep the shared receiver unchanged.
        x = bytearray(x)
    x += y
    return x


OPS = [
    ("strip()", lambda x: x.strip()),
    ("strip(None)", lambda x: x.strip(None)),
    ("strip(b'xy')", lambda x: x.strip(b"xy")),
    ("strip(ba'xy')", lambda x: x.strip(bytearray(b"xy"))),
    ("strip(mv'xy')", lambda x: x.strip(memoryview(b"xy"))),
    ("strip(b'')", lambda x: x.strip(b"")),
    ("lstrip()", lambda x: x.lstrip()),
    ("lstrip(b'xa')", lambda x: x.lstrip(b"xa")),
    ("rstrip()", lambda x: x.rstrip()),
    ("rstrip(mv' \\t')", lambda x: x.rstrip(memoryview(b" \t"))),
    ("replace(b'zz', b'q')", lambda x: x.replace(b"zz", b"q")),
    ("replace(b'a', b'q', 0)", lambda x: x.replace(b"a", b"q", 0)),
    ("replace(b'a', b'q', count=0)", lambda x: x.replace(b"a", b"q", count=0)),
    ("replace(b'a', b'a')", lambda x: x.replace(b"a", b"a")),
    ("replace(b'', b'')", lambda x: x.replace(b"", b"")),
    ("replace(b'', b'-')", lambda x: x.replace(b"", b"-")),
    ("replace(b'', b'-', 2)", lambda x: x.replace(b"", b"-", 2)),
    ("replace(b'a', b'q')", lambda x: x.replace(b"a", b"q")),
    ("replace(b'l', b'', count=1)", lambda x: x.replace(b"l", b"", count=1)),
    ("replace(ba'b', mv'bb')", lambda x: x.replace(bytearray(b"b"), memoryview(b"bb"))),
    ("replace(mv'l', ba'l')", lambda x: x.replace(memoryview(b"l"), bytearray(b"l"))),
    ("replace(B'o', b'o', -1)", lambda x: x.replace(B(b"o"), b"o", -1)),
    ("removeprefix(b'zz')", lambda x: x.removeprefix(b"zz")),
    ("removeprefix(b'')", lambda x: x.removeprefix(b"")),
    ("removeprefix(b'x')", lambda x: x.removeprefix(b"x")),
    ("removeprefix(mv'He')", lambda x: x.removeprefix(memoryview(b"He"))),
    ("removeprefix(self)", lambda x: x.removeprefix(bytes(x))),
    ("removesuffix(b'zz')", lambda x: x.removesuffix(b"zz")),
    ("removesuffix(ba'')", lambda x: x.removesuffix(bytearray())),
    ("removesuffix(b'x')", lambda x: x.removesuffix(b"x")),
    ("removesuffix(mv'ld')", lambda x: x.removesuffix(memoryview(b"ld"))),
    ("ljust(-5)", lambda x: x.ljust(-5)),
    ("ljust(n-1)", lambda x: x.ljust(len(x) - 1)),
    ("ljust(n)", lambda x: x.ljust(len(x))),
    ("ljust(n+1)", lambda x: x.ljust(len(x) + 1)),
    ("ljust(n+2, b'*')", lambda x: x.ljust(len(x) + 2, b"*")),
    ("rjust(n)", lambda x: x.rjust(len(x))),
    ("rjust(n, ba'*')", lambda x: x.rjust(len(x), bytearray(b"*"))),
    ("rjust(n+1)", lambda x: x.rjust(len(x) + 1)),
    ("rjust(n+3, ba'*')", lambda x: x.rjust(len(x) + 3, bytearray(b"*"))),
    ("center(n-1)", lambda x: x.center(len(x) - 1)),
    ("center(n, b'*')", lambda x: x.center(len(x), b"*")),
    ("center(n+1, b'*')", lambda x: x.center(len(x) + 1, b"*")),
    ("center(n+2)", lambda x: x.center(len(x) + 2)),
    ("center(n+3, b'*')", lambda x: x.center(len(x) + 3, b"*")),
    ("zfill(0)", lambda x: x.zfill(0)),
    ("zfill(n-1)", lambda x: x.zfill(len(x) - 1)),
    ("zfill(n)", lambda x: x.zfill(len(x))),
    ("zfill(n+1)", lambda x: x.zfill(len(x) + 1)),
    ("zfill(n+3)", lambda x: x.zfill(len(x) + 3)),
    ("expandtabs()", lambda x: x.expandtabs()),
    ("expandtabs(4)", lambda x: x.expandtabs(4)),
    ("expandtabs(0)", lambda x: x.expandtabs(0)),
    ("expandtabs(1)", lambda x: x.expandtabs(1)),
    ("expandtabs(-3)", lambda x: x.expandtabs(-3)),
    ("expandtabs(tabsize=3)", lambda x: x.expandtabs(tabsize=3)),
    ("translate(None)", lambda x: x.translate(None)),
    ("translate(IDENT)", lambda x: x.translate(IDENT)),
    ("translate(ba IDENT)", lambda x: x.translate(bytearray(IDENT))),
    ("translate(mv ROT)", lambda x: x.translate(memoryview(ROT))),
    ("translate(None, b'')", lambda x: x.translate(None, b"")),
    ("translate(None, b'zq')", lambda x: x.translate(None, b"zq")),
    ("translate(None, b'a')", lambda x: x.translate(None, b"a")),
    ("translate(IDENT, mv'l')", lambda x: x.translate(IDENT, memoryview(b"l"))),
    ("translate(ROT, b'x')", lambda x: x.translate(ROT, b"x")),
    ("translate(ROT, delete=ba'')", lambda x: x.translate(ROT, delete=bytearray())),
    ("lower()", lambda x: x.lower()),
    ("upper()", lambda x: x.upper()),
    ("swapcase()", lambda x: x.swapcase()),
    ("title()", lambda x: x.title()),
    ("capitalize()", lambda x: x.capitalize()),
    ("lower().lower()", lambda x: x.lower().lower()),
    ("upper().upper()", lambda x: x.upper().upper()),
    ("title().title()", lambda x: x.title().title()),
    ("capitalize().capitalize()", lambda x: x.capitalize().capitalize()),
    ("[:]", lambda x: x[:]),
    ("[0:]", lambda x: x[0:]),
    ("[:n]", lambda x: x[: len(x)]),
    ("[-100:100]", lambda x: x[-100:100]),
    ("[0:n:1]", lambda x: x[0 : len(x) : 1]),
    ("[::1]", lambda x: x[::1]),
    ("[slice(None)]", lambda x: x[slice(None)]),
    ("[1:]", lambda x: x[1:]),
    ("[:-1]", lambda x: x[:-1]),
    ("[-1:]", lambda x: x[-1:]),
    ("[::-1]", lambda x: x[::-1]),
    ("[::2]", lambda x: x[::2]),
    ("[0:0]", lambda x: x[0:0]),
    ("[5:2]", lambda x: x[5:2]),
    ("+ b''", lambda x: x + b""),
    ("+ ba''", lambda x: x + bytearray()),
    ("+ mv''", lambda x: x + memoryview(b"")),
    ("+ B''", lambda x: x + B()),
    ("+ b'!'", lambda x: x + b"!"),
    ("+ ba'!'", lambda x: x + bytearray(b"!")),
    ("+ mv'!'", lambda x: x + memoryview(b"!")),
    ("+ self", lambda x: x + x),
    ("b'' +", lambda x: b"" + x),
    ("ba'' +", lambda x: bytearray() + x),
    ("B'' +", lambda x: B() + x),
    ("mv'' +", lambda x: memoryview(b"") + x),
    ("b'!' +", lambda x: b"!" + x),
    ("ba'!' +", lambda x: bytearray(b"!") + x),
    ("+= b''", lambda x: iadd(x, b"")),
    ("+= mv''", lambda x: iadd(x, memoryview(b""))),
    ("b'' +=", lambda x: iadd(b"", x)),
    ("+= b'!'", lambda x: iadd(x, b"!")),
    ("* 1", lambda x: x * 1),
    ("bytes()", lambda x: bytes(x)),
    ("split(b'|')", lambda x: x.split(b"|")),
    ("split()", lambda x: x.split()),
    ("rsplit(b'|')", lambda x: x.rsplit(b"|")),
    ("rsplit()", lambda x: x.rsplit()),
    ("splitlines()", lambda x: x.splitlines()),
]


def show(value):
    if isinstance(value, (list, tuple)):
        return type(value).__name__ + "[" + ", ".join(show(v) for v in value) + "]"
    return f"{type(value).__name__}:{bytes(value)!r}"


def battery(receivers):
    lines = []
    for name, op in OPS:
        results = []
        for x in receivers:
            try:
                results.append(show(op(x)))
            except Exception as error:
                results.append("!" + type(error).__name__)
        lines.append(name + " " + " ".join(results))
    return lines


def main():
    receivers = []
    for data in DATA:
        receivers += [bytes(data), bytearray(data), B(data)]
    first = battery(receivers)
    for _ in range(24):
        if battery(receivers) != first:
            print("a later pass differs")
    for x in receivers:
        print(show(x), end=" ")
    print()
    print("\n".join(first))


main()
