"""Text: str.format, f-strings, %, str/repr of numbers, string.Template, textwrap, shlex, pprint, reprlib, difflib, html, keyword.

Library kernels of docs/roadmap/stdlib-in-rust.md (P0, "Library rows in the micro table"):
one loop per library operation, each run once at the size in KERNELS (about 8 ms under
CPython 3.13, at most about 20 ms under x2 when the plan measured it). Each returns a value
of the operation it times; the row prints a checksum of those values.
"""

import difflib
import html
import keyword
import pprint
import reprlib
import shlex
import string
import textwrap

S60 = "ACGT" * 15
_obj = {'value': 12345, 'name': 'abc', 'items': [1, 2.5, 'x', None, True], 'nested': {'a': 1}}
_text = 'the quick brown fox jumps over the lazy dog ' * 8


def str_format_method(n):
    f = '{} {:>8.3f} {name}'.format
    for i in range(n // 2): f(i, 1.5, name='x')
    return f(1, 1.5, name='x')


def fstring(n):
    x = 1.5
    for i in range(n // 2): f'{i} {x:>8.3f} {S60!r}'
    return f'{n} {x:>8.3f} {S60!r}'


def percent_format(n):
    for i in range(n // 2): '%d %8.3f %s' % (i, 1.5, 'x')
    return '%d %8.3f %s' % (n, 1.5, 'x')


def str_of_int_float(n):
    for i in range(n): str(i); repr(i + 0.5)
    return str(n), repr(n + 0.5)


def string_template(n):
    t = string.Template('$a and ${b}')
    for i in range(n // 10): t.substitute(a=1, b=2)
    return t.substitute(a=1, b=2)


def textwrap_wrap(n):
    for i in range(n // 200): textwrap.wrap(_text, 40)
    return textwrap.wrap(_text, 40)[:2]


def textwrap_dedent_indent(n):
    t = '    a\n    b\n    c\n'
    for i in range(n // 20): textwrap.indent(textwrap.dedent(t), '  ')
    return textwrap.indent(textwrap.dedent(t), '  ')


def shlex_split_quote(n):
    for i in range(n // 100): shlex.split('a "b c" d\\ e'); shlex.quote('a b')
    return shlex.split('a "b c" d\\ e'), shlex.quote('a b')


def pprint_pformat(n):
    for i in range(n // 500): pprint.pformat(_obj)
    return pprint.pformat(_obj)


def reprlib_repr(n):
    for i in range(n // 50): reprlib.repr(_obj)
    return reprlib.repr(_obj)


def difflib_ratio(n):
    for i in range(n // 2000): difflib.SequenceMatcher(None, 'the quick brown fox', 'the quack brown box').ratio()
    return difflib.SequenceMatcher(None, 'the quick brown fox', 'the quack brown box').ratio()


def html_escape_unescape(n):
    for i in range(n // 10): html.unescape(html.escape('<a href="x">&</a>'))
    return html.escape('<a href="x">&</a>')


def keyword_iskeyword_isidentifier(n):
    f = keyword.iskeyword
    for i in range(n): f('for'); 'abc'.isidentifier()
    return f('for'), 'abc'.isidentifier()


KERNELS = (
    (str_format_method, 66_000),
    (fstring, 55_000),
    (percent_format, 120_000),
    (str_of_int_float, 42_000),
    (string_template, 140_000),
    (textwrap_wrap, 48_000),
    (textwrap_dedent_indent, 120_000),
    (shlex_split_quote, 230_000),
    (pprint_pformat, 340_000),
    (reprlib_repr, 77_000),
    (difflib_ratio, 1_700_000),
    (html_escape_unescape, 50_000),
    (keyword_iskeyword_isidentifier, 370_000),
)


def main():
    results = [kernel(n) for kernel, n in KERNELS]
    checksum = 0
    for char in repr(results):
        checksum = (checksum * 31 + ord(char)) % 1_000_000_007
    print(len(results), checksum)


main()
