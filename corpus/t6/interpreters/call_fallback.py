# tier: 6
# features: py315, interpreters
# expect: stdout
import _interpreters as I

MODULE_CONSTANT = 5


def uses_global():
    return MODULE_CONSTANT


def with_defaults(x, y=2):
    return [x, y, {'key': x}]


def make_closure():
    value = 1

    def inner():
        return value
    return inner


class Point:
    def __init__(self, x):
        self.x = x

    def norm(self):
        return abs(self.x)


def attempt(label, *args):
    try:
        result, info = I.call(*args)
    except Exception as exc:
        links = []
        while exc is not None:
            links.append(f'{type(exc).__name__}: {exc}')
            exc = exc.__cause__
        print(label, '->', links)
    else:
        print(label, '=>', repr(result), None if info is None else info.formatted)


if __name__ == '__main__':
    interp = I.create()
    attempt('global func', interp, uses_global)
    attempt('defaults func', interp, with_defaults, (1,))
    attempt('closure', interp, make_closure())
    attempt('method', interp, Point(-3).norm)
    attempt('point arg', interp, getattr, (Point(7), 'x'))
    I.destroy(interp)
