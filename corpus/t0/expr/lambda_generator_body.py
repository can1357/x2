a = lambda: (yield value)
b = lambda source: (yield from source)
c = lambda: ((yield one), (yield two))
d = lambda x: (bound := x)
e = lambda: [x for x in source]
