# tier: 6
# features: code
# expect: stdout

import marshal
from types import FunctionType

from _wire import run_calls

SCALE = 3


def make_adder(start):
    total = start

    def accumulate(base, /, step=2, *extras, offset=11, **options):
        nonlocal total

        def compute():
            return base * step + sum(extras) + offset + options.get('bonus', 0) + SCALE

        total += compute()
        return total

    return accumulate


def factorial(value):
    return 1 if value < 2 else value * factorial(value - 1)


def constant():
    return 'wire constant sentinel'


replacement = range(3, 11, 2)
try:
    marshal.dumps(replacement)
except ValueError:
    pass
else:
    raise AssertionError('replacement constant must not be marshallable')

changed = constant.__code__.replace(co_consts=tuple(
    replacement if value == 'wire constant sentinel' else value
    for value in constant.__code__.co_consts
))
assert replacement in changed.co_consts
modified = FunctionType(changed, {})
accumulate = make_adder(7)
run_calls(
    (accumulate, (5,), {}, None),
    (accumulate, (2, 4, 6, 8), {'offset': 10, 'bonus': 12}, None),
    (factorial, (6,), {}, None),
    (lambda x, y=9: x * y, (4,), {}, None),
    (modified, (), {}, None),
)
