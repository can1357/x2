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
show(I.exec(interp, 'import _interpreters as J\nassert J.get_current()[0] != 0 and J.is_running(J.get_current()[0])'))
show(I.exec(interp, 'import _interpreters as J\nJ.destroy(J.get_current()[0])'))
show(I.exec(interp, 'import _interpreters as J\nJ.destroy(0)'))
show(I.exec(interp, 'import _interpreters as J\nJ.exec(0, "pass")'))
show(I.exec(interp, 'import _interpreters as J\nn = J.create()\nr = J.exec(n, "raise OSError(2, \'gone\')")\nJ.destroy(n)\nassert r.formatted == "OSError: [Errno 2] gone", r.formatted'))
print(I.capture_exception())
attempt('capture int', I.capture_exception, 5)
show(I.capture_exception(ValueError('v')))
try:
    1 / 0
except ZeroDivisionError as exc:
    info = I.capture_exception(exc)
    print(info.formatted, info.errdisplay.splitlines()[0], info.errdisplay.splitlines()[-1])
I.destroy(interp)
