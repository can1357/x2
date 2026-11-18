# tier: 6
# features: codeop, cpython_suite
# expect: stdout
# Incomplete-input detection (PyCF_ALLOW_INCOMPLETE_INPUT): a single-quoted string cut by
# the end of the input (or by a `\`-newline) needs more input and is located at its
# start, an f-string is an error; exec input counts a final newline in the location; the
# parser's warnings are issued before `_IncompleteInputError` (test_codeop).
import codeop
import warnings

cases = ["a = 'a\\", "a = 'a\\\n", "a = 'abc", "a = 'abc\n", "f(a = 'abc", "a = '\\\nb",
         "a = b'abc", "a = f'abc", "'''abc", "x = '''abc\n", "if x:\n  y = 'abc\n",
         "(1 +", "if 1:", "x = (", "def f(", "try:", "f(a,", "x = {1:", "(1,\n2",
         "[\n123 fur x", "(1 2", "foo(1 2", "(\n1\n2\n", "'\\e' + ("]
for flags, mode in ((0x4200, "single"), (0x4000, "exec")):
    for src in cases:
        with warnings.catch_warnings(record=True) as caught:
            warnings.simplefilter("always")
            try:
                compile(src, "<input>", mode, flags)
                result = "ok"
            except SyntaxError as exc:
                result = (type(exc).__name__, exc.msg, exc.lineno, exc.offset,
                          exc.end_lineno, exc.end_offset, exc.text)
        print(mode, repr(src), result, len(caught))
for src in ["a = 'a\\", "a = 9+ \\", "lambda z: \\", "x = '''xy"]:
    print(repr(src), codeop.compile_command(src))
with warnings.catch_warnings(record=True) as caught:
    warnings.simplefilter("always")
    try:
        codeop.Compile()("'\\e' + (", "<input>", "single")
    except SyntaxError as exc:
        print(type(exc).__name__, len(caught))
