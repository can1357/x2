"""Code-point sequence operators, slicing, repr/ascii, and format fields."""

from itertools import product

from _pools import TEXT
from _support import emit


for text in TEXT:
    for operation in ("repr", "ascii", "len"):
        emit(operation, text)
    for index in (-(1 << 100), -50, -3, -1, 0, 1, 2, 3, 50, 1 << 100):
        emit("getitem", text, index)
    for count in (-4, -1, 0, 1, 2, 5):
        emit("mul", text, count)
        emit("mul", count, text)
for left, right in product(TEXT[::2], repeat=2):
    for operation in ("add", "eq", "ne", "lt", "le", "gt", "ge", "contains"):
        emit(operation, left, right)
endpoints = (None, -(1 << 100), -12, -2, -1, 0, 1, 2, 12, 1 << 100)
steps = (None, -(1 << 100), -3, -1, 0, 1, 2, 3, 1 << 100)
for text, start, stop, step in product(TEXT[::4], endpoints, endpoints, steps):
    emit("slice", text, start, stop, step)

# Explicit argument binding, nested fields, access, conversions, escaping, and errors.
templates = (
    "", "{{}}", "{{{0}}}", "{}", "{0}", "{1}/{0}/{1}", "{0!s}", "{0!r}", "{0!a}",
    "{0:>12}", "{0:*^12}", "{0:+010.2f}", "{0:{1}}", "{name}", "{name!r:>12}",
    "{0[0]}", "{0[1]}", "{0.real}", "{0:{width}.{precision}f}", "{missing}",
    "{2}", "{} {0}", "{0} {}", "{", "}", "{0!q}", "{0:bad}", "{0:{1:{2}}}",
)
positionals = ([], ["é😀"], [123], [-1.25], [["a", "b"]], [3.125, ".2f"], ["x", 8], [1, 2, 3])
keywords = ([], [("name", "Straße")], [("name", 42), ("width", 10), ("precision", 3)])
for template, positional, named in product(templates, positionals, keywords):
    emit("str.format", template, positional, named)
for text, spec in product(TEXT[::3], ("", "s", ">12", "🦀^12", ".2", "12.3s", "+s", "=12", "012", "#s")):
    emit("format", text, spec)
for text, spec in product(TEXT[::3], ("%s", "%r", "%a", "%12s", "%-12.3s", "%c", "%d")):
    emit("percent_format", spec, text)
