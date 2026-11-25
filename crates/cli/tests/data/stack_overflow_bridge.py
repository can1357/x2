import sys


def _invoke(callback):
    return callback()


def at_limit(callback):
    depth, frame = 0, sys._getframe()
    while frame is not None:
        depth, frame = depth + 1, frame.f_back
    old_limit = sys.getrecursionlimit()
    try:
        sys.setrecursionlimit(depth + 1)
        return _invoke(callback)
    finally:
        sys.setrecursionlimit(old_limit)


def leaf():
    return 42
