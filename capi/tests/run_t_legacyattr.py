import sys

sys.path.insert(0, sys.argv[1])
import t_legacyattr as m


def show(label, thunk):
    try:
        print(label, "->", repr(thunk()))
    except Exception as error:
        print(label, "!!", type(error).__name__, error)


obj = m.Legacy(3)
show("get value", lambda: obj.value)
show("get missing", lambda: obj.missing)
show("get boom", lambda: obj.boom)
show("getattr default", lambda: getattr(obj, "missing", "dflt"))
show("hasattr", lambda: (hasattr(obj, "value"), hasattr(obj, "missing")))

obj.module_name = "scipy.linalg._fblas"
show("set new", lambda: (obj.module_name, obj.__dict__))
obj.value = 9
show("set value", lambda: obj.value)
show("setattr", lambda: (setattr(obj, "other", [1]), obj.other))


def assign_frozen():
    obj.frozen = 1


def assign_value_str():
    obj.value = "x"


show("set frozen", assign_frozen)
show("set value bad", assign_value_str)
del obj.module_name
show("deleted", lambda: obj.module_name)
show("delattr", lambda: (delattr(obj, "other"), hasattr(obj, "other")))


def delete_missing():
    del obj.nothing


def delete_value():
    del obj.value


show("del missing", delete_missing)
show("del value", delete_value)

show("c set", lambda: (m.c_set(obj, "via_c", 5), obj.via_c))
show("c get", lambda: m.c_get(obj, "via_c"))
show("c del", lambda: (m.c_del(obj, "via_c"), hasattr(obj, "via_c")))
show("c del missing", lambda: m.c_del(obj, "via_c"))
show("c set frozen", lambda: m.c_set(obj, "frozen", 1))
show("c get missing", lambda: m.c_get(obj, "via_c"))
show("final", lambda: (obj.value, sorted(obj.__dict__)))
