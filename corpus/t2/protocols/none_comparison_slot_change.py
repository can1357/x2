# tier: 2
# features: comparisons, dunders, inheritance
# expect: stdout
class Base:
    pass

class Child(Base):
    pass

def compare(x, other):
    for _ in range(2000):
        equal = x == other
        unequal = other != x
        branches = 0
        if x != None:
            branches += 1
        if None == x:
            branches += 2
    return equal, unequal, branches

x = Child()
print(compare(x, None))
Base.__eq__ = lambda self, other: 'equal'
print(compare(x, None))  # Inherited object.__ne__ delegates to the new __eq__.
Base.__ne__ = lambda self, other: 'unequal'
print(compare(x, None))
del Base.__eq__, Base.__ne__
print(compare(x, x))
print(compare(None, x))
