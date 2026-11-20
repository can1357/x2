import gc
import re
import sys

sys.path.insert(0, sys.argv[1])
import t_numbers as m

ADDRESS = re.compile(r" at 0x[0-9a-fA-F]*")


def show(label, thunk):
    # Object reprs carry addresses (possibly cut short by the label's width): drop them.
    label = ADDRESS.sub("", label)
    try:
        print(label, "->", repr(thunk()))
    except BaseException as error:
        print(label, "!!", type(error).__name__, repr(str(error)))


class Index:
    def __init__(self, v):
        self.v = v

    def __index__(self):
        return self.v


class IntLike:
    def __int__(self):
        return 42


class FloatLike:
    def __float__(self):
        return 2.5


class BadFloat:
    def __float__(self):
        return "x"


class ComplexLike:
    def __complex__(self):
        return 1 + 2j


class MyInt(int):
    pass


class MyFloat(float):
    pass


class MyComplex(complex):
    pass


class Num:
    def __add__(self, other):
        return ("add", other)

    def __radd__(self, other):
        return ("radd", other)

    def __iadd__(self, other):
        return ("iadd", other)

    def __pow__(self, other, mod=None):
        return ("pow", other, mod)

    def __rpow__(self, other, mod=None):
        return ("rpow", other, mod)

    def __neg__(self):
        return "neg"


BIG = 2**100
INTS = [0, 1, -1, 2**31 - 1, 2**31, -2**31, -2**31 - 1, 2**32 - 1, 2**32, 2**63 - 1, 2**63,
        -2**63, -2**63 - 1, 2**64 - 1, 2**64, -2**64, BIG, -BIG, True, MyInt(5), Index(7),
        Index(2**70), IntLike(), 1.5, "1", None]
CONVERSIONS = ["as_long", "as_long_and_overflow", "as_longlong_and_overflow", "as_unsigned_long",
               "as_unsigned_long_mask", "as_longlong", "as_unsigned_longlong",
               "as_unsigned_longlong_mask", "as_ssize_t", "as_size_t", "as_int", "as_double",
               "as_void_ptr", "fixed_width"]
for name in CONVERSIONS:
    for value in INTS:
        show(f"{name}({value!r:.30})", lambda: getattr(m, name)(value))

show("as_double 2**1024", lambda: m.as_double(2**1024))
show("as_double 2**1023", lambda: m.as_double(2**1023))
show("as_double 2**53+1", lambda: m.as_double(2**53 + 1))
for x in [0.0, -0.0, 1.9, -1.9, 1e300, float("inf"), float("-inf"), float("nan"), 2.0**63]:
    show(f"from_double({x!r})", lambda: m.from_double(x))

for text, base in [(b"123", 10), (b"  -0x1f  ", 0), (b"0b101", 0), (b"z", 36), (b"12abc", 10),
                   (b"1_000", 10), (b"1__0", 10), (b"", 10), (b"   ", 10), (b"0o17", 8),
                   (b"017", 0), (b"0", 0), (b"00", 0), (b"9" * 30, 10), (b"10", 1), (b"10", 37),
                   (b"+7", 10), (b"7 x", 10)]:
    show(f"from_string({text!r}, {base})", lambda: m.from_string(text, base))
for text, base in [("123", 10), ("\u0661\u0662", 10), ("  42  ", 0), ("x", 10), (b"12", 10),
                   ("1e3", 10), ("10", 2)]:
    show(f"from_unicode({text!r}, {base})", lambda: m.from_unicode(text, base))

for value in [0, 1, -1, 127, 128, 255, 256, -128, -129, 2**63, -2**63, BIG, -BIG, Index(5),
              MyInt(-3), 1.5]:
    for n in [0, 1, 2, 8, 16]:
        for flags in [-1, 0, 1, 3, 4, 5, 8, 16, 17, 1 | 4 | 8]:
            show(f"as_native_bytes({value!r:.30}, {n}, {flags})",
                 lambda: m.as_native_bytes(value, n, flags))
for data in [b"", b"\x01", b"\xff", b"\x00\x80", b"\x80\x00", b"\x01\x02\x03\x04\x05\x06\x07\x08\x09"]:
    for flags in [-1, 0, 1, 3, 4, 5]:
        for unsigned in [False, True]:
            show(f"from_native_bytes({data!r}, {flags}, {unsigned})",
                 lambda: m.from_native_bytes(data, flags, unsigned))
