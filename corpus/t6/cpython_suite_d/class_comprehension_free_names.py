# tier: 6
# features: comprehensions, classes, scoping, cpython_suite
# expect: stdout
# An inlined comprehension in a class body inside a function reads a name free in the
# comprehension from the function's cell, not from the class namespace or a `global` the
# class declared (PEP 709; test_listcomps test_in_class_scope_inside_function_2), and a
# name free in a nested comprehension that the enclosing comprehension binds reads that
# comprehension's variable (test_nested_free_var_in_expr).
y = "module"


def plain():
    y = 1
    class C:
        y = 2
        vals = [(x, y) for x in range(2)]
        sets = {y for x in range(1)}
        pairs = {x: y for x in range(1)}
    return C.vals, C.sets, C.pairs, C.y


def with_global():
    y = 1
    class C:
        global y
        y = 2
        locals()['y'] = 3
        vals = [(x, y) for x in range(2)]
    return C.vals


def nested():
    z = "z"
    class C:
        z = "class z"
        vals = [[(a, z) for a in range(1)] for b in range(2)]
        names = [z.upper() for _ in "ab"]
    return C.vals, C.names


def outer_variable():
    w = "w"
    class C:
        _C = "class _C"
        items = [(_C, [x for x in [1] if _C]) for _C in [0, 1]]
        mixed = [[(_C, w) for _ in "a"] for _C in "xy"]
    return C.items, C.mixed


class Top:
    _C = "class _C"
    items = [(_C, [x for x in [1] if _C]) for _C in [0, 1]]


print(plain())
print(with_global(), y)
print(nested())
print(outer_variable(), Top.items)
