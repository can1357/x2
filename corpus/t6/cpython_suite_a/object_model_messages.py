# tier: 6
# features: descriptors, functions, type, compile
# expect: stdout
# Messages from test_descr/test_funcattrs/test_code_module: ternary slot
# wrappers, undeletable function __dict__, deleting special type attributes,
# and the parser's MemoryError keeping its message.
def f():
    pass


class X:
    pass


CASES = [
    lambda: int().__pow__(),
    lambda: int().__pow__(1, 2, 3),
    lambda: (2.0).__rpow__(),
    lambda: (lambda: 0).__get__(),
    lambda: exec("del f.__dict__"),
    lambda: exec("del X.__doc__"),
    lambda: exec("del X.__bases__"),
    lambda: exec("del int.__doc__"),
    lambda: compile("-" * 100_000 + "1", "<s>", "eval"),
    lambda: compile("-" * 100_000 + "1", "<s>", "single"),
]
for case in CASES:
    try:
        case()
    except (TypeError, MemoryError) as error:
        print(type(error).__name__, error)
f.__dict__ = {"a": 1}
print(f.a)
