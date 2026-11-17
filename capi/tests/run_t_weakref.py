import gc
import sys
import weakref

sys.path.insert(0, sys.argv[1])
import t_weakref as m


def show(label, thunk):
    try:
        print(label, "->", repr(thunk()))
    except Exception as error:
        print(label, "!!", type(error).__name__, error)


def collect():
    for _ in range(3):
        gc.collect()


events = []
n = m.Node(1)
r = weakref.ref(n, lambda ref: events.append("python callback"))
show("alive", lambda: (r(), r() is n))
c = m.make_ref(n)
show("C ref", lambda: (type(c).__name__, m.deref(c)))
show("weakref count", lambda: weakref.getweakrefcount(n))
del n
collect()
show("after death", lambda: (r(), m.deref(c), sorted(events), m.log()))
leaf = m.Leaf()
lr = weakref.ref(leaf)
show("leaf ref", lambda: lr() is leaf)
d = weakref.WeakValueDictionary()
d["leaf"] = leaf
del leaf
collect()
show("leaf dead", lambda: (lr(), len(d)))


class PyNode(m.Node):
    pass


p = PyNode(5)
pr = weakref.ref(p)
show("subclass", lambda: (pr(), weakref.proxy(p).__repr__()))
del p
collect()
show("subclass dead", lambda: pr())
show("no weakref support", lambda: weakref.ref(1))
