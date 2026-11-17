# tier: 6
# features: marshal, code
# expect: stdout
import io
import marshal
from _codecheck import CODE, same

def make():
    def f(x):
        return x * 2
    return f

code = make.__code__
for version in range(marshal.version + 1):
    pair = marshal.loads(marshal.dumps((code, code, [code]), version))
    print(version, pair[0] is pair[1], pair[0] is pair[2][0], type(pair[0]).__name__)
buffer = io.BytesIO()
marshal.dump({'code': code, 'n': 3}, buffer)
marshal.dump(compile('1 + 1', 'e', 'eval'), buffer)
buffer.seek(0)
first = marshal.load(buffer)
second = marshal.load(buffer)
print(sorted(first), same(code, first['code']), eval(second), buffer.read())
loaded = marshal.loads(bytearray(marshal.dumps(code)))
print(same(code, loaded), type(loaded) is CODE)
data = marshal.dumps(code)
for attempt in (lambda: marshal.dumps(code, allow_code=False),
                lambda: marshal.loads(data, allow_code=False),
                lambda: marshal.dumps([1, (code,)], allow_code=False),
                lambda: marshal.loads(data[:len(data) // 2]),
                lambda: marshal.dumps(code, 4) == marshal.dumps(code, 4),
                lambda: marshal.dumps(code, 4) and 'ok'):
    try:
        print(attempt())
    except (ValueError, EOFError) as error:
        print(type(error).__name__, error)
