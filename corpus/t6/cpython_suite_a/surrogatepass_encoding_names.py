# tier: 6
# features: codecs, surrogatepass
# expect: stdout
# surrogatepass recognises CPython's standard encoding spellings only; a
# truncated name re-raises the error (test_codeccallbacks).
import codecs

handler = codecs.lookup_error("surrogatepass")
for name in ["utf-8", "UTF8", "utf_8", "CP_UTF8", "utf-16", "utf-16-le", "UTF_16_BE", "utf16le",
             "utf-32", "utf-32-be", "utf-16-", "utf-32-", "utf-8-sig", "utf--16", "latin-1"]:
    exc = UnicodeEncodeError(name, "\ud800", 0, 1, "test")
    try:
        print(name, handler(exc))
    except UnicodeEncodeError as error:
        print(name, "re-raised", error is exc)
data = (0xD800).to_bytes(2, "little")
for name in ["utf-16", "utf-16-"]:
    exc = UnicodeDecodeError(name, data, 0, 2, "test")
    try:
        print(name, handler(exc))
    except UnicodeDecodeError as error:
        print(name, "re-raised", error is exc)
