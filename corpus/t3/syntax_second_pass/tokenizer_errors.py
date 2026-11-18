# tier: 3
# features: syntaxerror, cpython_suite
# expect: stdout
# Tokenizer errors report end_offset == offset and the line without its newline; a line
# continuation at the end of the input is "unexpected EOF while parsing" (test_eof,
# test_syntax).
cases = [
    "1a", "x = 0x", "1_", "x = )", "(]", "(\n]", "€", "a\x01", "0b2", "1e", "1__0",
    "0o9", "1.e_", "ä = 5\\", "ä = 5\\\n", "\\", "\\\n", '"\\Xhh" \\', "x = (1,\\",
    "if 1:\n  x\\", "  \\",
]

for src in cases:
    try:
        compile(src, "<case>", "exec")
        print("ok   ", repr(src))
    except SyntaxError as exc:
        print(type(exc).__name__, repr(src), "|", exc.msg,
              exc.lineno, exc.offset, exc.end_lineno, exc.end_offset, repr(exc.text))
