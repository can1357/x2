# tier: 1
# features: lists, list, sort
# expect: stdout
import random


class P:
    def __init__(self, v):
        self.v = v

    def __lt__(self, other):
        pass


class Rev(P):
    def __lt__(self, other):
        return self.v > other.v


class Same(P):
    pass


objs = [(Rev, Same)[min(j * 2 // 3, 1)](j) for j in range(3)]
print([o.v for o in sorted(objs)])
rng = random.Random(3)
for size in (5, 40, 200):
    objs = [rng.choice((Rev, Same, P))(rng.randrange(20)) for _ in range(size)]
    print(size, [o.v for o in sorted(objs)][:20])
    print(size, [o.v for o in sorted(objs, reverse=True)][:20])


class Coin:
    def __init__(self, v, rng):
        self.v, self.rng = v, rng

    def __lt__(self, other):
        return self.rng.random() < 0.5


rng = random.Random(11)
for size in (7, 64, 500):
    print(size, [c.v for c in sorted(Coin(i, rng) for i in range(size))][:25])

