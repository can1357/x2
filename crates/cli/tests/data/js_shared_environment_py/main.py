# RUN: %tiers %s
# RUN: %s
# RUN: --gc-stress %s
# RUN: --gc-verify %s
# STDOUT-FILE: main.out
# Python's checks on a function's code and closure accept a JavaScript closure over a shared
# environment (longer than the function's own free variables) and refuse code that would
# read an entry the closure lacks or a cell where it holds a value.
import types

import closures as js


def attempt(label, action):
    try:
        print(label, "ok", action())
    except Exception as error:
        print(label, type(error).__name__)


f, g = js.two(0)
fs = js.many(0)
fz = fs[5]
lone = js.one(1)
by_value, by_cell = js.mixed({"v": "p"})
print("lengths", len(f.__closure__), len(fz.__closure__), fz.__code__.co_freevars, len(lone.__closure__))


def self_assign():
    f.__code__ = f.__code__
    return js.call(f)


attempt("self-assign", self_assign)
attempt(
    "rebuilt",
    lambda: js.call(types.FunctionType(f.__code__, f.__globals__, "h", None, f.__closure__)),
)
attempt(
    "rebuilt sibling",
    lambda: js.call(types.FunctionType(fz.__code__, fz.__globals__, "k", None, fs[0].__closure__)),
)
print("shared state", js.call(fz))


def retarget_sibling():
    fs[0].__code__ = fz.__code__
    return [js.call(fs[0]), js.call(fz)]


attempt("sibling code", retarget_sibling)


def short_closure():
    lone.__code__ = fz.__code__
    return [js.call(lone) for _ in range(3)]


attempt("code past the closure", short_closure)
attempt(
    "closure too short",
    lambda: js.call(types.FunctionType(fz.__code__, lone.__globals__, "h", None, lone.__closure__)),
)
print("lone", js.call(lone), js.call(lone))


def cell_over_value():
    by_value.__code__ = lone.__code__
    return js.call(by_value)


attempt("cell read of a value", cell_over_value)
attempt(
    "cell read of a value, rebuilt",
    lambda: js.call(types.FunctionType(lone.__code__, lone.__globals__, "h", None, by_value.__closure__)),
)
attempt(
    "value closure rebuilt",
    lambda: js.call(types.FunctionType(by_value.__code__, lone.__globals__, "h", None, by_value.__closure__)),
)
print("mixed", js.call(by_value), js.call(by_cell))
attempt("exec past the closure", lambda: exec(fz.__code__, {}, closure=lone.__closure__))
attempt("no closure", lambda: types.FunctionType(fz.__code__, lone.__globals__))


def swap_child():
    parent = js.many.__code__
    consts = list(parent.co_consts)
    children = [index for index, const in enumerate(consts) if hasattr(const, "co_freevars")]
    consts[children[0]] = consts[children[5]]
    return parent.replace(co_consts=tuple(consts)).co_name


attempt("child code reading another entry", swap_child)


def python_closures():
    def outer(x, y):
        def inner():
            return x + y

        def single():
            return x

        return inner, single

    inner, single = outer(1, 2)
    results = []
    for code, closure in ((inner.__code__, single.__closure__), (single.__code__, inner.__closure__)):
        try:
            types.FunctionType(code, globals(), "h", None, closure)
            results.append("ok")
        except ValueError as error:
            results.append(str(error))
    try:
        single.__code__ = inner.__code__
    except ValueError as error:
        results.append(str(error))
    return results


for line in python_closures():
    print("python", line)
