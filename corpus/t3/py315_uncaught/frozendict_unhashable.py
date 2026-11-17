# tier: 3
# features: py315, frozendict, uncaught
# expect: error: TypeError
# Hashing a frozendict with an unhashable value fails.
ok = frozendict(k=(1, 2))
print(hash(ok) == hash(frozendict(k=(1, 2))))
cache = {ok: "cached"}
print(cache[ok])
cache[frozendict(k=[1, 2])] = "never"
