import gc
import sys

sys.path.insert(0, sys.argv[1])
import t_percall as m


def show(label, thunk):
    try:
        print(label, "->", repr(thunk()))
    except Exception as error:
        print(label, "!!", type(error).__name__, error)


# Bound methods PyObject_GenericGetAttr makes inside a C tp_getattro: called at once,
# kept by Python, kept by C, called from C, handed back, compared by identity.
o = m.Meth()
show("hits", lambda: [o.hit() for _ in range(1000)][-1])
show("echo", lambda: [o.echo(i) for i in range(300)][-1])
show("owner", lambda: (o.owner(), o.owner(1, 2), o.owner(a=1)))
bound = o.hit
show("bound", lambda: (type(bound).__name__, bound.__name__, bound.__qualname__,
                       bound.__self__ is o, bound.__doc__, o.echo.__doc__, bound == o.hit,
                       bound is o.hit))
show("bound repr", lambda: repr(bound).split(" at ")[0])
kept = [o.echo for _ in range(200)]
gc.collect()
show("kept", lambda: ([k("x") for k in kept][-1], all(k.__self__ is o for k in kept)))
show("dyn", lambda: (o.dyn, getattr(o, "dyn")))
for name in ("hit", "echo", "owner"):
    show("keep_attr " + name, lambda: m.keep_attr(o, name))
    gc.collect()
    show("call_kept " + name, lambda: m.call_kept(*(("arg",) if name == "echo" else ())))
    first = m.get_kept()
    show("get_kept " + name, lambda: (first.__name__, first is m.get_kept(), m.is_kept(first),
                                      first.__self__ is o))
    del first
show("generic_calls", lambda: m.generic_calls(o, "hit", 500))
m.drop_kept()
gc.collect()
show("after drop", lambda: o.hit())

# tp_getattro raising, and the attribute fallbacks around it.
show("boom", lambda: o.boom)
show("boom default", lambda: getattr(o, "boom", "default"))
show("boom hasattr", lambda: hasattr(o, "boom"))
show("fail", lambda: o.fail)
show("fail hasattr", lambda: hasattr(o, "fail"))
show("missing", lambda: o.missing)
show("keep_attr boom", lambda: m.keep_attr(o, "boom"))

# A descriptor of another type does not apply to Meth instances.
m.Meth.foreign = m.Other.__dict__["hit"]
show("foreign", lambda: o.foreign)
show("foreign keep_attr", lambda: m.keep_attr(o, "foreign"))
del m.Meth.foreign


# Subclasses: an instance dict shadows the method, __getattribute__ overridden in Python,
# and __getattribute__ assigned on the class after its creation.
class WithDict(m.Meth):
    pass


w = WithDict()
show("subclass hit", lambda: (w.hit(), w.hit(), w.hit.__self__ is w))
w.hit = lambda: "instance"
show("shadowed", lambda: (w.hit(), w.echo(1)))
del w.hit
show("unshadowed", lambda: w.hit())


class Logged(m.Meth):
    def __getattribute__(self, name):
        found = super().__getattribute__(name)
        return ("logged", name, found() if name == "hit" else found)


lg = Logged()
show("logged", lambda: (lg.hit, lg.dyn))
show("logged boom", lambda: lg.boom)


class Late(m.Meth):
    pass


late = Late()
show("late before", lambda: late.hit())
Late.__getattribute__ = lambda self, name: "late:" + name
show("late after", lambda: (late.hit, late.anything))
del Late.__getattribute__
show("late restored", lambda: late.hit())

# The default C tp_getattro can use an unbound method descriptor at a method load.
# Reuse one bytecode site across instance shadowing and class slot invalidation.
def hit_at_site(obj):
    return obj.hit()


class GenericSubclass(m.Other):
    pass


default, child = m.Other(), GenericSubclass()
show("generic getattro", lambda: (hit_at_site(default), default.echo(42), default.fast(1, 2)))
show("generic inherited", lambda: [hit_at_site(child) for _ in range(12)][-1])
child.hit = lambda: "shadow"
show("generic shadow", lambda: hit_at_site(child))
del child.hit
GenericSubclass.__getattribute__ = lambda self, name: lambda: "override"
show("generic override", lambda: hit_at_site(child))
del GenericSubclass.__getattribute__
show("generic restored", lambda: hit_at_site(child))

# Binary/unary/comparison slots retain Python override and reflected priority.
class NumericSubclass(m.Numeric):
    def __add__(self, other):
        return "Python add"

    def __radd__(self, other):
        return "Python reflected"

    def __neg__(self):
        return "Python neg"

    def __lt__(self, other):
        return "Python less"


class Reflected:
    def __radd__(self, other):
        return "fallback reflected"


number, sub = m.Numeric(), NumericSubclass()
show("native binary", lambda: (number + number, number + 2, 2 + number))
show("native unary and compare", lambda: (-number, number < 2, 2 > number, number == object()))
show("subclass overrides", lambda: (sub + number, number + sub, -sub, sub < 2))
show("native not implemented", lambda: number + Reflected())
show("native unsupported", lambda: number + object())
show("native error", lambda: number + 13)


def enter_again(self):
    gc.collect()
    return self is number, self + 1, -self


