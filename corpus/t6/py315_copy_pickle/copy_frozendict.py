# tier: 6
# features: py315, copy, frozendict
# expect: stdout
# copy treats frozendict as atomic for copy() and rebuilds it for deepcopy().
import copy
fd = frozendict(a=[1, 2], b=frozendict(c=[3]))
shallow = copy.copy(fd)
print(shallow is fd)
deep = copy.deepcopy(fd)
print(deep == fd, deep is fd, deep["a"] is fd["a"], deep["b"]["c"] is fd["b"]["c"])
print(type(deep).__name__, type(deep["b"]).__name__)
atomic = frozendict(x=1, y="s")
print(copy.deepcopy(atomic) is atomic, copy.deepcopy(atomic) == atomic)
shared = [0]
pair = frozendict(p=shared, q=shared)
dp = copy.deepcopy(pair)
print(dp["p"] is dp["q"], dp["p"] is shared)
memo = {}
outer = [fd, fd]
dc = copy.deepcopy(outer, memo)
print(dc[0] is dc[1], dc[0] is fd)
class Sub(frozendict):
    pass
s = Sub(k=[1])
print(type(copy.copy(s)).__name__, type(copy.deepcopy(s)).__name__, copy.deepcopy(s))
