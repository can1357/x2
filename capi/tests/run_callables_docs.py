import sys

sys.path.insert(0, sys.argv[1])
import callables_docs as m


def show(label, thunk):
    try:
        print(label, "->", repr(thunk()))
    except Exception as error:
        print(label, "!!", type(error).__name__, error)


D = m.Doc
targets = [
    ("function", lambda: m.plain),
    ("type", lambda: D),
    ("member", lambda: D.__dict__["value"]),
    ("getset", lambda: D.__dict__["plus_one"]),
    ("method", lambda: D.__dict__["method"]),
]
for label, get in targets:
    show(label + " before", lambda: get().__doc__)
    show(label + " add", lambda: m.add_docstring(get(), f"The {label}."))
    show(label + " after", lambda: get().__doc__)
    show(label + " same again", lambda: m.add_docstring(get(), f"The {label}."))
    show(label + " different", lambda: m.add_docstring(get(), "Other."))
    show(label + " after", lambda: get().__doc__)

show("bound method doc", lambda: D().method.__doc__)
show("documented", lambda: D.documented.__doc__)
show("documented different", lambda: m.add_docstring(D.__dict__["documented"], "Other."))
show("not a str", lambda: m.add_docstring(m.plain, 5))


def func():
    """docstring"""


show("python function same", lambda: m.add_docstring(func, func.__doc__))
show("python function different", lambda: m.add_docstring(func, "x"))


def bare():
    pass


show("python function add", lambda: (m.add_docstring(bare, "added"), bare.__doc__))
show("builtin int", lambda: m.add_docstring(1, "x"))
