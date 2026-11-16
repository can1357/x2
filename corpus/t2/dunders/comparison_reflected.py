# tier: 2
# features: dunders
# expect: stdout
class C:
    def __lt__(self, other): print('lt'); return NotImplemented
    def __gt__(self, other): print('gt'); return 'answer'
print(C() < C())
