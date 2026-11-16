# tier: 2
# features: dunders
# expect: stdout
class C:
    def __contains__(self, value): print('contains', value); return [1]
print(3 in C(), 3 not in C())
