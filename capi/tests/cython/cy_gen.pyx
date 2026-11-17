# cython: language_level=3
"""Generators, closures, lambdas, comprehensions, coroutines and with-statements."""


def countdown(int n):
    while n > 0:
        yield n
        n -= 1
    return "done"


def delegate(n):
    result = yield from countdown(n)
    yield f"result={result}"


def make_adder(k):
    def add(x):
        return x + k
    return add


def make_counter():
    count = 0
    def inc(step=1):
        nonlocal count
        count += step
        return count
    return inc


def comprehensions(data):
    squares = [x * x for x in data if x % 2]
    pairs = {x: str(x) for x in data}
    unique = {x % 3 for x in data}
    gen = sum(x for x in data)
    return squares, sorted(pairs.items()), sorted(unique), gen


def sort_by(items):
    return sorted(items, key=lambda s: (len(s), s))


def echo():
    received = []
    try:
        while True:
            value = yield len(received)
            received.append(value)
    except GeneratorExit:
        received.append("closed")
        raise
    finally:
        print("echo finally", received)


async def double(x):
    return x * 2


async def gather(values):
    out = []
    for v in values:
        out.append(await double(v))
    return out


class Recorder:
    def __init__(self):
        self.log = []

    def __enter__(self):
        self.log.append("enter")
        return self

    def __exit__(self, kind, value, tb):
        self.log.append(f"exit {kind.__name__ if kind else None}")
        return kind is KeyError


def use_with():
    r = Recorder()
    with r:
        r.log.append("body")
    with r:
        raise KeyError("swallowed")
    return r.log
