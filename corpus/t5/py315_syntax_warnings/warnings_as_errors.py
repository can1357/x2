# tier: 5
# features: syntaxwarning, compile, warnings, syntaxerror
# expect: stdout
# A SyntaxWarning the filters turn into an error is raised as a SyntaxError at its place.
import warnings

def as_error(src, mode="exec"):
    with warnings.catch_warnings():
        warnings.simplefilter("error")
        try:
            compile(src, "<case>", mode)
        except SyntaxError as err:
            return (type(err).__name__, err.msg, err.lineno, err.offset, err.text)
    return None

for src in [
    'x = "\\d"',
    "x = 'ab\\q'",
    "x = b'\\400'",
    "x = '''one\ntwo\\d'''",
    "x = y is 1",
    "x = y is not 'a'",
    "assert (x, 1)",
    "f = (1, 2)(3)",
    "s = None[0]",
    "i = 'abc'['a']",
    "def f():\n    try:\n        pass\n    finally:\n        return 1",
    "x = 1\nx = '\\d'\ny = 2 is 2",
    "x = y is 1\nnonlocal z",
    "x = '\\d'\nx = (",
]:
    print(repr(src), as_error(src))

# Only the first warning is issued before the error; earlier ones are still delivered.
with warnings.catch_warnings(record=True) as caught:
    warnings.simplefilter("always")
    warnings.filterwarnings("error", message='"is not"')
    try:
        compile("a = x is 1\nb = x is not 2\nc = x is 3", "<case>", "exec")
    except SyntaxError as err:
        print("error", err.msg, err.lineno)
    print([str(w.message) for w in caught])

# Other categories in the filter leave SyntaxWarnings alone.
with warnings.catch_warnings(record=True) as caught:
    warnings.simplefilter("always")
    warnings.filterwarnings("error", category=DeprecationWarning)
    compile("x = y is 1", "<case>", "exec")
    print([w.category.__name__ for w in caught])

