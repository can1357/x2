# tier: 4
# features: generators, yield_from, jit
# expect: stdout
# throw() into an inner stage of a hot pipeline while the consumer loop runs.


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
    shifted = (value + 2 for value in numbers(n) if value % 2)
    inner = expand(shifted)
    sel = select(inner)
    total = count = thrown = 0
    for value in sel:
        total += value
        count += 1
        if count == at:
            thrown = inner.throw(KeyError(count))
            print("states", sel.gi_running, inner.gi_running, inner.gi_yieldfrom)
    print("throw", total, count, thrown)


run(40_000, 9_000)
run(40_000, 31)
