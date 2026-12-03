# RUN: %tiers %s
# RUN: --gc-stress %s
# RUN: --gc-verify %s
# STDOUT-FILE: main.out
# Functions of JavaScript code have no words for `__defaults__`, `__kwdefaults__`,
# `__module__`, the names, `__doc__`, the annotations or a shown code: each reads as its
# default and can be stored from Python like any function's, on every kind of JS function.
import copy
import functools
import gc
import pickle
import sys
import types

import fns


def pyfn(a, b=5, *, k=7):
    """Python docs."""
    return a + b + k


def show(label, f):
    print(
        label,
        f.__name__,
        f.__qualname__,
        f.__defaults__,
        f.__kwdefaults__,
        f.__doc__,
        f.__annotations__,
        len(f.__type_params__),
        sorted(f.__dict__),
        type(f.__code__).__name__,
        f.__closure__ is None,
    )


targets = {
    "arrow": fns.arrow,
    "plain": fns.plain,
    "method": fns.obj["method"],
    "ctor": fns.Klass.__init__,
    "member": fns.Klass.get,
    "static": fns.Klass.make,
    "gen": fns.gen,
    "async": fns.later,
}
for label, f in targets.items():
    assert type(f) is types.FunctionType, label
    show(label, f)
    assert f.__module__ == f.__globals__.get("__name__"), label

print("bound", type(fns.bound).__name__, fns.call(fns.bound, 4), fns.describe(fns.bound))

# Every attribute, stored and read back, with collections in between.
marker = object()
for label, f in targets.items():
    before = fns.describe(f)
    f.__defaults__ = (label, 1)
    gc.collect()
    f.__kwdefaults__ = {"k": label}
    f.__module__ = "mod." + label
    f.__name__ = "n_" + label
    f.__qualname__ = "Q.n_" + label
    gc.collect()
    f.__doc__ = "doc " + label
    f.__annotations__ = {"a": int}
    f.__type_params__ = (marker,)
    f.attr = label
    f.__dict__["other"] = 1
    gc.collect()
    show(label, f)
    assert f.__module__ == "mod." + label and f.__type_params__ == (marker,)
    assert f.attr == label and f.__dict__["attr"] == label and f.__dict__["other"] == 1
    # JavaScript sees the new name and the attributes; the rest is Python's.
    print(" js", before, "->", fns.describe(f))
    del f.__defaults__, f.__kwdefaults__
    f.__annotations__ = None
    del f.attr
    assert (f.__defaults__, f.__kwdefaults__, f.__annotations__) == (None, None, {})
    f.__dict__ = {"swapped": True}
    assert f.__name__ == "n_" + label and f.__module__ == "mod." + label and f.swapped

# Calls are unaffected by the stored members.
print(fns.arrow(1, 2), fns.plain(1), fns.obj["method"](4), fns.Klass.make(9).get(), next(fns.gen()))

# Fresh closures of one code are independent: only the renamed one changes.
made = fns.closures(4)
made[1].__name__ = "one"
made[2].__module__ = "elsewhere"
made[3].__defaults__ = (3,)
gc.collect()
print([f.__name__ for f in made], [f() for f in made])
print([f.__module__ == made[0].__module__ for f in made], [f.__defaults__ for f in made])
del made
gc.collect()

# `__module__` follows the globals until one is stored.
fresh = fns.closures(1)[0]
fresh.__globals__["__name__"], saved = "moved", fresh.__globals__.get("__name__")
print(fresh.__module__, fns.closures(1)[0].__module__)
fresh.__globals__["__name__"] = saved
fresh.__module__ = None
print(fresh.__module__)

# `__code__`: a function of JS code takes Python code and back, keeping its names.
swap = fns.closures(1)[0]
swap.__dict__.clear()
js_code = swap.__code__
try:
    swap.__code__ = pyfn.__code__
except ValueError as e:
    print("free vars:", "requires a code object with 1 free vars" in str(e))
free = fns.call
free_code = free.__code__
free.__code__ = (lambda *a: ("py", a)).__code__
print(free.__name__, free(1, 2, 3), free.__defaults__)
free.__defaults__ = (1,)
free.__code__ = free_code
print(free.__name__, free(fns.arrow, 2, 3), free.__defaults__)
free.__defaults__ = None

# `types.FunctionType` over JS and Python code, with and without optional arguments.
clone = types.FunctionType(fns.arrow.__code__, fns.arrow.__globals__)
print(clone.__name__, clone(2, 3), clone.__defaults__, clone.__module__ == fns.arrow.__globals__.get("__name__"))
named = types.FunctionType(fns.arrow.__code__, fns.arrow.__globals__, "named", (1, 2), None, {"k": 1})
print(named.__name__, named.__defaults__, named.__kwdefaults__, named(5, 6))
pyclone = types.FunctionType(pyfn.__code__, globals(), "pyclone", (10,), None, {"k": 0})
print(pyclone.__name__, pyclone(1), pyclone.__defaults__, pyclone.__kwdefaults__, pyclone.__module__)

# `functools.wraps` in both directions.
@functools.wraps(fns.plain)
def wrapper(*args):
    return fns.plain(*args)


print(wrapper.__name__, wrapper.__qualname__, wrapper.__doc__, wrapper.__wrapped__ is fns.plain, wrapper(1))
wrapped = functools.wraps(pyfn)(fns.closures(1)[0])
print(wrapped.__name__, wrapped.__qualname__, wrapped.__doc__, wrapped.__module__ == __name__, wrapped.__wrapped__ is pyfn, wrapped())
print(functools.update_wrapper(fns.closures(1)[0], pyfn).__dict__.keys() == {"__wrapped__"})

# Pickling is by qualified name, and copies are the function itself.
print(pickle.loads(pickle.dumps(pyfn)) is pyfn, copy.copy(fns.arrow) is fns.arrow, copy.deepcopy(pyfn) is pyfn)
unpicklable = fns.closures(1)[0]
unpicklable.__module__ = __name__
unpicklable.__qualname__ = "missing.name"
try:
    pickle.dumps(unpicklable)
except (pickle.PicklingError, AttributeError) as e:
    print(type(e).__name__)
pyfn.__module__, pyfn.__qualname__ = __name__, "pyfn"
print(pickle.loads(pickle.dumps(pyfn))(1))

# Sizes: a JS function is smaller than a Python one, whatever it stored.
print(sys.getsizeof(fns.closures(1)[0]) < sys.getsizeof(pyfn), sys.getsizeof(fns.arrow) == sys.getsizeof(fns.closures(1)[0]))

# Python functions keep every member inline.
show("pyfn", pyfn)
pyfn.__defaults__ = (1,)
pyfn.__kwdefaults__ = None
try:
    pyfn(1)
except TypeError as e:
    print("kwonly:", "k" in str(e))
pyfn.__kwdefaults__ = {"k": 1}
print(pyfn(1), pyfn.__module__ == __name__)

# Many outlined functions die and their tables with them.
for _ in range(3):
    batch = fns.closures(2000)
    for i, f in enumerate(batch):
        f.__defaults__ = (i,)
        f.__name__ = "f%d" % i
    assert all(f.__defaults__ == (i,) and f.__name__ == "f%d" % i and f() == i for i, f in enumerate(batch))
    del batch, f
    gc.collect()
print("done")
