"""Numeric format mini-language and percent conversions, including errors."""

from itertools import product
from random import Random

from _support import emit, from_bits, int_boundaries


rng = Random(0xF04A7)
integers = int_boundaries() + [False, True, 65, -65, 0x10FFFF, 0x110000]
floats = [0.0, -0.0, 1.0, -1.0, 0.125, -0.125, 1.23456789, -2.675,
          1e-310, 1e-5, 1e16, 1e300, float("inf"), float("-inf"), float("nan")]
floats.extend(from_bits(rng.getrandbits(64)) for _ in range(25))
specs = [""]
for fill_align, sign, alternate, zero_width, grouping, precision, kind in product(
    ("", ">", "<", "^", "=", "*>"),
    ("", "+", " "), ("", "#"), ("", "08", "12"),
    ("", ",", "_"), ("", ".2"), ("b", "c", "d", "e", "E", "f", "F", "g", "G", "n", "o", "s", "x", "X", "%"),
):
    # Deterministically sample this large cross product, retaining every axis.
    if rng.randrange(16) == 0:
        specs.append(fill_align + sign + alternate + zero_width + grouping + precision + kind)
specs.extend(("z", "z.1f", "+z.1f", "#010_x", "🦀^15", "é<12.3f", "0=+12.4g", "_>12d",
              "10.0f", ".0", ".17g", ",.2f", "_.6g", "{", "..2f", "++d", "5q", "1,2d"))
values = integers + floats
for spec in specs:
    # Include contrasting types for every spelling; rotate the boundary sample.
    chosen = [0, -1, 1 << 46, 1 << 64, 1.25, -0.0, float("inf"), float("nan")]
    chosen.extend(rng.sample(values, 5))
    for value in chosen:
        emit("format", value, spec)
for value, spec in product(values, ("", "+", "#", "08", "_", ",", ".0f", ".17g", "s")):
    emit("format", value, spec)

percent_specs = []
for flags, width, precision, kind in product(
    ("", "+", " ", "#", "0", "-", "+#0"), ("", "8"), ("", ".0", ".3"),
    ("d", "i", "u", "o", "x", "X", "e", "E", "f", "F", "g", "G", "c", "s", "r", "a"),
):
    percent_specs.append("%" + flags + width + precision + kind)
for spec in percent_specs:
    for value in (rng.choice(integers), rng.choice(floats), "é🦀"):
        emit("percent_format", spec, value)
for spec, value in product(
    ("%", "%q", "%b", "%_d", "%,d", "%5%", "%d %d", "literal %% %s", "%*.*f", "%#x", "%c"),
    (0, -1, 65, 0x110000, 1.25, "abc", (), (1,), (1, 2), (8, 3, 1.25)),
):
    emit("percent_format", spec, value)
