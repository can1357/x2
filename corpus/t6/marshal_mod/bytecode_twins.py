# tier: 6
# features: marshal, code
# expect: stdout
import marshal
import subprocess
import sys
from types import CodeType

if sys.implementation.name == 'x2':
    from _x2 import cpython_code, keep_compiled_sources

    keep_compiled_sources()
else:
    def cpython_code(code):
        return code

scope = {}
exec(compile('''\
def outer(n):
    def inner(v):
        return n + v
    return inner(2)
''', '<bytecode-twins>', 'exec'), scope)
native = scope['outer'].__code__
twin = cpython_code(native)
inner = next(c for c in twin.co_consts if isinstance(c, CodeType))

# The child has neither the source above nor any handed-out code entries.
child = '''\
import marshal, sys
from types import CodeType, FunctionType
native, twin, same = marshal.loads(sys.stdin.buffer.read())
assert twin is same
assert twin.co_code.hex() == sys.argv[1]
assert next(c for c in twin.co_consts if isinstance(c, CodeType)).co_code.hex() == sys.argv[2]
if sys.implementation.name == 'x2':
    from _x2 import cpython_code
    assert cpython_code(twin) is twin
    assert native.co_code != twin.co_code
print('fresh process:', FunctionType(native, {})(4), FunctionType(twin, {})(8))
'''
completed = subprocess.run(
    [sys.executable, '-c', child, twin.co_code.hex(), inner.co_code.hex()],
    input=marshal.dumps((native, twin, twin)), stdout=subprocess.PIPE, check=True,
)
print(completed.stdout.decode(), end='')
