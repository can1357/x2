# tier: 6
# features: pyexpat, codecs, cpython_suite
# expect: stdout
# A declared one-byte encoding whose codec moves an ASCII character XML relies on (EBCDIC,
# cp864's percent sign, mac_arabic) is libexpat's "unknown encoding"; compatible ones parse.
from xml.parsers import expat

for encoding in ['cp037', 'cp500', 'cp864', 'mac_arabic', 'cp1252', 'koi8_r', 'iso8859_7',
                 'mac_roman', 'cp437']:
    # EBCDIC-encoded input itself fails libexpat's autodetection at a token-dependent
    # column, so the incompatible codecs are declared in ASCII only.
    for encode in ('ascii',) if encoding in ('cp037', 'cp500') else (encoding, 'ascii'):
        parser = expat.ParserCreate()
        seen = []
        parser.StartElementHandler = lambda name, attrs: seen.append(name)
        data = (f'<?xml version="1.0" encoding="{encoding}"?>\n<root/>').encode(encode)
        try:
            parser.Parse(data, True)
            print(encoding, encode, 'parsed', seen)
        except expat.ExpatError as e:
            print(encoding, encode, e.code, e)
