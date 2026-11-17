# tier: 2
# features: dunders, format, repr
# expect: stdout
class P:
    def __repr__(self):
        return "P-repr"
    def __str__(self):
        return "P-str"
    def __format__(self, spec):
        return f"P-format[{spec}]"

p = P()
print(p, repr(p), str(p), f"{p}", f"{p!r}", f"{p!s}", f"{p:>5}", format(p, "x"))
print("%s %r" % (p, p), "{} {!r} {:q}".format(p, p, p))
class OnlyRepr:
    def __repr__(self):
        return "only-repr"
print(OnlyRepr(), str(OnlyRepr()), f"{OnlyRepr()}")
class BadStr:
    def __str__(self):
        return 5
try:
    str(BadStr())
except TypeError as error:
    print("TypeError:", error)
try:
    format(OnlyRepr(), "x")
except TypeError as error:
    print("TypeError:", error)
