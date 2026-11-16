# tier: 6
# features: operator
# expect: stdout
import operator as o
a = [1, 2, 3]
print(o.setitem(a, 1, 8), a)
print(o.delitem(a, 0), a, o.getitem(a, -1))
try: o.indexOf(a, 99)
except Exception as e: print(type(e).__name__)
