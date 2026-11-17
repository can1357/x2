# tier: 6
# features: py315, pickle, frozendict, sentinel
# expect: stdout
# Pickling frozendict and module-level sentinels.
import pickle
fd = frozendict(a=1, b=[2, frozendict(c=3)])
for proto in range(pickle.HIGHEST_PROTOCOL + 1):
    try:
        back = pickle.loads(pickle.dumps(fd, proto))
    except TypeError as exc:
        print(proto, "TypeError", exc)
        continue
    print(proto, back, back == fd, type(back["b"][1]).__name__)
MARK = sentinel("MARK")
print(pickle.loads(pickle.dumps(MARK)) is MARK, MARK.__reduce__())
print(pickle.loads(pickle.dumps([MARK, MARK])) == [MARK, MARK])
local = sentinel("not_global")
try:
    pickle.dumps(local)
except pickle.PicklingError as exc:
    print("PicklingError", type(exc).__name__)
class Sub(frozendict):
    pass
s = pickle.loads(pickle.dumps(Sub(x=1)))
print(type(s).__name__, s)
shared = [1]
obj = frozendict(p=shared, q=shared)
back = pickle.loads(pickle.dumps(obj))
print(back["p"] is back["q"])
