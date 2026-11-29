# RUN: --jit=off --baseline=always --jit-dump=trace -S %s
# STDOUT: none_comparisons.py.out

# Compare literal None after adding and removing inherited rich methods.

class Base: pass
class Child(Base): pass
def probe(x):
    return x == None, None == x, x != None, None != x, 1 if x == None else 0
x = Child()
for _ in range(64):
    assert probe(None) == (True, True, False, False, 1)
    assert probe(1) == probe(x) == (False, False, True, True, 0)
seen = []
def eq(self, other):
    seen.append('eq')
    return 'equal'
Base.__eq__ = eq
print(probe(x), seen)
Base.__ne__ = lambda self, other: []
print(probe(x))
del Base.__eq__
del Base.__ne__
print(probe(x))
