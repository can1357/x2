a = [[x * y for y in ys] for x in xs]
b = {x: {y for y in ys if y != x} for x in xs}
c = ((x for x in row) for row in rows)
d = [z for row in rows for z in [x for x in row]]
e = [lambda: x for x in xs]
