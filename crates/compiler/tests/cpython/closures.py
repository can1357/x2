def outer(x):
    def inner(y):
        return x + y
    return inner


def counter():
    count = 0
    def increment():
        nonlocal count
        count += 1
        return count
    return increment


def lambdas(a):
    f = lambda x: x * a
    g = lambda: 0
    return f(1) + g()


def defaults(a, b=1, *args, c, d=2, **kwargs):
    return a, b, args, c, d, kwargs


def posonly(a, /, b, *, c):
    return a + b + c


def nested_defaults(k):
    def f(x=k, *, y=k + 1):
        return x + y
    return f


def comprehensions(seq):
    a = [x * 2 for x in seq]
    b = {x for x in seq if x}
    c = {x: x + 1 for x in seq}
    d = [(x, y) for x in seq for y in seq if x != y]
    return a, b, c, d


def generator_expression(seq):
    return sum(x * x for x in seq)


def comprehension_closure(seq, k):
    return [lambda: x + k for x in seq]


def cell_argument(a):
    def g():
        return a
    a += 1
    return g
