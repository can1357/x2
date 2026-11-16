# tier: 7
# features: kernel, generators, comprehensions
# expect: stdout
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


def main():
    source = numbers(193)
    shifted = (value + 2 for value in source if value % 2)
    pipeline = (value * value for value in select(expand(shifted)))
    total = 0
    count = 0
    for value in pipeline:
        total += value
        count += 1
    print(total, count)


main()
