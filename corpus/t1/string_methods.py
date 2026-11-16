# tier: 1
# features: str, methods, slicing
# expect: stdout
s = "  Hello, World!  "
print(repr(s.strip()), repr(s.lstrip()), repr(s.rstrip()))
t = s.strip()
print(t.lower(), t.upper(), t.swapcase(), t.title())
print(t.split(", "), t.split(), "a,,b".split(","), "".split(","), "".split())
print("-".join(["x", "y", "z"]), "".join([]))
print(t.find("o"), t.rfind("o"), t.find("zz"), t.index("W"), t.count("l"))
print(t.replace("l", "L"), t.replace("l", "L", 1), t.startswith("Hell"), t.endswith("!"))
print(t[::-1], t[1:5], t[-6:], t[::2], t[5:1], t[-100:3])
print("abc" * 3, "abc" * 0, "abc" * -1 == "")
print("x" in t, "World" in t, "" in t)
print("%s has %d chars, ratio %.3f" % (t, len(t), len(t) / 3))
print(f"{t!r:>20}|{42:05d}|{3.14159:.2f}|{255:x}|{'left':<6}|")
print("ß".upper(), "İ".lower() == "i̇", len("é"), "straße".casefold())
print("a1b2".isalnum(), "123".isdigit(), " ".isspace(), "Ab".istitle())
print("tab\tsep".expandtabs(4), "x".center(5, "*"), "7".zfill(3), "-7".zfill(4))
print("one two".partition(" "), "a.b.c".rpartition("."), "abc".partition("z"))
