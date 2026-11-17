# tier: 6
# features: py315, re
# expect: stdout
# re.prefixmatch is the new name for re.match; Pattern.prefixmatch too.
import re
print(re.match is re.prefixmatch, "prefixmatch" in re.__all__)
m = re.prefixmatch(r"(\d+)-(\d+)", "12-34 rest")
print(m, m.groups(), m.span())
print(re.prefixmatch(r"\d", "a1"), re.search(r"\d", "a1"))
p = re.compile(r"[a-z]+")
print(p.prefixmatch("abc123"), p.prefixmatch("123abc"), p.prefixmatch("xyz", 1))
print(p.prefixmatch("abcdef", 2, 4), p.match("abcdef", 2, 4))
print(type(p.prefixmatch("a")) is re.Match, re.Match.__name__)
print(re.prefixmatch(r"(?P<w>\w+)", "hi there").groupdict())
print(re.prefixmatch(b"ab", b"abc"), re.prefixmatch("", ""))
print(re.compile(r"x").prefixmatch.__name__)
try:
    re.prefixmatch("(", "x")
except re.error as exc:
    print("PatternError", exc)
