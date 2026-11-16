# tier: 2
# features: dunders
# expect: stdout
class C:
    def __eq__(self, other): print('eq'); return True
print(C() != C())
