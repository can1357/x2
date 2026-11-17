# tier: 3
# features: raise, finally
# expect: stdout
# A raise caught by an `except` around a `finally` that re-raises it: the finally's
# handler observes the exception (jitfuzz findings 252362288876213, 27871532840564).

class E5(Exception):
    pass

def r5_2(i):
    raise E5(i)

def r5_1(i):
    return r5_2(i) + 1

def through(n):
    fin = caught = 0
    for i in range(n):
        try:
            try:
                v = r5_1(i)
            finally:
                fin += 1
        except (E5, TypeError) as e:
            caught += e.args[0]
    return fin, caught

def missing(n):
    fin = caught = 0
    dct = {j: j * j for j in range(1)}
    for i in range(n):
        try:
            try:
                v = dct[i % 2]
            finally:
                fin += 1
        except LookupError:
            caught += 1
    return fin, caught

def here(n):
    fin = caught = 0
    for i in range(n):
        try:
            try:
                raise KeyError(i)
            finally:
                fin += 2
        except KeyError:
            caught += 1
    return fin, caught

for n in (5, 16, 3000):
    print(n, through(n), missing(n), here(n))
