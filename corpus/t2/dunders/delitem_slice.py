# tier: 2
# features: dunders
# expect: stdout
class C:
    def __delitem__(self, key): print(key.start, key.stop, key.step)
c = C(); del c[:3]
