# tier: 4
# features: jit, exceptions
# expect: stdout
# `except A:` in a hot loop whose raised class `E` has its bases reassigned mid-loop: the
# match must follow the new MRO (the type's identity stays the same).


class A(Exception):
    pass


class B(Exception):
    pass


class E(A):
    pass


def run(n):
    caught = 0
    escaped = 0
    for i in range(n):
        if i == n // 2:
            E.__bases__ = (B,)
        try:
            try:
                raise E(i)
            except A:
                caught += 1
        except B:
            escaped += 1
    return caught, escaped


print(run(4000))
