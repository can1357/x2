# tier: 6
# features: assert, traceback, cpython_suite
# expect: stdout
# A failed assert raises at the position of its test, so tracebacks underline the
# condition (CPython's RAISE_VARARGS at LOC(test); test_exceptions).
import traceback

sources = [
    "assert 1 > 2",
    "assert None",
    "assert 1 > 2, 'message'",
    "assert (\n    1 > 2), \\\n    'message'",
]
for source in sources:
    code = compile(source, "<assert>", "exec")
    try:
        exec(code)
    except AssertionError as error:
        frame = traceback.extract_tb(error.__traceback__)[-1]
        print(repr(source), frame.lineno, frame.end_lineno, frame.colno, frame.end_colno,
              repr(error))
