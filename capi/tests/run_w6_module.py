import gc
import importlib.machinery
import io
import sys
import types
import warnings

sys.path.insert(0, sys.argv[1])

import w6_module as m


def show(label, thunk):
    try:
        result = thunk()
    except BaseException as error:
        cause = error.__cause__
        extra = f" (cause {type(cause).__name__}: {cause})" if cause is not None else ""
        print(label, "!!", type(error).__name__, error, extra)
    else:
        print(label, "->", repr(result))


def spec(name):
    return importlib.machinery.ModuleSpec(name, None)


class Thing:
    pass


print("module", m.__name__, m.__doc__, m.KIND)

# module object accessors
plain = types.ModuleType("plainmod")
show("get_dict", lambda: m.get_dict(plain) is plain.__dict__)
show("get_dict non-module", lambda: m.get_dict(3))
show("get_name", lambda: m.get_name(plain))
show("get_name non-module", lambda: m.get_name("x"))
show("get_name_object", lambda: m.get_name_object(plain))
nameless = types.ModuleType("nameless")
del nameless.__name__
show("get_name nameless", lambda: m.get_name_object(nameless))
nameless.__name__ = 5
show("get_name not str", lambda: m.get_name_object(nameless))
show("filename missing", lambda: m.get_filename_object(plain))
plain.__file__ = "/tmp/plain.py"
show("filename", lambda: m.get_filename_object(plain))
plain.__file__ = 7
show("filename not str", lambda: m.get_filename_object(plain))
show("filename non-module", lambda: m.get_filename_object(Thing()))
show("def plain", lambda: m.get_def_is_null(plain))
show("def non-module", lambda: m.get_def_is_null(1))
show("state plain", lambda: m.get_state_is_null(plain))
show("state non-module", lambda: m.get_state_is_null(1))
show("state size plain", lambda: m.get_state_size(plain))
show("state size non-module", lambda: m.get_state_size(Thing()))
show("token plain", lambda: m.get_token_is_null(plain))
show("token non-module", lambda: m.get_token_is_null([]))
show("new", lambda: (lambda mod: (type(mod).__name__, mod.__name__, mod.__doc__, mod.__package__,
                                  mod.__loader__, mod.__spec__))(m.new_module("pkg.sub")))
show("new object", lambda: m.new_module_object(42).__dict__)
show("exec plain", lambda: m.exec_module(plain))
show("exec non-module", lambda: m.exec_module(Thing()))

# PyModule_Add*
target = types.ModuleType("target")
show("add things", lambda: m.add_things(target))
show("added", lambda: (target.INT, target.TEXT, target.REF, target.ADDED, target.STOLEN,
                       target.Widget.__name__, target.extra() is target, target.extra.__doc__,
                       target.extra.__module__, target.__doc__))
show("add errors", lambda: m.add_object_errors(Thing()))

# single-phase
single = m.create_single()
show("single", lambda: (single.__name__, single.__doc__, single.identity() is single,
                        m.single_state(single), sorted(k for k in vars(single))))
freeable = m.create_freeable()
show("free calls alive", m.free_calls)
del freeable
gc.collect()
show("free calls after", m.free_calls)
show("create with slots", m.create_with_slots)
with warnings.catch_warnings():
    warnings.simplefilter("error")
    show("create bad api", m.create_bad_api)
with warnings.catch_warnings(record=True) as caught:
    warnings.simplefilter("always")
    show("create bad api warn", lambda: m.create_bad_api().__name__)
    show("warning", lambda: [(w.category.__name__, str(w.message)) for w in caught])
show("def init", m.def_init)
show("state api", lambda: m.state_api(types.ModuleType("w6_single")))

# multi-phase from slots
tables = ["ok", "no_abi", "two_exec", "negative", "unknown", "huge_id", "optional",
          "end_flags", "dup_doc", "null_doc", "methods_not_static", "nested", "too_deep",
          "create_none_state", "create_none_exec", "create_none_token", "create_none_plain",
          "create_null", "create_unreported", "create_custom", "exec_silent", "exec_unreported",
          "future_abi", "ft_abi", "minor_abi", "v2_abi", "null_abi", "name_mismatch"]
for index, label in enumerate(tables):
    def make(index=index, label=label):
        result = m.from_slots(index, spec("slot_" + label), True)
        if isinstance(result, types.ModuleType):
            return (result.__name__, result.__doc__,
                    sorted(k for k in vars(result) if not k.startswith("__")))
        return result
    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always")
        show("slots " + label, make)
        for w in caught:
            print("  warning", w.category.__name__, w.message)
show("slots NULL", lambda: m.from_slots(-1, spec("null"), False))
show("slots ok details", lambda: m.slots_ok_details(m.from_slots(0, spec("details"), False)))
show("slots spec without name", lambda: m.from_slots(0, object(), False))
show("exec twice", lambda: m.exec_twice(spec("twice")))

defs = ["ok", "legacy", "bad", "token", "name", "dup", "sub", "neg", "create"]
for index, label in enumerate(defs):
    def make(index=index, label=label):
        module, def_ok, before, after = m.from_def(index, spec("def_" + label))
        if isinstance(module, types.ModuleType):
            return (module.__name__, module.__doc__,
                    sorted(k for k in vars(module) if not k.startswith("__")),
                    def_ok, before, after)
        return module, def_ok, before, after
    show("def " + label, make)

for index in range(6):
    show(f"abi check {index}", lambda index=index: m.abi_check(index))

