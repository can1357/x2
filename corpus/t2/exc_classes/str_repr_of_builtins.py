# tier: 2
# features: exceptions, repr
# expect: stdout
cases = [KeyError("k"), KeyError(), KeyError(1, 2), StopIteration(5), SystemExit(3),
         UnicodeDecodeError("utf-8", b"\xff", 0, 1, "invalid start byte"),
         SyntaxError("msg", ("f.py", 1, 2, "x y")), AttributeError("a", name="n", obj=None),
         ImportError("i", name="mod", path="p"), NameError("n", name="v")]
for e in cases:
    print(type(e).__name__, "|", str(e), "|", repr(e))
print(StopIteration(5).value, SystemExit(3).code, SystemExit().code)
print(ImportError("i", name="mod").name, NameError("n", name="v").name)
try:
    ImportError("x", bad=1)
except TypeError as error:
    print("TypeError:", error)
