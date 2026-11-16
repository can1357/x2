# tier: 2
# features: dunders
# expect: stdout
class C:
    def __setitem__(self, key, value): print(key.start, key.stop, key.step, value)
c = C(); c[1::2] = [4, 5]
