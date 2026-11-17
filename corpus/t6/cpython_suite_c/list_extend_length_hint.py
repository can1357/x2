# tier: 6
# features: list_methods, cpython_suite
# expect: stdout
# list.extend ignores a __length_hint__ that would overflow len + hint (CPython's
# list_extend_iter); an empty list still refuses an impossible hint (test_userlist).
import sys
from collections import UserList

class Lying:
    def __init__(self, hint, items=()):
        self.hint, self.items = hint, list(items)
    def __iter__(self):
        return self
    def __next__(self):
        if self.items:
            return self.items.pop(0)
        raise StopIteration
    def __length_hint__(self):
        return self.hint

for start in ([1, 2, 3, 4], [], [0]):
    for hint in (sys.maxsize, sys.maxsize - 1, 0, 3):
        a = list(start)
        try:
            a.extend(Lying(hint, "xy"))
            print(len(start), hint == sys.maxsize, a)
        except MemoryError:
            print(len(start), hint == sys.maxsize, "MemoryError")
u = UserList([1, 2, 3, 4])
u.extend(Lying(sys.maxsize))
print(u)
