# tier: 2
# features: dunders
# expect: stdout
class C:
    def __index__(self): return 9
print(int(C()), float(C()))
