# tier: 7
# features: program, jit, generator
# expect: stdout
# `yield from` over a tuple the generator builds each step, consumed by hot loops: the trace
# keeps the tuple and its iterator out of memory and writes them into the generator's frame
# only when it leaves. Leaving at every point (a branch not taken while recording, the
# delegate half consumed, an exception, `break`, `close`, collections between items, the
# generator inspected by `gi_frame`) must show the interpreter's values and state.
def numbers(n):
    for i in range(n):
        yield i % 97


def expand(values):
    for value in values:
        yield from (value, value + 1)


def expand_three(values):
    for value in values:
        yield from (value, value * 2, -value)


def select(values):
    for value in values:
        if value % 3:
            yield value


def pipeline(n):
    total = 0
    count = 0
    for value in select(expand(numbers(n))):
        total += value
        count += 1
    return total, count


def half_consumed(n):
    gen = expand(numbers(n))
    seen = []
    for value in gen:
        seen.append(value)
        if len(seen) == n + n // 2 + 1:
            break
    # The delegate is mid-tuple: the next item comes from the same tuple.
    seen.append(next(gen))
    seen.append(next(gen))
    return sum(seen), len(seen), seen[-3:]


def with_exception(n, bad):
    total = 0
    try:
        for value in expand(numbers(n)):
            if value == bad:
                raise ValueError(value)
            total += value
    except ValueError as error:
        return total, error.args
    return total, None


def closed_midway(n):
    gen = expand_three(numbers(n))
    total = 0
    for value in gen:
        total += value
        if total > 5000:
            break
    gen.close()
    return total, gen.gi_frame


def collected(n):
    gen = expand(numbers(n))
    total = 0
    for k, value in enumerate(gen):
        total += value
        if k % 499 == 0:
            # Enough garbage for the collector to run between items.
            junk = [[j] * 8 for j in range(2000)]
            total += len(junk)
    return total


def frame_locals(n):
    gen = expand(numbers(n))
    total = 0
    for k, value in enumerate(gen):
        total += value
        if k == n:
            return total, sorted(gen.gi_frame.f_locals)


def send_none(n):
    gen = expand(numbers(n))
    total = next(gen)
    for _ in range(2 * n - 1):
        total += gen.send(None)
    return total


for n in (5, 300, 3000):
    print(pipeline(n))
    print(half_consumed(n))
    print(with_exception(n, 91))
    print(with_exception(n, 1000))
    print(closed_midway(n))
    print(collected(n))
    print(frame_locals(n))
    print(send_none(n))
