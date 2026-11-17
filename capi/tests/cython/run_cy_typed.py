import sys

sys.path.insert(0, sys.argv[1])
import cy_typed as m

print(m.div(7, 2), m.catch(m.div, 1, 0), m.fib(50), m.catch(m.fib, -1))
print(m.mean([1, 2, 3.5]), m.catch(m.mean, []) if False else None)
try:
    m.mean([])
except ValueError as e:
    print("ValueError", e)
try:
    m.mean(None)
except TypeError as e:
    print("TypeError", e)
print(m.square(7), m.square(2.5), m.hypot(3, 4), m.pymod(-7, 3))
print(m.catch(m.div, 2 ** 40, 1))
try:
    m.to_char(300)
except OverflowError as e:
    print("OverflowError", e)
print(m.to_char(200))
print(m.strings("héllo", b"abc"))
print(m.kwonly(1), m.kwonly(1, b=3, z=4, y=5))
try:
    m.kwonly(1, 2)
except TypeError as e:
    print("TypeError", e)
try:
    m.div("x", 1)
except TypeError as e:
    print("TypeError", e)
print(m.varargs(), m.varargs(1, 2, 3))
try:
    m.reraise()
except RuntimeError as e:
    print("RuntimeError", e, repr(e.__cause__), e.__context__ is e.__cause__)
print(issubclass(m.AppError, ValueError), m.AppError.__module__, m.fib.__name__, m.fib.__qualname__)
