# tier: 3
# features: syntaxerror, cpython_suite
# expect: stdout
# expected ':' and other header rules: invalid_with_stmt, invalid_except_stmt,
# invalid_match_stmt and case outside match, in exec and interactive mode (test_syntax).
cases = [
    "with a as b\n", "with blech as something\n    pass\n", "with blech, block as something\n    pass\n",
    "with (blech as something)\n    pass\n", "with (blech, block as something)\n    pass\n",
    "with (blech, block as something, bluch)\n    pass\n", "with a as f():\n    pass\n",
    "try:\n    pass\nexcept\n    pass\n", "try:\n    pass\nexcept*\n    pass\n",
    "match x\n    case list():\n        pass\n", "match(x)\n",
    "case 'pattern': ...\n", "case 1 | 2: ...\n", "case [] if x > 1: ...\n", "case match: ...\n",
    "case some:\n    case 1: ...\n", "if x = 1:\n    pass\n",
    "1\n2", "c = '''\nd=1\n'''\na = 1\n\nb = 2\n", "x = 1\n\n# c\n",
]

for src in cases:
    for mode in ("exec", "single"):
        try:
            compile(src, "<case>", mode)
            print("ok   ", mode, repr(src))
        except SyntaxError as exc:
            print(type(exc).__name__, mode, repr(src), "|", exc.msg,
                  exc.lineno, exc.offset, exc.end_lineno, exc.end_offset)
