# tier: 4
# features: generators, genexpr, jit
# expect: stdout
# all(), any() and sum() over generator expressions in hot loops: lengths that change, items
# of other kinds, a body that calls or raises, and free variables of the enclosing frame.


class Var:
    def __init__(self, i):
        self.mark = i % 3
        self.stay = i % 4 != 0
        self.value = i
        self.by = None if i % 5 else self


def run(n):
    pool = [Var(i) for i in range(12)]
    alls = anys = total = 0
    for i in range(n):
        inputs = pool[i % 7:i % 7 + 1 + i % 3]
        mark = i % 3
        if all(v.stay for v in inputs):
            alls += 1
        if any(v.mark == mark or v.by is None for v in inputs):
            anys += 1
        total += sum(v.value for v in inputs)
        total += sum(x * 0.5 for x in (1.0, 2.0, i % 4 * 1.0))
    print("plain", alls, anys, total)


def odd_items(n):
    seen = 0
    for i in range(n):
        items = [i % 3, "", None, [i % 2]] if i % 50 else [Var(i)]
        seen += all(x for x in items[:2])
        seen += any(x for x in items)
        seen += sum(k for k in range(i % 5))
    print("odd", seen)


def failing(n):
    caught = 0
    for i in range(n):
        try:
            caught += sum(10 // (k - 3) for k in range(i % 5))
        except ZeroDivisionError:
            caught -= 1
        caught += all(len(str(k)) == 1 for k in range(i % 12))
    print("failing", caught)


run(6000)
odd_items(6000)
failing(6000)
