# tier: 6
# features: codecs, dict, exceptions
# expect: stdout
# Notes CPython adds to propagating exceptions: codec functions that fail and
# dict update elements that are not sequences (test_codecs, test_dict).
import codecs


def failing(*args):
    raise RuntimeError("boom")


def search(name):
    if name == "noted_test":
        return codecs.CodecInfo(failing, failing, name="noted_test")
    return None


codecs.register(search)
for action in [lambda: "x".encode("noted_test"), lambda: codecs.encode("x", "noted_test"),
               lambda: b"x".decode("noted_test"), lambda: codecs.decode(b"x", "noted_test")]:
    try:
        action()
    except RuntimeError as error:
        print(error, error.__notes__)
codecs.unregister(search)

try:
    {}.update([object() for _ in range(3)])
except TypeError as error:
    print(error, error.__notes__)


def badgen():
    yield "key"
    raise TypeError("oops")


try:
    dict([[1, 2], badgen()])
except TypeError as error:
    print(error, error.__notes__)
try:
    dict([(1, 2, 3)])
except ValueError as error:
    print(error, getattr(error, "__notes__", None))
