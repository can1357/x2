# tier: 2
# features: exceptions, init
# expect: stdout
class NoSuperInit(Exception):
    def __init__(self, a, b):
        self.a = a

class WithSuper(Exception):
    def __init__(self, a, b):
        super().__init__(a + b)

class NewOverride(Exception):
    def __new__(cls, *args):
        obj = super().__new__(cls, "fixed")
        return obj

e1 = NoSuperInit(1, 2)
print(e1.args, str(e1), repr(e1), e1.a)
e2 = WithSuper(1, 2)
print(e2.args, str(e2), repr(e2))
e3 = NewOverride(1, 2)
print(e3.args, repr(e3))
e4 = Exception()
print(e4.args, repr(e4), str(e4) == "")
print(repr(Exception(1, "two")), str(Exception((1,))))
