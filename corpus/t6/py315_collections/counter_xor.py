# tier: 6
# features: py315, collections
# expect: stdout
# Counter gained symmetric difference: ^ and ^= (absolute count differences).
from collections import Counter
p = Counter(a=5, b=3, c=2, d=2)
q = Counter(a=1, b=3, c=5, e=1)
print(p ^ q)
print(q ^ p, (p ^ q) == (q ^ p))
print((p ^ q) == ((p - q) | (q - p)))
print(Counter("aab") ^ Counter("abb"), Counter() ^ Counter(), Counter(x=1) ^ Counter())
neg = Counter(a=-2, b=1)
print(neg ^ Counter(a=1), Counter(a=1) ^ neg)
print(Counter(a=0) ^ Counter(b=0))
c = Counter(a=5, b=3, c=2, d=2)
alias = c
c ^= Counter(a=1, b=3, c=5, e=1)
print(c, c is alias)
c ^= Counter(a=-1)
print(c)
try:
    Counter() ^ {"a": 1}
except TypeError as exc:
    print("TypeError", exc)
print(Counter.__xor__(Counter(), {"a": 1}))
cp, cq = Counter(a=1, b=0, c=1), Counter(c=1, d=0, e=1)
print(sorted(set(cp ^ cq)), sorted({"a", "c"} ^ {"c", "e"}))
