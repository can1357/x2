# tier: 6
# features: memoryview, bytes, mmap, cpython_suite
# expect: stdout
# memoryview tuple keys follow memory_subscript/memory_ass_sub; bytes.hex takes a
# Py_ssize_t bytes_per_sep; mmap.find never clamps start; mmap subscripts re-check a map
# closed by __index__ (test_memoryview, test_mmap).
import mmap, sys

m = memoryview(bytearray(b'abcdef'))
for key in [(slice(0, 1, 1), slice(0, 1, 2)), (0, 0), (slice(0, 1), 0), (0,), (), 'a']:
    for op in ('get', 'set'):
        try:
            if op == 'get':
                m[key]
            else:
                m[key] = b'a'
            print(key, op, 'ok')
        except Exception as e:
            print(key, op, type(e).__name__, e)
for sep in [5, -5, sys.maxsize, -sys.maxsize, sys.maxsize + 1, 2**1000]:
    for obj in (b'abcde', bytearray(b'abcde'), memoryview(b'abcde')[::-1]):
        try:
            print(sep, obj.hex(':', sep))
        except OverflowError as e:
            print(sep, 'OverflowError', e)

data = b'one two ones'
n = len(data)
mm = mmap.mmap(-1, n)
mm.write(data)
for args in [(b'', n + 1), (b'', n), (b'one', 1, -2), (b'', -1), (b'one', n + 5, 2), (b'e', -3)]:
    print(args, mm.find(*args), mm.rfind(*args), data.find(*args), data.rfind(*args))

for make in (lambda m, X: m[X()], lambda m, X: m[X():5], lambda m, X: m[5:X():-1],
             lambda m, X: m.find(b'1', 1, X())):
    mm = mmap.mmap(-1, 16)
    class X:
        def __index__(self):
            mm.close()
            return 3
    try:
        make(mm, X)
        print('no error')
    except ValueError as e:
        print('ValueError', e)
