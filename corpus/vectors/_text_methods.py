"""Shared method matrix with domain-specific str and bytes argument spellings."""

from itertools import product

from _support import emit


def emit_methods(kind, values):
    """Exercise corresponding methods while preserving each domain's differences."""
    if kind == "str":
        unary = (
            "upper lower casefold title capitalize swapcase isalpha isdigit isdecimal "
            "isnumeric isalnum isspace isupper islower istitle isidentifier isprintable isascii"
        ).split()
        trim_chars = (None, "", " \t\n", "ab", "é", "😀", "\u2003\u00a0")
        separators = (None, "", " ", "a", "--", "😀")
        partitions = ("", "a", " ", "--", "é", "😀")
        needles = ("", "a", "ab", " ", "é", "😀")
        affixes = ("", "a", "é", "😀", ("a", "b"), (), ("a", 1))
        old_values = ("", "a", "ab", "é", "😀")
        new_values = ("", "X", "😀")
        join_values = ([], [""], ["a", "b"], ("é", "😀"), ["a", 1], b"abc")
        fills = (" ", "-", "é", "😀", "", "ab")
        codec_method = "encode"
    elif kind == "bytes":
        unary = "upper lower title capitalize swapcase isalpha isdigit isalnum isspace isupper islower istitle isascii".split()
        trim_chars = (None, b"", b" \t\n", b"ab", b"\xff\x00")
        separators = (None, b"", b" ", b"a", b"--", b"\x00")
        partitions = (b"", b"a", b" ", b"--", b"\x00", b"\xff")
        needles = (b"", b"a", b"ab", b"\x00", b"\xff", 0, 255, 256, -1)
        affixes = (b"", b"a", b"\xff", (b"a", b"b"), (), (b"a", 1))
        old_values = (b"", b"a", b"ab", b"\x00")
        new_values = (b"", b"X", b"\xff")
        join_values = ([], [b""], [b"a", b"b"], (b"\xff", b"\x00"), [b"a", 1], "abc")
        fills = (b" ", b"-", b"\xff", b"", b"ab", "x")
        codec_method = "decode"
    else:
        raise ValueError(f"unknown text domain: {kind}")
    bounds = ((None, None), (0, 0), (0, 2), (1, -1), (-20, 20), (20, 30), (3, 1), (-(1 << 100), 1 << 100))
    for value in values:
        def case(name, *args):
            emit(kind + "." + name, value, *args)

        for name in unary:
            case(name)
        for name, chars in product(("strip", "lstrip", "rstrip"), trim_chars):
            case(name, chars)
        for name, separator, maximum in product(("split", "rsplit"), separators, (-2, -1, 0, 1, 3)):
            case(name, separator, maximum)
        for keepends in (False, True):
            case("splitlines", keepends)
        for separator in partitions:
            case("partition", separator)
            case("rpartition", separator)
        for name, needle, (start, stop) in product(("find", "rfind", "index", "rindex", "count"), needles, bounds):
            case(name, needle, start, stop)
        for name, needle, (start, stop) in product(("startswith", "endswith"), affixes, bounds):
            case(name, needle, start, stop)
        for old, new, maximum in product(old_values, new_values, (-2, -1, 0, 1, 3)):
            case("replace", old, new, maximum)
        for elements in join_values:
            case("join", elements)
        for name, width, fill in product(("center", "ljust", "rjust"), (-2, 0, 1, 2, 5, 12), fills):
            case(name, width, fill)
        for width in (-2, 0, 1, 2, 5, 12):
            case("zfill", width)
        for size in (-8, -1, 0, 1, 2, 4, 8, 16):
            case("expandtabs", size)
        for encoding, errors in product(("utf-8", "latin-1", "ascii"), ("strict", "ignore", "replace", "backslashreplace")):
            case(codec_method, encoding, errors)
        case(codec_method, "not-a-codec", "strict")
