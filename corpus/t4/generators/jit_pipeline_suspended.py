# tier: 4
# features: generators, yield_from, jit
# expect: stdout
# gi_running, gi_frame and its line between items of a hot pipeline and after it.


def numbers(n):
    for i in range(n):
        yield i % 997


def expand(values):
    for value in values:
        try:
            yield from (value, value + 1)
        except KeyError as error:
            yield -1000 - error.args[0]


def select(values):
    for value in values:
        if value % 3:
            yield value


def run(n):
    gen = select(expand(numbers(n)))
    total = 0
    for _ in range(n // 2):
        total += next(gen)
    frame = gen.gi_frame
    line = frame.f_lineno - frame.f_code.co_firstlineno
    print("suspended", total, gen.gi_running, line, gen.gi_yieldfrom)
    rest = sum(gen)
    print("rest", rest, gen.gi_frame is None, gen.gi_running)


run(30_000)
run(31)
