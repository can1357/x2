# tier: 6
# features: py315, interpreters
# expect: stdout
import _interpreters as I


def show(info):
    print(None if info is None else info.formatted)


def attempt(label, func, *args, **kwargs):
    try:
        result = func(*args, **kwargs)
    except Exception as exc:
        print(label, '->', type(exc).__name__, exc, '| cause', repr(exc.__cause__))
    else:
        print(label, '=>', result)


def script():
    z = 3
    assert z == 3


def takes_args(a):
    pass


def returns_value():
    return 5


def generator():
    yield 1


def make_closure():
    v = 1

    def inner():
        print(v)
    return inner


interp = I.create()
show(I.exec(interp, script))
show(I.exec(interp, script.__code__))
show(I.run_func(interp, script))
show(I.run_string(interp, 'w = 1'))
attempt('args', I.exec, interp, takes_args)
attempt('returns', I.exec, interp, returns_value)
attempt('generator', I.exec, interp, generator)
attempt('closure', I.exec, interp, make_closure())
attempt('lambda', I.exec, interp, lambda: None)
attempt('builtin', I.exec, interp, len)
attempt('int', I.exec, interp, 1)
attempt('syntax', I.exec, interp, '1/')
attempt('run_string code', I.run_string, interp, script.__code__)
attempt('run_func str', I.run_func, interp, 'x = 1')
I.destroy(interp)
