# tier: 3
# features: with, contextlib
# expect: stdout
from contextlib import contextmanager, ExitStack

@contextmanager
def tag(name, suppress=False):
    print("open", name)
    try:
        yield name
    except Exception as error:
        print("saw", name, repr(error))
        if not suppress:
            raise
    finally:
        print("close", name)

with tag("a"), tag("b", suppress=True), tag("c"):
    raise ValueError("deep")
print("continued")
with ExitStack() as stack:
    names = [stack.enter_context(tag(n)) for n in "xy"]
    stack.callback(print, "callback ran")
    print(names)
