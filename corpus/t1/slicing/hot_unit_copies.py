# tier: 1
# features: slicing, lists, jit
# expect: stdout
# Step-1 list slice copies in loops hot enough to trace: bounds of every form, copies that
# must not alias their source, and iteration over a copy while the source grows and shrinks.


class Box:
    def __init__(self, v):
        self.v = v

    def __repr__(self):
        return f"Box({self.v})"


def copies(items):
    out = []
    n = len(items)
    for i in range(-n - 2, n + 3):
        total = 0
        for _ in range(60):
            total += len(items[i:]) + len(items[:i]) + len(items[i:i + 2]) + len(items[:])
        out.append((i, total, items[i:], items[:i], items[i:-1]))
    return out


for row in copies([1, "two", 3.0, None, (5,)]):
    print(row)
print(copies([])[:2])

src = [Box(i) for i in range(6)]
lengths = 0
for i in range(300):
    part = src[i % 6:]
    part.append(i)
    part[0] = -i
    lengths += len(part)
print(src, lengths)

bodies = [[float(i), 0.0] for i in range(5)]
seen = 0
for step in range(200):
    for i in range(len(bodies)):
        for b in bodies[i + 1:]:
            b[1] += b[0] * 0.5
            seen += 1
            if step == 50 and i == 0:
                bodies.append([9.0, 0.0])
            if step == 120 and i == 1 and len(bodies) > 5:
                bodies.pop()
print(seen, bodies)
