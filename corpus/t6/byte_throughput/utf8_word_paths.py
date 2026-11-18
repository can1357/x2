# tier: 6
# features: codecs, unicode
# expect: stdout
import codecs

# UTF-8 decoding, str construction and encoding around eight-byte word boundaries.
pieces = ['a', '\xe9', '\xff', '\u0100', '\u20ac', '\U0001f600', '\n']
for piece in pieces:
    for before in range(0, 18):
        for after in (0, 1, 7, 8, 9):
            text = 'x' * before + piece + 'y' * after
            raw = text.encode()
            assert raw.decode() == text, (piece, before, after)
            assert raw.decode('utf-8', 'replace') == text
            assert str(raw, 'utf-8') == text
            assert text.encode('utf-8') == raw
            assert len(raw.decode()) == len(text)
    print(repr(piece), 'ok', end='; ')
print()
lat = ''.join(chr(c) for c in range(256))
for shift in range(9):
    s = lat[shift:] + 'abcdefgh' * 3 + lat[:shift]
    assert s.encode().decode() == s
    assert s.encode('utf-8') == bytes(b for ch in s for b in ch.encode())
print('latin range', len(lat.encode()))
bad = [b'\xc0\x80', b'\xc1\xbf', b'\xe0\x80\x80', b'\xe0\x9f\xbf', b'\xed\xa0\x80', b'\xed\xbf\xbf',
       b'\xf0\x80\x80\x80', b'\xf0\x8f\xbf\xbf', b'\xf4\x90\x80\x80', b'\xf5\x80\x80\x80', b'\x80',
       b'\xbf', b'\xff', b'\xe2\x82', b'\xe2', b'\xf0\x9f\x98', b'\xe2\x28\xa1', b'\xf0\x9f\x28']
for seq in bad:
    for pre in (b'', b'abc', b'abcdefgh', b'abcdefghijklmno'):
        raw = pre + seq + b'tail'
        try:
            raw.decode()
        except UnicodeDecodeError as e:
            print(seq.hex(), len(pre), e.start, e.end, e.reason, end=' | ')
        print(repr(raw.decode('utf-8', 'replace')), repr(raw.decode('utf-8', 'surrogateescape')))
    try:
        (b'abcdefghij' + seq).decode()
    except UnicodeDecodeError as e:
        print('end', seq.hex(), e.start, e.end, e.reason)
for seq in (b'\xe2\x82', b'\xf0\x9f\x98', b'\xc3', b'\xe2\x82\xac'):
    for pre in (b'', b'abcdefghijk', '\xe9t\xe9 '.encode()):
        dec = codecs.getincrementaldecoder('utf-8')()
        print(repr(dec.decode(pre + seq)), dec.getstate()[0].hex(), end=' ')
        try:
            print(repr(dec.decode(b'', True)), end=' / ')
        except UnicodeDecodeError as e:
            print(e.start, e.end, e.reason, end=' / ')
        print(codecs.utf_8_decode(pre + seq, 'strict', False)[1])
