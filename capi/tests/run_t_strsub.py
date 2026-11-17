import sys

sys.path.insert(0, sys.argv[1])
import t_strsub as m


def show(label, func):
    try:
        value = func()
    except Exception as e:
        print(label, "!!", type(e).__name__, e)
    else:
        print(label, "->", type(value).__name__, repr(value))


for make, arg in ((m.StrSub, "héllo"), (m.BytesSub, b"ab"), (m.FloatSub, 1.25), (m.make_str, "x")):
    show(make.__name__, lambda: (make(arg), isinstance(make(arg), (str, bytes, float)),
                                 make(arg) == arg))
show("float extra", lambda: m.FloatSub(3.0).extra())
show("str upper", lambda: m.StrSub("ab").upper())
show("bytes len", lambda: len(m.BytesSub(b"xyz")))
show("str concat", lambda: m.StrSub("a") + "b")
b = m.alloc_bytes(b"num\x00py")
print(type(b).__name__, repr(b), len(b), b == b"num\x00py", hash(b) == hash(b"num\x00py"))

show("dual mro", lambda: [t.__name__ for t in m.BytesDual.__mro__])
show("dual alloc", lambda: (m.alloc_dual(b"ab\x00c"), m.alloc_dual(b"ab\x00c") == b"ab\x00c",
                            len(m.alloc_dual(b"xyz"))))

show("str dual mro", lambda: [t.__name__ for t in m.StrDual.__mro__])
show("str dual", lambda: (lambda s: (s, type(s).__name__, s == "h\xe9llo", len(s),
                                     hash(s) == hash("h\xe9llo"), s.upper(), s[1:3],
                                     str(s), type(str(s)).__name__))(m.StrDual("h\xe9llo")))
show("str dual from C", lambda: m.make_str_dual("x\u20acy"))


class Py(m.StrSub):
    pass


show("python subclass", lambda: (type(Py("q")).__name__, Py("q") == "q"))