# import API
show("import json", lambda: m.import_module("json").__name__)
show("import missing", lambda: m.import_module("w6_no_such_module"))
show("import dotted", lambda: m.import_import("os.path").__name__)
show("import non-str", lambda: m.import_import(5))
show("level abs", lambda: m.import_level("os.path", None, None, 0).__name__)
show("level from", lambda: m.import_level("os.path", None, ["join"], 0).__name__)
show("level null name", lambda: m.import_level(None, None, None, 0))
show("level non-str", lambda: m.import_level(3, None, None, 0))
show("level negative", lambda: m.import_level("os", None, None, -1))
show("level relative no globals", lambda: m.import_level("x", None, None, 1))
show("level relative", lambda: m.import_level("util", {"__package__": "importlib",
                                                       "__name__": "importlib.x"},
                                              ["find_spec"], 1).__name__)
show("level relative no package", lambda: m.import_level("x", {"__name__": "top"}, None, 1))
show("level string", lambda: m.import_level_string("email.mime", None, None, 0).__name__)
show("level empty", lambda: m.import_level("", None, None, 0))
show("add module new", lambda: m.add_module("w6_added"))
show("add module existing", lambda: m.add_module("json")[0].__name__)
show("added in sys.modules", lambda: type(sys.modules["w6_added"]).__name__)
show("get module", lambda: m.get_module("json").__name__)
show("get module missing", lambda: m.get_module("w6_not_loaded"))
show("module dict", m.module_dict_is_sys_modules)
import json
show("reload", lambda: m.reload_module(json) is json)
show("reload non-module", lambda: m.reload_module(5))
code = compile("VALUE = 6 * 7\nNAME = __name__\n", "<w6>", "exec")
show("exec code", lambda: (lambda mod: (mod.VALUE, mod.NAME, mod.__file__ if hasattr(mod, "__file__") else None))(m.exec_code_module("w6_exec", code)))
show("exec code path", lambda: m.exec_code_module("w6_exec_path", code, "/tmp/w6_exec.py").__file__)
bad = compile("raise ValueError('boom')", "<w6>", "exec")
show("exec code raises", lambda: m.exec_code_module("w6_exec_bad", bad))
show("exec code removed", lambda: "w6_exec_bad" in sys.modules)
# The tag is sys.implementation.cache_tag: `cpython-315` on CPython, `x2-315` on x2 (ADR 0079).
show("magic", lambda: (lambda number, tag: (number.to_bytes(4, "little") == importlib.util.MAGIC_NUMBER,
                                            tag == sys.implementation.cache_tag))(*m.magic()))
show("frozen missing", lambda: m.import_frozen("w6_not_frozen"))
show("import attr", lambda: m.import_attr("os.path", "join").__name__)
show("import attr missing", lambda: m.import_attr("os.path", "w6_nothing"))

# sys API
show("sys maxsize", lambda: m.sys_get_object("maxsize") == sys.maxsize)
show("sys missing", lambda: m.sys_get_object("w6_missing"))
show("sys set", lambda: (m.sys_set_object("w6_value", [1, 2]), sys.w6_value))
show("sys delete", lambda: (m.sys_set_object("w6_value", ...), hasattr(sys, "w6_value")))
show("sys delete missing", lambda: m.sys_set_object("w6_value", ...))
show("sys get attr", lambda: m.sys_get_attr("platform") == sys.platform)
show("sys get attr missing", lambda: m.sys_get_attr("w6_missing"))
show("sys get attr non-str", lambda: m.sys_get_attr(1.5))
show("sys get attr string missing", lambda: m.sys_get_attr_string("w6_missing"))
show("sys optional", lambda: m.sys_get_optional("byteorder"))
show("sys optional missing", lambda: m.sys_get_optional("w6_missing"))
show("sys optional non-str", lambda: m.sys_get_optional_object(b"bytes"))

saved = sys.stdout, sys.stderr
sys.stdout, sys.stderr = io.StringIO(), io.StringIO()
try:
    kept = [m.sys_write(which, "t\u00e9xt", which) for which in range(4)]
    out, err = sys.stdout.getvalue(), sys.stderr.getvalue()
finally:
    sys.stdout, sys.stderr = saved
print("sys write", repr(out), repr(err), [type(e).__name__ for e in kept])

capture = io.StringIO()
sys.stdout = capture
try:
    m.sys_write_long()
finally:
    sys.stdout = saved[0]
text = capture.getvalue()
print("sys write long", len(text), text[-20:])


class Broken:
    def write(self, text):
        raise OSError("no")


sys.stderr = Broken()
try:
    show("sys write fallback", lambda: type(m.sys_write(1, "fallback", 1)).__name__)
finally:
    sys.stderr = saved[1]

python_log = []


def python_hook(event, args):
    if event.startswith("w6."):
        python_log.append((event, args))


sys.addaudithook(python_hook)
show("audit no C hook", lambda: m.audit("w6.first", 1))
log = m.add_audit_hook()
show("audit", lambda: m.audit("w6.second", 2))
show("audit block", lambda: m.audit("w6.block", 3))
show("audit tuple", lambda: m.audit_tuple("w6.tuple", (1, "a")))
show("audit tuple none", lambda: m.audit_tuple("w6.none", None))
show("audit tuple bad", lambda: m.audit_tuple("w6.bad", [1]))
show("python audit", lambda: sys.audit("w6.python", "x"))
show("C log", lambda: log)
show("python log", lambda: python_log)
