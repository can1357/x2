# tier: 1
# features: bytes, methods, errors
# expect: stdout
b = b"hello world"
for call in [lambda: b.split(b""), lambda: b.find("h"), lambda: b.join([b"a", "b"]),
             lambda: b.replace("l", b"L"), lambda: b.center(3, b"ab"), lambda: b.decode("nope"),
             lambda: b.index(b"z"), lambda: b.count(300), lambda: b.startswith(["h"]),
             lambda: bytes.fromhex("zz"), lambda: bytes.fromhex("a"), lambda: b.hex(":", 0)]:
    try:
        print(repr(call()))
    except (TypeError, ValueError, LookupError) as error:
        print(type(error).__name__ + ":", error)
print(b.count(104), b.find(111), b.split(None, 1), b.hex("-", 2))
