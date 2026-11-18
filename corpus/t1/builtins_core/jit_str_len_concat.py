# tier: 1
# features: strings, jit
# expect: stdout
# `len()` of strs (constant, built, non-ASCII) and fused concatenation chains in hot loops,
# with an operand that changes between str and another kind.


def lengths(n):
    names = ["alpha", "βeta", "", "g\u00e4mma", "\U0001f600x"]
    total = 0
    for i in range(n):
        a = names[i % 5]
        b = names[(i // 5) % 5]
        s = a + ":" + b + "!"
        total += len(s) + len(a) + len("const") + len(a + b)
        t = "[" + a
        t = t + b
        total += len(t)
    return total, s, t


def mixed(n):
    parts = ["x", "yy", 3, "zzz"]
    out = 0
    errors = 0
    for i in range(n):
        a = "p" + str(i % 7)
        b = parts[i % 4] if i > n // 2 else "q"
        try:
            s = a + "-" + b + "."
            out += len(s)
        except TypeError:
            errors += 1
    return out, errors


print(lengths(3000))
print(mixed(3000))
