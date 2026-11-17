# tier: 1
# features: formatting, fstrings
# expect: stdout
x, s, f = 42, "text", 3.14159
print(f"{x!r:>6}|{s!a}|{f=:.2f}|{x=}|{ x = }")
print(f"{x:#010b}|{x:,}|{1234567.891:_.2f}|{-x:+}|{x:^7}|{s:*<8}")
print(f"{'nested ' + f'{x}'}|{{braces}}|{x:{'>'}{5}}")
width, precision = 10, 3
print(f"{f:{width}.{precision}}|{f:{width}.{precision}e}")
print(f"{[1, 2][-1]}|{ {'a': 1}['a'] }|{(lambda: 'lam')()}")
print(f"{None!s:>5}|{True:d}|{0.5:%}|{1e-7:g}|{float('inf'):5}")
for spec in ["d", ".2f", "x"]:
    try:
        print(format("str", spec))
    except ValueError as error:
        print("ValueError:", error)
try:
    f"{x:,d,}"
except ValueError as error:
    print("ValueError:", error)
print(f"{'multi'}" f"{x}" "plain")
