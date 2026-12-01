"""Leaf declarations of operator (ADR 0223): arithmetic, comparison, truth and identity
functions on ints and floats in hot loops, a raising call inside a trace, and operands
outside the declared kinds."""

import _operator
import operator


def numbers(n):
    total = 0
    errors = 0
    for i in range(1, n):
        total = operator.add(total, operator.mul(i, 3))
        total = operator.sub(total, operator.floordiv(i, 7)) + operator.mod(i, 5)
        total += operator.and_(i, 0xFF) ^ operator.lshift(1, i % 8)
        total += operator.truediv(i, 4.0) > 100 and 1 or 0
        if operator.lt(i, 10) or operator.eq(i, 2500):
            total += operator.neg(i) + operator.index(i)
        if operator.truth(i % 2) and operator.is_not(i, None):
            total = operator.iadd(total, 1)
        if i % 400 == 0:
            try:
                operator.floordiv(i, 0)
            except ZeroDivisionError:
                errors += 1
    return total, errors


def digests(n):
    equal = 0
    for i in range(n):
        if _operator._compare_digest(b"secret", b"secret") and _operator._compare_digest("a", "b") is False:
            equal += 1
    return equal


class Number:
    def __add__(self, other):
        return "added"

    def __bool__(self):
        return False


def outside_the_kinds():
    return [
        operator.add(Number(), 1),
        operator.add("a", "b"),
        operator.truth(Number()),
        operator.lt([1], [2]),
        operator.add(10**30, 1),
        operator.pow(2, 100),
    ]


print(numbers(3000))
print(digests(3000))
print(outside_the_kinds())
