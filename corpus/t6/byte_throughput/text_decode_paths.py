# tier: 6
# features: codecs, io, unicode
# expect: stdout
import codecs, io
samples = [b'plain ascii', 'caf\xe9 na\xefve'.encode(), '\u20ac \u4e2d\u6587'.encode(),
           '\U0001f600 x'.encode(), b'\xff bad', b'\xed\xa0\x80 surrogate', b'tail \xe2\x82']
for raw in samples:
    for errors in ('strict', 'replace', 'surrogateescape', 'surrogatepass', 'ignore'):
        try:
            print(repr(raw.decode('utf-8', errors)), end=' ')
        except UnicodeDecodeError as e:
            print('UDE', e.start, e.end, e.reason, end=' ')
    print(repr(raw.decode('latin-1')), repr(raw.decode('utf-8-sig', 'replace')))
print(repr(codecs.BOM_UTF8.__add__('\xe9'.encode()).decode('utf-8-sig')))
text = 'a\xe9\u20ac\U0001f600z' * 3
encoded = text.encode()
for cut in range(len(encoded) + 1):
    dec = codecs.getincrementaldecoder('utf-8')()
    out = dec.decode(encoded[:cut]) + dec.decode(encoded[cut:], final=True)
    assert out == text, cut
    head = codecs.utf_8_decode(encoded[:cut], 'strict', False)
    print(cut, head[1], len(head[0]), end='; ')
print()
dec = codecs.getincrementaldecoder('utf-8')()
print(repr(dec.decode(b'\xe2\x82')), repr(dec.decode(b'\xac!')), repr(dec.decode(b'', True)))
try:
    codecs.getincrementaldecoder('utf-8')().decode(b'ok\xe2\x82', final=True)
except UnicodeDecodeError as e:
    print('final', e.start, e.end, e.reason)
for translate in (True, False):
    nd = io.IncrementalNewlineDecoder(codecs.getincrementaldecoder('latin-1')(), translate)
    parts = [b'one\ntwo\r', b'\nthree\rfour\r', b'', b'five\xe9\n', b'six\r']
    got = [nd.decode(p) for p in parts] + [nd.decode(b'', final=True)]
    print(translate, got, nd.newlines)
nd = io.IncrementalNewlineDecoder(None, True)
print(nd.decode('a\nb'), nd.newlines, repr(nd.decode('\u20ac\n', final=True)), nd.newlines)
print(repr(bytes(range(256)).decode('latin-1')[120:136]), bytes([0xe9]).decode('latin-1'))
for s in ['\xff', '\u0100', '\uffff', '\U00010000', 'a\xff\xe9b', 'x\u0100', '\xe9' * 3 + '\U0010ffff', '\x80\xbf\xc0']:
    b = s.encode()
    d = b.decode()
    print(len(d), d == s, [hex(ord(c)) for c in d][:4], d.isascii(), max(map(ord, d)) < 256, str(b, 'utf-8') == s)
