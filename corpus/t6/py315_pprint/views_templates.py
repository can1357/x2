# tier: 6
# features: py315, pprint
# expect: stdout
# pprint in 3.15 wraps dict views and t-string Templates/Interpolations.
import pprint
d = dict.fromkeys("abcdefghijklmnopqrst", 0)
pprint.pprint(d.keys())
pprint.pprint({"z": 1, "a": 2}.items(), width=12)
pprint.pprint({"x": [1] * 30}.values(), width=40)
pprint.pprint({}.keys())
name = "world"
t = t"hello {name!r:>10} and {len(name)}"
pprint.pprint(t)
pprint.pprint(t, width=40)
pprint.pprint(t.interpolations[0], width=30)
import collections
pprint.pprint(collections.OrderedDict(a=1).keys())
