# tier: 6
# features: list, generators, types, cpython_suite
# expect: stdout
# list == re-checks lengths after a mutating __eq__; list.__init__ accepts keywords when a
# subclass overrides __new__; __class_getitem__ = None is unsubscriptable.

class X:
    def __eq__(self, other):
        list2.clear()
        return NotImplemented
class Y:
    def __eq__(self, other):
        list1.clear()
        return NotImplemented
list1, list2 = [X()], [Y()]
print(list1 == list2, list1 != list2)
class Z:
    def __eq__(self, other):
        list3.clear()
        return NotImplemented
list3, list4 = [Z()], [1]
print(list3 == list4, list3 < list4)

class WithNew(list):
    def __new__(cls, seq, extra=None):
        self = super().__new__(cls, seq)
        self.extra = extra
        return self
w = WithNew([1, 2], extra=3)
print(type(w).__name__, list(w), w.extra)
class Plain(list):
    pass
for call in (lambda: Plain(sequence=()), lambda: list(x=1), lambda: Plain([1], [2])):
    try:
        call()
    except TypeError as e:
        print(e)

class NoneGetitem(tuple):
    __class_getitem__ = None
class D:
    __class_getitem__ = None
for cls in (NoneGetitem, D):
    try:
        cls[int]
    except TypeError as e:
        print(e)

