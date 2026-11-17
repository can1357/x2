# tier: 6
# features: builtins, pickle
# expect: stdout
# __reduce__/__setstate__ of enumerate, zip, map, filter and reversed, and pickling them.
import copy
import pickle

e = enumerate("abc", 5)
next(e)
cls, (it, count) = e.__reduce__()
print(cls.__name__, count, list(it))
z = zip([1, 2], [3, 4], strict=True)
print(z.__reduce__()[0].__name__, len(z.__reduce__()[1]), z.__reduce__()[2:])
z.__setstate__(0)
print(z.__reduce__()[2:], zip().__reduce__())
m = map(abs, [-1, -2])
print(m.__reduce__()[1][0], m.__reduce__()[2:])
m.__setstate__(1)
print(m.__reduce__()[2:])
print(filter(None, [0, 1]).__reduce__()[1][0])
r = reversed([1, 2, 3])
print(r.__reduce__())
for state in (10, 0, -1, -5):
    r = reversed([1, 2, 3])
    r.__setstate__(state)
    print(state, r.__reduce__(), list(r))
try:
    reversed([1]).__setstate__("a")
except TypeError as exc:
    print("TypeError", exc)
r = reversed([1, 2])
list(r)
print(r.__reduce__())
for obj in (enumerate([7, 8], 3), zip("ab", "cd"), map(abs, [-1, -2]), filter(None, [0, 3]),
            reversed([4, 5, 6])):
    print(type(obj).__name__, list(pickle.loads(pickle.dumps(obj))), list(copy.copy(obj)))
print(enumerate.__reduce__.__doc__, "|", zip.__setstate__.__doc__)
print(map.__setstate__.__text_signature__, zip.__reduce__.__text_signature__)
