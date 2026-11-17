import gc
import sys

sys.path.insert(0, sys.argv[1])
import w2_alloc as m


def collect():
    for _ in range(4):
        gc.collect()


def show(label, thunk):
    try:
        print(label, "->", repr(thunk()))
    except Exception as error:
        print(label, "!!", type(error).__name__, error)


for family, name in enumerate(("PyMem_Raw", "PyMem", "PyObject")):
    show(name, lambda: m.mem_family(family))
show("hooks", m.hook_counts)
show("arena", m.arena)

p = m.new_plain(41)
show("new_plain", lambda: (type(p).__name__, m.plain_value(p)))
del p
show("init_raw plain", lambda: m.plain_value(m.init_raw(-9)))
v = m.init_raw(4)
show("init_raw var", lambda: (type(v).__name__, m.var_items(v)))
del v
show("init_null", m.init_null)
show("new_var", lambda: m.var_items(m.new_var(5)))
show("new_var 0", lambda: m.var_items(m.new_var(0)))
show("gc_cycle", m.gc_cycle)
show("generic_alloc", m.generic_alloc)

t = m.Thing()
show("thing tracked", t.is_tracked)
show("thing dict", lambda: m.dict_ptr(t))
t.x = 1
show("thing dict after setattr", lambda: m.dict_ptr(t))
show("thing get_dict", lambda: m.get_dict(t))
show("thing set_dict", lambda: m.set_dict(t, {"y": 2}))
show("thing vars", lambda: vars(t))
show("thing y", lambda: t.y)
show("thing set_dict delete", lambda: m.set_dict(t, ...))
show("thing set_dict list", lambda: m.set_dict(t, [1]))
show("thing __dict__ =", lambda: setattr(t, "__dict__", {"z": 3}) or vars(t))
show("plain dict", lambda: m.dict_ptr(m.new_plain(1)))
show("plain get_dict", lambda: m.get_dict(m.new_plain(1)))
show("plain set_dict", lambda: m.set_dict(m.new_plain(1), {}))
show("plain set_dict list", lambda: m.set_dict(m.new_plain(1), []))
del t
collect()
show("thing log", m.take_log)

mo = m.Managed()
show("managed dict empty", lambda: m.dict_ptr(mo))
mo.a = 1
show("managed dict", lambda: m.dict_ptr(mo))
show("managed get_dict", lambda: m.get_dict(mo))
show("managed visit", mo.visit_dict)
show("managed set_dict", lambda: m.set_dict(mo, {"b": 2}))
show("managed vars", lambda: vars(mo))
mo.clear_dict()
show("managed after clear", lambda: vars(mo))
mo.c = 3
show("managed reuse", lambda: (vars(mo), m.dict_ptr(mo)))
del mo


class Sub(m.Thing):
    pass


s = Sub()
s.k = "v"
show("sub dict", lambda: m.dict_ptr(s))
show("sub vars", lambda: vars(s))
show("sub tracked", s.is_tracked)
del s
collect()
show("sub log", m.take_log)

x = m.make_thing([1, 2])
show("call_finalizer", lambda: m.call_finalizer(x))
show("log after call_finalizer", m.take_log)
del x
collect()
show("log after del", m.take_log)

r = m.make_thing("r")
r.set_resurrect()
del r
collect()
show("resurrect log", m.take_log)
back = m.take_resurrected()
show("resurrected", lambda: type(back).__name__)
del back
collect()
show("after resurrect", m.take_log)

show("weakrefs Thing", lambda: m.supports_weakrefs(m.Thing))
show("weakrefs Plain", lambda: m.supports_weakrefs(m.Plain))
show("weakrefs Sub", lambda: m.supports_weakrefs(Sub))
show("weakrefs object", lambda: m.supports_weakrefs(object))
show("weakrefs int", lambda: m.supports_weakrefs(int))
show("is_gc Plain", lambda: m.is_gc(m.new_plain(0)))
show("is_gc list", lambda: m.is_gc([]))
show("is_gc int", lambda: m.is_gc(5))
show("clear_weakrefs live", lambda: m.clear_weakrefs_live(m.Thing()))
show("clear_weakrefs plain", lambda: m.clear_weakrefs_live(m.new_plain(0)))
show("gc_state", m.gc_state)

keep = [m.Thing() for _ in range(3)]
show("visit all", lambda: m.visit_objects(m.Thing, 0))
show("visit stop", lambda: m.visit_objects(m.Thing, 2))
show("visit list", lambda: m.visit_objects(list, 1))
del keep
show("tracemalloc", m.tracemalloc_track)
collect()
show("final log", m.take_log)
