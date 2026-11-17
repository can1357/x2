# tier: 2
# features: py315, code, type
# expect: stdout
# types.CodeType with empty bytecode: Cython's code objects (names, file and line carriers).
import types

C = types.CodeType
c = C(2, 0, 1, 4, 0, 3, b"", (None,), ("g",), ("a", "b", "k", "loc"),
      "x.pyx", "fn", "Mod.fn", 42, b"", b"", ("fv",), ("cv",))
for name in ["co_argcount", "co_posonlyargcount", "co_kwonlyargcount", "co_nlocals",
             "co_stacksize", "co_flags", "co_code", "co_consts", "co_names", "co_varnames",
             "co_filename", "co_name", "co_qualname", "co_firstlineno", "co_linetable",
             "co_exceptiontable", "co_freevars", "co_cellvars"]:
    print(name, repr(getattr(c, name)))
print(list(c.co_lines()), list(c.co_positions()))
print(repr(c).split(" at ")[0], repr(c).split(", ")[-1])
r = c.replace(co_name="other", co_firstlineno=7, co_freevars=(), co_cellvars=())
print(r.co_name, r.co_qualname, r.co_firstlineno, r.co_varnames, r.co_freevars)
f = types.FunctionType(r, {})
print(f.__name__, f.__qualname__, f.__code__.co_filename)
n = C(0, 0, 0, 0, 0, 0, b"", (), (), (), "x.pyx", "f", "f", -5, b"", b"")
print(n.co_firstlineno, n.co_varnames, n.co_stacksize)

base = [1, 0, 0, 1, 0, 3, b"", (), (), ("a",), "f.pyx", "n", "n", 1, b"", b""]
def attempt(label, index, value, extra=()):
    args = list(base)
    if index is not None:
        args[index] = value
    try:
        made = C(*args, *extra)
        print(label, "ok", made.co_stacksize, made.co_nlocals)
    except Exception as error:
        print(label, type(error).__name__, error)

attempt("neg argcount", 0, -1)
attempt("posonly>argcount", 1, 2)
attempt("neg kwonly", 2, -1)
attempt("nlocals", 3, 2)
attempt("neg stacksize", 4, -1)
attempt("neg flags", 5, -1)
attempt("str argcount", 0, "x")
attempt("big argcount", 0, 2**40)
attempt("odd code", 6, b"\0")
attempt("consts list", 7, [])
attempt("names int", 8, (1,))
attempt("varnames small", 9, ())
attempt("filename bytes", 10, b"f")
attempt("qualname int", 12, 1)
attempt("lineno str", 13, "1")
attempt("linetable str", 14, "")
attempt("freevars list", None, None, ([],))
attempt("varargs", 5, 3 | 4)
attempt("bool", 0, True)
try:
    c.replace(co_bogus=1)
except TypeError as error:
    print("replace", error)
