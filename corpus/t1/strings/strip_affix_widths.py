# tier: 1
# features: strings, str
# expect: stdout
"""strip with character sets of every width, and startswith/endswith with affixes wider
or narrower than the text, bounds, and lazily checked tuples."""

for text, chars in [
    ("xxhixx", "x"),
    ("\xe9\xe9hi\xe9", "\xe9"),
    ("\xe9\xe9hi\xe9", "\u0101\xe9"),
    ("\xe9hi\xe9", "\u0101"),
    ("\u0101hi\u0101", "\u0101"),
    ("\u0101hi\u0101", "h\u0101"),
    ("abcba", "ab"),
    ("aaaa", "a"),
    ("abc", ""),
    ("", "a"),
]:
    results = (text.strip(chars), text.lstrip(chars), text.rstrip(chars))
    print(ascii(results), [r.isascii() for r in results], [r == eval(ascii(r)) for r in results])

text = "pre\xe9middle\u0101post"
for affix in ["pre", "pre\xe9", "\u0101post", "post", "\xe9", "", "\U00010400", text + "!"]:
    print(ascii(affix), text.startswith(affix), text.endswith(affix),
          text.startswith(affix, 3), text.endswith(affix, 0, 11),
          "pre\xe9".startswith(affix), "\xe9".endswith(affix), "pre".startswith(affix, 1))
print(text.startswith(("x", "pre")), text.endswith(("x", "post")), text.startswith(()))
print(text.startswith(("pre", 1)))
for call in (lambda: text.startswith(("x", 1)), lambda: text.endswith(1)):
    try:
        call()
    except TypeError as error:
        print("TypeError", error)
