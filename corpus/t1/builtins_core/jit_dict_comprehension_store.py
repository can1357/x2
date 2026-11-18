# tier: 1
# features: dicts, comprehensions, jit
# expect: stdout
# Dict comprehensions and displays in hot loops: int, float, str and bool keys, repeated
# keys (the last value wins, the first key object stays), and a key whose hash runs Python.


class Key:
    def __init__(self, n):
        self.n = n

    def __hash__(self):
        return self.n % 3

    def __eq__(self, other):
        return isinstance(other, Key) and other.n % 3 == self.n % 3

    def __repr__(self):
        return f"Key({self.n})"


def build(n):
    total = 0
    last = None
    for r in range(n):
        squares = {i: i * i + r for i in range(10) if i % 3}
        mixed = {1: "a", 1.0: "b", True: "c", "s": r}
        halves = {i / 2: i for i in range(6)}
        total += sum(squares.values()) + len(mixed) + len(halves)
        last = (squares, mixed, halves)
    return total, last


def strange(n):
    out = None
    for r in range(n):
        out = {Key(i): i for i in range(r % 7)}
    return out


print(build(2000))
print(strange(500))
