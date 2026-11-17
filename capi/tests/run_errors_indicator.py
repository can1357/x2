import sys

sys.path.insert(0, sys.argv[1])
import errors_indicator as m


def show(label, thunk):
    try:
        print(label, "->", repr(thunk()).replace(__file__.rsplit("/", 1)[0] + "/", ""))
    except BaseException as error:
        print(label, "!!", type(error).__name__, repr(str(error)), error.args)


class MyError(Exception):
    pass


class Weird(Exception):
    def __init__(self, *args):
        super().__init__("weird", *args)


inst = ValueError("given instance")
for label, type_, value in [
    ("class+str", ValueError, "msg"),
    ("class+tuple", ValueError, (1, 2)),
    ("class+empty tuple", KeyError, ()),
    ("class+None", RuntimeError, None),
    ("class+NULL", RuntimeError, ...),
    ("class+own instance", ValueError, inst),
    ("superclass+instance", Exception, inst),
    ("subclass+base instance", MyError, Exception("base")),
    ("unrelated instance", TypeError, inst),
    ("user class tuple", Weird, ("a", "b")),
    ("KeyError tuple", KeyError, ("k",)),
    ("OSError errno tuple", OSError, (2, "nf")),
    ("StopIteration tuple", StopIteration, (5,)),
    ("not a class", 5, "x"),
    ("not an exception class", int, "x"),
]:
    show(f"set_object {label}", lambda t=type_, v=value: m.set_object(t, v))
show("set_none_string ValueError", lambda: m.set_none_string(ValueError))
show("set_none_string MyError", lambda: m.set_none_string(MyError))
show("occurred builtin", lambda: m.occurred_identity(IndexError))
show("occurred user", lambda: m.occurred_identity(MyError))
show("fetch_forms", m.fetch_forms)
for label, type_, value in [
    ("lazy str", ValueError, "s"),
    ("lazy NULL", ValueError, ...),
    ("lazy tuple", OSError, (13, "denied", "f")),
    ("instance", ValueError, ValueError("i")),
    ("subclass instance for base", LookupError, KeyError("k")),
    ("base instance for subclass", KeyError, LookupError("l")),
    ("failing constructor", Weird, ("x",)),
]:
    show(f"normalize {label}", lambda t=type_, v=value: m.normalize_forms(t, v))
show("raised_roundtrip", lambda: m.raised_roundtrip(lambda: 1 / 0))
show("raised_roundtrip ok", lambda: m.raised_roundtrip(lambda: "fine"))
show("handled outside", lambda: m.handled(None))
try:
    raise KeyError("handled one")
except KeyError:
    show("handled inside", lambda: m.handled(None))
    print("after restore:", repr(sys.exception()))
    show("handled replace", lambda: m.handled(TypeError("replacement")))
    print("after replace:", repr(sys.exception()))
    show("clear_handled", m.clear_handled)
    print("after clear:", repr(sys.exception()))
for label, given, exc in [
    ("class class", KeyError, LookupError),
    ("class other", KeyError, ValueError),
    ("instance class", KeyError("k"), LookupError),
    ("class tuple", KeyError, (ValueError, (TypeError, LookupError))),
    ("class empty tuple", KeyError, ()),
    ("NULL given", ..., KeyError),
    ("NULL exc", KeyError, ...),
    ("non-exception given", 5, int),
    ("int int", int, int),
    ("class instance exc", KeyError, KeyError("k")),
    ("user", MyError, Exception),
]:
    show(f"given {label}", lambda g=given, e=exc: m.given_matches(g, e))
show("pending matches", lambda: m.pending_matches(KeyError, (ValueError, LookupError)))
show("pending no match", lambda: m.pending_matches(KeyError, TypeError))
for i in range(6):
    show(f"canned {i}", lambda i=i: m.canned(i))
for cls in (TypeError, MyError, OSError, m.__class__, ImportCycleError):
    show(f"class_name {cls.__name__}", lambda c=cls: m.class_name(c))
show("format_forms", lambda: m.format_forms("\u20ac"))


class Failing(Exception):
    def __init__(self, *args):
        raise RuntimeError("constructor failed")


class NotAnException(Exception):
    def __new__(cls, *args):
        return 42


show("set_object failing constructor", lambda: m.set_object(Failing, ("x", 1)))
show("set_object failing constructor str", lambda: m.set_object(Failing, "y"))
show("set_object new returns int", lambda: m.set_object(NotAnException, "z"))
show("normalize failing constructor", lambda: m.normalize_forms(Failing, "n"))
try:
    m.set_object(Failing, ("x", 1))
except BaseException as error:
    print("raised:", type(error).__name__, getattr(error, "__notes__", None))
