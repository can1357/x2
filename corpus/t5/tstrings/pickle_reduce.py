# tier: 5
# features: tstrings, pep750, pickle
# expect: stdout
import copy
import pickle
from string.templatelib import Interpolation, Template
x = 1
t = t'a{x!r:>3}b{x}'
fn, args = t.__reduce__()
print(fn.__module__, fn.__name__, args)
i = t.interpolations[0]
print(i.__reduce__())
for proto in range(pickle.HIGHEST_PROTOCOL + 1):
    u = pickle.loads(pickle.dumps(t, proto))
    print(proto, u.strings, u.interpolations)
print(pickle.loads(pickle.dumps(i)))
print(copy.copy(t), copy.deepcopy(i))
print(Template.__reduce__(Template())[1], Interpolation(2).__reduce__())
