# tier: 6
# features: pickle, cpython_suite
# expect: stdout
# _pickle keeps memo indices too sparse for its array in a dict (CPython's memo_dict), so a
# PUT/LONG_BINPUT with a huge index neither allocates a huge table nor fails.
import io, pickle, struct, sys

def text(n):
    return b'((lp' + str(n).encode() + b'\ng' + str(n).encode() + b'\nt.'

def binary(n):
    return b'(]r' + struct.pack('<I', n) + b'j' + struct.pack('<I', n) + b't.'

for n in [0, 5, 31, 32, 64, 10**6, 10**9, 10**12]:
    if n > sys.maxsize:
        continue
    value = pickle.loads(text(n))
    print(n, value, value[0] is value[1])
for n in [0, 33, 2**20, 2**32 - 1]:
    value = pickle.loads(binary(n))
    print(n, value, value[0] is value[1])

# The memo proxy copies only the array entries, as in CPython.
u = pickle.Unpickler(io.BytesIO(text(10**9)))
print(u.load(), u.memo.copy())
u = pickle.Unpickler(io.BytesIO(text(3)))
print(u.load(), u.memo.copy())
u.memo.clear()
print(u.memo.copy())
try:
    pickle.loads(b'g1000000\n.')
except pickle.UnpicklingError as exc:
    print(type(exc).__name__, exc)
