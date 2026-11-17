# tier: 1
# features: functions, unpacking, errors
# expect: stdout
def f(*args, **kwargs):
    return args, sorted(kwargs)

print(f(*"ab", *range(2), **{"x": 1}, **{"y": 2}))
for call in [lambda: f(*5), lambda: f(**[1]), lambda: f(**{"x": 1}, x=2),
             lambda: f(**{"x": 1}, **{"x": 2}), lambda: f(**{1: 2})]:
    try:
        call()
    except TypeError as error:
        print("TypeError:", error)

class M:
    def keys(self):
        return ["k"]
    def __getitem__(self, key):
        return key * 2
print(f(**M()))
