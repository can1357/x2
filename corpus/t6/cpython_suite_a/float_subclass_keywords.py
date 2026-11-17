# tier: 6
# features: float, subclass
# expect: stdout
# float() rejects keywords unless a subclass has its own __init__ to take
# them (test_float.test_keywords_in_subclass).
class Plain(float):
    pass


class WithInit(float):
    def __init__(self, arg, newarg=None):
        self.newarg = newarg


for call in (lambda: float(x=1), lambda: Plain(x=0), lambda: Plain(2.5, y=1)):
    try:
        call()
    except TypeError as error:
        print("TypeError", error)
u = WithInit(2.5, newarg=3)
print(type(u).__name__, float(u), u.newarg)
try:
    WithInit(1.0, 2.0, 3.0)
except TypeError as error:
    print("TypeError", error)
print(float(), Plain(), float("1e3"))
