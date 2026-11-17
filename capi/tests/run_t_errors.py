import sys
import warnings

sys.path.insert(0, sys.argv[1])
import t_errors as m


def show(label, thunk):
    try:
        print(label, "->", repr(thunk()))
    except BaseException as error:
        print(label, "!!", type(error).__module__, type(error).__name__, repr(str(error)), error.args)


for i in range(12):
    show(f"raise {i}", lambda: m.raise_kind(i))
show("raise bad arg", lambda: m.raise_kind("x"))
show("null without error", lambda: m.null_without_error())
try:
    m.result_with_error()
except SystemError as error:
    print("result with error:", error, "| cause:", repr(error.__cause__), "| context:", repr(error.__context__))
try:
    m.chain()
except ValueError as error:
    print("chain:", repr(error), repr(error.__cause__), repr(error.__context__), error.__notes__,
          error.__suppress_context__)
show("fetch_restore lookup", lambda: m.fetch_restore(lambda: {}["k"]))
show("fetch_restore lazy", lambda: m.fetch_restore(lambda: m.raise_kind(0)))
show("fetch_restore ok", lambda: m.fetch_restore(lambda: "fine"))
try:
    m.catch_and_replace(lambda: 1 / 0)
except RuntimeError as error:
    print("replaced:", error, repr(error.__context__))
show("catch other", lambda: m.catch_and_replace(lambda: [][1]))
print(m.CustomError.__doc__, m.CustomError.__module__, [c.__name__ for c in m.SubError.__mro__])
try:
    m.raise_kind(5)
except LookupError as error:
    print("SubError caught as LookupError", error.args, isinstance(error, m.CustomError))
with warnings.catch_warnings(record=True) as caught:
    warnings.simplefilter("always")
    m.warn(7)
print([(w.category.__name__, str(w.message)) for w in caught])
with warnings.catch_warnings():
    warnings.simplefilter("error")
    show("warning as error", lambda: m.warn(1))
try:
    try:
        raise KeyError("ctx")
    except KeyError:
        raise ValueError("v", 2) from TypeError("cause")
except ValueError as error:
    show("exception_api", lambda: m.exception_api(error))
show("exception_api fresh", lambda: m.exception_api(OSError(2, "x")))
show("unicode error", lambda: m.unicode_error())
