# tier: 6
# features: operator
# expect: stdout
from operator import attrgetter
class C: pass
a, b = C(), C()
a.child = b
b.value = 7
a.name = 'root'
print(attrgetter('child.value')(a))
print(attrgetter('name', 'child.value')(a))
try: attrgetter('child.missing')(a)
except Exception as e: print(type(e).__name__)
