# tier: 6
# features: operator
# expect: stdout
import operator as o
print([f(2, 3) for f in [o.lt, o.le, o.eq, o.ne, o.ge, o.gt]])
a = []
print(o.is_(a, a), o.is_not(a, []), o.truth(a), o.not_(a))
print(o.contains([1, 2], 2), o.countOf([1, 2, 1], 1), o.indexOf([1, 2], 2))
