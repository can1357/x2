# tier: 1
# features: functions, callable
# expect: stdout
class Multiplier:
    def __init__(self, k):
        self.k = k
    def __call__(self, *xs):
        return [x * self.k for x in xs]

double = Multiplier(2)
print(double(1, 2, 3), sorted([3, 1, 2], key=Multiplier(-1)))
funcs = [double, len, lambda x: x, print, Multiplier]
print([callable(f) for f in funcs])
print(list(map(Multiplier(3), [1, 2])))
class Meta(type):
    def __call__(cls, *args):
        return f"Meta.__call__{args}"
class K(metaclass=Meta):
    pass
print(K(1, 2))
