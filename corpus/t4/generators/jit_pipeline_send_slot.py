# tier: 4
# features: generators, yield_from, jit
# expect: stdout
# A hot pipeline whose middle stage delegates to a fresh tuple (`yield from`): stages that a
# trace suspends inline must be resumed by the interpreter with the sent value in place.


def numbers(n):
    for i in range(n):
        yield i % 997


def expand(values):
    for value in values:
        yield from (value, value + 1)


def select(values):
    for value in values:
        if value % 3:
            yield value


def run(n):
    source = numbers(n)
    shifted = (value + 2 for value in source if value % 2)
    pipeline = (value * value for value in select(expand(shifted)))
    total = count = 0
    for value in pipeline:
        total += value
        count += 1
    print(total, count)


run(20_000)
run(5_000)
run(9)
