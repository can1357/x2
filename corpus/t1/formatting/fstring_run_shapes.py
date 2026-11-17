# tier: 1
# features: formatting, fstrings
# expect: stdout
# Single fields whose result is used before (or instead of) being built into a string, in
# loops hot enough to be traced: each result must be the formatted value.


def build():
    return [(f"{i}" * 3, float) for i in range(60)]


def shapes(n):
    out = []
    for i in range(n):
        a = f"{i}" * 2
        b = f"{i:>3}" + "!"
        c = f"{i:x}" % ()
        d = f"{i}" == str(i)
        e = f"{i:04}"[1:3]
        t = (f"{i}", float, len, f"{i:b}")
        lst = [f"{-i}", int, f"{i * 0.5:.1f}"]
        dct = {f"{i}": str, "k": f"{i:o}"}
        two = f"{i}" + f"{i + 1:>2}"
        never = f"{i:_}"
        out.append((a, b, c, d, e, t[0], t[1].__name__, t[3], lst[0], lst[1].__name__,
                    lst[2], sorted(dct)[0], dct["k"], two, len(never)))
    return out


total = 0
for rnd in range(30):
    dt = build()
    total += len(dt[0][0]) + len(dt[-1][0])
    rows = shapes(40)
print(total, dt[7], dt[59][1].__name__)
print(rows[0])
print(rows[13])
print(rows[39])
