import re
import sys
import warnings

sys.path.insert(0, sys.argv[1])
import w8_getargs as m

warnings.simplefilter("always")


def show(label, thunk):
    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always")
        try:
            result = repr(thunk())
        except Exception as error:
            result = "!! %s: %s" % (type(error).__name__, error)
    notes = "".join(" [%s: %s]" % (w.category.__name__, w.message) for w in caught)
    line = "%s -> %s%s" % (label, result, notes)
    print(re.sub(r" at 0x[0-9a-f]+", "", line))


class Index:
    def __init__(self, value):
        self.value = value

    def __index__(self):
        return self.value


class Floaty:
    def __float__(self):
        return 2.5


class BadFloat:
    def __float__(self):
        return "nope"


class Complexy:
    def __complex__(self):
        return 1 + 2j


class IntSub(int):
    pass


class StrSub(str):
    pass


class Seq:
    def __len__(self):
        return 2

    def __getitem__(self, index):
        if index >= 2:
            raise IndexError(index)
        return index + 10


INTS = [0, 1, -1, 127, 128, 255, 256, -128, -129, 32767, 32768, -32768, -32769, 65535, 65536,
        2**31 - 1, 2**31, -2**31, -2**31 - 1, 2**32 - 1, 2**32, 2**63 - 1, 2**63, -2**63,
        -2**63 - 1, 2**64 - 1, 2**64, -2**64, True, IntSub(5), Index(7), Index(2**70), 1.5, "3",
        None, b"4"]
for code in "bBhHiIlkLKn":
    for value in INTS:
        show("unit %s %r" % (code, value if not isinstance(value, Index) else ("Index", value.value)),
             lambda: m.unit(code, value))

REALS = [0, 1.5, -2.25, 10**400, 2**1023, True, Floaty(), BadFloat(), Index(3), "1.0", None,
         1 + 2j, float("inf")]
for code in "fdD":
    for value in REALS:
        label = type(value).__name__ if isinstance(value, (Floaty, BadFloat, Index)) else repr(value)
        show("unit %s %s" % (code, label), lambda: m.unit(code, value))
show("unit D complexy", lambda: m.unit("D", Complexy()))
show("unit f overflow", lambda: m.unit("f", 1e300))

for code in ["c", "C", "p"]:
    for value in [b"x", b"xy", b"", bytearray(b"z"), bytearray(b"zz"), "a", "ab", "", "\u263a",
                  StrSub("q"), 0, 1, [], [0], None]:
        show("unit %s %r" % (code, value), lambda: m.unit(code, value))


class BadBool:
    def __bool__(self):
        raise RuntimeError("no truth")


show("unit p badbool", lambda: m.unit("p", BadBool()))

TEXTS = ["abc", "caf\u00e9", "a\x00b", "\ud800", StrSub("sub"), b"bytes", b"nul\x00",
         bytearray(b"ba"), memoryview(b"mv"), memoryview(b"abcdef")[::2], None, 5, ""]
for code in ["s", "z", "y", "s#", "z#", "y#", "s*", "z*", "y*", "w*", "S", "Y", "U", "es", "et",
             "es#", "et#"]:
    for value in TEXTS:
        show("unit %s %r" % (code, value), lambda: m.unit(code, value))
show("unit es unencodable", lambda: m.unit("es", "\u263a"))
show("unit et# bytearray", lambda: m.unit("et#", bytearray(b"raw\x00x")))
show("fixed_es fits", lambda: m.fixed_es("abcd"))
show("fixed_es too long", lambda: m.fixed_es("abcdef"))
show("unit O", lambda: m.unit("O", [1]))
show("object_type ok", lambda: m.object_type(5))
show("object_type bad", lambda: m.object_type("5"))
show("object_type sub", lambda: m.object_type(IntSub(3)))

show("tuples", lambda: m.tuples((1, (2, "x"))))
show("tuples opt", lambda: m.tuples((1, (2, "x")), 3))
show("tuples list", lambda: m.tuples([1, [2, "x"]]))
show("tuples seq", lambda: m.tuples((1, Seq())))
show("tuples short", lambda: m.tuples((1,)))
show("tuples long", lambda: m.tuples((1, (2, 3, 4))))
show("tuples int", lambda: m.tuples(5))
show("tuples str", lambda: m.tuples("ab"))
show("tuples None", lambda: m.tuples(None))
show("tuples inner bad", lambda: m.tuples((1, (2.5, 3))))
show("tuples list short", lambda: m.tuples([1]))
show("tuple_strings tuple", lambda: m.tuple_strings(("s", 1)))
show("tuple_strings list", lambda: m.tuple_strings(["s", 1]))
show("tuple_strings list short", lambda: m.tuple_strings(["s"]))

for which in range(12):
    for rest in [(), (1,), (1, 2), (1, 2, 3), ("x", 2), (1, "y")]:
        show("messages %d %r" % (which, rest), lambda: m.messages(which, rest))

