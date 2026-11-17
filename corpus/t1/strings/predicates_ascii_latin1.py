# tier: 1
# features: strings, str
# expect: stdout
"""Character predicates over every ASCII and Latin-1 code point, alone and in ASCII and
mixed strings, including the empty string and case predicates without cased letters."""

names = ["isalpha", "isalnum", "isdecimal", "isdigit", "isnumeric", "isspace",
         "isprintable", "islower", "isupper", "istitle", "isidentifier", "isascii"]
for name in names:
    hits = [cp for cp in range(256) if getattr(chr(cp), name)()]
    print(name, len(hits), hits[:40])
samples = ["", " ", "abc", "ABC", "aBc", "a1", "123", "1a", "\t\n\x0b\x0c\r\x1c ", "x y",
           "_a1", "12 3", "a!", "~", "\x7f", "Hello World", "hello world", "1A", "a\xe9",
           "\xb2\xb3", "\xbd", "\xa0\x85", "\xdf\xff", "\xc0B"]
for text in samples:
    print(ascii(text), "".join("1" if getattr(text, name)() else "0" for name in names))
