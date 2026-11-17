# tier: 1
# features: lists, list, sort
# expect: stdout
import random

budget = 0


class Boom:
    def __init__(self, v):
        self.v = v

    def __lt__(self, other):
        global budget
        budget -= 1
        if budget == 0:
            raise ValueError("boom")
        return self.v < other.v


for limit in (1, 5, 40, 300, 900):
    budget = limit
    items = [Boom(v) for v in random.Random(limit).sample(range(200), 200)]
    try:
        items.sort()
    except ValueError as e:
        print(limit, e, [b.v for b in items][:15], sorted(b.v for b in items) == list(range(200)))
