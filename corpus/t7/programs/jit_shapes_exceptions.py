# tier: 7
# features: jit, loops, exceptions
# expect: stdout
# Exceptions raised and caught inside hot loops, try/finally, and else clauses.


class Odd(Exception):
    pass


def check(n):
    if n % 2:
        raise Odd(n)
    return n


caught = 0
total = 0
for i in range(3000):
    try:
        total += check(i)
    except Odd as exc:
        caught += exc.args[0] % 7
print(total, caught)

table = {i: i * i for i in range(0, 1000, 3)}
misses = 0
hits = 0
for i in range(2000):
    try:
        hits += table[i]
    except KeyError:
        misses += 1
print(hits, misses)

finals = 0
for i in range(1500):
    try:
        if i % 5 == 0:
            continue
        finals += 1
    finally:
        finals += 10
print(finals)

elses = 0
for i in range(1200):
    try:
        v = 100 // (i % 9)
    except ZeroDivisionError:
        elses -= 1
    else:
        elses += v
print(elses)
nested = 0
for i in range(800):
    try:
        try:
            [][i]
        except IndexError:
            raise ValueError(i) from None
    except ValueError as exc:
        nested += exc.args[0]
print(nested)
