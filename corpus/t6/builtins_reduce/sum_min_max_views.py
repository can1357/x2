# tier: 6
# features: builtins, dict
# expect: stdout
# sum/min/max over dicts and dict views: native items, mixed types, NaN, ties, mutation.
nan = float('nan')
ints = {i: i * i % 37 for i in range(50)}
print(sum(ints), sum(ints.values()), sum(ints.keys(), 10), min(ints.values()), max(ints))
floats = {'a': 1.5, 'b': -2.25, 'c': 1e308, 'd': 1e308}
print(sum(floats.values()), min(floats.values()), max(floats.values()))
print(sum({1: 2**70, 2: 3}.values()), sum({1: 2**62, 2: 2**62}.values()), sum({1: True, 2: 3}.values()))
print(sum({1: 1, 2: 2.5, 3: 3}.values()), sum({1: 1, 2: 1j}.values()), sum({0.5: 0}))
print(max({1: nan, 2: 1.0, 3: 2.0}.values()), max({1: 1.0, 2: nan, 3: 2.0}.values()))
print(min({1: 3, 2: 1.0, 3: 1}.values()), min({1: 1, 2: 1.0}.values()), max({1: 1.0, 2: 1}.values()))
print(max({1: [1], 2: [2], 3: [0]}.values()), min({'b': 1, 'a': 2}), max({}.values(), default='empty'))
print(max({1: 5, 2: 5.0}.values()), max({1: 2, 2: 7}.values(), key=lambda v: -v))
try:
    sum({1: 1, 2: 'x'}.values())
except TypeError as error:
    print('TypeError', error)
try:
    min({}.keys())
except ValueError as error:
    print('ValueError', error)
data = {1: 1, 2: 2, 3: 3}


class Grow:
    def __radd__(self, other):
        data[len(data) + 10] = 0
        return other


data[4] = Grow()
data[5] = 5
try:
    print(sum(data.values()))
except RuntimeError as error:
    print('RuntimeError', error)


class Less:
    def __init__(self, value):
        self.value = value

    def __lt__(self, other):
        return self.value < (other.value if isinstance(other, Less) else other)

    def __gt__(self, other):
        return self.value > (other.value if isinstance(other, Less) else other)

    def __repr__(self):
        return f'Less({self.value})'


print(min({1: 5, 2: Less(3), 3: 1, 4: 0.5}.values()), max({1: 5, 2: Less(9), 3: 7}.values()))
print(sum(range(10)), sum([1, 2, 3][::2]), sum((x for x in ints.values() if x % 2), 0.5))
