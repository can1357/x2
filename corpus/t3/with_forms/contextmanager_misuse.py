# tier: 3
# features: with, contextlib, errors
# expect: stdout
from contextlib import contextmanager

@contextmanager
def no_yield():
    if False:
        yield

@contextmanager
def two_yields():
    yield 1
    yield 2

@contextmanager
def ignores_throw():
    try:
        yield
    except ValueError:
        yield

for cm in [no_yield, two_yields, ignores_throw]:
    try:
        with cm():
            if cm is ignores_throw:
                raise ValueError("x")
        print(cm.__name__, "ok")
    except (RuntimeError, ValueError) as error:
        print(cm.__name__, type(error).__name__ + ":", error)
