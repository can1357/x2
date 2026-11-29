# RUN: --jit=off --baseline=off %s
# RUN: --jit=on --baseline=off %s
# RUN: --jit=on --baseline=on %s
# RUN: --jit=on --baseline=on --jit-hotloop=3 %s
# STDOUT-FILE: str_identity_paths.out

# str results that may be the receiver or a shared object: case conversions, expandtabs,
# translate, "%s" % s, f-strings with one non-empty part, and str() of small ints. Prints
# values and types only, never identities; compared with CPython 3.15 under every tier.


class S(str):
    pass


class Custom(str):
    def __str__(self):
        return "custom"


class LoudInt(int):
    def __str__(self):
        return "loud"

    def __repr__(self):
        return "LoudInt()"


class PlainInt(int):
    pass


def shown(value):
    return f"{type(value).__name__}:{value!r}"


METHODS = ("lower", "upper", "casefold", "swapcase", "capitalize", "title")
CASES = [
    "", "a", "A", "1", " ", "é", "É", "ß", "µ", "ÿ", "Ÿ", "İ", "ı", "ǅ", "ǆ", "Ǆ", "Σ", "σ",
    "ς", "ﬁ", "ŉ", "ᾳ", "😀", "𐐀", "𐐨",
    "hello", "HELLO", "Hello", "hELLO", "Hello World", "hello world", "HeLLo wOrLd",
    "123 abc", "123", "  ", "x1y", "they're bill's friends", "hello_world", "a-b c.d",
    "élan", "ÉLAN", "Élan", "éLAN", "straße", "STRASSE", "mµ", "Mµ", "ÿes", "ÀÉÎõü",
    "àéîõü", "Àéîõü", "plain ascii then é", "PLAIN ASCII THEN É", "µ only µ",
    "ΑΣ", "ΑΣ Α", "ΑΣΑ", "Σ.", "aΣ'", "ΣΑΣ", "ωmega", "Ωmega", "ΩMEGA", "ǅungla", "ǆungla",
    "Ǆungla", "ǅUNGLA", "a😀b", "A😀B", "𐐀𐐨", "ﬁsh", "Ŀ", "İstanbul", "ıi", "ᾳ ᾼ",
    "Ǳ ǲ ǳ", "123 ΣΑΣ", "café ΩΣ", "no change 1", "NO CHANGE 2",
]

print("== case conversions")
for case in CASES:
    print(repr(case), " ".join(shown(getattr(case, name)()) for name in METHODS))

print("== case conversions of subclass instances")
for case in ["", "a", "A", "hello", "HELLO", "Hello World", "élan", "ÉLAN", "ωmega", "ΑΣ", "😀"]:
    instance = S(case)
    print(repr(case), " ".join(shown(getattr(instance, name)()) for name in METHODS))


def hot_case(words):
    out = []
    for word in words:
        out.append(word.lower())
        out.append(word.upper())
    return out


print("== hot case loop")
words = ["abc", "ABC", "AbC", "x1", "already lower", "ALREADY UPPER"] * 40
words[150] = "Élan"
words[151] = S("SubClass")
words[200] = "ΩΣ"
words[201] = "é"
result = hot_case(words)
print(len(result), result[:8], result[300:306], result[400:404])
print(sum(1 for value in result if type(value) is str))


def hot_split(words):
    total = 0
    for word in words:
        total += len(word.upper().split())
    return total


print("== hot upper split")
split_words = ["one two", "ONE TWO THREE", "x", "", "  a  b  "] * 40
split_words[100] = "é b c"
split_words[101] = S("p q")
print(hot_split(split_words))

print("== expandtabs")
TABS = [
    "", "no tabs here", "\t", "a\tb", "ab\tc\td", "abc\rde\tf", "ab\ncd\tx", "\t\t",
    "x\n\ty", "é\tΩ\t😀", "line one\r\n\tline two", "1234567\t8", "12345678\t9",
]
for text in TABS:
    print(repr(text), [text.expandtabs(size) for size in (8, 4, 1, 0, -3)])
print(shown(S("no tab").expandtabs()), shown(S("a\tb").expandtabs(2)), shown(S("").expandtabs()))
for bad in ("x", 2**70):
    try:
        "a\tb".expandtabs(bad)
    except (TypeError, OverflowError) as error:
        print(type(error).__name__, error)

print("== translate")
TABLES = [
    {},
    {ord("a"): ord("a")},
    {ord("a"): "a"},
    {ord("a"): S("a")},
    {ord("a"): True, 1: 1},
    {ord("a"): None},
    {ord("a"): "A"},
    {ord("a"): "aa"},
    {ord("a"): ""},
    {ord("c"): "C"},
    {ord("é"): "e"},
    {ord("Ω"): "O", ord("😀"): None},
    {ord("😀"): "😀"},
    str.maketrans("abc", "abc"),
    str.maketrans("abc", "xyz", "é"),
]
for text in ["", "a", "abc", "cab", "aéb", "élan", "Ωmega😀", "zzz", "ab\x01"]:
    print(repr(text), [shown(text.translate(table)) for table in TABLES])
