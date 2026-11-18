# tier: 3
# features: syntaxerror, cpython_suite
# expect: stdout
# Missing commas, dict key/value errors, 'not' after an operator and incompatible string
# prefixes (test_syntax).
cases = [
    "[1, 2 3]", "{1, 2 3}", "{1:2, 2:5 3:12}", "(1, 2 3)", "(mat x)", "(match x)",
    "[*a b]", "[print x]", "[a if b else c d]", "{1:2, 3:4, 5:}", "{1:}",
    "{1:2, 3 4}", "3 + not 3", "3 * not 3", "+ not 3", "- not 3", "~ not 3", "3 + - not 3",
    "3 + not -1", "3 // not 3", "3 << not 3", "ub''", "bu\"x\"", "ur''", "ru\" \"", "uf'{1}'",
    "fu\"\"", "ut'{1}'", "tu\"2\"", "bf'{x}'", "fb\"t\"", "bt\"t\"", "tb''", "tf\"{0}\"",
    "ft'{x=}'", "turf\"{x}\"", "brft\"{x}\"", "x = ub''", "bb''", "rb'x'",
    "{**a for a in {1: 2}.items(): b}", ", ".join("a%d" % i for i in range(256)) + ", *r = x",
    ", ".join("a%d" % i for i in range(255)) + ", *r = x",
]

for src in cases:
    for mode in ("exec", "single"):
        try:
            compile(src, "<case>", mode)
            print("ok   ", mode, repr(src))
        except SyntaxError as exc:
            print(type(exc).__name__, mode, repr(src), "|", exc.msg,
                  exc.lineno, exc.offset, exc.end_lineno, exc.end_offset)
