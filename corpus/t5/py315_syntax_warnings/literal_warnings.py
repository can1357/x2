# tier: 5
# features: syntaxwarning, compile, warnings
# expect: stdout
# Tokenizer and parser SyntaxWarnings: invalid escapes, numbers touching keywords.
import warnings

def warned(src, filename="<case>"):
    with warnings.catch_warnings(record=True) as caught:
        warnings.simplefilter("always")
        compile(src, filename, "exec")
    return [(w.category.__name__, w.lineno, str(w.message), w.filename) for w in caught]

cases = [
    'x = "\\d"',
    "x = 'ab\\q' 'c\\w'",
    "x = b'\\d' + b'\\u1234' + b'\\N{BULLET}'",
    "x = '\\400' + '\\777x' + b'\\400'",
    "x = '''first\nsecond \\d'''",
    "x = f'\\d{y}' + t'\\e{y}'",
    "x = f'{y}\\q{z:\\w}'",
    "x = f'\\{y}'",
    "x = rb'\\d' + r'\\q' + rf'\\w{y}'",
    "x = '\\8\\9'",
    "x = 1if y else 2",
    "x = 1.5and y",
    "x = 1jor y",
    "x = 0o7in y",
    "x = 0b1 or 0x1for_ in y",
    "x = 1_0is y",
]
for src in cases:
    try:
        result = warned(src)
    except SyntaxError as err:
        print(repr(src), "SyntaxError", err.msg, err.lineno)
        continue
    print(repr(src))
    for category, line, message, filename in result:
        print("   ", category, line, filename, message)
