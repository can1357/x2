# tier: 6
# features: set_methods, set, add, discard, remove, pop, clear
# expect: stdout
s = set()
print(s.add(1), s.add(True), sorted(s))
print(s.discard(2), s.remove(1), len(s))
try:
    s.remove(1)
except KeyError as e:
    print(type(e).__name__)
s.add(7)
print(getattr(s, "pop")(), len(s))
try:
    getattr(s, "pop")()
except KeyError as e:
    print(type(e).__name__)
s.add(8)
print(s.clear(), len(s))