for which, rest in [(0, ("a", 5)), (0, ("a", "b")), (1, (1,)), (1, ("x",)), (2, (1,)),
                    (3, (b"x",)), (3, (memoryview(b"abc"), 4))]:
    show("converters %d %r" % (which, rest), lambda: m.converters(which, rest))

show("keywords", lambda: m.keywords(1))
show("keywords all", lambda: m.keywords(1, 2, 3, c="c"))
show("keywords by name", lambda: m.keywords(1, b=3, a=2))
show("keywords posonly by name", lambda: m.keywords(a=1))
show("keywords too many", lambda: m.keywords(1, 2, 3, 4))
show("keywords too many kw", lambda: m.keywords(a=1, b=2, c=3, d=4, e=5))
show("keywords kwonly positional", lambda: m.keywords(1, 2, 3, 4))
show("keywords dup", lambda: m.keywords(1, 2, a=3))
show("keywords unknown", lambda: m.keywords(1, aa=3))
show("keywords unknown far", lambda: m.keywords(1, zzzz=3))
show("keywords missing", lambda: m.keywords())
show("keywords nonstr", lambda: m.keywords(1, **{"a": 1, "b": 2}))
show("keywords conv error", lambda: m.keywords(1, b="x"))
show("required ok", lambda: m.keywords_required(1, "s"))
show("required kw", lambda: m.keywords_required(beta="s", alpha=2))
show("required missing", lambda: m.keywords_required(1))
show("required missing kw", lambda: m.keywords_required(beta="s"))
show("required none", lambda: m.keywords_required())
for which in range(8):
    show("keywords_bad %d" % which, lambda: m.keywords_bad(which))
show("validate ok", lambda: m.validate({"a": 1}))
show("validate bad", lambda: m.validate({1: 1}))
show("validate notdict", lambda: m.validate([]))

show("fast", lambda: m.fast(1))
show("fast all", lambda: m.fast(1, 2, 3, z=4))
show("fast kw", lambda: m.fast(1, y=5, x=6))
show("fast none", lambda: m.fast())
show("fast too many", lambda: m.fast(1, 2, 3, 4))
show("fast unknown", lambda: m.fast(1, w=2))
show("fast typo", lambda: m.fast(1, yy=2))
show("fast dup", lambda: m.fast(1, 2, x=3))
show("fast bad", lambda: m.fast(1, 2, "y"))
show("fast posonly kw", lambda: m.fast(x=1))
show("fast_stack", lambda: m.fast_stack(1, 2, y=3, z=4))
show("fast_stack missing", lambda: m.fast_stack())
show("fast_stack unknown", lambda: m.fast_stack(1, q=1))
show("fast_stack kw only", lambda: m.fast_stack(1, 2, 3, 4))

show("unpack_kw", lambda: m.unpack_kw(1, c=3))
show("unpack_kw all", lambda: m.unpack_kw(1, 2, c=3, d=4))
show("unpack_kw byname", lambda: m.unpack_kw(a=1, b=2, c=3))
show("unpack_kw missing c", lambda: m.unpack_kw(1, 2))
show("unpack_kw missing a", lambda: m.unpack_kw(c=3))
show("unpack_kw too many", lambda: m.unpack_kw(1, 2, 3, c=3))
show("unpack_kw dup", lambda: m.unpack_kw(1, a=2, c=3))
show("unpack_kw unknown", lambda: m.unpack_kw(1, c=3, e=5))
show("unpack_kw way too many", lambda: m.unpack_kw(1, 2, 3, 4, 5))
show("unpack_kw none", lambda: m.unpack_kw())

show("stack_parse", lambda: m.stack_parse(1))
show("stack_parse 2", lambda: m.stack_parse(1, "s"))
show("stack_parse 0", lambda: m.stack_parse())
show("stack_parse bad", lambda: m.stack_parse("a"))
show("array_parse", lambda: m.array_parse(1, 2.5))
show("array_parse kw", lambda: m.array_parse(1, b=3.5))
show("array_parse kw a", lambda: m.array_parse(a=4))
show("array_parse bad", lambda: m.array_parse(c=4))

for which in range(6):
    for n in [0, 1, 2, 3, 4]:
        show("positional %d %d" % (which, n), lambda: m.positional(which, n))

show("compat", lambda: m.compat(7))
show("compat bad", lambda: m.compat("x"))
show("compat_bad", lambda: m.compat_bad(1))
show("unpack_tuple", lambda: m.unpack_tuple())
show("unpack_tuple 2", lambda: m.unpack_tuple(1, 2))
show("unpack_tuple 3", lambda: m.unpack_tuple(1, 2, 3))
show("unpack_not_tuple", lambda: m.unpack_not_tuple([1]))
show("va_parse", lambda: m.va_parse(1))
show("va_parse s", lambda: m.va_parse(1, "x"))
show("va_parse kw", lambda: m.va_parse(1, b="kw"))
show("va_parse bad", lambda: m.va_parse())
