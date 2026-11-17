# tier: 6
# features: pyexpat, cpython_suite
# expect: stdout
# Element content models nest without bound: parsing them must not recurse natively, and
# converting a too-deep model for ElementDeclHandler raises RecursionError (test_pyexpat).
from xml.parsers import expat

seen = []
p = expat.ParserCreate()
p.ElementDeclHandler = lambda name, model: seen.append((name, model))
p.Parse(b'<!DOCTYPE r [\n<!ELEMENT r ((a, (b | c)*)+, d?, (e | f))>\n'
        b'<!ELEMENT m (#PCDATA | x | y)*>\n<!ELEMENT e EMPTY>\n'
        b'<!ELEMENT n (((((z)))))>\n]>\n<r/>', True)
for item in seen:
    print(item)

for bad in [b'(a, b | c)', b'(a, (#PCDATA))', b'((a)', b'(a,)']:
    p = expat.ParserCreate()
    p.ElementDeclHandler = lambda *args: None
    try:
        p.Parse(b'<!DOCTYPE r [<!ELEMENT r ' + bad + b'>]><r/>', True)
        print(bad, "accepted")
    except expat.ExpatError as exc:
        print(bad, exc)

N = 500_000
data = (b'<!DOCTYPE root [\n<!ELEMENT root ' + b'(a, ' * N + b'a' + b')' * N
        + b'>\n]>\n<root/>\n')
p = expat.ParserCreate()
p.ElementDeclHandler = lambda name, model: None
try:
    p.Parse(data, True)
    print("parsed")
except RecursionError:
    print("RecursionError")
p = expat.ParserCreate()
p.Parse(data, True)
print("parsed without a handler")
