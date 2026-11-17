import sys

sys.path.insert(0, sys.argv[1])
import w4_slots as m

Num = m.Num


def show(label, thunk):
    try:
        result = thunk()
        print(label, "->", repr(result))
    except BaseException as error:
        print(label, "!!", type(error).__name__ + ":", error)


print("== forward wrappers")
for name, value in vars(Num).items():
    if type(value).__name__ == "wrapper_descriptor":
        print(" ", name, value.__text_signature__, "|", value.__doc__)
n = Num(3)
show("repr", lambda: repr(n))
show("hash", lambda: hash(n))
show("n + 1", lambda: n + 1)
show("1 + n", lambda: 1 + n)
show("n - n", lambda: n - n)
show("Num.__radd__(n, 2)", lambda: Num.__radd__(n, 2))
show("Num.__add__(n)", lambda: Num.__add__(n))
show("Num.__add__(n, 1, 2)", lambda: Num.__add__(n, 1, 2))
show("Num.__add__(n, x=1)", lambda: Num.__add__(n, x=1))
show("Num.__add__(1, 2)", lambda: Num.__add__(1, 2))
show("pow(n, 2)", lambda: pow(n, 2))
show("pow(n, 2, 5)", lambda: pow(n, 2, 5))
show("pow(2, n)", lambda: pow(2, n))
show("Num.__pow__(n)", lambda: Num.__pow__(n))
show("Num.__rpow__(n, 2, 3)", lambda: Num.__rpow__(n, 2, 3))
show("n < 1", lambda: n < 1)
show("n >= 1", lambda: n >= 1)
show("Num.__eq__(n, 4)", lambda: Num.__eq__(n, 4))
show("len(n)", lambda: len(n))
show("n[2]", lambda: n[2])
show("n[-1]", lambda: n[-1])
show("Num.__getitem__(n, -6)", lambda: Num.__getitem__(n, -6))
show("n[7]", lambda: n[7])
show("n['x']", lambda: n["x"])
show("n[2**70]", lambda: Num.__getitem__(n, 2**70))


def store():
    n["k"] = 1
    first = n.recorded
    del n["k"]
    return first, n.recorded


show("setitem/delitem", store)
show("Num.__setitem__(n, 1)", lambda: Num.__setitem__(n, 1))
show("Num.__get__(n, 1)", lambda: Num.__get__(n, 1))
show("Num.__get__(n, None, int)", lambda: Num.__get__(n, None, int))
show("Num.__get__(n, None)", lambda: Num.__get__(n, None))
show("Num.__get__(n)", lambda: Num.__get__(n))
show("n(1, k=2)", lambda: n(1, k=2))
show("n()", lambda: n())
show("Num.__init__(n, 5)", lambda: (Num.__init__(n, 5), repr(n)))
show("Num.__init__(n, 'x')", lambda: Num.__init__(n, "x"))
show("list(Num(3))", lambda: list(Num(3)))
show("next(Num(0))", lambda: next(Num(0)))
show("Num.__neg__(n)", lambda: Num.__neg__(n))
show("Num.__neg__(n, 1)", lambda: Num.__neg__(n, 1))
show("Num.__new__(Num) type", lambda: type(Num.__new__(Num)).__name__)
show("Num.__new__(int)", lambda: Num.__new__(int))


class Sub(Num):
    def __add__(self, other):
        return ("Sub.add", other)


s = Sub(2)
show("s + 1", lambda: s + 1)
show("n + s", lambda: n + s)
show("s - 1", lambda: s - 1)
show("vars(Sub)", lambda: sorted(k for k in vars(Sub) if k.startswith("__a")))

print("== reverse slots")


class Py:
    def __init__(self, v):
        self.v = v

    def __repr__(self):
        return f"Py({self.v})"

    def __add__(self, other):
        return ("Py.add", other)

    def __radd__(self, other):
        return ("Py.radd", other)

    def __eq__(self, other):
        return ("Py.eq", other)

    __hash__ = None

    def __getitem__(self, key):
        return ("Py.getitem", key)

    def __len__(self):
        return 4

    def __call__(self, *args, **kwargs):
        return ("Py.call", args, kwargs)

    def __getattr__(self, name):
        return ("Py.getattr", name)


class PySub(Py):
    def __radd__(self, other):
        return ("PySub.radd", other)


class It:
    def __init__(self):
        self.n = 2

    def __iter__(self):
        return self

    def __next__(self):
        if self.n == 0:
            raise StopIteration
        self.n -= 1
        return self.n


class Desc:
    def __get__(self, instance, owner):
        return ("Desc.get", instance, owner)


class Hashy:
    def __hash__(self):
        return 2**100

    def __bool__(self):
        return 7


class Plain:
    pass


p = Py(1)
for label, obj in [("int", 1), ("float", 1.5), ("str", "s"), ("bytes", b"b"),
                   ("bytearray", bytearray(b"x")), ("list", [1]), ("tuple", (1,)),
                   ("dict", {}), ("set", set()), ("range", range(2)), ("Py", p),
                   ("It", It()), ("Desc", Desc()), ("Plain", Plain()), ("Num", n),
                   ("Sub", s)]:
    print(" ", label.ljust(10), m.slot_mask(obj))
