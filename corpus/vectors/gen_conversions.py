"""Float text, parser errors, exact integer strings, and rounding boundaries."""

from itertools import product
from random import Random

from _support import emit, float_bits, from_bits, int_boundaries, random_int


rng = Random(0xC0A7)
values = [from_bits(rng.getrandbits(64)) for _ in range(12000)]
for exponent in range(-1074, 1024, 7):
    value = 2.0 ** exponent
    raw = float_bits(value)
    for bits in (raw - 1, raw, raw + 1):
        values.extend((from_bits(bits), from_bits(bits | (1 << 63))))
for exponent in range(-323, 309):
    value = float(f"1e{exponent}")
    raw = float_bits(value)
    for bits in (raw - 1, raw, raw + 1):
        values.extend((from_bits(bits), from_bits(bits | (1 << 63))))
values.extend((0.0, -0.0, float("inf"), float("-inf"), float("nan"), 2.675, -2.675))
for value in values:
    emit("repr", value)
for value in values[::5] + [0.0, -0.0, float("inf"), float("-inf"), float("nan")]:
    emit("int", value)
    emit("round", value)
for value, digits in product(values[::80] + [0.5, 1.5, 2.5, -0.5, -1.5, -2.5, 2.675],
                             (-(1 << 100), -400, -324, -309, -100, -17, -2, -1, 0, 1, 2, 15, 16, 17, 100, 308, 324, 400, 1 << 100, None)):
    emit("round_ndigits", value, digits)

integers = int_boundaries() + [random_int(rng, 2048) for _ in range(500)]
integers.extend((1 << 1024, -(1 << 1024), (1 << 1024) - (1 << 970), (1 << 1024) - (1 << 971)))
for value in integers:
    emit("str", value)
    emit("float", value)
    emit("round", value)
for value, digits in product(integers[::8], (-1000, -100, -64, -20, -1, 0, 1, 1000, None)):
    emit("round_ndigits", value, digits)

spellings = (
    "", " ", "+", "-", "0", "-0", "+123", "  -123\t", "1_000", "_1", "1_", "1__0",
    "0b101", "0B_101", "0o755", "0O_7", "0xAbCd", "0X_FF", "010", "08", "0_0", "z",
    "1.0", "1e3", "nan", "inf", "１２３", "١٢٣", "\u00a0123\u2003", "1\x002", "−1", "1 2",
)
for spelling, base in product(spellings, (0, 2, 8, 10, 16)):
    emit("int_parse", spelling, base)
for base, spec in ((2, "b"), (8, "o"), (10, "d"), (16, "x")):
    for value in integers[::3]:
        text = format(abs(value), spec)
        grouped = "_".join(text[index:index + 3] for index in range(0, len(text), 3))
        for spelling in (text, "-" + text, "+" + grouped, " \t" + grouped + "\n"):
            emit("int_parse", spelling, base)
for spelling in (
    "", " ", "+", "-", ".", ".5", "5.", "0", "-0", "+0.0", "1e-324", "5e-324", "1e309",
    "-1e9999", "1_000.5_0", "1__0", "_1.0", "1_.0", "1._0", "1e_2", "1e+2", "1e", "--1",
    "nan", "NaN", "+nan", "-NaN", "inf", "Infinity", "-infinity", " nan ", "1.0f", "0x1p0",
    "１２.５", "١٢.٥", "\u200312.5\u00a0", "1\x002", "1,000", "1 2", "∞",
):
    emit("float", spelling)
