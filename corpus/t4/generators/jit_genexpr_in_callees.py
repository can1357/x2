# tier: 4
# features: generators, genexpr, jit
# expect: stdout
# Consumers of generator expressions inside functions a hot loop calls (inlined into its
# trace): all/any over attributes with a free variable, sum/min/sorted/join, item kinds that
# change, bodies that call (the trace ends before them), and a recursive encoder.


class V:
    def __init__(self, mark, stay):
        self.mark = mark
        self.stay = stay


def ready(vs, mark):
    return all(v.mark == mark or v.stay for v in vs)


def stats(xs):
    return sum(x * 2 for x in xs), min(x for x in xs), sorted(x % 4 for x in xs)


def label(words, sep):
    return sep.join(w.upper() for w in words) + "|" + sep.join(w for w in words)


def encode(value):
    if isinstance(value, list):
        return "[" + ",".join(encode(item) for item in value) + "]"
    return str(value)


def run(n):
    vs = [V(1, False), V(2, True), V(1, False)]
    total = 0
    out = []
    for i in range(n):
        vs[1].stay = i % 9 != 0
        total += ready(vs, 1 + i % 2)
        xs = [i % 5, (i * 3) % 7, 2.5 if i % 97 == 96 else 4]
        s, m, o = stats(xs)
        total += int(s + m) + o[0]
        text = label(["ab", "c", "de"][: i % 3 + 1], "-")
        total += len(text)
        total += len(encode([i % 3, [i % 5, [1, 2]], []]))
        if i % 500 == 1:
            out.append((s, m, o, text, encode([i, [i + 1]])))
    return total, out


print(run(3000))