for value in [0, 1, -1, 255, 256, -256, 2**64 - 1, -2**63, BIG]:
    for n in [1, 2, 8, 16]:
        for little in [False, True]:
            for signed in [False, True]:
                show(f"byte_array({value!r}, {n}, {little}, {signed})",
                     lambda: m.byte_array(value, n, little, signed))

for value in [0, 1, -1, 2**64, -2**64, True, False, MyInt(-9), 3, -7]:
    show(f"signs({value!r})", lambda: m.signs(value))
for value in [1.5, "x", Index(3)]:
    show(f"sign_error({value!r:.20})", lambda: m.sign_error(value))
for value in [0, 1, -1, 2**30, 2**30 - 1, -2**30, 2**31, 2**40, 2**62, 2**63 - 1, -2**63, 2**63,
              BIG, True, False, MyInt(5)]:
    show(f"compact({value!r})", lambda: m.compact(value))
RADIX_BITS = 30
RADIX_MASK = (1 << RADIX_BITS) - 1
for value in [False, True, 0, -6, -5, 1024, 1025, RADIX_MASK, -RADIX_MASK,
              -(2**30 + 17), 2**46 + 2**30 + 9, 2**63, -2**63,
              -(2**100 + 2**62 + 13), 2**341 + 2**303 + 2**65 + 11,
              -(2**1181 + 2**1098 + 2**33 + 99), MyInt(0), MyInt(1), MyInt(-2**301)]:
    count = (value.bit_length() + RADIX_BITS - 1) // RADIX_BITS
    sign = 1 if value == 0 else 2 if value < 0 else 0
    small_int = 4 if type(value) is int and -5 <= value <= 1024 else 0
    limbs = tuple((abs(value) >> (i * RADIX_BITS)) & RADIX_MASK for i in range(count))
    expected = ((count << 3) | sign | small_int, int(not -2**63 <= value < 2**63), limbs)
    assert m.long_payload(value) == expected, (value, m.long_payload(value), expected)
    if type(value) is int and -2**63 <= value < 2**63:
        assert m.fresh_long_payload(value) == expected

# Alternate one- and two-digit immediates through a crowded reuse cache.
for i in range(192):
    value = 2000 + i if i % 2 == 0 else -(2**43 + 2000 + i)
    assert m.fresh_long_payload(value) == m.long_payload(value)

def collect_then_return(x):
    gc.collect()
    return x

for subtype in [False, True]:
    for negative, digits in [(False, ()), (True, (3822,)), (True, (91, 16)),
                             (False, (14, 0, 27, 0, 928)), (True, (1, 0, 3) * 14)]:
        built = m.make_long_payload(subtype, negative, digits)
        expected = sum(d << (i * RADIX_BITS) for i, d in enumerate(digits))
        expected = -expected if negative else expected
        assert built == expected and type(built) is (m.LongProbe if subtype else int)
        if subtype or len(digits) >= 4:
            assert m.long_roundtrip_identity(built, collect_then_return)
            assert m.long_payload(built)[2] == digits
for n in [0, -4432, -(2**43 + 1), 2**160 + 12]:
    built, allocs = m.long_slot_new(n)
    assert allocs == 1 and type(built) is m.LongProbe and built == n
    assert m.long_roundtrip_identity(built, collect_then_return)
    before = m.long_alloc_count()
    built = m.LongProbe(n)
    assert m.long_alloc_count() == before + 1
    assert type(built) is m.LongProbe and built == n
    assert m.long_roundtrip_identity(built, collect_then_return)
# Parsing text allocates a new wide int inside int.__new__, with no Python owner.
# The C allocator must be able to collect before the subtype's digits are written.
m.long_collect_in_alloc(gc.collect)
try:
    for value in [2**2049 + 2**1207 + 17, -(2**1301 + 2**857 + 2**31 + 29)]:
        text = str(value)
        expected_payload = m.long_payload(value)
        before = m.long_collection_count()
        built, allocs = m.long_slot_new(text)
        assert allocs == 1 and m.long_collection_count() == before + 1
        assert type(built) is m.LongProbe and built == value
        assert m.long_payload(built) == expected_payload
        assert m.long_roundtrip_identity(built, collect_then_return)

        before = m.long_collection_count()
        built = m.LongProbe(text)
        assert m.long_collection_count() == before + 1
        assert type(built) is m.LongProbe and built == value
        assert m.long_payload(built) == expected_payload
        assert m.long_roundtrip_identity(built, collect_then_return)
finally:
    m.long_collect_in_alloc(None)

