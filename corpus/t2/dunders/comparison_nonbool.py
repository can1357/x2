# tier: 2
# features: dunders
# expect: stdout
class C:
    def __lt__(self, other): return ['result']
    def __eq__(self, other): return 17
print(C() < C(), C() == C(), C() != C())
