# tier: 6
# features: contextlib
# expect: stdout
from contextlib import contextmanager
@contextmanager
def cm():
    print('enter')
    try: yield 7
    finally: print('exit')
with cm() as x: print(x)
