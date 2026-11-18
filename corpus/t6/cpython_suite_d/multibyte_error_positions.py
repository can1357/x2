# tier: 6
# features: codecs, cjk, cpython_suite
# expect: stdout
# The CJK codecs' own error-handler protocol (multibytecodec_encerror/_decerror): a position
# that overflows Py_ssize_t reads as -1 (IndexError, not OverflowError), a str replacement is
# encoded strictly on its own, their TypeError texts, final= keywords, setstate checks.
import codecs
import sys


def run(label, fn):
    try:
        print(label, repr(fn()))
    except Exception as e:
        extra = (e.object, e.start, e.end) if hasattr(e, "object") else ""
        print(label, type(e).__name__, e, extra)


for pos in (sys.maxsize + 1, -sys.maxsize - 2, 100, -100, 3):
    codecs.register_error("t.mb", lambda e, p=pos: ("x", p))
    for enc in ("gb2312", "iso2022_jp", "big5"):
        run(f"enc {enc} {pos}", lambda: "a\udc80b".encode(enc, "t.mb"))
        run(f"dec {enc} {pos}", lambda: b"a\xffb".decode(enc, "t.mb"))
for rep in (["x"], (b"x", 3), ("x", 1.0), ("\u20ac\udc80", 3), ("\udc80", 10**30)):
    codecs.register_error("t.mb", lambda e, r=rep: r)
    for enc in ("gb2312", "iso2022_jp"):
        run(f"rep {enc} {rep!r}", lambda: "a\udc80b".encode(enc, "t.mb"))
    run(f"rep dec {rep!r}", lambda: b"a\xffb".decode("gb2312", "t.mb"))
codecs.register_error("t.mb", lambda e: ("z", sys.maxsize + 1))
run("incremental enc", lambda: codecs.getincrementalencoder("gb2312")("t.mb").encode("a\udc80"))
run("incremental dec", lambda: codecs.getincrementaldecoder("gb2312")("t.mb").decode(b"a\xff"))
run("final enc", lambda: codecs.getincrementalencoder("gb2312")().encode(input="ab", final=True))
run("final dec", lambda: codecs.getincrementaldecoder("gb2312")().decode(b"ab", final=True))
d = codecs.getincrementaldecoder("euc_jp")()
for st in (123, ("invalid", 0), (b"1234", "invalid"), (b"123456789", 0), (b"1",), (b"1", True)):
    run(f"dec setstate {st!r}", lambda: (d.setstate(st), d.getstate()))
e = codecs.getincrementalencoder("euc_jp")()
for st in (-1, int.from_bytes(b"\x09" + b"\0" * 16, "little"), "x"):
    run(f"enc setstate {st!r}", lambda: e.setstate(st))
