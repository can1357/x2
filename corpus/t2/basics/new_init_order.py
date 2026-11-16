# tier: 2
# features: basics
# expect: stdout
class C:
    def __new__(cls, x):
        print('new', cls.__name__, x)
        return object.__new__(cls)
    def __init__(self, x): print('init', x)
print(type(C(4)).__name__)
