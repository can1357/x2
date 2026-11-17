# tier: 2
# features: py315, code
# expect: stdout
# co_code as an identity token: equal for code that runs the same way, accepted back by
# code.replace and types.CodeType (hypothesis's lambda keys and identity checks).
import types

FIELDS = ["co_argcount", "co_posonlyargcount", "co_kwonlyargcount", "co_nlocals",
          "co_stacksize", "co_flags", "co_code", "co_consts", "co_names", "co_varnames",
          "co_filename", "co_name", "co_qualname", "co_firstlineno", "co_linetable",
          "co_exceptiontable", "co_freevars", "co_cellvars"]

ident_a = eval(compile("lambda x: x", "a.py", "eval"))
ident_b = eval(compile("lambda y: y", "b.py", "eval"))
plus_one = eval(compile("lambda y: y + 1", "c.py", "eval"))
print(type(ident_a.__code__.co_code).__name__, len(ident_a.__code__.co_code) % 2)
print(ident_a.__code__.co_code == ident_b.__code__.co_code)
print(ident_a.__code__.co_code == plus_one.__code__.co_code)


def is_identity_function(f):
    code = f.__code__
    if code.co_argcount != 1 or code.co_kwonlyargcount > 0:
        return False
    return code.co_code == (lambda x: x).__code__.co_code


print([is_identity_function(f) for f in (ident_a, ident_b, plus_one, lambda q: q * 2)])


def scale(a, b=3, *, c=4):
    total = a * b
    try:
        total += c
    except TypeError:
        total = None
    return total


c = scale.__code__
same = c.replace(co_code=c.co_code, co_consts=c.co_consts)
print(types.FunctionType(same, globals(), "scale", (3,), None)(2, c=1))
moved = c.replace(co_filename="elsewhere.py", co_firstlineno=500, co_name="moved")
print(moved.co_filename, moved.co_firstlineno, moved.co_name, moved.co_code == c.co_code)

built = types.CodeType(*[getattr(c, name) for name in FIELDS])
print(built.co_name, built.co_varnames, built.co_code == c.co_code)
fn = types.FunctionType(built, globals(), "built", (3,), None)
fn.__kwdefaults__ = {"c": 4}
print(fn(5), fn("x", c=1), fn(2, 2, c=0))

renamed = types.CodeType(*[
    {"co_name": "renamed", "co_qualname": "renamed", "co_firstlineno": 77}.get(name, getattr(c, name))
    for name in FIELDS
])
print(renamed.co_name, renamed.co_firstlineno, renamed.co_filename == c.co_filename)
