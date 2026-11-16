# tier: 2
# features: dunders
# expect: stdout
class C:
    def __getitem__(self, key):
        if isinstance(key, slice): return key.start, key.stop, key.step
        return key
c = C(); print(c[2:8:2], c[::-1], c[-3], c[1, 2])
