import gc
import sys

sys.path.insert(0, sys.argv[1])
import t_cycles as m

Node = m.Node


def collect():
    total = 0
    for _ in range(3):
        total += gc.collect()
    return total


collect()
m.stats()

# A cycle C object -> Python list -> C object.
a = Node(1)
items = [a]
a.ref = items
del a, items
print("node-list cycle", collect(), m.stats())

# A C object referring to itself, made from Python.
a = Node(2)
a.ref = a
del a
print("self cycle", collect(), m.stats())

# Built and dropped by C: one member never crosses into Python.
m.c_cycle()
print("c cycle", m.stats())
collect()
print("c cycle collected", m.stats())
m.c_self_cycle()
collect()
print("c self cycle collected", m.stats())

# Plain release without a cycle is immediate in CPython and at the next collection on x2.
a = Node(3)
a.ref = [1, 2, 3]
del a
collect()
print("acyclic", m.stats())

# An external C reference keeps the whole cycle alive.
a = Node(4)
b = Node(5)
a.ref = [b]
b.ref = a
m.keep(b)
del a, b
collect()
print("kept", m.stats())
m.unkeep()
collect()
print("unkept", m.stats())

# A live cycle stays intact: the C-only edge is still there after collections.
a = Node(6)
b = Node(7)
a.ref = b
b.ref = {"back": a}
del b
collect()
print("live cycle", m.ref_id(a), m.stats())
del a
collect()
print("live cycle dropped", m.stats())


# A Python object with __del__ on the cycle: __del__ runs once, then the cycle is freed.
class Holder:
    def __del__(self):
        print("Holder.__del__", type(self.node).__name__)


h = Holder()
h.node = Node(8)
h.node.ref = h
del h
collect()
print("with __del__", m.stats())


# A Python subclass with a __dict__ on the cycle.
class Sub(Node):
    pass


s = Sub(9)
s.ref = s
s.extra = [s]
del s
collect()
print("subclass", m.stats())

# DEBUG_SAVEALL keeps the cycle in gc.garbage; clearing it frees the cycle.
gc.set_debug(gc.DEBUG_SAVEALL)
a = Node(10)
a.ref = [a]
del a
collect()
print("saved", sorted(type(o).__name__ for o in gc.garbage), m.stats())
gc.set_debug(0)
gc.garbage.clear()
collect()
print("garbage cleared", m.stats())

# Many cycles at once.
for i in range(1000):
    n = Node(i)
    n.ref = [n, {"n": n}]
del n
collect()
print("many", m.stats())

# A deep chain of tuples seen by C dies at once: freed without native recursion (trashcan).
chain = ()
for _ in range(300000):
    chain = (chain,)
print("tuple chain", m.tuple_depth(chain))
del chain
collect()
print("tuple chain freed", m.stats())

# Cycles through the storage of slice, builtin-method and cell mirrors are collected.
import types

a = Node(20)
a.ref = slice(a, None, 2)
del a
collect()
print("slice cycle", m.stats())
a = Node(21)
a.ref = a.__sizeof__
del a
collect()
print("builtin method cycle", m.stats())
a = Node(22)
a.ref = types.CellType(a)
del a
collect()
print("cell cycle", m.stats())

# DEBUG_SAVEALL saves C-only members too.
gc.set_debug(gc.DEBUG_SAVEALL)
m.c_self_cycle()
collect()
print("saved c-only", sorted(type(o).__name__ for o in gc.garbage), m.stats())
gc.set_debug(0)
gc.garbage.clear()
collect()
print("c-only garbage cleared", m.stats())
