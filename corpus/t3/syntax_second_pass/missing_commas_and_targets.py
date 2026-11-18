# tier: 3
# features: syntaxerror, cpython_suite
# expect: stdout
# Second-pass errors in call arguments and subscripts (missing comma, multi-line string
# concatenation on its last line, "Is this intended to be part of the string?"), `<>`
# with and without barry_as_FLUFL, except/except* mixing, pattern targets, positional
# class patterns, parenthesized tuple targets, a bracket never closed once the second
# pass reaches the end, a non-printable character after a parser error, a stray
# character after a line continuation, and f'{a + }' (test_syntax, test_fstring).
cases = [
    "f(a b)", "f(a, b c)", "f(x=1 y)", "f(*a b)", "f(**a b)", "f(a b=1)", "f(a if b else c d)",
    "x[a b]", "x[a, b c]", "x[a:b c]", "x[a::b c]", "x[*a b]", "x[(a, b) c]", "x[a := 1 2]",
    "f(lambda: 1 2)", "f(a := 1 2)", "f(not a b)", "f(a\nb)", "f(-a b)", "f(print x)",
    "class C(a b): pass", "[a := 1 2]", '[\n"a"\n"b" c]', 'f(\n"a"\n"b"\nc)',
    'print(\n    "line1"\n    "line2"\n    "line3"\n    x=1\n)',
    '"The interesting object "The important object" is very important"',
    'x = "a" b c "d"', "f(a b", "(a, b c", "x[a b", "[\n123 fur x\nin range(3)\nif x\n]",
    "1<>2", "1 <> 2 <> 3", "from __future__ import barry_as_FLUFL\n1<>2",
    "from __future__ import barry_as_FLUFL\na != b",
    "try: pass\nexcept ValueError: pass\nexcept* TypeError: pass",
    "try: pass\nexcept* ValueError: pass\nexcept TypeError: pass",
    "match 1:\n    case x as obj.attr:\n        ...\n", "match x:\n  case 42 as 1+2+4:\n    ...\n",
    "match x:\n  case (32 as x) | (42 as a()):\n    ...\n", "match x:\n  case 42 as (a, b):\n    ...\n",
    "match y:\n case e(e=v,v,", "match y:\n case C(a=1, b, c):\n  pass\n",
    '(a, "b", c) = (1, 2, 3)', "(a, True, c) = (1, 2, 3)", "(a, *True, c) = (1, 2, 3)",
    "(a, f(), c) = 1", "(a, b + 1, c) = 1", '("b", a) = 1', "with(0,,):\n\x01", "x = (1,,)\n\x01",
    "f(,)\x01", "a = 3 \\ 4", "1,\\#\n2", "\nfgdfgf\n1,\\#\n2\n", "(1\\ 2)",
    "f'{a + }'", "f'{a - }'", "f'{a + b + }'",
]

for src in cases:
    try:
        compile(src, "<case>", "exec")
        print("ok   ", repr(src))
    except SyntaxError as exc:
        print(type(exc).__name__, repr(src), "|", exc.msg,
              exc.lineno, exc.offset, exc.end_lineno, exc.end_offset)
