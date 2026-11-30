"""Leaf declarations and native special methods with typed entries in traces (ADR 0223).

`_x2.leaf_check`, `_x2.leaf_pair` and `_x2.LeafBox.get` are declared leaves; `LeafBox`'s
special methods have typed entries. Every result must be the interpreter's.
"""

import _x2

LeafBox = _x2.LeafBox


def checks(n):
    """A leaf that raises: every 50th call raises ValueError inside the trace."""
    total = caught = 0
    for i in range(n):
        try:
            total += _x2.leaf_check(i % 50 - 1)
        except ValueError:
            caught += 1
    return total, caught


def pairs(n):
    """A leaf that allocates: its fresh tuples survive collections."""
    kept = []
    for i in range(n):
        pair = _x2.leaf_pair(i, str(i))
        if i % 100 == 0:
            kept.append(pair)
    return kept[:3], sum(pair[0] for pair in kept), all(pair[1] == str(pair[0]) for pair in kept)


def patched(n):
    """The module attribute is replaced mid-loop: the callee guard fails."""
    original = _x2.leaf_check
    out = 0
    try:
        for i in range(n):
            if i == n // 2:
                _x2.leaf_check = lambda x: -x
            out += _x2.leaf_check(i)
    finally:
        _x2.leaf_check = original
    return out


class Sub(LeafBox):
    pass


def gets(n):
    """A leaf method whose class gains an override mid-loop."""
    box = Sub(5)
    total = 0
    try:
        for i in range(n):
            if i == n // 2:
                Sub.get = lambda self: 100
            total += box.get()
    finally:
        del Sub.get
    return total


def operators(n):
    """Typed special methods: forward, reflected, in place, comparisons, len, subscript."""
    one = LeafBox(1)
    acc = LeafBox(0)
    equal = less = items = length = 0
    for i in range(n):
        acc = acc + one
        acc = 1 + acc
        acc += 2
        if acc == acc:
            equal += 1
        if one < acc:
            less += 1
        items += acc[3]
        length += len(one)
    return acc.get(), equal, less, items, length


class Right:
    def __radd__(self, other):
        return "right"


class Priority(LeafBox):
    def __radd__(self, other):
        return "priority"


def fallbacks(n):
    """NotImplemented goes on with the protocol; a subclass's reflected method goes first."""
    things = [LeafBox(2)] * n + [Right(), Priority(3), 5, LeafBox(4)]
    out = []
    for x in things:
        result = LeafBox(1) + x
        out.append(result if isinstance(result, str) else result.get())
    same = sum(1 for x in things if LeafBox(1) == x)
    return out[-4:], sum(r for r in out if isinstance(r, int)), same


print(checks(2000))
print(pairs(3000))
print(patched(2000))
print(gets(2000))
print(operators(1000))
print(fallbacks(500))