show("nb_add(Py, 1)", lambda: m.call_nb_add(p, 1))
show("nb_add(1, Py)", lambda: m.call_nb_add(1, p))
show("nb_add(Py, PySub)", lambda: m.call_nb_add(p, PySub(2)))
show("nb_add(1, 2)", lambda: m.call_nb_add(1, 2))
show("nb_add(1, 2.5)", lambda: m.call_nb_add(1, 2.5))
show("nb_add([1], [2])", lambda: m.call_nb_add([1], [2]))
show("nb_add(Num, 1)", lambda: m.call_nb_add(n, 1))
show("nb_power(2, 10, None)", lambda: m.call_nb_power(2, 10, None))
show("nb_power(2, 10, 7)", lambda: m.call_nb_power(2, 10, 7))
show("richcompare(Py, 1, EQ)", lambda: m.call_richcompare(p, 1, 2))
show("richcompare(Py, 1, LT)", lambda: m.call_richcompare(p, 1, 0))
show("richcompare(1, 2, LT)", lambda: m.call_richcompare(1, 2, 0))
show("richcompare(1, 'a', LT)", lambda: m.call_richcompare(1, "a", 0))
show("hash(Py)", lambda: m.call_hash(p))
show("hash(Hashy)", lambda: m.call_hash(Hashy()) == hash(Hashy()))
show("hash('s')", lambda: m.call_hash("s") == hash("s"))
show("hash(-1)", lambda: m.call_hash(-1))
show("repr(Py)", lambda: m.call_repr(p))
show("repr(Plain) prefix", lambda: m.call_repr(Plain())[:22])
show("sq_item(Py, 3)", lambda: m.call_sq_item(p, 3))
show("sq_item([5, 6], 1)", lambda: m.call_sq_item([5, 6], 1))
show("sq_item([5, 6], 9)", lambda: m.call_sq_item([5, 6], 9))
show("sq_item({}, 0)", lambda: m.call_sq_item({}, 0))
show("sq_length(Py)", lambda: m.call_sq_length(p))
show("sq_length('abc')", lambda: m.call_sq_length("abc"))
show("mp_subscript(Py, 'k')", lambda: m.call_mp_subscript(p, "k"))
show("mp_subscript({1: 2}, 1)", lambda: m.call_mp_subscript({1: 2}, 1))
show("mp_subscript({}, 1)", lambda: m.call_mp_subscript({}, 1))


def mp_ass():
    d = {}
    m.call_mp_ass(d, "a", 1)
    m.call_mp_ass(d, "b", 2)
    m.call_mp_ass(d, "a")
    return d


show("mp_ass(dict)", mp_ass)
show("mp_ass(Py)", lambda: m.call_mp_ass(p, 1, 2))
it = It()
show("iternext(It) 1", lambda: m.call_iternext(it))
show("iternext(It) 2", lambda: m.call_iternext(it))
show("iternext(It) 3", lambda: m.call_iternext(it))
li = iter([7])
show("iternext(list_iterator) 1", lambda: m.call_iternext(li))
show("iternext(list_iterator) 2", lambda: m.call_iternext(li))
show("iternext(Plain)", lambda: m.call_iternext(Plain()))
show("tp_call(Py)", lambda: m.call_tp_call(p, (1, 2), {"k": 3}))
show("tp_call(len)", lambda: m.call_tp_call(len, ("abc",)))
show("tp_call(Num)", lambda: m.call_tp_call(n, (1,)))
show("getattro(Py, 'v')", lambda: m.call_getattro(p, "v"))
show("getattro(Py, 'zz')", lambda: m.call_getattro(p, "zz"))
show("getattro(1, 'real')", lambda: m.call_getattro(1, "real"))
show("getattro(1, 'zz')", lambda: m.call_getattro(1, "zz"))


def setattro():
    obj = Plain()
    m.call_setattro(obj, "a", 1)
    first = vars(obj).copy()
    m.call_setattro(obj, "a")
    return first, vars(obj)


show("setattro(Plain)", setattro)
show("setattro(1, 'x', 2)", lambda: m.call_setattro(1, "x", 2))
show("nb_bool(Hashy)", lambda: m.call_nb_bool(Hashy()))
show("nb_bool(0)", lambda: m.call_nb_bool(0))
show("nb_bool([])", lambda: m.call_nb_bool([]))
show("descr_get(Desc, 1, int)", lambda: m.call_descr_get(Desc(), 1, int))
show("descr_get(Desc, None, int)", lambda: m.call_descr_get(Desc(), None, int))

print("== explicit builtin slots")


class F(float):
    def __lt__(self, other):
        return "F.lt"

    def __sub__(self, other):
        return "F.sub"


class I(int):
    def __add__(self, other):
        return "I.add"


show("float.tp_richcompare(F(1), 2.0, LT)", lambda: m.float_richcompare(F(1), 2.0, 0))
show("float.tp_richcompare(1.0, 2.0, GE)", lambda: m.float_richcompare(1.0, 2.0, 5))
show("float.tp_richcompare(1, 2.0, LT)", lambda: m.float_richcompare(1, 2.0, 0))
show("long.nb_add(I(1), 2)", lambda: m.long_add(I(1), 2))
show("long.nb_add(1.5, 2)", lambda: m.long_add(1.5, 2))
show("long.nb_add(1, 2**70)", lambda: m.long_add(1, 2**70))
show("float.nb_subtract(F(5), 2)", lambda: m.float_sub(F(5), 2))
show("float.nb_subtract(1, 2.5)", lambda: m.float_sub(1, 2.5))
show("list.sq_item([1, 2], -1)", lambda: m.list_item([1, 2], -1))
show("list.sq_item([1, 2], 1)", lambda: m.list_item([1, 2], 1))
show("object.tp_new(Plain)", lambda: type(m.object_new(Plain)).__name__)
show("same_slots(F, float)", lambda: m.same_slots(F, float))
show("same_slots(I, int)", lambda: m.same_slots(I, int))
show("same_slots(bool, int)", lambda: m.same_slots(bool, int))
show("same_slots(Plain, object)", lambda: m.same_slots(Plain, object))
for t in (object, int, type, Plain, Py, Num):
    show(f"generic_attr({t.__name__})", lambda t=t: m.generic_attr(t))
