# tier: 1
# features: functions, keywords, errors, loops
# expect: stdout
# Defaults and keyword-only defaults replaced after hot calls, and the errors of calls a
# direct binder hands to the general one.


def loads(s, *, cls=None, hook=None, parse_float=None, parse_int=None, **kw):
    return (s, cls, hook, parse_float, parse_int, sorted(kw.items()))


def mixed(a, b=2, /, c=3, *args, d, e=5, **kw):
    return (a, b, c, args, d, e, sorted(kw.items()))


def required(s, *, key):
    return (s, key)


def attempt(call):
    try:
        return call()
    except TypeError as error:
        return str(error)


for i in range(300):
    loads(i)
    mixed(i, d=0)
    required(i, key=i)

loads.__kwdefaults__ = {"parse_int": 4, "parse_float": 3, "hook": 2, "cls": 1}
print(loads(0))
loads.__kwdefaults__ = {"cls": 1}
print(attempt(lambda: loads(0)))
loads.__kwdefaults__ = None
print(attempt(lambda: loads(0)))

print(attempt(lambda: mixed(1, c=1, c2=2)))
print(attempt(lambda: required(1)))
print(attempt(lambda: required(1, key=1, key2=2)))
print(attempt(lambda: mixed(1, 2, 3, c=4, d=0)))
print(attempt(lambda: mixed()))
print(attempt(lambda: required(1, 2)))

mixed.__defaults__ = (20, 30)
print(mixed(1, d=0))
mixed.__kwdefaults__ = {"e": 50}
print(attempt(lambda: mixed(1)))
print(mixed(1, d=4))
