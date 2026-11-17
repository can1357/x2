import sys

sys.path.insert(0, sys.argv[1])
import w3_types as m


def show(label, thunk):
    try:
        print(label, "->", repr(thunk()))
    except Exception as error:
        print(label, "!!", type(error).__name__, error)


def facts(tp):
    d = m.type_facts(tp)
    return " ".join(f"{k}={d[k]}" for k in sorted(d))


# PyType_Ready of static types.
for tp in (m.Base, m.Derived, m.Abstract, m.generic, m.floating, m.float64, m.Pair):
    print(tp.__name__, facts(tp))
show("Base mro", lambda: [c.__name__ for c in m.Base.__mro__])
show("float64 mro", lambda: [c.__name__ for c in m.float64.__mro__])
show("float64 bases", lambda: [c.__name__ for c in m.float64.__bases__])
show("float64 chain", lambda: m.base_chain(m.float64))
show("Base doc", lambda: m.Base.__doc__)
show("twice doc", lambda: m.Base.twice.__doc__)
show("Base module", lambda: (m.Base.__module__, m.Base.__qualname__, repr(m.Base)))
b = m.Base(21)
show("Late", lambda: (m.Late(1).value, m.Late.__new__(m.Late, 1, 2).value))
show("LateInherit", lambda: m.LateInherit(1).value)
show("LateInherit unsafe", lambda: m.Base.__new__(m.LateInherit, 7))
show("Base()", lambda: (repr(b), b.value, b.twice(), b == m.Base(21), b != m.Base(2)))
show("Base hash", lambda: hash(b))
show("Base __hash__", lambda: m.Base.__dict__.get("__hash__", "missing"))
d = m.Derived(5)
show("Derived()", lambda: (type(d).__name__, repr(d), d.value, isinstance(d, m.Base)))
show("Derived hash slot", m.derived_hash)
show("Derived hash", lambda: hash(d))
show("Abstract()", lambda: m.Abstract())
show("generic()", lambda: m.generic())
show("float64(2.5)", lambda: (m.float64(2.5) + 1, type(m.float64(2.5)).__name__, isinstance(m.float64(1), float)))
show("Pair((1, 2))", lambda: (m.Pair((1, 2)), type(m.Pair((1, 2))).__name__, len(m.Pair((1, 2)))))
show("immutable static", lambda: setattr(m.Base, "x", 1))
show("dict wrappers", lambda: sorted(k for k in m.Base.__dict__ if k.startswith("__") and k not in ("__doc__", "__module__")))

# Names.
for tp in (m.Base, int, m.float64):
    show(f"names {tp.__name__}", lambda tp=tp: m.names(tp))

# Subtype tests and lookups.
show("is_subtype", lambda: (m.is_subtype(m.Derived, m.Base), m.is_subtype(m.Base, m.Derived),
                           m.is_subtype(m.float64, float), m.is_subtype(m.float64, m.generic),
                           m.is_subtype(bool, int), m.is_subtype(m.Pair, tuple)))
show("lookup", lambda: (m.lookup(m.Derived, "twice"), m.lookup(m.Derived, "value"),
                       m.lookup(m.Derived, "__repr__"), m.lookup(m.Derived, "nope")))
show("builtin statics", m.builtin_statics)
for tp in (int, bool, float, str, bytes, tuple, list, dict, type, object, BaseException, OSError, KeyError):
    print("builtin", tp.__name__, facts(tp))

# Slots.
show("get_slots Base", lambda: m.get_slots(m.Base))
show("get_slots Derived", lambda: m.get_slots(m.Derived))
show("get_slot 0", lambda: m.get_slot_id(m.Base, 0))
show("get_slot 1", lambda: m.get_slot_id(m.Base, 1))
show("get_slot 95", lambda: m.get_slot_id(m.Base, 95))
show("get_slot 300", lambda: m.get_slot_id(m.Base, 300))
show("get_slot -1", lambda: m.get_slot_id(m.Base, -1))

# Heap types from specs.
heap = m.make_heap(None)
H = heap[0]
show("heap facts", lambda: heap[1:])
show("heap names", lambda: (H.__name__, H.__qualname__, H.__module__, H.__doc__, m.names(H)))
show("heap type facts", lambda: facts(H))
show("heap payload", lambda: m.heap_payload_roundtrip(H))
h = H()
h.attr = 3
show("heap dict", lambda: (h.attr, h.__dict__))
show("heap mutable", lambda: (setattr(H, "flag", 1), H.flag))
sub_heap = m.make_heap((m.Base,))
show("heap over Base", lambda: (sub_heap[1:], [c.__name__ for c in sub_heap[0].__mro__]))
show("spec bad slot", lambda: m.spec_error(0))
show("spec dup members", lambda: m.spec_error(1))
show("spec no name", lambda: m.spec_error(2))
F = m.make_frozen()
show("frozen", lambda: (facts(F), F.__module__))
show("frozen setattr", lambda: setattr(F, "x", 1))
show("immutable from mutable", lambda: m.immutable_from_mutable(H))
show("no module", m.no_module)
show("base by token", lambda: m.base_by_token_error(H))


class Mutable:
    pass


show("freeze mutable base", lambda: m.freeze(type("X", (Mutable,), {})))
Y = type("Y", (), {})
show("freeze", lambda: (m.freeze(Y), Y.__flags__ & (1 << 8) != 0))
show("freeze setattr", lambda: setattr(Y, "z", 1))


# Mirrors of Python classes.
class Sub(m.Base):
    def __repr__(self):
        return "<Sub>"


class Plain:
    pass


show("mirror Sub", lambda: m.mirror_facts(Sub))
show("mirror Plain", lambda: m.mirror_facts(Plain))
s = Sub(4)
show("Sub()", lambda: (repr(s), s.value, s.twice(), type(s).__name__, s == Sub(4)))
s.extra = 1
show("Sub dict", lambda: s.__dict__)
show("Sub names", lambda: m.names(Sub))
