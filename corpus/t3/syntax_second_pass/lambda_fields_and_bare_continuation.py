# tier: 3
# features: syntaxerror, fstrings, cpython_suite
# expect: stdout
# A lambda in an f-string field is reported as needing parentheses only where the grammar
# parses an expression (after `{`, `,`, `else`, `yield`); a `\` ending `eval`/`single` input
# (no newline added) is followed by nothing; `ast.parse` feature versions reject `@`, async
# comprehensions and underscores in numbers below 3.5/3.6 (test_fstring, test_type_comments).
import ast

for src in ["f'{1 + lambda:x}'", "f'{-lambda:x}'", "f'{not lambda:x}'", "f'{x if y else lambda:x}'",
            "f'{x, lambda:x}'", "f'{*lambda:x}'", "f'{await lambda:x}'", "f'{x == lambda:x}'",
            "f'{x and lambda:x}'", "f'{y := lambda:x}'", "f'{lambda:x}'", "f'{yield lambda:x}'",
            "f'{x if lambda:x}'", "f'{1, -lambda:x}'", "f'{[lambda:x]}'", "f'{+ lambda:None}'",
            "f'{lambda x:}'", "f'{lambda :}'", "f'{lambda *arg, :x}'"]:
    try:
        compile(src, "<s>", "eval")
        print(repr(src), "ok")
    except SyntaxError as exc:
        print(repr(src), exc.msg, exc.offset, exc.end_offset)
for src in ["\\", "x + \\", "x + \\\n", "x + \\\n\\", "(x + \\", "  \\", "{\\", "x # c \\",
            "(x # \\", "f'{{{\\}}}'"]:
    for mode in ("exec", "eval", "single"):
        try:
            compile(src, "<s>", mode)
            print(repr(src), mode, "ok")
        except SyntaxError as exc:
            print(repr(src), mode, (exc.msg, exc.lineno, exc.offset, exc.end_lineno,
                                    exc.end_offset, exc.text))
for src, versions in [("a = b @ c\n", (4, 5)), ("a @= c\n", (4, 5)),
                      ("async def f(xs):\n    [x async for x in xs]\n", (5, 6)),
                      ("a = 42_42\n", (5, 6)), ("a = 4242\n", (4,))]:
    for minor in versions:
        try:
            ast.parse(src, feature_version=(3, minor))
            print(repr(src), minor, "ok")
        except SyntaxError as exc:
            print(repr(src), minor, exc.msg)
