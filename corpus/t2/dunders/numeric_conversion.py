# tier: 2
# features: dunders
# expect: stdout
class C:
    def __int__(self): return 2**80
    def __float__(self): return 1.25
print(int(C()), float(C()))