assert m.long_export_survives()
print("stock long payload, constructors and export lifetime ok")

for value in [0, 5, -BIG, True, MyInt(3)]:
    show(f"copy({value!r})", lambda: m.copy(value))
show("long_info", lambda: m.long_info())
for value in [0, 1, -1, 2**62, 2**63 - 1, -2**63, 2**63, -2**63 - 1, 2**64, BIG, -BIG, True,
              MyInt(-4), Index(3), 1.5, "x"]:
    show(f"export({value!r:.30})", lambda: m.export(value))
for negative, digits in [(False, []), (False, [5]), (True, [5]), (False, [0, 1]),
                         (True, [1, 2, 3]), (False, [2**30 - 1, 2**30 - 1, 2**30 - 1]),
                         (False, [0, 0, 0]), (True, [0]), (False, [1, 0, 0])]:
    show(f"writer({negative}, {digits})", lambda: m.writer(negative, digits))
show("writer discard", lambda: m.writer(False, [1, 2], True))
show("writer negative count", lambda: m.writer(False, Index(0)))
for text, base in [(b"123", 10), (b"-0x10", 16), (b"0x10", 0), (b"99999999999999999999", 10),
                   (b"-99999999999999999999", 10), (b"abc", 10), (b"  12", 10), (b"z", 36)]:
    show(f"strtol({text!r}, {base})", lambda: m.strtol(text, base))

for value in [1.5, -0.0, 3, BIG, 2**1024, MyFloat(2.5), FloatLike(), BadFloat(), Index(4),
              "1.5", None, 1 + 2j, True]:
    show(f"float_as_double({value!r:.30})", lambda: m.float_as_double(value))
for value in ["1.5", "  -inf ", "nan", "1_0.5", "1e400", "0x10", "abc", "", b"2.5",
              bytearray(b"3.5"), memoryview(b"4.5"), 5, "\u0661.5", "1.5\x00"]:
    show(f"float_from_string({value!r})", lambda: m.float_from_string(value))
show("float_info", lambda: m.float_info())
for x in [0.0, -0.0, 1.0, -2.5, 65504.0, 65520.0, 1e-8, 6e-8, 1e300, 3.4e38, 3.5e38, float("inf"),
          float("-inf"), float("nan"), 1e-320, 0.1]:
    for size in [2, 4, 8]:
        for le in [0, 1]:
            show(f"float_pack({x!r}, {size}, {le})", lambda: m.float_pack(x, size, le))
for data in [b"\x7c\x00", b"\x7e\x00", b"\xfc\x01", b"\x7f\x80\x00\x00", b"\x7f\xc0\x00\x01",
             b"\x7f\xf0\x00\x00\x00\x00\x00\x00", b"\x00\x01", b"\x00\x00\x00\x01"]:
    for le in [0, 1]:
        show(f"float_unpack({data!r}, {le})", lambda: m.float_unpack(data, le))
for value in [1.25, MyFloat(-3.5), 7]:
    show(f"float_field({value!r})", lambda: m.float_field(value))

for value in [1 + 2j, MyComplex(3, -4), 2.5, 7, ComplexLike(), FloatLike(), Index(3), "x",
              -0.0j, complex(float("nan"), float("inf"))]:
    show(f"complex_parts({value!r:.30})", lambda: m.complex_parts(value))
show("complex_new", lambda: m.complex_new(1.5, -0.0))
for op, a, b in [("sum", 1 + 2j, 3 - 1j), ("diff", 1 + 2j, 3 - 1j), ("neg", 1 + 2j, 0j),
                 ("prod", 1 + 2j, 3 - 1j), ("quot", 1 + 2j, 3 - 1j), ("quot", 1 + 2j, 0j),
                 ("pow", 1 + 2j, 2 + 0j), ("pow", 0j, -1 + 0j), ("pow", 0j, 1j), ("pow", 0j, 0j),
                 ("pow", 1e300 + 1e300j, 3 + 0j), ("abs", 3 + 4j, 0j), ("abs", 1e308 + 1e308j, 0j),
                 ("abs", complex(float("inf"), float("nan")), 0j),
                 ("quot", 1 + 1j, complex(1e-310, 1e-310))]:
    show(f"complex_arith({op}, {a!r}, {b!r})", lambda: m.complex_arith(op, a, b))

for value in [0, 1, -5, 2**40]:
    show(f"bool_from_long({value})", lambda: m.bool_from_long(value))
