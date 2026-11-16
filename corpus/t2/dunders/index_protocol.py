# tier: 2
# features: dunders
# expect: stdout
class C:
    def __index__(self): return 2
c = C(); print([10, 20, 30][c], 'abcd'[:c], list(range(c)), bin(c))
