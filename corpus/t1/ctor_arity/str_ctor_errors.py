# tier: 1
# features: builtins, str, errors
# expect: stdout
for args in [(1, 2, 3, 4), (b"abc", "ascii"), (b"\xff", "utf-8", "replace"), (b"\xff", "utf-8"),
             (1, "utf-8"), ("x", "utf-8"), (bytearray(b"hi"), "latin-1"), (b"x", "nope")]:
    try:
        print(args, repr(str(*args)))
    except (TypeError, ValueError, LookupError) as error:
        print(args, type(error).__name__ + ":", error)
print(str(object=5), str(encoding="ascii", object=b"z"))
try:
    str(errors="strict")
    print("empty with errors ok", repr(str(errors="strict")))
except TypeError as error:
    print("TypeError:", error)
