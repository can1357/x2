# tier: 6
# features: py315, interpreters
# expect: stdout
import _interpreters as I


def chain(exc):
    links = []
    while exc is not None:
        links.append(f'{type(exc).__name__}: {str(exc).splitlines()[-1] if str(exc) else ""}')
        exc = exc.__cause__
    return links


def attempt(label, *args, **kwargs):
    try:
        result, info = I.call(*args, **kwargs)
    except Exception as exc:
        print(label, '->', chain(exc))
    else:
        print(label, '=>', repr(result), None if info is None else info.formatted)


def raises():
    raise KeyError('missing')


if __name__ == '__main__':
    interp = I.create()
    attempt('lambda', interp, lambda: 3)
    attempt('lambda args', interp, lambda a, b: a * b, (6, 7))
    attempt('lambda kwargs', interp, lambda **kw: sorted(kw.items()), (), {'b': 2, 'a': 1})
    attempt('builtin len', interp, len, ('abc',))
    attempt('builtin dict', interp, dict, (), {'a': 1})
    attempt('builtin int', interp, int, ('42',))
    attempt('builtin pow', interp, pow, (2, 100))
    attempt('raises', interp, raises)
    attempt('preserve', interp, raises, preserve_exc=True)
    attempt('not callable', interp, 5)
    attempt('args list', interp, len, [1])
    attempt('kwargs list', interp, len, (1,), [])
    attempt('list result', interp, list, ('ab',))
    attempt('set arg', interp, sorted, ({3, 1, 2},))
    attempt('big int', interp, abs, (-2 ** 70,))
    attempt('nested', interp, lambda t: t, ((1, [2, (3,)], b'x'),))
    attempt('exc result', interp, ValueError, ('made',))
    result, info = I.call(interp, raises)
    print(info.errdisplay.splitlines()[0], info.errdisplay.splitlines()[-1])
    I.destroy(interp)
