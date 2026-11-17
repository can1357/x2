# tier: 6
# features: exceptions, import, unicode
# expect: stdout
# str() of a UnicodeError converts reason and encoding before it reads
# `object`; a failed import's ModuleNotFoundError leaves `path` unset
# (test_exceptions).
class Evil(str):
    def __str__(self):
        mutate(exc)
        return self


for mutate in (lambda e: setattr(e, "object", None), lambda e: delattr(e, "object")):
    for exc in [UnicodeEncodeError(Evil("utf-8"), "x", 0, 1, "r"),
                UnicodeDecodeError("utf-8", b"x", 0, 1, Evil("r")),
                UnicodeTranslateError("x", 0, 1, Evil("r"))]:
        try:
            print(repr(str(exc)))
        except TypeError as error:
            print("TypeError", error)

print(str(UnicodeEncodeError("ascii", "\xff", 0, 1, "no")))
try:
    import does_not_exist_anywhere
except ModuleNotFoundError as error:
    print(repr(error), error.path)
print(repr(ImportError("m", name="n", path=None)))
