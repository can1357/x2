import re
import sys

sys.path.insert(0, sys.argv[1])
import callables as m


def clean(text):
    return re.sub(r"0x[0-9a-f]+", "0x?", text)


def show(label, thunk):
    try:
        print(label, "->", clean(repr(thunk())))
    except Exception as error:
        print(label, "!!", type(error).__name__, clean(str(error)))
        cause = error.__cause__
        if cause is not None:
            print("   cause:", type(cause).__name__, clean(str(cause)))


# module functions: every convention and its argument errors
show("noargs", lambda: m.noargs())
show("noargs(1)", lambda: m.noargs(1))
show("noargs(k=1)", lambda: m.noargs(k=1))
show("o()", lambda: m.o())
show("o(1, 2)", lambda: m.o(1, 2))
show("o(k=1)", lambda: m.o(k=1))
show("varargs(k=1)", lambda: m.varargs(k=1))
show("varargs_kw(1, a=2)", lambda: m.varargs_kw(1, a=2))
show("varargs_kw()", lambda: m.varargs_kw())
show("fast(k=1)", lambda: m.fast(k=1))
show("fast(1, 2)", lambda: m.fast(1, 2))
show("fast_kw(1, b=2)", lambda: m.fast_kw(1, b=2))
show("null()", lambda: m.null())
show("result_and_error()", lambda: m.result_and_error())
show("raise_key(5)", lambda: m.raise_key(5))

# type methods
t = m.Thing(7)
show("t.noargs()", lambda: t.noargs())
show("t.noargs(1)", lambda: t.noargs(1))
show("Thing.noargs(t, 1)", lambda: m.Thing.noargs(t, 1))
show("Thing.noargs()", lambda: m.Thing.noargs())
show("Thing.noargs(1)", lambda: m.Thing.noargs(1))
bound = t.noargs
show("bound(1)", lambda: bound(1))
show("t.noargs(k=1)", lambda: t.noargs(k=1))
show("bound(k=1)", lambda: bound(k=1))
show("t.o()", lambda: t.o())
show("t.o(1, 2)", lambda: t.o(1, 2))
show("t.o(2)", lambda: t.o(2))
show("t.varargs(1, k=2)", lambda: t.varargs(1, k=2))
show("t.varargs(1, 2)", lambda: t.varargs(1, 2))
show("t.varargs_kw(1, k=2)", lambda: t.varargs_kw(1, k=2))
show("t.fast(1, k=2)", lambda: t.fast(1, k=2))
show("t.fast_kw(1, k=2)", lambda: t.fast_kw(1, k=2))
show("t.defining(1, 2)", lambda: t.defining(1, 2))
show("Thing.cm(1)", lambda: m.Thing.cm(1))
show("t.cm(k=1)", lambda: t.cm(k=1))
show("Thing.sm(1, 2)", lambda: m.Thing.sm(1, 2))
show("t.null()", lambda: t.null())
show("Thing.cm_null()", lambda: m.Thing.cm_null())


class Sub(m.Thing):
    pass


s = Sub(3)
show("s.noargs(1)", lambda: s.noargs(1))
show("s.defining()", lambda: s.defining())
show("Sub.cm()", lambda: Sub.cm())
print(type(m.Thing.__dict__["noargs"]).__name__, type(m.Thing.__dict__["cm"]).__name__,
      type(m.Thing.__dict__["sm"]).__name__)
print(m.Thing.noargs.__doc__, m.Thing.noargs.__text_signature__, m.Thing.cm.__doc__,
      m.Thing.__dict__["sm"].__doc__)
print(m.Thing.noargs.__qualname__, t.noargs.__qualname__, m.Thing.cm.__qualname__)
print(clean(repr(m.Thing.__dict__["noargs"])), clean(repr(t.noargs)), clean(repr(m.noargs)))
print(m.noargs.__module__, m.noargs.__self__ is m, t.noargs.__self__ is t, m.Thing.cm.__self__)

