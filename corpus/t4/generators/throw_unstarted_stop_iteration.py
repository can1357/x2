# tier: 4
# features: generators, pep479
# expect: stdout
import inspect


def one():
    try:
        yield 1
    except BaseException as error:
        print("caught inside", type(error).__name__)
        yield 2


def calls(f):
    f()
    yield 1


def stop():
    raise StopIteration(3)


def outcome(label, action):
    try:
        print(label, "->", action())
    except BaseException as error:
        context = type(error.__context__).__name__ if error.__context__ else None
        print(label, type(error).__name__, error, context)


for thrown in (StopIteration(7), StopIteration(), ValueError(1)):
    gen = one()
    outcome("unstarted", lambda: gen.throw(thrown))
    print(" state", inspect.getgeneratorstate(gen))

gen = one()
next(gen)
outcome("suspended", lambda: gen.throw(StopIteration(8)))
print(" state", inspect.getgeneratorstate(gen))
outcome("first call raises", lambda: next(calls(stop)))


def delegating():
    yield from one()


outer = delegating()
outcome("delegated unstarted", lambda: outer.throw(StopIteration(9)))
