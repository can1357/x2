# tier: 1
# features: formatting, ints
# expect: stdout
for n in [0, 7, -7, 255, 2**46, -2**46 - 1, 10**20]:
    print(f"{n:b}|{n:#o}|{n:#X}|{n:,}|{n:_d}|{n:+08d}|{n:e}|{n:.2%}")
for spec in ["c", "s", ".2d", "=+10", "#b"]:
    try:
        print(repr(format(65, spec)))
    except ValueError as error:
        print(spec, "ValueError:", error)
print(format(True, "d"), format(True), format(5, ""), format(-5, "=5"), format(5, "^#7x"))
