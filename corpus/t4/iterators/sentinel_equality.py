# tier: 4
# features: iterators
# expect: stdout
class Stop:
    def __eq__(self, other):
        print('compare', other)
        return other == 2
values = iter([1, 2, 3])
print(list(iter(lambda: next(values), Stop())))
print(next(values))
