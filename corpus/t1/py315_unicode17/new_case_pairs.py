# tier: 1
# features: py315, unicode, str
# expect: stdout
# Unicode 17.0 adds new Latin case pairs; str case methods follow them.
pairs = ["\ua7ce\ua7cf", "\ua7d2\ua7d3", "\ua7d4\ua7d5"]
for pair in pairs:
    upper, lower = pair
    print(f"U+{ord(upper):04X} U+{ord(lower):04X}",
          upper.isupper(), lower.islower(),
          f"{ord(upper.lower()):04X}", f"{ord(lower.upper()):04X}",
          lower.casefold() == upper.casefold(), upper.swapcase() == lower)
word = "".join(pairs)
print(ascii(word.upper()), ascii(word.lower()))
print(ascii(word.title()), ascii(word.capitalize()), ascii(word.swapcase()))
print(word.isalpha(), word.isidentifier(), word.isprintable(), len(word))
print(("\ua7cf" * 3).upper() == "\ua7ce" * 3, "\ua7ce".lower() * 2 == "\ua7cf\ua7cf")
# U+0295 LATIN LETTER PHARYNGEAL VOICED FRICATIVE became an uncased letter (Lo).
c = "\u0295"
print(c.islower(), c.isupper(), c.isalpha(), c.upper() == c, c.lower() == c)
print(("x" + c).islower(), (c + "X").isupper(), ("a" + c).title() == "A" + c)
