# tier: 6
# features: collections
# expect: stdout
from collections import namedtuple
P = namedtuple('P', 'x y', defaults=[9])
p = P(2)
print(p, p._fields, p._field_defaults)
print(p._replace(y=4), p._asdict(), P._make([5, 6]))
try:
    p._replace(z=1)
except Exception as e:
    print(type(e).__name__)
