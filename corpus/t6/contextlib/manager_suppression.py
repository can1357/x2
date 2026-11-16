# tier: 6
# features: contextlib
# expect: stdout
from contextlib import contextmanager
@contextmanager
def cm():
    try: yield
    except KeyError: print('suppressed')
with cm(): raise KeyError('x')
print('after')
