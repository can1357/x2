# tier: 6
# features: compile, syntax_errors, cpython_suite
# expect: stdout
# CPython's messages for Python 2 statements, unclosed brackets, stray characters,
# assignment-expression targets and repeated keyword arguments (test_grammar, test_print,
# test_named_expressions, test_keywordonlyarg).
cases = [
    'print "Hello"', 'print foo', 'exec "x" in d', 'x = print foo', 'f(print foo)',
    'if 1: print foo', 'for i in s: print i', 'print foo,', 'print {1: foo}',
    'print (foo.)', 'print {1: (foo.)}', 'not print foo', 'print -1', 'print, foo',
    '(print) foo', 'print', 'print >>f, x',
    'def foo(', '\ndef foo(', 'def foo(\n', 'x = [1,\n2', 'f(a, {b: (c',
    '((a, b) := (1, 2))', '(lambda: x := 1)', '(x.y := 1)', '([a] := 1)', '(a[0] := 1)',
    '(1 := 2)', '(f() := 1)', '(True := 1)', '(None := 1)', '(a + b := 1)', '(match := 1)',
    'f(k1=1, k1=2)', 'f(p, k1=50, *(1,2), k1=100)', 'f(k1=1, **a, k1=2)',
    'class C(x=1, x=2): pass', 'f(a=1, b=2, **{"a": 3})',
]
for source in cases:
    try:
        compile(source, '<s>', 'exec')
        print(repr(source), 'ok')
    except SyntaxError as e:
        end = e.end_offset if 'never closed' in e.msg or 'call to' in e.msg else '-'
        offset = '-' if e.msg == 'invalid syntax' else e.offset
        print(repr(source), type(e).__name__, e.msg, e.lineno, offset, end)

for source in ['1\u2044 2', 'a\u20acb = 1', 'x = \u00b7', 'a\x01b', 'x = \u200b', 'a\u00a0= 1']:
    try:
        compile(source, '<s>', 'exec')
    except SyntaxError as e:
        print(ascii(source), e.msg, e.lineno, e.offset)
