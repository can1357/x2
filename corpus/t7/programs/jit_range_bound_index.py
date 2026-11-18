# tier: 7
# features: program, jit, list, range
# expect: stdout
# `seq[j]` under `for j in range(...)` in hot loops, where the trace checks the iterator's
# last index once: ascending and descending steps, ranges that run past the list (the check
# fails at recording or later), a loop left by `break` before its out-of-range end, lists
# resized inside the loop, negative indices and empty ranges must give the interpreter's
# results and errors.


def total(values, start, stop, step):
    s = 0
    for j in range(start, stop, step):
        s += values[j]
    return s


def guarded(values, stop):
    s = 0
    try:
        for j in range(stop):
            s += values[j]
    except IndexError as error:
        return s, str(error)
    return s, None


def until_negative(values, stop):
    s = 0
    for j in range(stop):
        if values[j] < 0:
            break
        s += values[j]
    return s


def growing(values, stop):
    s = 0
    for j in range(stop):
        s += values[j]
        values.append(j)
    return s, len(values)


def shrinking(values, stop):
    s = 0
    try:
        for j in range(stop):
            s += values[j]
            if j % 5 == 4:
                values.pop()
    except IndexError as error:
        return s, str(error)
    return s, None


def stored(values, stop):
    for j in range(stop):
        values[j] = values[j] * 2 + j
    return sum(values)


def main():
    base = list(range(100))
    for _ in range(3):
        print(total(base, 0, 100, 1), total(base, 0, 100, 3), total(base, 99, -1, -1),
              total(base, 98, 0, -4), total(base, 5, 5, 1), total(base, -100, 0, 1))
    for stop in (50, 100, 120):
        print(guarded(base, stop))
    marked = list(range(60)) + [-1] + list(range(100))
    print(until_negative(marked, len(marked) + 10))
    print(growing(list(range(10)), 200))
    print(shrinking(list(range(80)), 80))
    print(stored(list(range(90)), 90))
    print(total(base, 0, 200, 2) if len(base) > 199 else guarded(base, 101))


main()
