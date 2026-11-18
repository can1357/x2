# tier: 6
# features: pyexpat, cpython_suite
# expect: stdout
# expat detects UTF-16 from a NUL byte without BOM or declaration, and ParserCreate
# (encoding='utf-16') honours a BOM (test_pyexpat, test_sax).
import xml.parsers.expat as expat
for enc in ('utf-16be', 'utf-16le'):
    out = []
    p = expat.ParserCreate()
    p.CharacterDataHandler = out.append
    p.Parse('<a>\u20ac</a>'.encode(enc), True)
    print(enc, out)
out = []
p = expat.ParserCreate(encoding='utf-16')
p.CharacterDataHandler = out.append
data = '<a>x</a>'.encode('utf-16')
for i in range(len(data)):
    p.Parse(data[i:i + 1], i == len(data) - 1)
print(out)
try:
    expat.ParserCreate().Parse(b"\0\r\n", True)
except expat.ExpatError as e:
    print(e)
