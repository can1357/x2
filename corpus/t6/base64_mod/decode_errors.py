# tier: 6
# features: base64, errors
# expect: stdout
import base64, binascii
for data, kwargs in [("YWJj!", {"validate": True}), ("YWJj!", {}), ("YWJ", {}), ("é", {}),
                     ("MZXW6===", {}), ("mzxw6===", {"casefold": True}), ("mzxw6===", {}), ("ZZ", {})]:
    for fn in (base64.b64decode, base64.b32decode):
        if fn is base64.b32decode and "validate" in kwargs or fn is base64.b64decode and "casefold" in kwargs:
            continue
        try:
            print(fn.__name__, repr(data), fn(data, **kwargs))
        except (binascii.Error, ValueError) as error:
            print(fn.__name__, repr(data), type(error).__name__ + ":", error)
try:
    base64.b16decode("0g")
except binascii.Error as error:
    print("Error:", error)
try:
    base64.b64encode("str")
except TypeError as error:
    print("TypeError:", error)
