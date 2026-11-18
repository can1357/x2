# tier: 4
# features: generators, exceptions, jit
# expect: stdout
# Helpers raising inside inlined generator bodies themselves (ADR 0117 slice 3), unwinding
# through the body's own handlers: caught in the body, a finally block on the way out, next()
# raising StopIteration in a body (RuntimeError), and a missing attribute.
def caught(stacks):
    t = 0
    for stack in stacks:
        try:
            t += stack.pop()
        except IndexError:
            t -= 1
        yield t
def with_finally(stack, n, log):
    try:
        for i in range(n):
            yield stack.pop()
    finally:
        log.append(n)
def stops(items, n):
    it = iter(items)
    for i in range(n):
        yield next(it) * 2
class V:
    def __init__(self, v):
        self.value = v
def attr_body(objs):
    for o in objs:
        yield o.value
def drive(n):
    out = [sum(caught([list(range(i % 4)) for i in range(n)]))]
    log = []
    try:
        out.append(sum(with_finally(list(range(n // 2)), n, log)))
    except IndexError as e:
        out.append((str(e), log))
    try:
        out.append(sum(stops(range(n // 2), n)))
    except RuntimeError as e:
        out.append((str(e), type(e.__cause__).__name__))
    objs = [V(i) for i in range(n)]
    objs[n - 2] = object()
    try:
        out.append(sum(attr_body(objs)))
    except AttributeError as e:
        out.append(str(e))
    return out
for n in (5, 60, 300, 1000):
    print(n, drive(n))
