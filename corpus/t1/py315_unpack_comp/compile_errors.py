# tier: 1
# features: py315, comprehensions, unpacking, syntaxerror
# expect: stdout
# Invalid starred comprehensions are rejected with specific messages.
sources = [
    "[*x for x in y]",
    "{*x for x in y}",
    "{**x for x in y}",
    "(*x for x in y)",
    "f(*x for x in y)",
    "[**x for x in y]",
    "{*x: 1 for x in y}",
    "{**x: 1 for x in y}",
    "{k: **v for k in y}",
    "[*x, y for x in z]",
    "{*x, *y for x in z}",
    "{**x, **y for x in z}",
    "[(*x) for x in y]",
    "[*(*x) for x in y]",
    "[*x if c else y for x in z]",
    "[* for x in y]",
    "[x for x in *y]",
    "[*x async for x in y]",
]
for src in sources:
    try:
        compile(src, "<case>", "eval")
        print("ok   ", src)
    except SyntaxError as exc:
        print("error", src, "|", exc.msg, exc.lineno, exc.offset, exc.end_offset)
