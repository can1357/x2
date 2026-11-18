# tier: 6
# features: codeop, cpython_suite
# expect: stdout
# `single`/`eval` input has no final newline added: a name, number or operator ending it
# leaves CPython's tokenizer at the end of the input, so PyCF_ALLOW_INCOMPLETE_INPUT reports
# `incomplete input` at that token (`exec` input is tokenized with a newline added and
# reports the parser's error). A body on the header line of a compound statement needs a
# final newline in `single` mode; a generic error at the end marker of `single`/`eval` input
# has offset 0; a bracket left open is reported with its line without the newline once the
# tokenizer has read past that line; a missing comma after a parenthesized element starts
# at the element inside its parentheses (codeop, test_codeop, test_syntax).
import codeop

cases = ["x = 1 2", "x = 1 +", "foo(1 2", "(1 2", "a b", "print 1", "x = a.", "x = 1 2\n",
         "f(a b", "1 +", 'x = "a" b', "if x y", "x = [1, 2 3", "a = b c", "lambda x",
         "x = 3j 4", "[\n123 fur x", "[\n123 fur x y", "x = 1 2 # c", "del 1",
         "x = (1, 2) 3", "x =", "1 1.", "x.y z", "if 1: pass", "if 1: pass\n",
         "class A: x = 1; y = 2", "if 1:\n  pass\nelse: pass", "if 1:\n  pass",
         "while 0: pass  # c", "if 1: pass\n#c", "@d\ndef f(): pass", "", "# c", "\n",
         "(\n1\n2\n", "(\n1\n2", "f(\n  a\n", "(\n", "(", "(\n1 2\n"]
for flags, mode in ((0x4200, "single"), (0x4000, "single"), (0x4000, "eval"),
                    (0x4000, "exec"), (0, "single"), (0, "eval"), (0, "exec")):
    for src in cases:
        try:
            compile(src, "<input>", mode, flags)
            result = "ok"
        except SyntaxError as exc:
            result = (type(exc).__name__, exc.msg, exc.lineno, exc.offset,
                      exc.end_lineno, exc.end_offset, exc.text)
        print(hex(flags), mode, repr(src), result)
for src in ["if 1: pass", "def f(x, x): ...", "x = 1 2", "for x in y: pass"]:
    try:
        print(repr(src), codeop.compile_command(src) is None)
    except SyntaxError as exc:
        print(repr(src), type(exc).__name__, exc.msg)
for src in ["x[(a, b) c]", "x[(a) c]", "x[(a, b) c, d]", "f((a) c)", "[(a) c]", "{(a) c}",
            "((a) c)", "x[1, (a) c]", "[((a)) c]", "f(((a)) c)", "[(a, b) c]",
            "[(x for x in y) c]", "f((yield) c)", "[1, (a) c]", "x[a, b c]"]:
    try:
        compile(src, "<s>", "exec")
    except SyntaxError as exc:
        print(repr(src), exc.msg, exc.offset, exc.end_offset)
