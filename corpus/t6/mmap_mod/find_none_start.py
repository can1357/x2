# tier: 6
# features: mmap
# expect: stdout
# find/rfind with start=None search from the current position and ignore end entirely
# (even a non-integer); an explicit start honours end.
import mmap
m = mmap.mmap(-1, 16)
m.write(b'abcabcabcabcabca')
m.seek(1)
cases = [(b'abc',), (b'abc', None), (b'abc', None, 5), (b'abc', None, 'x'), (b'abc', None, 2**80),
         (b'abc', None, -3), (b'abc', None, 1.5), (b'', None, 2), (b'abc', 0, None), (b'abc', 2, 8),
         (b'abc', 0, -5), (b'abc', -5), (b'abc', -100, 100), (b'abc', True, 5), (b'', 20),
         (b'abc', 2**80), (b'abc', 0, 2**80), (b'a', 0, 'x'), (b'a', 1.5), ('a',)]
for name in ('find', 'rfind'):
    method = getattr(m, name)
    for args in cases:
        try:
            print(name, args, method(*args))
        except (TypeError, OverflowError) as e:
            print(name, args, type(e).__name__, e)
m.seek(16)
print(m.find(b'', None, 3), m.rfind(b'', None, 3), m.find(b'a', None, 3), m.rfind(b'a', None, 3))
m.close()
