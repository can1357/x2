# tier: 6
# features: operator
# expect: stdout
import operator as o
for f in [o.add, o.sub, o.mul, o.truediv, o.floordiv, o.mod, o.pow]:
    print(f.__name__, f(-7, 3))
print(o.neg(3), o.pos(-2), o.abs(-4), o.invert(2))
print(o.lshift(1, 65), o.rshift(-8, 2), o.and_(6, 3), o.or_(6, 3), o.xor(6, 3))