# constructors and accessors
show("new_bad_flags", lambda: m.new_bad_flags())
show("descr_bad_flags", lambda: m.descr_bad_flags())
plain = m.new_plain(None)
show("plain()", lambda: plain())
print(plain.__name__, plain.__doc__, plain.__text_signature__, plain.__self__, plain.__module__,
      clean(repr(plain)))
bound_plain = m.new_plain(t)
show("bound_plain()", lambda: bound_plain())
print(bound_plain.__qualname__, clean(repr(bound_plain)))
show("cmethod_no_flag", lambda: m.cmethod_no_flag(m.Thing))
show("cmethod_no_class", lambda: m.cmethod_no_class())
cm = m.cmethod(m.Thing)
show("cmethod()", lambda: cm(1, 2))
show("info(noargs)", lambda: m.info(m.noargs)[0:1] + (m.info(m.noargs)[1] is m,) + m.info(m.noargs)[2:])
show("info(plain)", lambda: m.info(plain))
show("info(bound_plain)", lambda: m.info(bound_plain)[1] is t)
show("info(cm)", lambda: m.info(cm)[0:1] + (m.info(cm)[1] is m,) + m.info(cm)[2:])
show("info(1)", lambda: m.info(1))
show("get_function_bad(1)", lambda: m.get_function_bad(1))
show("get_self_bad(1)", lambda: m.get_self_bad(1))
show("Thing.sm self", lambda: m.Thing.sm())

# calling from C


def py(*args, **kwargs):
    return ("py", args, kwargs)


class Meth:
    def run(self, *args, **kwargs):
        return ("run", type(self).__name__, args, kwargs)

    @classmethod
    def crun(cls, *args):
        return ("crun", cls.__name__, args)

    @staticmethod
    def srun(*args):
        return ("srun", args)


show("call", lambda: m.call(py, (1, 2), {"a": 3}))
show("call no kwargs", lambda: m.call(py, (1,)))
show("call bad kw", lambda: m.call(py, (), {1: 2}))
show("call not callable", lambda: m.call(5, ()))
show("call module", lambda: m.call(re, ()))
show("call_object None", lambda: m.call_object(py, None))
show("call_object list", lambda: m.call_object(py, [1]))
show("call_object tuple", lambda: m.call_object(py, (1, 2)))
show("call_no_args", lambda: m.call_no_args(py))
show("call_one_arg", lambda: m.call_one_arg(py, 9))
show("vectorcall", lambda: m.vectorcall(py, (1, 2), ("a", "b"), (3, 4), True))
show("vectorcall no flag", lambda: m.vectorcall(py, (1,), None, (), False))
show("vectorcall C fast_kw", lambda: m.vectorcall(m.fast_kw, (1,), ("x",), (2,), True))
show("vectorcall C varargs_kw", lambda: m.vectorcall(m.varargs_kw, (1,), ("x",), (2,), False))
show("vectorcall method", lambda: m.vectorcall(t.o, (5,), None, (), True))
show("vectorcall type", lambda: m.vectorcall(m.Thing, (4,), None, (), True).noargs())
show("vectorcall int", lambda: m.vectorcall(int, ("12",), ("base",), (16,), True))
show("vectorcall_dict", lambda: m.vectorcall_dict(py, (1,), {"k": 2}))
show("vectorcall_dict None", lambda: m.vectorcall_dict(py, (1,), None))
show("vectorcall_dict bad", lambda: m.vectorcall_dict(py, (), {3: 4}))
show("vectorcall_method", lambda: m.vectorcall_method("run", (Meth(), 1), ("k",), (2,)))
show("vectorcall_method cls", lambda: m.vectorcall_method("crun", (Meth(), 1), None, ()))
show("vectorcall_method static", lambda: m.vectorcall_method("srun", (Meth(), 1), None, ()))
show("vectorcall_method missing", lambda: m.vectorcall_method("nope", (Meth(),), None, ()))
show("vectorcall_method C", lambda: m.vectorcall_method("o", (t, 3), None, ()))
show("vectorcall_method str", lambda: m.vectorcall_method("upper", ("abc",), None, ()))
show("method_no_args", lambda: m.method_no_args([3, 1, 2], "copy"))
show("vectorcall_call py", lambda: m.vectorcall_call(py, (1,), {"z": 0}))
show("vectorcall_call C", lambda: m.vectorcall_call(m.fast_kw, (1,), {"z": 0}))
show("vectorcall_call Thing", lambda: m.vectorcall_call(t, (), None))
show("vectorcall_call int", lambda: m.vectorcall_call(5, (), None))
show("has_vectorcall", lambda: [m.has_vectorcall(x) for x in (py, m.fast, len, 5, Meth().run)])
show("callable", lambda: [m.callable(x) for x in (py, m.fast, len, 5, Meth, Meth(), t.o)])
show("nargs", lambda: m.nargs())
show("C raises through call", lambda: m.call(m.raise_key, ("k",)))

