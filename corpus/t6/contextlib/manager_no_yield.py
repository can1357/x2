# tier: 6
# features: contextlib
# expect: stdout
from contextlib import contextmanager
@contextmanager
def cm():
    if False: yield
try:
    with cm(): print('body')
except Exception as e: print(type(e).__name__)
