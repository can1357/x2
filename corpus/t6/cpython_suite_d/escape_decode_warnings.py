# tier: 6
# features: codecs, warnings, cpython_suite
# expect: stdout
# codecs.escape_decode warns (DeprecationWarning) about the first invalid escape: an unknown
# character, or an octal value above 0o377 (test_codecs EscapeDecodeTest.test_warnings).
import codecs
import warnings

for data in [b"\\z", b"\\Z", b"\\8", b"\\\xfa", rb"\400", rb"\777", rb"\q\400", b"\\x41",
             rb"\n\t\0", b"ok"]:
    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always")
        result = codecs.escape_decode(data)
    print(data, result, [(w.category.__name__, str(w.message)) for w in caught])
with warnings.catch_warnings():
    warnings.simplefilter("error")
    try:
        codecs.escape_decode(b"\\z")
    except DeprecationWarning as error:
        print("error filter:", error)
