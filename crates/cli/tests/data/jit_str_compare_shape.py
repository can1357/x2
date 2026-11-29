# RUN: --jit=off --baseline=off %s
# RUN: --jit=on --baseline=off %s
# RUN: --jit=on --baseline=on %s
# RUN: --jit=on --baseline=on --jit-hotloop=3 %s
# STDOUT: jit_str_compare_shape.py.out

# One loop per fused compare: str ordering, `x.lower() == y.lower()` and `x.upper() != "K"`,
# `s[a:b] == t`, `s[1:4] != t` and `len(s[a:])`.


def ordering(n):
    words = ["apple", "banana", "cherry", "\xe9t\xe9", "\u20ac", "\U0001f600"]
    text = "the quick brown fox"
    count = 0
    for i in range(n):
        a = words[i % 6]
        b = words[(i + 1) % 6]
        if a < b:
            count += 1
        count += a >= b
        if text[i % 19] < "n":
            count += 1
    return count


def folding(n):
    xs = ["Hello", "WORLD", "caf\xe9", "Stra\xdfe"]
    ys = ["hello", "world", "CAF\xc9", "STRASSE"]
    count = 0
    for i in range(n):
        x = xs[i % 4]
        y = ys[i % 4]
        if x.lower() == y.lower():
            count += 1
        count += x.upper() != "WORLD"
    return count


def slicing(n):
    s = "hello world"
    t = "world"
    count = 0
    for i in range(n):
        a = i % 7
        if s[a:a + 5] == t:
            count += 1
        count += s[1:4] != t
        count += len(s[a:])
    return count


print(ordering(3000), folding(3000), slicing(3000))
