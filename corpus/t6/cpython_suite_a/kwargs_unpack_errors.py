# tier: 6
# features: calls, kwargs, dict
# expect: stdout
# A KeyError raised by a ** mapping propagates; only a real duplicate becomes
# "got multiple values"; keys() returning a non-iterable uses 3.15's message
# (test_extcall).
class BrokenKeys:
    def keys(self):
        return 1


class D:
    def keys(self):
        return ["a"]

    def __getitem__(self, key):
        raise KeyError("some error")


def f(*args, **kwargs):
    return kwargs


for call in (lambda: f(**BrokenKeys()), lambda: {}.update(BrokenKeys()), lambda: dict(BrokenKeys()),
             lambda: {**BrokenKeys()}, lambda: f(**D()), lambda: f(a=1, **{"a": 2}),
             lambda: f(**{"a": 1}, **{"a": 2}), lambda: f(**{1: 2}), lambda: f(**{"a": 1}, **D()),
             lambda: f(**[1])):
    try:
        print(call())
    except Exception as error:
        print(type(error).__name__, error)
print(f(**{"x": 1}, **{"y": 2}), f(*(), **{}))
