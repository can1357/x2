# tier: 6
# features: xxsubtype, capi
# expect: stdout
# CPython's xxsubtype test module: C subtypes of list and dict with an extra slot.
import xxsubtype as x

print(x.__doc__.splitlines()[0])
print(sorted(n for n in dir(x) if not n.startswith("__")))
l = x.spamlist([1, 2])
l.setstate(5)
print(l, l.getstate(), l.state, type(l).__mro__)
d = x.spamdict(a=1)
d.setstate(7)
print(d, d.getstate(), d.state, type(d).__mro__)
print(x.spamlist.classmeth(1, 2, k=3), x.spamlist.staticmeth(4, 5))
print(l.classmeth(6), x.spamlist.getstate.__doc__)
class S(x.spamlist):
    pass
s = S()
s.append(3)
s.setstate(9)
print(s, s.getstate(), isinstance(s, list))
for target, value in [(l, 3), (d, "x")]:
    try:
        target.state = value
    except AttributeError as e:
        print("AttributeError", e)
try:
    l.setstate("no")
except TypeError as e:
    print("TypeError", e)
print(x.spamlist() == [], x.spamdict() == {}, len(x.spamlist(range(4))))
