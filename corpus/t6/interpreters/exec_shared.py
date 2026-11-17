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
attempt('shared none', I.exec, interp, 'pass', shared=None)
attempt('shared list', I.exec, interp, 'pass', shared=[])
attempt('shared unshareable', I.exec, interp, 'pass', shared={'a': [1]})
attempt('attrs empty', I.set___main___attrs, interp, {})
attempt('attrs list', I.set___main___attrs, interp, [])
attempt('attrs key', I.set___main___attrs, interp, {1: 2})
attempt('attrs value', I.set___main___attrs, interp, {'ok': 1, 'bad': [1]})
def chain(exc):
    links = []
    while exc is not None:
        links.append(f'{type(exc).__name__}: {exc}')
        exc = exc.__cause__
    return links


for value in (2 ** 63, -2 ** 63 - 1, (1, [2]), ((1, [2]),)):
    try:
        I.set___main___attrs(interp, {'v': value})
    except I.NotShareableError as exc:
        print(chain(exc))
I.set___main___attrs(interp, {'shared_value': (1, 2.5, 'text', b'raw', None, True, (2 ** 63 - 1, -2 ** 63))})
show(I.exec(interp, 'assert shared_value == (1, 2.5, "text", b"raw", None, True, (2 ** 63 - 1, -2 ** 63)), shared_value'))
show(I.exec(interp, 'assert s == "\\udc80x", ascii(s)', shared={'s': '\udc80x'}))
show(I.exec(interp, 'assert sorted(k for k in dir() if k.startswith("__")) == ["__builtins__", "__doc__", "__loader__", "__name__", "__package__", "__spec__"], dir()'))
show(I.exec(interp, 'assert __name__ == "__main__" and __spec__ is None and __package__ is None'))
I.destroy(interp)
