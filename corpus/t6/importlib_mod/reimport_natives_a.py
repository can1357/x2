# tier: 6
# features: import, native_modules
# expect: stdout
# Native modules imported again after `del sys.modules[name]` (part 1 of 3): objects
# made before still work with the module imported again; interpreter-wide settings are kept.
import sys
import importlib


def again(name):
    del sys.modules[name]
    return importlib.import_module(name)


import _thread
rlock, lock = _thread.RLock(), _thread.allocate_lock()
_thread.stack_size(1 << 20)
thread2 = again("_thread")
print("_thread:", rlock.acquire(), rlock.acquire(timeout=1), lock.acquire(), lock.acquire(timeout=0.01),
      thread2.stack_size(), "RLock" in repr(rlock))
rlock.release(); rlock.release(); lock.release(); thread2.stack_size(0)

import itertools
chain = itertools.chain([1, 2], [3])
next(chain)
itertools2 = again("itertools")
print("itertools:", list(chain), list(itertools2.islice(itertools.count(5), 3)),
      list(itertools2.chain(itertools.repeat(1, 2), [9])))

import _collections
dq = _collections.deque([1, 2, 3], maxlen=4)
_collections2 = again("_collections")
dq.append(4); dq.append(5)
print("_collections:", list(dq), list(_collections2.deque(dq)), dq.maxlen)

import _functools
from functools import Placeholder
part = _functools.partial(pow, Placeholder, 2)
_functools2 = again("_functools")
print("_functools:", part(5), _functools2.reduce(lambda a, b: a + b, [1, 2, 3]), _functools2.partial(part, 3)())

import _io
bio = _io.BytesIO(b"line1\nline2\n")
_io2 = again("_io")
text = _io2.TextIOWrapper(bio, encoding="ascii")
print("_io:", text.readline().strip(), _io2.BytesIO(bio.getvalue()).read(5))
