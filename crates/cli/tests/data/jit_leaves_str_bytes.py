"""Leaf declarations of str, bytes and bytearray methods (ADR 0223): case conversions,
predicates, searches, splits, strips and padding in hot loops, a raising search inside a
trace, and operands outside the declared kinds."""


def text(n):
    words = ["Alpha", "beta42", "  gamma  ", "delta-epsilon", "ZETA"]
    total = 0
    errors = 0
    for i in range(n):
        word = words[i % 5]
        total += len(word.lower()) + len(word.upper()) + word.isalpha() + word.isdigit()
        total += word.rfind("a") + word.count("e") + len(word.strip()) + len(word.split("-"))
        total += len(word.replace("a", "AA")) + len(word.partition("e")[2]) + len(word.rjust(12, "."))
        total += len(word.removeprefix("Al")) + len(word.zfill(8)) + word.find("t", 1)
        if i % 300 == 0:
            try:
                word.index("?")
            except ValueError:
                errors += 1
    return total, errors


def binary(n):
    lines = [b"GET /index HTTP/1.1", b"Host: example", b"  padded  ", bytearray(b"mixed Case")]
    total = 0
    for i in range(n):
        line = lines[i % 4]
        total += len(line.upper()) + line.isalpha() + line.rfind(b" ") + line.count(b"e")
        total += len(line.strip()) + len(line.split(b" ")) + len(line.replace(b"e", b"E"))
        total += len(line.partition(b":")[0]) + len(line.ljust(24, b"-")) + len(line.hex())
    return total


class Text(str):
    def lower(self):
        return "overridden"


class Index:
    def __index__(self):
        return 2


def outside_the_kinds():
    return [
        Text("ABC").lower(),
        "abcabc".find("c", Index()),
        "abc".startswith(("x", "a")),
        "a,b,,c".split(",", Index()),
        b"abc".find(98),
        b"a-b".split(bytearray(b"-")),
        bytearray(b"xyz").upper(),
        "x".center(5, Text("*")),
    ]


print(text(3000))
print(binary(3000))
print(outside_the_kinds())
