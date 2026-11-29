# RUN: --jit=off --baseline=off %s
# STDOUT-FILE: str_identity_x2.out

# x2's identity contract for str results (implementation-defined in Python, so not
# compared with CPython): a no-op result of an exact str is the receiver itself, a subclass
# instance gives a distinct exact str, and the decimal strs of 0 to 1023 are shared.


class S(str):
    pass


class Missing:
    def __getitem__(self, key):
        raise IndexError(key)


def fact(label, value):
    print(label, value)


def receiver(label, source, result):
    fact(label, result is source and type(result) is str)


def copied(label, source, result):
    fact(label, result is not source and type(result) is str and result == source)


print("== case conversions")
for source in ["hello world", "123 abc!", "élan café", "ωmega", "ǆungla", "a😀b"]:
    receiver(f"lower {source!r}", source, source.lower())
    receiver(f"casefold {source!r}", source, source.casefold())
for source in ["HELLO WORLD", "123 ABC!", "ÉLAN CAFÉ", "ΩMEGA", "ǄUNGLA", "A😀B"]:
    receiver(f"upper {source!r}", source, source.upper())
for source in ["Hello World", "Élan Café", "Ωmega", "ǅungla", "123 Abc"]:
    receiver(f"title {source!r}", source, source.title())
for source in ["Hello world", "Élan café", "Ωmega", "ǅungla", "123 abc"]:
    receiver(f"capitalize {source!r}", source, source.capitalize())
for source in ["123 !?", "  ", "😀😀", "ǅǅ"]:
    receiver(f"swapcase {source!r}", source, source.swapcase())
for name, source in [
    ("lower", "Hello"), ("lower", "ÉLAN"), ("lower", "ΑΣ"), ("lower", "İx"),
    ("upper", "hELLO"), ("upper", "straße"), ("upper", "µs"), ("upper", "ÿes"),
    ("casefold", "ẞig"), ("casefold", "µs"), ("title", "hello World"), ("title", "ǆungla"),
    ("capitalize", "hello"), ("capitalize", "Hello World"), ("swapcase", "aB"),
]:
    result = getattr(source, name)()
    fact(f"changed {name} {source!r}", result is not source and result != source)
for name in ["lower", "upper", "casefold", "swapcase", "capitalize", "title"]:
    for source in ["123 abc", "Hello World", "ωmega"]:
        instance = S(source)
        result = getattr(instance, name)()
        fact(f"subclass {name} {source!r}", result is not instance and type(result) is str)
a, b = "a", "A"
fact("one character results are the shared strs", S(a).upper() is b.upper() is S(b).upper())

print("== expandtabs")
no_tab = "no tab\nhere"
receiver("expandtabs without a tab", no_tab, no_tab.expandtabs())
receiver("expandtabs(0) without a tab", no_tab, no_tab.expandtabs(0))
with_tab = "a\tb"
fact("expandtabs with a tab", with_tab.expandtabs() is not with_tab)
tabless = S(no_tab)
copied("subclass expandtabs", tabless, tabless.expandtabs())

print("== translate")
text = "abcé😀"
for label, table in [
    ("empty table", {}),
    ("same ordinal", {ord("a"): ord("a")}),
    ("same character", {ord("é"): "é"}),
    ("same astral character", {ord("😀"): "😀"}),
    ("lookup errors", Missing()),
]:
    receiver(f"translate {label}", text, text.translate(table))
for label, table in [("deletion", {ord("b"): None}), ("replacement", {ord("c"): "C"}),
                     ("expansion", {ord("a"): "aa"}), ("ordinal", {ord("é"): ord("e")})]:
    fact(f"translate {label}", text.translate(table) is not text)
untranslated = S(text)
copied("subclass translate", untranslated, untranslated.translate({}))

print("== percent")
word = "word"
receiver("%s of an exact str", word, "%s" % word)
receiver("%s of a one-tuple", word, "%s" % (word,))
fact("%r makes a new str", ("%r" % word) is not word)
fact("%5s makes a new str", ("%5s" % word) is not word)
fact("%s! makes a new str", ("%s!" % word) is not word)
sub = S("sub")
copied("%s of a subclass instance", sub, "%s" % sub)
copied("%s of a subclass in a tuple", sub, "%s" % (sub,))

print("== f-strings")
empty = ""
receiver("one part", word, f"{word}")
receiver("empty then part", word, f"{empty}{word}")
receiver("part then empties", word, f"{word}{empty}{empty}")
receiver("many empties then part", word, f"{empty}{empty}{empty}{empty}{empty}{empty}{word}")
fact("two parts", f"{word}{word}" is not word)
fact("part and literal", f"{word}!" is not word)
copied("subclass part", sub, f"{empty}{sub}")

print("== small int strs")
for number in [10, 11, 99, 100, 255, 256, 500, 1000, 1022, 1023]:
    fact(f"str({number}) shared", str(number) is str(number))
for number in [-1, -10, -1023, 1024, 1025, 2**40]:
    fact(f"str({number}) fresh", str(number) is not str(number))
n = 777
fact("repr shares", repr(n) is str(n))
fact("f-string shares", f"{n}" is str(n))
fact("int.__str__ shares", n.__str__() is str(n))
fact("one digit is the shared character", str(7) is chr(55))
fact("bool stays a name", str(True) == "True" and str(False) == "False")
