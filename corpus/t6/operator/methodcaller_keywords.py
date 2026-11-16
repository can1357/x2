# tier: 6
# features: operator
# expect: stdout
from operator import methodcaller
print(methodcaller('replace', 'a', 'x', 1)('banana'))
class C:
    def f(self, x, *, y): return x + y
print(methodcaller('f', 3, y=4)(C()))
