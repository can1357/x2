# tier: 6
# features: generators, frames, cpython_suite
# expect: stdout
# gen.throw() into a generator suspended in `yield from` links its frame as the current one
# while the delegate runs, as CPython's _gen_throw does (test_generators
# GeneratorStackTraceTest): the delegate's frames see it as their caller, and its gi_frame
# has the thrower as f_back; close() links nothing.
import sys

def names(frame):
    out = []
    while frame.f_back is not None:
        out.append(frame.f_code.co_name); frame = frame.f_back
    return out

def inner():
    print("inner start", names(sys._getframe()))
    try:
        yield
    except Exception as e:
        print("inner caught", type(e).__name__, names(sys._getframe()))
        print("outer running", OUTER.gi_running, OUTER.gi_frame.f_back.f_code.co_name)
    yield 2

def outer():
    yield from inner()
    print("outer after", names(sys._getframe()))

class Custom:
    __iter__ = lambda self: self
    __next__ = lambda self: 1

    def throw(self, *args):
        print("custom throw", names(sys._getframe()))
        return 7

    def close(self):
        print("custom close", names(sys._getframe()))

def wrap(target):
    yield from target

def driver():
    global OUTER  # noqa
    OUTER = outer()
    OUTER.send(None)
    print(OUTER.throw(RuntimeError))
    print(OUTER.gi_frame.f_back)
    w = wrap(Custom())
    next(w)
    print(w.throw(ValueError))
    w.close()
    w = wrap(wrap(Custom()))
    next(w)
    print(w.throw(KeyError))
    try: w.throw(GeneratorExit)
    except GeneratorExit: print("GeneratorExit propagated")

driver()
