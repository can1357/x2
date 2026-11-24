import math


def classify(x):
    score = 0
    for _ in range(40):
        if math.isfinite(x):
            score += 1
        if math.isnan(x):
            score += 2
    return score


for x, score in [(-0.0, 40), (math.nan, 80), (math.inf, 0), (-math.inf, 0), (5e-324, 40), (7, 40)]:
    assert classify(x) == score


class NumberLike:
    calls = 0

    def __float__(self):
        self.calls += 1
        return math.nan


x = NumberLike()
assert classify(x) == 80 and x.calls == 80
try:
    classify("1")
except TypeError:
    pass
else:
    raise AssertionError("Python must not coerce a string")

math.isnan = math.isfinite
assert classify(0.5) == 120
print("predicates ok")
