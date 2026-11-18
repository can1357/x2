# tier: 3
# features: syntaxerror, cpython_suite
# expect: stdout
# f-/t-string error messages and positions: the tokenizer's unterminated-literal and
# missing-'}' errors, invalid_fstring_replacement_field and conversion errors, string
# escape decoding errors (test_fstring, test_tstring, test_eof).
cases = [
    "'abc", "f'abc", "t'abc", "'''abc", "f'''abc\n", "'''a\nb\n", "x=1\n'a\\\nb",
    "'ab\\'", "b'ab\\'c", "f'ab\\'", "f'{a'", "f'{'", "f'{}'", "f'}'", "t'}'",
    "f'{a!z}'", "f'{a!'", "f'{a:'", "f'{a=!'", "f'{!r}'", "f'{a b}'", "f'{a:{b'",
    "t'{'", "f'{lambda x: 1}'", "t'{lambda x: 1}'", "f'{lambda:1}'", "f'''\n{a\n'''",
    "f'{a!}'", "f'{=}'", "f'{:x}'", "f'{a!r=}'", "f'{a! r}'", "f'{a!1}'", "f'{a!r b}'",
    "f'{a=b}'", "f'{*}'", "f'{,}'", "f'{import}'", "f'{a.}'", "f'{a * }'", "f'{a + }'",
    "f'{x}}'", "f'{{}'", "f'{x:{'", "f'{a:{b:{c:{d}}}}'", "f'a{x:y\n}'", "f'{x)}'",
    "f'{1, lambda:x}'", "f'{a $ b}'", "'\\N'", "'\\N{'", "'\\N{NOPE}'", "'\\xZZ'",
    "'a\\u12'", "'\\U1234'", "'\\U00110000'", "b'\\xZZ'", "f'\\xZZ'", "f'{x}\\xZZ'",
    "f'a{x}b\\N{NOPE}{y}'", "f'\\N{'", "'é\\x4'",
]

for src in cases:
    try:
        compile(src, "<case>", "exec")
        print("ok   ", repr(src))
    except SyntaxError as exc:
        print(type(exc).__name__, repr(src), "|", exc.msg,
              exc.lineno, exc.offset, exc.end_lineno, exc.end_offset, repr(exc.text))
