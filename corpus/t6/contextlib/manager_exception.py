# tier: 6
# features: contextlib
# expect: stdout
from contextlib import contextmanager
@contextmanager
def cm():
    try: yield
    except ValueError as e:
        print('caught', type(e).__name__)
        raise
try:
    with cm(): raise ValueError('x')
except Exception as e: print(type(e).__name__)
