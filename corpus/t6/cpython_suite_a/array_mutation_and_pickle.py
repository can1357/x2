# tier: 6
# features: array, pickle, reversed
# expect: stdout
# __setitem__ re-checks the index after converting the value (which may
# shrink the array), and an exhausted reversed() pickles as reversed(())
# (test_array).
import array
import pickle

victim = array.array("i", range(8))


class Index:
    def __index__(self):
        victim.clear()
        return 0


try:
    victim[1] = Index()
except IndexError as error:
    print("IndexError", error, len(victim))

floats = array.array("d", [1.0, 2.0, 3.0])


class Float:
    def __float__(self):
        floats.pop()
        floats.pop()
        return 0.0


try:
    floats[1] = Float()
except IndexError as error:
    print("IndexError", error, floats)
floats.append(5.0)
floats[0] = 7.0
print(floats)

orig = array.array("b", [1, 2, 3])
it = reversed(orig)
print(list(it), it.__reduce__())
for proto in range(pickle.HIGHEST_PROTOCOL + 1):
    copy, data = pickle.loads(pickle.dumps((it, orig), proto))
    print(proto, type(copy).__name__, list(copy), data)
