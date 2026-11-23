def fresh_apply(f, x):
    return f(x)


def fresh_plain(n):
    total = 0
    for i in range(n):
        total += fresh_apply(lambda x: x + 3, i)
    return total


def fresh_one(n, bias):
    total = 0
    for i in range(n):
        total += fresh_apply(lambda x: bias + x, i)
    return total


def fresh_captured(n, bias, trip):
    total = 0
    for i in range(n):
        total += fresh_apply(lambda x: bias + 1000 if x == trip else bias + x, i)
    return total


def fresh_default(n, bias):
    total = 0
    for i in range(n):
        total += fresh_apply(lambda x, k=i: bias + x + k, i)
    return total


def fresh_escape(n, trip):
    # The original and replacement have the same number of free variables. Changing code
    # through an alias between creation and application must invalidate the inline proof.
    bias = 3
    def other(x):
        return x - bias
    total = 0
    for i in range(n):
        fn = lambda x: x + bias
        alias = [fn]
        if i == trip:
            alias[0].__code__ = other.__code__
        total += fresh_apply(fn, i)
    return total


def fresh_escaped_defaults(n, trip):
    total = 0
    for i in range(n):
        fn = lambda x, k=i: x + k
        if i == trip:
            fn.__defaults__ = (700,)
        total += fresh_apply(fn, i)
    return total


def fresh_nested_apply(f, x):
    # Both lists can be sunk; an exit in f must reconstruct them as well as its header.
    keep = [[x]]
    result = f(x)
    return result + 1 + keep[0][0]


def fresh_nested_frames(n, bias, trip):
    total = 0
    for i in range(n):
        total += fresh_nested_apply(lambda x: bias + 1000 if x == trip else bias + x, i)
    return total


def fresh_mutable_cell(n, bias):
    total = 0
    for i in range(n):
        fn = lambda x: x + bias
        bias += 1
        total += fresh_apply(fn, i)
    return total
