# `with` through Python context managers in every tier: `__enter__` and `__exit__` inlined
# (exact and packing `__exit__` signatures), side exits and frame reads inside them, a class
# whose methods change in the middle of the loop, exceptions through and out of both methods,
# truthy results on the normal edge, generator-based and contextlib managers, a lock wrapper
# whose methods call the lock's natives, and the lock family's methods in a loop.
import contextlib
import sys
import threading
import traceback

log = []


class Counting:
    def __init__(self):
        self.k = 0

    def __enter__(self):
        self.k += 1
        if self.k % 7 == 3:
            caller = sys._getframe(1)
            log.append(("enter", caller.f_code.co_name, caller.f_lineno))
            return 2.5
        return self.k

    def __exit__(self, *exc):
        if self.k % 11 == 5:
            log.append(("exit", exc, sys._getframe(1).f_code.co_name))
        return self.k % 13 == 0


class Rest:
    def __enter__(self):
        return self

    def __exit__(self, kind, *rest):
        if kind is not None:
            log.append(("rest", kind.__name__, type(rest[0]).__name__, type(rest[1]).__name__))
        return kind is ZeroDivisionError


class Defaults:
    def __enter__(self):
        return "d"

    def __exit__(self, kind=None, value=None, tb=None, *more):
        assert more == (), more
        return None


class AllPacked:
    def __enter__(self):
        return 1

    def __exit__(*args):
        assert len(args) == 4 and isinstance(args[0], AllPacked), args
        return False


def mixed(n):
    a, b, c, d = Counting(), Rest(), Defaults(), AllPacked()
    total = 0.0
    for i in range(n):
        with a as x, b, c as y, d as z:
            total += x + z
            if i % 50 == 49:
                1 / 0
        if i == 400:
            Counting.__exit__ = lambda self, kind, value, tb: False
        if i == 700:
            Counting.__enter__ = lambda self: 0.25
    return total


print("mixed", mixed(1000), len(log), log[:3], log[-2:])


class Failing:
    def __enter__(self):
        raise LookupError("enter fails")

    def __exit__(self, *exc):
        log.append("never")


class ExitRaises:
    def __enter__(self):
        return self

    def __exit__(self, kind, value, tb):
        raise KeyError("exit fails")


def failing(n):
    seen = 0
    for i in range(n):
        try:
            with Failing() if i % 3 == 0 else ExitRaises():
                seen += 1
        except LookupError as error:
            seen += 100
            if i == n - 1 or i == n - 2:
                lines = traceback.format_exception(error)
                print("".join(lines).replace(__file__, "FILE"), end="")
    return seen


print("failing", failing(301))


@contextlib.contextmanager
def tagged(tag):
    log.append(tag)
    yield tag * 2
    log.append(-tag)


def library(n):
    total = 0
    nothing = contextlib.nullcontext(3)
    for i in range(n):
        with contextlib.suppress(KeyError):
            total += 1
            if i % 99 == 0:
                raise KeyError(i)
        with nothing as three:
            total += three
        with tagged(i % 5) as twice:
            total += twice
    return total


del log[:]
print("library", library(600), sum(log), len(log))


class Wrapped:
    def __init__(self):
        self.lock = threading.Lock()

    def __enter__(self):
        return self.lock.__enter__()

    def __exit__(self, kind, value, tb):
        return self.lock.__exit__(kind, value, tb)


def locked(n):
    w = Wrapped()
    total = 0
    for i in range(n):
        with w as held:
            total += i + held
    return total, w.lock.locked()


print("locked", locked(2000))


def lock_family(n):
    plain, again = threading.Lock(), threading.RLock()
    out = []
    message = None
    for i in range(n):
        got = plain.acquire()
        second = plain.acquire(False)
        held = plain.locked()
        plain.release()
        try:
            plain.release()
        except RuntimeError as error:
            message = str(error)
        again.acquire()
        again.acquire(True)
        depth = again._recursion_count()
        state = again._release_save()
        owned = again._is_owned()
        again._acquire_restore(state)
        again.release()
        again.release()
        if i % 100 == 0:
            out.append((got, second, held, message, depth, owned, again._is_owned(), again._recursion_count()))
    return out, plain.locked(), again._is_owned()


print("lock family", lock_family(400))
