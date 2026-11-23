# tier: 6
# features: code
# expect: stdout
import sys
from types import CodeType, FunctionType

if sys.implementation.name == 'x2':
    from _x2 import cpython_code
else:
    def cpython_code(code):
        return code

fields = (
    'argcount', 'posonlyargcount', 'kwonlyargcount', 'nlocals', 'stacksize',
    'flags', 'code', 'consts', 'names', 'varnames', 'filename', 'name',
    'qualname', 'firstlineno', 'linetable', 'exceptiontable', 'freevars', 'cellvars',
)


def code_fields(code):
    return tuple(getattr(code, 'co_' + field) for field in fields)


def first():
    return 1700


def second():
    return 2900


first_twin = cpython_code(first.__code__)
second_twin = cpython_code(second.__code__)
copy = first_twin.replace()
assert copy is not first_twin
assert cpython_code(copy) is copy
assert code_fields(copy) == code_fields(first_twin)
print('replace:', FunctionType(copy, {})())

first_fields = list(code_fields(first_twin))
# Picklers can copy the reported bytes. Another twin with the same bytes must not
# displace the first twin's executable body.
first_fields[6] = memoryview(first_fields[6]).tobytes()
assert second_twin.co_code == first_fields[6]
rebuilt = CodeType(*first_fields)
assert code_fields(rebuilt) == tuple(first_fields)
print('constructor:', FunctionType(rebuilt, {})())
