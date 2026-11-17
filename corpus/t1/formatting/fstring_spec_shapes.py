# tier: 1
# features: formatting, fstrings
# expect: stdout
# Conversions with constant specs, several fields per f-string and format()/str.format, each
# inside a loop hot enough to be traced.

VALUES = [0, -7, 2**46, -2**80, 2.5, -0.0, float("nan"), "", "abc", "\xe9\u2605", "q'\"", True, None]
TEMPLATE = '''
def run(values):
    out = []
    for _ in range(6):
        out = []
        for v in values:
            try:
                out.append(f"{v%s}")
            except Exception as error:
                out.append("E:" + type(error).__name__ + ":" + str(error))
    return out
'''

for conversion in ("!r", "!s", "!a"):
    for spec in ("", ">12", "<6", "^7", ".3", "*^15.4", "+", "d"):
        namespace = {}
        field = conversion + (":" + spec if spec else "")
        exec(TEMPLATE % field, namespace)
        print(repr(field), "|".join(namespace["run"](VALUES * 6)[-len(VALUES):]))

# Several fields per f-string per f-string, the shapes the benchmark uses.
total = 0
for i in range(-300, 300):
    s = f"{i}:{i * 2:>8}|{'x' if i & 1 else 'y'}"
    t = f"[{i:+06,}] {i / 7:.3f} {str(i):^9} {i:#x}{i * 1.5:10.2e}<{-i:_}>"
    total += len(s) + len(t)
    if i % 97 == 0:
        print(s, t)
print(total)

# format() and str.format go through the same int, float and str formatters.
for value in (12345, -6.5, "ab", 2**70):
    for spec in ("", ">9", "+,", "x", ".2f", ".1s", "^10"):
        try:
            print(repr(format(value, spec)), repr("{:{}}".format(value, spec)))
        except ValueError as error:
            print("ValueError:", error)

# Guards inside an f-string (overflow, branches, a walrus) exit to its first field.
x, acc = 0, []
for i in range(200):
    big = i * 2**40
    acc.append(f"{i:>4}|{big * 64:x}|{x}{(x := x + 1)}|{'odd' if i % 3 else 'three':^7}")
print(len("".join(acc)), acc[0], acc[-1], acc[133])
