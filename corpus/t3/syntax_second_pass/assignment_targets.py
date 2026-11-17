# tier: 3
# features: syntaxerror, cpython_suite
# expect: stdout
# invalid_named_expression's "cannot assign to X here" and invalid_assignment's targets,
# named with _PyPegen_get_expr_name (test_syntax).
cases = [
    "f() = 1", "a + 1 = 2", "1 = 1", "'abc' = 1", "... = 1", "a if 1 else b = 1",
    "{1, 2, 3} = 42", "{1: 2} = 42", "f'{x}' = 42", "t'{x}' = 42", "x = f() = 1",
    "a, f() = 1", "f(), b = 1", "*a, f() = 1", "(a, b) + 1 = 2", "True = 1", "f() = yield",
    "x + 1 = y + 2 if z", "if x.a = 3:\n    pass\n", "while x.a = 3:\n    pass\n",
    "if (x) = 1:\n    pass\n", "(True := 1)", "del a if b else c", "del (a < b)",
    "for a < b in c: pass", "[x for a, b, (c + 1, d()) if y]", "[x for x if range(1)]",
    "assert 1, (1 = b)", "x = 1 if 1 else pass", "x = pass if 1 else 1", "x = pass if 1 else pass",
]

for src in cases:
    for mode in ("exec", "single"):
        try:
            compile(src, "<case>", mode)
            print("ok   ", mode, repr(src))
        except SyntaxError as exc:
            print(type(exc).__name__, mode, repr(src), "|", exc.msg,
                  exc.lineno, exc.offset, exc.end_lineno, exc.end_offset)
