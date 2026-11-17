# tier: 4
# features: coroutines, exceptions, throw, exception_chaining
# expect: stdout
import sys
class Fut:
    __await__ = lambda self: (yield self)
async def run(make):
    try:
        raise KeyError(3)
    except Exception as handled:
        exc_to_throw.append(make(handled))
        print('before await', repr(sys.exception()))
        try:
            await Fut()
        except BaseException as exc:
            print('caught', repr(exc), repr(exc.__context__), exc is exc.__context__)
        print('after await', repr(sys.exception()))
exc_to_throw = []
def drive(make):
    exc_to_throw.clear()
    c = run(make)
    c.send(None)
    try:
        c.throw(exc_to_throw[0])
    except StopIteration:
        pass
    print('driver after', repr(sys.exception()))
drive(lambda h: ValueError('v'))
drive(lambda h: h)
try:
    raise OSError('outer')
except OSError:
    drive(lambda h: ValueError('w'))
def gen():
    try:
        1 / 0
    except ZeroDivisionError:
        try:
            yield 1
        except LookupError as e:
            print('gen caught', repr(e), repr(e.__context__))
        try:
            yield 2
        except GeneratorExit as e:
            print('gen exit', repr(e.__context__))
            raise
def outer_gen():
    try:
        raise TypeError('t')
    except TypeError:
        yield from gen()
for g, e in ((gen(), IndexError('i')), (outer_gen(), IndexError('j'))):
    next(g)
    print(g.throw(e))
    g.close()
fresh = gen()
try:
    fresh.throw(ValueError('fresh'))
except ValueError as e:
    print('fresh', repr(e.__context__))
