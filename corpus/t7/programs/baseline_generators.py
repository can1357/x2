# tier: 7
# features: program, generators, dict, class, exceptions
# expect: stdout
# The baseline tier's iteration, generator and exception templates (docs/design/baseline-tier.md
# §17): generator resume and suspension by every resumer (a loop, `next()`, `send()`,
# `yield from` a generator, a list or a tuple), the cases left to the generic step (a frame
# object, a handler around the `YIELD`, a large image, `throw()`/`close()` after a templated
# suspension, a native consumer), native iterators with fused rows, `isinstance`, and the
# exception-handler opcodes. Everything runs hot enough to be compiled.
import sys


def count(n):
    for i in range(n):
        yield i


def echo():
    total = 0
    while True:
        got = yield total
        if got is None:
            return total
        total += got


def delegate(n):
    yield from count(n)
    yield from (n, n + 1)
    yield from [n * 2]
    return n


def outer(n):
    result = yield from delegate(n)
    yield result


def guarded(n):
    try:
        for i in range(n):
            yield i
    finally:
        log.append(n)


def wide(n):
    a0 = a1 = a2 = a3 = a4 = a5 = a6 = a7 = a8 = a9 = n
    b0 = b1 = b2 = b3 = b4 = b5 = b6 = b7 = b8 = b9 = n + 1
    for i in range(n):
        yield i + a0 + a1 + a2 + a3 + a4 + a5 + a6 + a7 + a8 + a9
        yield b0 + b1 + b2 + b3 + b4 + b5 + b6 + b7 + b8 + b9


def handled(n):
    for i in range(n):
        try:
            if i % 3 == 0:
                raise KeyError(i)
            yield i
        except KeyError:
            yield sys.exc_info()[0].__name__


log = []


def generators(r):
    total = sum(x for x in count(r))
    for x in delegate(r % 5):
        total += x
    total += sum(outer(r % 4))
    g = count(3)
    total += next(g) + next(g) + next(g)
    total += next(g, 100)
    e = echo()
    next(e)
    for v in range(r % 6):
        total += e.send(v)
    try:
        e.send(None)
    except StopIteration as stop:
        total += stop.value
    for x in guarded(r % 3):
        total += x
        if x == 1:
            break
    total += sum(wide(3))
    out = []
    for x in handled(5):
        out.append(x)
    f = count(10)
    next(f)
    total += f.gi_frame.f_lineno if f.gi_frame else 0
    total += next(f)
    t = count(10)
    next(t)
    try:
        t.throw(ValueError("in"))
    except ValueError:
        total += 7
    c = count(10)
    next(c)
    c.close()
    total += next(c, 50)
    return total, out


def native_rows(r):
    d = {i: i * 3 for i in range(r % 9 + 1)}
    total = 0
    for k, v in d.items():
        total += k * v
    for k in d:
        total += k
    for v in d.values():
        total -= v
    for i, x in enumerate(d):
        total += i ^ x
    for a, b in zip(d, d.values()):
        total += a - b
    for a, b, c in zip(d, d, d):
        total += a + b + c
    for pair in d.items():
        total += pair[0]
    for i, pair in enumerate(d.items()):
        total += i + pair[1]
    for x in map(abs, d):
        total += x
    for x in filter(None, d):
        total += x
    try:
        for k in d:
            d[k + 100] = 0
    except RuntimeError as error:
        total += len(str(error))
    return total


class Meta(type):
    def __instancecheck__(cls, other):
        return other == 42


class Fancy(metaclass=Meta):
    pass


class A:
    pass


class B(A):
    pass


def checks(r):
    objs = [A(), B(), 1, "s", None, 2.0, 42, True]
    total = 0
    for o in objs:
        total += isinstance(o, A) + 2 * isinstance(o, B) + 4 * isinstance(o, (int, str))
        total += 8 * isinstance(o, Fancy) + 16 * isinstance(o, object) + 32 * isinstance(o, bool)
    try:
        isinstance(1, 2)
    except TypeError:
        total += 100
    return total + r % 2


def exceptions(r):
    total = 0
    for i in range(10):
        try:
            try:
                if i % 2:
                    raise KeyError(i)
                total += 1
            except KeyError as error:
                total += error.args[0]
                try:
                    raise ValueError(i) from error
                except ValueError:
                    total += sys.exc_info()[1].args[0]
                total += isinstance(sys.exc_info()[1], KeyError)
            finally:
                total += 1
            if i == 9 - r % 3:
                raise IndexError(i)
        except (IndexError, TypeError) as error:
            total += 10 * error.args[0]
        except Exception:
            total -= 1000
    return total + (sys.exc_info()[0] is None)


results = []
for r in range(300):
    results.append((generators(r), native_rows(r), checks(r), exceptions(r)))
print(results[0])
print(results[-1])
print(sum(g + n + c + e for (g, _), n, c, e in results))
