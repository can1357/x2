# tier: 6
# features: pyexpat, cpython_suite
# expect: stdout
# pyexpat: ErrorLineNumber/ErrorColumnNumber/ErrorByteIndex are libexpat's current position
# inside handlers; a name in the prolog or epilog followed by a character that cannot end it
# is an invalid token there; the allocation tracker's limits (SetAllocTracker*) reject a
# parse whose memory outgrows its input (test_pyexpat, test_xml_etree).
import xml.parsers.expat as expat
import xml.etree.ElementTree as ET

for doc in [b"foobar<", b"foo", b"<!DOCTYPE doc SYSTEM 'doc.dtd'><doc>&ldots;&ndots;</doc>",
            b"<a>x</a>\n<b>", b"<a/>foo<", b"<a/>foo", b"<a/>foo>", b"foo>", b"1abc<",
            b"foo:bar<", b"foo+<", b"a b", b"foo\xc3\xa9<", b"f<", b"foo bar<", b"foo&"]:
    parser = expat.ParserCreate()
    log = []
    parser.DefaultHandlerExpand = lambda data: log.append(
        (data, parser.ErrorLineNumber, parser.ErrorColumnNumber, parser.ErrorByteIndex))
    try:
        parser.Parse(doc, True)
    except expat.ExpatError as exc:
        log.append((str(exc), exc.lineno, exc.offset, parser.ErrorByteIndex))
    print(doc, log)
for doc in ["foobar<", "<tag>&foo;</tag>", "<!DOCTYPE doc SYSTEM 'doc.dtd'><doc>&ldots;&ndots;</doc>"]:
    try:
        ET.XML(doc)
    except ET.ParseError as exc:
        print(str(exc), exc.position)


def payload(ncols, nrows):
    text = ['<?xml version="1.0"?>\n<!DOCTYPE doc [\n<!ENTITY e0 "x">\n']
    for row in range(1, nrows + 1):
        refs = f"&e{row - 1};" * ncols
        text.append(f'<!ENTITY e{row} "{refs}">\n')
    text.append(f"]>\n<doc>&e{nrows};</doc>\n")
    return "".join(text)


for threshold, factor, ncols, nrows in [(3, 1.0, 10, 4), (10**5, 1.0, 10, 4), (0, 1.0, 1, 2),
                                         (0, 1e4, 1, 2), (None, None, 10, 4)]:
    parser = expat.ParserCreate()
    if threshold is not None:
        parser.SetAllocTrackerActivationThreshold(threshold)
        parser.SetAllocTrackerMaximumAmplification(factor)
    try:
        parser.Parse(payload(ncols, nrows), True)
        print(threshold, factor, "parsed")
    except expat.ExpatError as exc:
        print(threshold, factor, expat.ErrorString(exc.code))
