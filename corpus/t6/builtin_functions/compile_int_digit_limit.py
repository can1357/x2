# tier: 6
# features: compile, sys, ast, codeop
# expect: stdout
# Decimal literals are checked against sys.set_int_max_str_digits() when compiled (exec,
# eval, ast.parse, codeop), with CPython's message and no column.
import sys, ast, codeop
for limit in (640, 11111, 0):
    sys.set_int_max_str_digits(limit)
    for src in ('x = ' + '1' * 700, 'x = ' + '1_' * 699 + '1', 'f(\n  ' + '2' * 700 + ')', 'x = ' + '0' * 700, 'x = 0b1' + '0' * 7000, 'x = ' + '1' * 700 + '.5', 'x = ' + '1' * 700 + 'j'):
        for how in ('exec', 'eval-ish', 'ast', 'codeop'):
            try:
                if how == 'exec':
                    compile(src, '<s>', 'exec')
                elif how == 'eval-ish':
                    compile(src.split('= ', 1)[-1] if '=' in src else src + '\n', '<s>', 'eval')
                elif how == 'ast':
                    ast.parse(src)
                else:
                    codeop.compile_command(src + '\n', '<s>', 'single')
                result = 'ok'
            except SyntaxError as e:
                result = '%s|%s|%s|%s|%s' % (e.msg[:60], e.lineno, e.offset, e.end_lineno, e.end_offset)
            print(limit, len(src), how, result)
sys.set_int_max_str_digits(4300)
x = 4300 * '7'
print(len(str(eval(x))))
try:
    exec('y = ' + '7' * 4301)
except SyntaxError as e:
    print(e.msg)
