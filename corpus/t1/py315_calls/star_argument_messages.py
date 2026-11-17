# tier: 1
# features: py315, calls, unpacking, exceptions
# expect: stdout
# Messages for bad * and ** arguments at call sites (3.15 wording).
def f(*args, **kwargs):
    return args, kwargs
cases = ["f(*1)", "f(*None)", "print(*1)", "[].append(*1)", "f(**[])", "f(**1)",
         "f(*[], **{1: 2})", "f(**{'a': 1}, **{'a': 2})", "max(*5)", "dict(**[1])"]
for src in cases:
    try:
        eval(src)
    except TypeError as exc:
        print(f"{src:28} | {exc}")
class KeysBroken:
    def keys(self):
        raise AttributeError("keys broke")
    def __getitem__(self, key):
        return key
try:
    f(**KeysBroken())
except AttributeError as exc:
    print("AttributeError propagated:", exc)
class NoKeys:
    def __getitem__(self, key):
        return key
try:
    f(**NoKeys())
except TypeError as exc:
    print("TypeError", exc)
print(f(*frozendict(a=1), **frozendict(b=2)))
