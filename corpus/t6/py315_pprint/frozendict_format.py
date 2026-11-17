# tier: 6
# features: py315, pprint, frozendict
# expect: stdout
# pprint formats frozendict like dict, sorted by default, wrapping long values.
import pprint
fd = frozendict({"b": 1, "a": list(range(12)), "c": frozendict(x=1)})
pprint.pprint(fd)
pprint.pprint(fd, width=30)
pprint.pprint(fd, width=30, sort_dicts=False)
pprint.pprint(frozendict(), width=1)
class Settings(frozendict):
    pass
pprint.pprint(Settings(alpha="a" * 30, beta="b" * 30))
pprint.pprint([frozendict(k=i) for i in range(3)], width=20)
print(pprint.saferepr(fd))
print(pprint.isreadable(fd), pprint.isrecursive(fd))
loop = []
loop.append(frozendict(me=loop))
print(pprint.isrecursive(loop), pprint.isreadable(loop))
pprint.pprint(frozendict(n=123456789), underscore_numbers=True)
pprint.pprint(frozendict(deep=frozendict(deeper=frozendict(deepest=1))), depth=2)
