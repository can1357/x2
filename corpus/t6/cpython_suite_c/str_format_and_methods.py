# tier: 6
# features: str_methods, cpython_suite
# expect: stdout
# %-format TypeErrors name the argument's fully qualified type (%T); str.maketrans takes a
# frozendict; __getnewargs__ returns a copy (test_str).
import types

mod = types.ModuleType("pkg.mod")
exec("class PseudoFloat:\n    def __float__(self): return 3.5\n", mod.__dict__)
pseudo = mod.PseudoFloat()
for template, value in [("%x", pseudo), ("%x", 3.14), ("%d", "a"), ("%c", pseudo),
                        ("%*d", ("a", 1)), ("%(a)s", 1), ("%f", "x"), ("%X", object())]:
    try:
        print(repr(template % value))
    except TypeError as error:
        print(template, "->", error)
try:
    b"%b" % pseudo
except TypeError as error:
    print("%b ->", error)
table = str.maketrans(frozendict({"s": "S", "T": "t"}))
print(sorted(table.items()), "sTan".translate(table))
for text in ("abc", "", "x", "\u20ac" * 3):
    copy = text.__getnewargs__()[0]
    print(repr(copy), copy == text, copy is not text, type(copy).__name__)