# method-like objects
mo = m.method_new(py, 1)
show("method_new", lambda: (type(mo).__name__, mo(2)))
show("method_new NULL", lambda: m.method_new(py, None))
show("method_parts", lambda: m.method_parts(mo))
show("method_parts bad", lambda: m.method_parts(py))
sm = m.staticmethod(py)
cl = m.classmethod(py)
show("staticmethod", lambda: (type(sm).__name__, sm.__func__ is py))
show("classmethod", lambda: (type(cl).__name__, cl.__func__ is py))


class Holder:
    s = m.staticmethod(py)
    c = m.classmethod(py)
    i = m.instancemethod(py)


h = Holder()
show("Holder.s", lambda: h.s(1))
show("Holder.c", lambda: h.c(1)[1][0].__name__)
show("Holder.i", lambda: h.i(1)[1][0] is h)
show("Holder.i class", lambda: Holder.i(1))
im = Holder.__dict__["i"]
show("instancemethod type", lambda: (type(im).__name__, im.__func__ is py, im(5)))
show("instancemethod_function", lambda: m.instancemethod_function(im) is py)
proxy = m.dictproxy({"a": 1})
show("dictproxy", lambda: (type(proxy).__name__, proxy["a"], len(proxy)))
show("dictproxy bad", lambda: m.dictproxy(5))
show("dictproxy list", lambda: m.dictproxy([1]))

# PyFunction


def target(a, b=2, *, c=3):
    return a + b + c


def outer():
    x = 1

    def inner():
        return x

    return inner


parts = m.function_parts(target)
show("function_parts", lambda: (parts[0] is target.__code__, parts[1] is globals(), parts[2],
                                parts[3], parts[4], parts[5], parts[6]))
show("function_parts closure", lambda: type(m.function_parts(outer())[5][0]).__name__)
show("function_parts bad", lambda: m.function_parts(len))
show("set_defaults", lambda: (m.function_set_defaults(target, (10,)), target(1)))
show("set_defaults None", lambda: (m.function_set_defaults(target, None), target.__defaults__))
show("set_defaults bad", lambda: m.function_set_defaults(target, [1]))
show("set_kwdefaults", lambda: (m.function_set_kwdefaults(target, {"c": 0}), target(1, 1)))
show("set_kwdefaults bad", lambda: m.function_set_kwdefaults(target, 3))
made = m.function_new(target.__code__, {"__name__": "fake"})
show("function_new", lambda: (made.__name__, made.__qualname__, made.__module__, made(1, 1, c=1)))
made_q = m.function_new(target.__code__, {}, "Q.target")
show("function_new qualname", lambda: (made_q.__qualname__, made_q.__module__))

# descriptors from C
d = m.descriptors()
print(type(d[0]).__name__, type(d[1]).__name__, d[2], d[3].__name__, d[4], d[5])
show("descr call", lambda: d[0](t))
show("cm descr call", lambda: d[1](m.Thing, 1))
