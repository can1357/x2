# tier: 2
# features: dunders
# expect: stdout
class A:
    def __add__(self, other): print('add'); return NotImplemented
class B:
    def __radd__(self, other): print('radd'); return 7
print(A() + B())
