import io
import os
import sys
import warnings

sys.path.insert(0, sys.argv[1])
import errors_report as m

HERE = os.path.dirname(os.path.abspath(__file__))


def clean(text):
    return text.replace(HERE + os.sep, "")


def show(label, thunk):
    try:
        print(label, "->", clean(repr(thunk())))
    except BaseException as error:
        print(label, "!!", type(error).__name__, clean(repr(str(error))), clean(repr(error.args)))


def hook(info):
    print("  unraisablehook:", info.exc_type.__name__, repr(info.exc_value),
          repr(info.err_msg), repr(info.object), info.exc_traceback is not None)


sys.unraisablehook = hook
for which in range(4):
    show(f"unraisable {which}", lambda w=which: m.unraisable(w, "the object"))
sys.unraisablehook = sys.__unraisablehook__


def make_exc():
    try:
        try:
            {}["missing"]
        except KeyError as inner:
            raise ValueError("outer value") from inner
    except ValueError as error:
        error.add_note("a note")
        return error


for which in range(6):
    captured = io.StringIO()
    saved = sys.stderr
    sys.stderr = captured
    for name in ("last_exc", "last_type", "last_value", "last_traceback"):
        if hasattr(sys, name):
            delattr(sys, name)
    try:
        result = m.print_forms(which, make_exc())
    finally:
        sys.stderr = saved
    print(f"print_forms {which} -> {result}",
          [name for name in ("last_exc", "last_type", "last_value", "last_traceback") if hasattr(sys, name)])
    print(clean(captured.getvalue()), end="")


def failing():
    raise RuntimeError("from callable")


try:
    m.traceback_here(failing)
except RuntimeError as error:
    saved_tb = error.__traceback__
    tb = saved_tb
    entries = []
    while tb is not None:
        entries.append((tb.tb_frame.f_code.co_name, tb.tb_lineno))
        tb = tb.tb_next
    print("traceback_here entries:", entries)
    out = io.StringIO()
    show("traceback_print", lambda: m.traceback_print(error.__traceback__, out))
    print(clean(out.getvalue()), end="")
show("traceback_print None", lambda: m.traceback_print(None, io.StringIO()))
show("traceback_print bad", lambda: m.traceback_print(5, io.StringIO()))
show("traceback_print bad file", lambda: m.traceback_print(saved_tb, 5))

for which in range(6):
    show(f"signals {which}", lambda w=which: m.signals(w))

for which in range(3):
    show(f"chain1 {which}", lambda w=which: m.chain1(w))

v1, v2, t1 = ValueError(1), ValueError(2), TypeError(3)
try:
    raise ExceptionGroup("eg", [v1, v2, t1])
except ExceptionGroup as caught_group:
    orig = caught_group
try:
    raise KeyError("new")
except KeyError as caught_key:
    new_key = caught_key
show("prep empty", lambda: m.prep_reraise(orig, []))
show("prep none", lambda: m.prep_reraise(orig, [None, None]))
show("prep subset", lambda: m.prep_reraise(orig, [orig.split(ValueError)[0]]))
show("prep raised new", lambda: m.prep_reraise(orig, [new_key]))
show("prep unraised orig", lambda: m.prep_reraise(ExceptionGroup("x", [v1]), [None]))
show("prep mixed", lambda: m.prep_reraise(orig, [orig.split(TypeError)[0], new_key]))
show("prep not group", lambda: m.prep_reraise(new_key, [new_key]))
show("prep not group other", lambda: m.prep_reraise(new_key, [None]))
show("prep bad list", lambda: m.prep_reraise(orig, (1,)))

registry = {}
cases = [
    (0, UserWarning, None), (1, UserWarning, None), (2, DeprecationWarning, [1]),
    (3, RuntimeWarning, None), (4, UserWarning, registry), (5, FutureWarning, None),
    (6, SyntaxWarning, None), (7, ResourceWarning, "the source"), (8, None, None),
    (9, UserWarning, None),
]
with warnings.catch_warnings(record=True) as caught:
    warnings.simplefilter("always")
    for which, category, extra in cases:
        show(f"warn {which}", lambda w=which, c=category, e=extra: m.warn_forms(w, c, e))
for w in caught:
    print(" ", w.category.__name__, repr(str(w.message)), os.path.basename(w.filename), w.lineno,
          repr(w.source))
print("registry keys:", sorted(map(repr, registry)))
with warnings.catch_warnings():
    warnings.simplefilter("error")
    for which, category, extra in cases[:4]:
        show(f"warn error {which}", lambda w=which, c=category, e=extra: m.warn_forms(w, c, e))
read_end, write_end = os.pipe()
os.set_blocking(write_end, False)
show("wakeup_fd set", lambda: m.wakeup_fd(write_end))
show("wakeup_fd reset", lambda: m.wakeup_fd(-1)[0] == write_end)
show("wakeup_fd none", lambda: m.wakeup_fd(-1))
os.close(read_end)
os.close(write_end)