print(shown(S("abc").translate({})), shown(S("abc").translate({97: "z"})))


class Logged:
    def __init__(self, answers):
        self.answers = answers
        self.seen = []

    def __getitem__(self, key):
        self.seen.append(key)
        answer = self.answers.get(key, LookupError)
        if isinstance(answer, type) and issubclass(answer, BaseException):
            raise answer(key)
        return answer


for text, answers in [
    ("aébé", {}),
    ("aébé", {ord("b"): "b", ord("é"): ord("é")}),
    ("aébé", {ord("b"): "B"}),
    ("aébé", {ord("é"): None}),
    ("aébé", {ord("a"): KeyError, ord("é"): IndexError}),
]:
    table = Logged(answers)
    print(repr(text), shown(text.translate(table)), table.seen)
for text, answers in [
    ("aébé", {ord("b"): ValueError}),
    ("aébé", {ord("é"): 2.5}),
    ("aébé", {ord("b"): 0x110000}),
    ("aébé", {ord("b"): -1}),
    ("aébé", {ord("a"): "A", ord("b"): ZeroDivisionError}),
]:
    table = Logged(answers)
    try:
        text.translate(table)
    except Exception as error:
        print(repr(text), type(error).__name__, error, table.seen)

print("== percent")
for template, args in [
    ("%s", "hello"),
    ("%s", ""),
    ("%s", ("hello",)),
    ("%s", ("",)),
    ("%s", "é😀"),
    ("%s", S("sub")),
    ("%s", (S("sub"),)),
    ("%s", Custom("ignored")),
    ("%s", (Custom("ignored"),)),
    ("%s", ["list"]),
    ("%s", 42),
    ("%s", 3.5),
    ("%s", None),
    ("%r", "hello"),
    ("%a", "é"),
    ("%5s", "ab"),
    ("%-5s|", "ab"),
    ("%.1s", "ab"),
    ("%s!", "ab"),
    ("<%s", "ab"),
    ("%s%s", ("a", "b")),
    ("%(k)s", {"k": "v"}),
    ("%%", ()),
    (S("%s"), "from subclass template"),
]:
    print(repr(template), shown(template % args))
for template, args in [("%s", ()), ("%s", ("a", "b")), ("%s", {"k": "v"})]:
    try:
        print(repr(template), shown(template % args))
    except TypeError as error:
        print(repr(template), "TypeError", error)

print("== f-strings")
empty, text, other, sub = "", "text", "é😀", S("sub")
values = [
    f"{text}", f"{empty}{text}", f"{text}{empty}", f"{empty}{text}{empty}{empty}",
    f"{empty}{empty}", f"{text}{text}", f"{text}!", f"{other}{empty}", f"{sub}{empty}",
    f"{empty}{sub}", f"{text!r}{empty}", f"{empty}{text:>6}", f"{empty}{42}", f"{empty}{empty}{empty}{empty}{empty}{text}",
    f"{empty}{empty}{empty}{empty}{empty}{empty}{empty}{empty}{empty}{empty}{empty}{empty}{empty}{empty}{empty}{empty}{empty}{text}",
]
print([shown(value) for value in values])


def hot_fstrings(parts):
    out = []
    for left, right in parts:
        out.append(f"{left}{right}")
        out.append(f"<{left}>")
    return out


pairs = [("", "a"), ("b", ""), ("", ""), ("c", "d")] * 50
pairs[120] = (S("s"), "")
pairs[121] = ("", 7)
built = hot_fstrings(pairs)
print(len(built), built[:8], built[240:246], [type(value).__name__ for value in built[240:244]])

print("== str of ints")
numbers = [-1025, -1024, -1000, -11, -10, -9, -1, 0, 1, 9, 10, 11, 99, 100, 101, 255, 256,
           999, 1000, 1022, 1023, 1024, 1025, 4096, 2**31, 2**63 - 1, -2**63, 2**64, 10**30]
for number in numbers:
    print(number, str(number), repr(number), f"{number}", "%d" % number, "%s" % number,
          format(number), format(number, ""), str(PlainInt(number)), number.__str__())
print(str(True), repr(False), f"{True}", str(LoudInt(500)), repr(LoudInt(500)), f"{LoudInt(5)}")


def hot_ints(count):
    out = []
    for value in range(-20, count, 7):
        out.append(str(value))
        out.append(f"{value}")
        out.append(repr(value * 3))
    return out


strings = hot_ints(1200)
print(len(strings), strings[:6], strings[-6:])
print(sum(len(value) for value in strings), sum(int(value) for value in strings))
interned = __import__("sys").intern(str(512))
print(interned, interned == "512", str(512) == interned)
