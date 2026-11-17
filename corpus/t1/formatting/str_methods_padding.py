# tier: 1
# features: strings, formatting
# expect: stdout
print(repr("abc".center(8, "*")), repr("abc".ljust(2)), repr("ab".rjust(5, "0")), repr("-5".zfill(4)))
print(repr("+0x1".zfill(6)), repr("x".zfill(0)), repr("tab\there".expandtabs(4)), repr("a\tb".expandtabs(0)))
print("Hello World".swapcase(), "ﬁ".upper(), "ß".casefold(), "İ".lower().encode("unicode_escape"))
print("title case's here".title(), "  strip me  ".strip(" se"), "xxhixx".strip("x"))
print("a-b_c".partition("_"), "abc".rpartition("z"), "a,b,,c".split(","), "a b  c".split())
print("one\ntwo\r\nthree\r".splitlines(), "x\ny\n".splitlines(keepends=True))
print("abc".removeprefix("ab"), "abc".removesuffix("x"), "%".join("abc"))
for bad in [lambda: "a".center(5, ""), lambda: "a".split(""), lambda: "a".join([1])]:
    try:
        bad()
    except (TypeError, ValueError) as error:
        print(type(error).__name__ + ":", error)
