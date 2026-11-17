# tier: 7
# features: program, jit, ints, generators
# expect: stdout
# Side exits of loops that carry wide ints (64-bit values on an `i64` PHI, jit-ir.md §2.1):
# side traces start at exits whose snapshot holds a wide int (the head boxes it through the
# unsink call, an immediate or a new big int), exits inside generator bodies restore them, and
# fast exits box the values in the immediate range and leave the others to the handler.


def branchy(start, n):
    # Exits at the `i % 3` and `i % 7` guards carry the wide `s` across 2**46 and 2**62.
    s = start
    for i in range(n):
        if i % 3 == 0:
            s += i * 5
        elif i % 7 == 0:
            s -= i
        else:
            s += 1
    return s


def with_objects(start, n):
    # A sunk tuple and a wide int in the same exit snapshots.
    s = start
    last = None
    for i in range(n):
        pair = (i, i + 1)
        if i % 4 == 1:
            last = pair
            s += pair[1]
        else:
            s += pair[0]
    return s, last


def numbers(n):
    for i in range(n):
        if i % 5 == 2:
            yield i * 3
        else:
            yield i


def consume(start, n):
    # The generator body inlined into the consumer's loop; its branch exits inside the body.
    s = start
    for value in numbers(n):
        s += value
        if value % 11 == 3:
            s ^= 1
    return s


def mixed(n):
    # A value that goes wide and back (`s` crosses below the immediates again).
    s = 2**46 - 50
    for i in range(n):
        if i % 2:
            s += 37
        else:
            s -= 30
        if i == n // 2:
            s -= 2**47
    return s


for start in (0, 2**46 - 3000, 2**50, 2**62 - 10000, -(2**46) - 5, -(2**63) + 10**6):
    print(branchy(start, 4000))
    print(with_objects(start, 3000))
    print(consume(start, 3000))
print(mixed(5000))
