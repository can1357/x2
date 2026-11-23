# tier: 6
# features: code
# expect: stdout
import sys
from types import FunctionType

if sys.implementation.name == 'x2':
    from _x2 import cpython_code
else:
    def cpython_code(code):
        return code


def read_names(n):
    return left(n) - right(n)


names_code = read_names.__code__
names_twin = cpython_code(names_code)
swap = {'left': 'right', 'right': 'left'}
swapped_code = names_code.replace(
    co_code=names_code.co_code,
    co_names=tuple(swap[name] for name in names_code.co_names),
)
swapped = cpython_code(swapped_code)
assert swapped.co_code == names_twin.co_code
assert swapped.co_names == tuple(swap[name] for name in names_twin.co_names)
env = {'left': lambda n: n * 2, 'right': lambda n: n + 1}
print('name replacement:', FunctionType(swapped, env)(4))
