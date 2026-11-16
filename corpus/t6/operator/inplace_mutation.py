# tier: 6
# features: operator
# expect: stdout
import operator as o
a = [1]
b = o.iadd(a, [2])
print(a, b is a)
print(o.imul(a, 2), a)
print(o.iconcat(a, [3]), o.concat((1,), (2,)))
print(o.iadd(2, 3), o.ipow(2, 5))
