import sys

sys.path.insert(0, sys.argv[1])
import t_methods as m


def show(label, thunk):
    try:
        print(label, "->", repr(thunk()))
    except Exception as error:
        print(label, "!!", type(error).__name__, error)


show("noargs", lambda: m.noargs())
show("noargs(1)", lambda: m.noargs(1))
show("noargs(k=1)", lambda: m.noargs(k=1))
show("o", lambda: m.o([1, 2]))
show("o()", lambda: m.o())
show("o(1, 2)", lambda: m.o(1, 2))
show("o(x=1)", lambda: m.o(x=1))
show("varargs", lambda: m.varargs(1, "two", 3.0))
show("varargs()", lambda: m.varargs())
show("varargs(k=1)", lambda: m.varargs(k=1))
show("varargs_kw", lambda: m.varargs_kw(1, a=2))
show("varargs_kw()", lambda: m.varargs_kw())
show("fastcall", lambda: m.fastcall(1, 2, 3))
show("fastcall(*range)", lambda: m.fastcall(*range(5)))
show("fastcall(k=1)", lambda: m.fastcall(k=1))
show("fastcall_kw", lambda: m.fastcall_kw(1, b=2, a=3))
show("fastcall_kw(**)", lambda: m.fastcall_kw(**{"z": 1}))
show("self_is_module", lambda: m.self_is_module())
print(m.noargs.__name__, m.noargs.__doc__, m.o.__doc__, m.varargs.__doc__)
print(m.noargs.__module__, type(m.noargs).__name__, m.noargs.__self__ is m)
print(m.__doc__, m.__name__)

w = m.Widget(5)
show("Widget.method", lambda: w.method(1, x=2))
show("Widget.method unbound", lambda: m.Widget.method(w, 3))
show("Widget.cm", lambda: m.Widget.cm(1))
show("instance.cm", lambda: w.cm(2))
show("Widget.sm", lambda: m.Widget.sm(1, 2))
show("instance.sm", lambda: w.sm())
show("tag", lambda: w.tag())
show("tag unbound", lambda: m.Widget.tag(w))
show("tag wrong self", lambda: m.Widget.tag(1))
show("__len__ coexist", lambda: w.__len__())
show("Widget(tag=9).tag", lambda: m.Widget(tag=9).tag())
show("Widget('x')", lambda: m.Widget("x"))
show("Widget(1, 2)", lambda: m.Widget(1, 2))
show("Widget(bad=1)", lambda: m.Widget(bad=1))
print(type(m.Widget.__dict__["method"]).__name__, type(m.Widget.__dict__["cm"]).__name__,
      type(m.Widget.__dict__["sm"]).__name__)
print(m.Widget.__doc__, m.Widget.method.__doc__, m.Widget.__module__, m.Widget.__name__,
      m.Widget.__qualname__)


class Sub(m.Widget):
    def tag(self):
        return ("sub", super().tag())


s = Sub(3)
show("Sub.tag", lambda: s.tag())
show("Sub.method", lambda: s.method())
show("Sub.cm", lambda: Sub.cm())
