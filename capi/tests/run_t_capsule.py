import gc
import sys

sys.path.insert(0, sys.argv[1])
import t_capsule as m


def show(label, thunk):
    try:
        print(label, "->", repr(thunk()))
    except Exception as error:
        print(label, "!!", type(error).__name__, error)


def collect():
    for _ in range(3):
        gc.collect()


named = m.make("pkg.api", False)
show("type", lambda: (type(named).__name__, type(named).__module__))
show("repr prefix", lambda: repr(named).split(" at ")[0])
show("inspect", lambda: m.inspect(named, "pkg.api"))
show("wrong name", lambda: m.inspect(named, "other.api"))
show("NULL name for named", lambda: m.inspect(named, None))
unnamed = m.make(None, False)
show("unnamed", lambda: m.inspect(unnamed, None))
show("unnamed asked by name", lambda: m.inspect(unnamed, "x"))
show("not a capsule", lambda: m.inspect(1, None))
show("mutate", lambda: m.mutate(named))
show("import", lambda: m.import_("t_capsule._C_API"))
show("import missing attr", lambda: m.import_("t_capsule._nope"))
show("import missing module", lambda: m.import_("no_such_module_xyz._C_API"))
show("import wrong name", lambda: m.import_("t_capsule.make"))
show("calls before", lambda: m.calls())
with_destructor = m.make("d", True)
show("calls alive", lambda: m.calls())
del with_destructor, named
collect()
show("calls after release", lambda: m.calls())
show("capsule instantiation", lambda: type(unnamed)())
