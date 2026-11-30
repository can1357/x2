"""Regular expressions: compiled and module-level match, search, sub, findall, split.

Library kernels of docs/roadmap/stdlib-in-rust.md (P0, "Library rows in the micro table"):
one loop per library operation, each run once at the size in KERNELS (about 8 ms under
CPython 3.13, at most about 20 ms under x2 when the plan measured it). Each returns a value
of the operation it times; the row prints a checksum of those values.
"""

import re

_re = re.compile(r'(\w+)@(\w+)\.com')


def re_match_compiled(n):
    m = _re.match
    for i in range(n // 2): m('user@example.com')
    return m('user@example.com').groups()


def re_module_search(n):
    for i in range(n // 4): re.search(r'\d+', 'abc 123 def')
    return re.search(r'\d+', 'abc 123 def').group()


def re_sub(n):
    s = re.sub
    for i in range(n // 4): s(r'[aeiou]', '-', 'the quick brown fox')
    return s(r'[aeiou]', '-', 'the quick brown fox')


def re_findall(n):
    f = _re.findall; t = 'a@b.com c@d.com e@f.com'
    for i in range(n // 4): f(t)
    return f(t)


def re_split(n):
    f = re.compile(r'[,;]\s*').split
    for i in range(n // 4): f('a, b;c,  d')
    return f('a, b;c,  d')


KERNELS = (
    (re_match_compiled, 140_000),
    (re_module_search, 150_000),
    (re_sub, 68_000),
    (re_findall, 130_000),
    (re_split, 190_000),
)


def main():
    results = [kernel(n) for kernel, n in KERNELS]
    checksum = 0
    for char in repr(results):
        checksum = (checksum * 31 + ord(char)) % 1_000_000_007
    print(len(results), checksum)


main()
