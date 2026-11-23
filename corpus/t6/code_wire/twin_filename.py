# tier: 6
# features: code
# expect: stdout

import sys
from types import CodeType, FunctionType

from _wire import DYNAMIC_FILENAME, code_fields


def triple(value):
    return value * 3


code = triple.__code__
if sys.implementation.name == 'x2':
    from _x2 import cpython_code

    code = cpython_code(code)

new_code = CodeType(*code_fields(code, DYNAMIC_FILENAME))
print(new_code.co_filename, FunctionType(new_code, {})(14))