for x in [0.0, -0.0, 1.0, 1.5, -1.5, 1e300, float("inf"), float("-inf"), 2.0**61, -1.0]:
    show(f"hash_double({x!r})", lambda: m.hash_double(x, None))
show("hash_double nan none", lambda: m.hash_double(float("nan"), None))

for text in [b"1.5", b"  1.5", b"1.5abc", b"inf", b"-Infinity", b"nan", b"1e500", b"-1e500",
             b"1e-500", b"abc", b"", b"0x1p3", b"1_0", b"+.5"]:
    for use_end in [False, True]:
        for use_exc in [False, True]:
            show(f"string_to_double({text!r}, {use_end}, {use_exc})",
                 lambda: m.string_to_double(text, use_end, use_exc))
for value in [0.0, -0.0, 1.0, 0.1, 1e16, 1e-5, 123.456, float("inf"), float("-inf"), float("nan"),
              1e22, 5e-324]:
    for code, precision in [("r", 0), ("e", 3), ("f", 2), ("g", 5), ("E", 2), ("F", 1), ("G", 4),
                            ("r", 3)]:
        for flags in [0, 1, 2, 4, 8, 7]:
            show(f"double_to_string({value!r}, {code}, {precision}, {flags})",
                 lambda: m.double_to_string(value, code, precision, flags))

OPS = ["Add", "Subtract", "Multiply", "MatrixMultiply", "FloorDivide", "TrueDivide", "Remainder",
       "Divmod", "Lshift", "Rshift", "And", "Xor", "Or", "InPlaceAdd", "InPlaceSubtract",
       "InPlaceMultiply", "InPlaceMatrixMultiply", "InPlaceFloorDivide", "InPlaceTrueDivide",
       "InPlaceRemainder", "InPlaceLshift", "InPlaceRshift", "InPlaceAnd", "InPlaceXor",
       "InPlaceOr"]
PAIRS = [(7, 2), (7.5, 2), (1, 0), (1.0, 0), ([1], [2]), ([1], 3), (3, [1]), ("a", "b"),
         ("a", 3), ("x%s", 5), (Num(), 1), (1, Num()), (None, 1), (1, "a"), ({1}, {2}),
         ((1,), (2,)), (2 + 1j, 1j), (1, -1)]
for op in OPS:
    for a, b in PAIRS:
        show(f"{op}({a!r:.20}, {b!r:.20})", lambda: m.binary(op, a, b))
lst = [1]
print("inplace list identity", m.binary("InPlaceAdd", lst, [2]) is lst, lst)
for a, b, c in [(2, 10, None), (2, 10, 7), (2, -1, None), (2, -1, 5), (2.0, 0.5, None),
                (-8.0, 1 / 3, None), (0, -1, None), (Num(), 2, None), (2, Num(), None),
                (Num(), 2, 5), (2, 3, 5.0), (None, 2, None), ("a", 2, None), (2, 3, Num()),
                (3, 2, 0)]:
    for inplace in [False, True]:
        show(f"power({a!r:.20}, {b!r:.20}, {c!r:.20}, {inplace})", lambda: m.power(a, b, c, inplace))
for op in ["Negative", "Positive", "Absolute", "Invert", "Index", "Long", "Float"]:
    for a in [5, -2.5, False, BIG, "x", None, Num(), Index(3), IntLike(), FloatLike(), 1 + 1j,
              MyInt(4), MyFloat(1.5), b"12", "12", bytearray(b"7"), [1], Index(1.5)]:
        if op == "Invert" and a is False:
            continue
        show(f"{op}({a!r:.20})", lambda: m.unary(op, a))
for a in [255, -255, 0, BIG, Index(10), True, 1.5, "x"]:
    for base in [2, 8, 10, 16, 3]:
        show(f"to_base({a!r:.20}, {base})", lambda: m.to_base(a, base))
for a in [5, -5, 2**70, -2**70, Index(2**70), Index(-2**70), True, 1.5, "x", MyInt(2**80)]:
    for which in [0, 1, 2]:
        show(f"as_ssize({a!r:.20}, {which})", lambda: m.as_ssize(a, which))
for a in [5, 1.5, 1j, "x", None, Index(1), IntLike(), FloatLike(), ComplexLike(), True, b"1",
          [1], MyInt(1), Num()]:
    show(f"checks({a!r:.20})", lambda: m.checks(a))
for i in [0, 1, 2, 3, 4, 6, 9, 10, 11, 12, 13, 15]:
    show(f"null_args({i})", lambda: m.null_args(i))
