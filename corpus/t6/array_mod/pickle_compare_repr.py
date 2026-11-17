# tier: 6
# features: array, pickle, comparison
# expect: stdout
import pickle, copy
from array import array
for code, init in [("d", [1.5, -0.0]), ("B", [0, 255]), ("q", [-2**63]), ("w", "xy")]:
    a = array(code, init)
    for protocol in (0, 2, 4):
        assert pickle.loads(pickle.dumps(a, protocol)) == a
    print(repr(a), copy.deepcopy(a) == a, a.__reduce_ex__(2)[1])
print(array("b", [1, 2]) == array("d", [1.0, 2.0]), array("b", [1]) < array("b", [1, 0]))
print(array("f", [float("nan")]) == array("f", [float("nan")]), array("b") == array("w"))
try:
    array("b", [1]) < array("w", "a")
except TypeError as error:
    print("TypeError:", error)
class Sub(array):
    pass
s = Sub("i", [3])
print(repr(s), s * 2, type(s * 2).__name__, type(s + s).__name__)
