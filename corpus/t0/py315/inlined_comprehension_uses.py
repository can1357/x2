def outer(ys, zs):
    q = 1
    unused = 2
    return [y for y in [1] if ys and q] + [zs]
def bound_later():
    result = [w for _ in [1]]
    w = 3
    return result
def nested():
    v = 1
    def inner():
        return [v for _ in [1]]
    return inner
class Body:
    a = 1
    b = [a for _ in [1]]
f = lambda x: x
g = (y for y in [1])
h = [lambda: z for z in [1]]
k = {key: (lambda: key) for key in [1]}
