# tier: 2
# features: py315, frozendict, exec
# expect: stdout
# exec/eval with frozendict globals run read-only (CPython 3.15, ADR 0045): module-level
# stores fail through the frozendict locals, `global` stores and deletes raise TypeError,
# a failing `del` is a NameError, and globals() is the frozendict itself.
import builtins

fd = frozendict({"__builtins__": builtins, "x": 1})
programs = [
    "print(x)",
    "y = 2",
    "del x",
    "del nosuch",
    "x += 1",
    "global q\nq = 1",
    "global x\nx = 2",
    "global q\ndel q",
    "global x\ndel x",
    "import os",
    "class C: pass",
    "def f(): pass",
    "globals()['z'] = 1",
    "print(type(globals()).__name__)",
    "print((lambda: x + 1)())",
    "print([x * k for k in range(3)])",
    "type T = int",
]
for program in programs:
    try:
        exec(program, fd)
        print("ok", repr(program))
    except Exception as error:
        print(type(error).__name__, error, "|", repr(program))
print(eval("globals()", fd) is fd, eval("x + 1", fd), dict(fd) == {"__builtins__": builtins, "x": 1})
try:
    exec("pass", frozendict(x=1))
except TypeError as error:
    print("TypeError", error)


class Picky(dict):
    def __delitem__(self, key):
        raise ValueError("boom")


try:
    exec("del x", {}, Picky(x=1))
except Exception as error:
    print(type(error).__name__, error, error.__context__)
