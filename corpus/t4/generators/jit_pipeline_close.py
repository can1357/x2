# tier: 4
# features: generators, yield_from, jit
# expect: stdout
# close() of a middle stage of a hot pipeline during its consumer loop.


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


def run(n, at):
    sel = select(expand(numbers(n)))
    total = count = 0
    for value in sel:
        total += value
        count += 1
        if count == at:
            sel.close()
    print("close", total, count, sel.gi_frame is None, sel.gi_running)


run(40_000, 12_345)
run(40_000, 7)
