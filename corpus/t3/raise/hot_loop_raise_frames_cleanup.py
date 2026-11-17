# tier: 3
# features: raise, with, chaining
# expect: stdout
import traceback

log = []
class Guard:
    def __enter__(self):
        return self
    def __exit__(self, kind, value, tb):
        log.append(kind.__name__ if kind else None)
        return False
def leaf(i):
    raise ValueError(i)
def with_frame(i):
    with Guard():
        return leaf(i)
def finally_frame(i):
    try:
        return with_frame(i)
    finally:
        log.append(i % 2)
def reraiser(i):
    try:
        return finally_frame(i)
    except ValueError:
        raise
def causer(i):
    try:
        return reraiser(i)
    except ValueError as error:
        raise KeyError(i) from error
def contexter(i):
    try:
        leaf(i)
    except ValueError:
        raise LookupError(i)
def run(n, f):
    total, last = 0, None
    for i in range(n):
        try:
            f(i)
        except Exception:
            total += 1
        except BaseException as error:
            last = error
        try:
            f(i)
        except Exception as error:
            total += error.args[0]
            last = error
    chain = [type(last.__cause__).__name__, type(last.__context__).__name__]
    names = [frame.name for frame in traceback.extract_tb(last.__traceback__)]
    return total, chain, names, last.__suppress_context__, log[-3:], len(log)
for n in (2, 2500):
    for f in (with_frame, finally_frame, reraiser, causer, contexter):
        print(n, f.__name__, run(n, f))
        log.clear()
