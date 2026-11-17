# tier: 2
# features: py315, code, annotations, sys
# expect: stdout
# Assorted 3.15 object-model changes: co_lnotab removed, __main__ without
# __cached__, __annotate__ result checking, UTF-8 mode flag.
import sys
def f(a: int) -> str:
    return str(a)
print(hasattr(f.__code__, "co_lnotab"), hasattr(f.__code__, "co_lines"))
print("__cached__" in globals(), __spec__, __name__)
def g():
    pass
g.__annotate__ = lambda fmt: 1
try:
    g.__annotations__
except TypeError as exc:
    print("TypeError", exc)
g.__annotate__ = lambda fmt: {"x": int}
print(g.__annotations__)
try:
    g.__annotate__ = 5
except TypeError as exc:
    print("TypeError", exc)
print(sys.flags.utf8_mode, sys.getfilesystemencoding())