show("reentrant slot", lambda: number + enter_again)

# METH_VARARGS argument tuples: kept by C, returned, passed into Python, read after a
# collection, unique while the call runs.
show("va_keep", lambda: m.va_keep(1, 2.5, "three", (4, 5), 10**20))
gc.collect()
show("va_kept", lambda: (m.va_kept(), m.va_is_kept(m.va_kept()), m.va_kept() is m.va_kept()))
show("va_keep empty", lambda: (m.va_keep(), m.va_kept()))
show("va_same", lambda: (m.va_same(1, 2), m.va_same(), m.va_same(*range(20))[-1]))
show("va_unique", lambda: (m.va_unique(1), m.va_unique(), m.va_unique(*range(9))))
show("va rejects keywords", lambda: m.va_same(item=1))
existing_args, existing_kwargs = (1, 2), {"item": 3}
show("va caller tuple", lambda: m.call_tuple(m.va_same, existing_args) is existing_args)
show("va caller kwargs", lambda: tuple(
    actual is original
    for actual, original in zip(m.call_tuple(m.va_kw, existing_args, existing_kwargs),
                                (existing_args, existing_kwargs))
))
show("va caller rejects keywords", lambda: m.call_tuple(m.va_same, existing_args, existing_kwargs))
stored = []
show("va_callback", lambda: m.va_callback(lambda args: stored.append(args) or len(args), 7, 8.5))
gc.collect()
show("va stored", lambda: (len(stored), stored[0][1:], type(stored[0][0]).__name__))
show("va_kw", lambda: (m.va_kw(1, 2, a=3), m.va_kw(), m.va_kept()))
total = 0
for i in range(2000):
    total += m.va_keep(i, i + 0.5)[0]
gc.collect()
show("va loop", lambda: (total, m.va_kept()))

# Borrowed list items kept across a list mutation (the caller holds the old item too).
item = 10**30
lst = [1, item, "s"]


def replace(target):
    target[1] = "new"
    gc.collect()


show("borrow across", lambda: m.list_borrow_across(lst, 1, replace, item))
lst = [None, (1, 2), 3.5]
held = lst[1]
show("borrow tuple", lambda: m.list_borrow_across(lst, 1, lambda t: t.reverse(), held))
values = [10**12 + i for i in range(50)]
show("borrow grow", lambda: (m.list_borrow_grow(values), len(values), values[-1]))

# A type whose tp_alloc is its own.
made = [m.Counted() for _ in range(300)]
show("counted", lambda: (m.counts()[0], made[0].serial, made[-1].serial))


class SubCounted(m.Counted):
    pass


sub = SubCounted()
show("subcounted", lambda: (sub.serial, type(sub).__name__, m.counts()[0]))
del made, sub
for _ in range(1000):
    m.Counted()
gc.collect()
gc.collect()
allocs, deallocs = m.counts()
show("counted freed", lambda: (allocs, deallocs >= allocs - 10))

# memoryview buffers C holds while Python code runs.
SIMPLE, WRITABLE, FORMAT = 0, 1, 4
ba = bytearray(b"abcdef")
mv = memoryview(ba)
show("hold mv", lambda: m.hold_buffer(mv, SIMPLE))
show("release while held", lambda: mv.release())
show("with while held", lambda: [None for _ in [0] if mv.__exit__(None, None, None)])
show("resize while held", lambda: ba.extend(b"gh"))
m.write_held(ord("Z"))
show("write through", lambda: (bytes(ba), m.held_bytes()))
del mv
gc.collect()
show("held after collect", lambda: m.held_bytes())
m.release_held()
gc.collect()
ba.extend(b"gh")
show("resized after release", lambda: bytes(ba))
mv = memoryview(ba)
mv2 = memoryview(mv)
show("hold mv of mv", lambda: m.hold_buffer(mv2, WRITABLE))
show("release inner while held", lambda: mv.release())
show("release outer while held", lambda: mv2.release())
m.release_held()
show("release after", lambda: (mv2.release(), mv.release(), mv.obj if False else "ok"))
mv3 = memoryview(b"xyz")
mv3.release()
show("hold released", lambda: m.hold_buffer(mv3, SIMPLE))
ro = memoryview(b"readonly")
show("writable of readonly", lambda: m.hold_buffer(ro, WRITABLE))
show("readonly simple", lambda: m.hold_buffer(ro, SIMPLE))
show("strided", lambda: m.hold_buffer(memoryview(b"abcdef")[::2], SIMPLE))
show("sliced", lambda: m.hold_buffer(memoryview(b"abcdef")[1:4], SIMPLE))
show("format flag", lambda: m.hold_buffer(memoryview(b"abc"), FORMAT))
show("cast 2d", lambda: m.hold_buffer(memoryview(bytearray(range(12))).cast("B", (3, 4)), SIMPLE))
show("cast ints", lambda: m.hold_buffer(memoryview(bytearray(8)).cast("i"), SIMPLE))
m.release_held()
show("buffer loop", lambda: (m.buffer_loop(memoryview(b"abc" * 10), 1000),
                             m.buffer_loop(memoryview(ba), 10), m.buffer_loop(b"xy", 5)))
