import re
import sys
import warnings

sys.path.insert(0, sys.argv[1])
import callables_members as m


def show(label, thunk):
    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always")
        try:
            print(label, "->", re.sub(r"0x[0-9a-f]+", "0x?", repr(thunk())))
        except Exception as error:
            print(label, "!!", type(error).__name__, error)
    for warning in caught:
        print("   warning:", warning.category.__name__, warning.message)


r = m.Rec()
NAMES = ["short", "int", "long", "float", "double", "string", "object", "char", "byte", "ubyte",
         "ushort", "uint", "ulong", "inplace", "bool", "object_ex", "longlong", "ulonglong",
         "ssize", "readonly", "none"]
for name in NAMES:
    show("get " + name, lambda: getattr(r, name))

VALUES = {
    "short": [1, -1, 40000, -40000, 2 ** 70, 1.5, "x"],
    "int": [7, 2 ** 31, -2 ** 31 - 1, 2 ** 63, True],
    "long": [2 ** 63 - 1, 2 ** 63, -2 ** 63],
    "float": [1.25, 3, 1e300, "x"],
    "double": [2.5, 2 ** 1100, None],
    "string": ["y"],
    "object": [[1], None],
    "char": ["z", "zz", "", 5, "\u00e9"],
    "byte": [127, 128, -129, 300],
    "ubyte": [255, 256, -1],
    "ushort": [65535, 65536, -1],
    "uint": [4294967295, 4294967296, -1, -2 ** 40, 2 ** 64, 2.0],
    "ulong": [2 ** 64 - 1, 2 ** 64, -1, -2 ** 63 - 1],
    "inplace": ["q"],
    "bool": [True, 1, None],
    "object_ex": [(1, 2)],
    "longlong": [-2 ** 63, 2 ** 63],
    "ulonglong": [2 ** 64 - 1, 2 ** 64, -5, -2 ** 70],
    "ssize": [2 ** 63 - 1, 2 ** 63, 1.0, "s"],
    "readonly": [1],
    "none": [1],
}


class Index:
    def __index__(self):
        return 9


for name, values in VALUES.items():
    for value in values + [Index()]:
        def assign(name=name, value=value):
            setattr(r, name, value)
            return getattr(r, name)

        show(f"set {name}={value!r}" if not isinstance(value, Index) else f"set {name}=Index()",
             assign)

for name in NAMES:
    show("del " + name, lambda: delattr(r, name))
show("get object_ex after del", lambda: r.object_ex)
show("del object_ex again", lambda: delattr(r, "object_ex"))
show("get object after del", lambda: r.object)

show("value", lambda: r.value)
show("value = 5", lambda: (setattr(r, "value", 5), r.value)[1])
show("value = 'x'", lambda: setattr(r, "value", "x"))
show("del value", lambda: delattr(r, "value"))
show("getonly", lambda: r.getonly)
show("getonly = 1", lambda: setattr(r, "getonly", 1))
show("del getonly", lambda: delattr(r, "getonly"))
show("setonly", lambda: r.setonly)
show("setonly = 3", lambda: (setattr(r, "setonly", 3), r.value)[1])
show("null", lambda: r.null)
def store_null():
    r.null = 1


show("null = 1", store_null)
show("descriptor on wrong object", lambda: m.Rec.__dict__["int"].__get__(5))
show("descriptor set on wrong object", lambda: m.Rec.__dict__["int"].__set__(5, 1))
show("getset on wrong object", lambda: m.Rec.__dict__["value"].__get__(5))
show("getset set on wrong object", lambda: m.Rec.__dict__["value"].__set__(5, 1))
print(type(m.Rec.__dict__["int"]).__name__, type(m.Rec.__dict__["value"]).__name__)
print(repr(m.Rec.__dict__["int"]), repr(m.Rec.__dict__["value"]))
print(m.Rec.short.__doc__, m.Rec.readonly.__doc__, m.Rec.value.__doc__, m.Rec.int.__doc__)
print(m.Rec.int.__qualname__, m.Rec.value.__qualname__, m.Rec.int.__objclass__.__name__)


class SubRec(m.Rec):
    pass


s = SubRec()
show("sub int", lambda: (setattr(s, "int", 3), s.int)[1])
show("sub value", lambda: s.value)

show("get_one int", lambda: m.get_one(r, 1))
show("get_one relative", lambda: m.get_one(r, -1))
show("get_one bad type", lambda: m.get_one(r, -2))
show("set_one int", lambda: (m.set_one(r, 1, 11), r.int)[1])
show("set_one readonly", lambda: m.set_one(r, 19, 1))
show("set_one relative", lambda: m.set_one(r, -1, 1))
show("set_one bad type", lambda: m.set_one(r, -2, 1))
show("new_member_relative", lambda: m.new_member_relative())
d = m.new_descriptors()
print(type(d[0]).__name__, type(d[1]).__name__, d[2], d[3])
show("descr get", lambda: d[0].__get__(r))
show("descr getset get", lambda: d[1].__get__(r))
