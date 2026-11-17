# tier: 6
# features: py315, interpreters
# expect: stdout
import _interpreters as I


def show(info):
    if info is None:
        print('None')
        return
    print(sorted(vars(info)))
    print(' type:', vars(info.type))
    print(' msg:', repr(info.msg))
    print(' formatted:', repr(info.formatted))
    print(' errdisplay:', repr(getattr(info, 'errdisplay', None)))


def attempt(label, func, *args, **kwargs):
    try:
        result = func(*args, **kwargs)
    except Exception as exc:
        print(label, '->', type(exc).__name__, exc, '| cause', repr(exc.__cause__))
    else:
        print(label, '=>', result)


interp = I.create()
show(I.exec(interp, 'x = 40 + 2'))
show(I.exec(interp, 'assert x == 42, x'))
show(I.exec(interp, 'raise ValueError("boom")'))
show(I.exec(interp, 'raise ValueError'))
show(I.exec(interp, 'raise KeyboardInterrupt'))
show(I.exec(interp, 'import sys; sys.exit(3)'))
show(I.exec(interp, 'class Custom(Exception): pass\nraise Custom("mine")'))
show(I.exec(interp, 'def inner():\n    raise TypeError(1, 2)\ninner()'))
show(I.exec(interp, 'import _interpreters\nraise _interpreters.InterpreterError("nested")'))
show(I.exec(interp, 'print(undefined_name)'))
show(I.exec(interp, b'y = 7'))
show(I.exec(interp, 'assert y == 7'))


I.destroy(interp)
