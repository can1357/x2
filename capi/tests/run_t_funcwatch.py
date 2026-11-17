import gc
import sys

sys.path.insert(0, sys.argv[1])
import t_funcwatch as m


def show(label, thunk):
    try:
        print(label, "->", repr(thunk()))
    except Exception as error:
        print(label, "!!", type(error).__name__, error)


def hook(unraisable):
    message = unraisable.err_msg or ""
    print("unraisable:", message.split(" at ")[0], type(unraisable.exc_value).__name__,
          unraisable.exc_value)


sys.unraisablehook = hook


def collect():
    for _ in range(3):
        gc.collect()


def early(x):
    return x


show("clear unknown", lambda: m.clear(3))
show("clear invalid", lambda: m.clear(9))
a = m.add(0)
b = m.add(1)
show("ids", lambda: (a, b))
m.start()


def made(x, y=1, *, z=2):
    return x + y + z


lam = lambda: None


def outer():
    v = 1

    def inner():
        return v

    return inner


inner = outer()
made.__defaults__ = (5,)
made.__defaults__ = None
del made.__defaults__
made.__kwdefaults__ = {"z": 3}
made.__kwdefaults__ = None
made.__code__ = lam.__code__
made.__name__ = "renamed"
made.__qualname__ = "Q.renamed"
m.set_defaults(lam, (1,))
m.set_kwdefaults(lam, {"k": 1})
fresh = m.new_function(early.__code__, globals())
for event in m.stop():
    value = event[3]
    print(event[:3], value.co_name if hasattr(value, "co_name") else value)

show("bad defaults setter", lambda: setattr(early, "__defaults__", 1))
m.start()
del inner
collect()
del early
collect()
print(sorted(e for e in set(m.stop()) if e[2] in ("early", "outer.<locals>.inner")))

m.start()
m.fail()


def failing():
    pass


print(m.stop())
m.clear(b)
m.start()


def only_a():
    pass


print(m.stop())
m.clear(a)
m.start()


def none():
    pass


print(m.stop())
ids = [m.add(2) for _ in range(8)]
show("ids full", lambda: ids)
show("ninth", lambda: m.add(2))
for watcher in ids:
    m.clear(watcher)
show("cleared twice", lambda: m.clear(ids[0]))


def target(a, b=2, *, c=3):
    return ("python", a, b, c)


show("before", lambda: target(1))
m.set_vectorcall(target)
show("direct", lambda: target(1))
show("keywords", lambda: target(1, c=4))
show("vectorcall api", lambda: m.vectorcall_call(target, 7))
show("map", lambda: list(map(target, [1, 2])))
show("loop", lambda: [target(i) for i in range(3)][-1])


class Holder:
    method = target


show("bound method", lambda: [type(x).__name__ for x in Holder().method(9)[3]])
show("code kept", lambda: target.__code__.co_name)
show("defaults kept", lambda: target.__defaults__)
target.__code__ = target.__code__
show("after code assignment", lambda: target(1))
m.set_vectorcall(target, True)
show("raising", lambda: target(1))
target.__defaults__ = (5,)
show("after defaults", lambda: target(1))
