# tier: 6
# features: py315, frozendict, reprlib, operator, functools, types
# expect: stdout
# frozendict with assorted stdlib helpers.
import reprlib, copy, types, operator, functools, string
fd = frozendict({i: i * i for i in range(10)})
print(reprlib.repr(fd))
print(reprlib.repr(frozendict(a=1)), reprlib.repr([frozendict()]))
try:
    copy.replace(fd, a=1)
except TypeError as exc:
    print("TypeError", exc)
mp = types.MappingProxyType(fd)
print(mp[3], len(mp), type(mp.copy()).__name__)
print(operator.itemgetter(1, 2)(fd), operator.or_(frozendict(a=1), {"b": 2}))
print(functools.reduce(operator.or_, [frozendict(a=1), {"b": 2}, frozendict(c=3)]))
@functools.lru_cache
def total(mapping):
    return sum(mapping.values())
print(total(frozendict(a=1, b=2)), total(frozendict(b=2, a=1)), total.cache_info())
print(string.Template("$a-$b").substitute(frozendict(a=1, b=2)))
print("{a}".format_map(frozendict(a=2)), "%(a)s" % frozendict(a=3))
print(eval("a + 1", {}, frozendict(a=4)))
try:
    exec("a = 1", {}, frozendict())
except TypeError as exc:
    print("TypeError", exc)
try:
    eval("x", frozendict(x=1))
except TypeError as exc:
    print("TypeError", exc)
print(vars(types.SimpleNamespace(**frozendict(q=1))))
print(sorted(fd.items(), key=operator.itemgetter(1), reverse=True)[:3])
