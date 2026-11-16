# tier: 3
# features: exceptions, chaining, cause, context
# expect: stdout
def show(e):
    print(type(e).__name__, e.args, type(e.__cause__).__name__, type(e.__context__).__name__,
          e.__suppress_context__)


try:
    try:
        {}["k"]
    except KeyError:
        raise ValueError("implicit")
except ValueError as e:
    show(e)
try:
    try:
        int("x")
    except ValueError as inner:
        raise TypeError("explicit") from inner
except TypeError as e:
    show(e)
    print(e.__cause__)
try:
    try:
        raise OSError(2, "gone")
    except OSError:
        raise LookupError("hidden") from None
except LookupError as e:
    show(e)
err = None
try:
    raise IndexError("first")
except IndexError as caught:
    err = caught
print(type(err).__name__, "caught" in dir())
try:
    raise RuntimeError
except RuntimeError as e:
    print(repr(e), str(e) == "", e.args)
try:
    raise ValueError("a", 1)
except (TypeError, ValueError) as e:
    print(repr(e), str(e))
