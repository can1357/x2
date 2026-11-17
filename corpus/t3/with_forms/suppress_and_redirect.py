# tier: 3
# features: with, contextlib
# expect: stdout
import contextlib, io
with contextlib.suppress(KeyError, IndexError):
    {}["x"]
print("suppressed KeyError")
try:
    with contextlib.suppress(KeyError):
        raise ValueError("not suppressed")
except ValueError as error:
    print("ValueError:", error)
buffer = io.StringIO()
with contextlib.redirect_stdout(buffer):
    print("captured line")
print(repr(buffer.getvalue()))
with contextlib.nullcontext("value") as v:
    print(v)
@contextlib.contextmanager
def cm():
    yield "decorated"
@cm()
def decorated():
    print("inside decorated function")
decorated()
