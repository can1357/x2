# tier: 6
# features: memoryview
# expect: stdout
import hashlib

def digest(data):
    return hashlib.sha1(bytes(data)).hexdigest()[:12]

b = bytes(range(256)) * 4
mv = memoryview(b)

# Plain slices: ints, None, negative bounds, steps, empty and clamped results.
for key in [slice(0, 8), slice(None, 5), slice(1020, None), slice(-5, None), slice(-3, -1),
            slice(None, None, 3), slice(10, 2, -2), slice(None, None, -1), slice(5, 5),
            slice(2000, 3000), slice(-5000, 3), slice(7, 1), slice(0, 1024, 1000)]:
    s = mv[key]
    print(key, len(s), s.nbytes, s.strides, s.shape, s.c_contiguous, s.contiguous,
          s.readonly, s.obj is b, digest(s), s.tobytes() == b[key])

# Slices of slices keep the original exporter and stride arithmetic.
s = mv[100:900:3][10:200:2][::-1]
print(len(s), s.strides, s.obj is b, s.tobytes() == b[100:900:3][10:200:2][::-1])

# Step zero raises before any view is published.
try:
    mv[::0]
except ValueError as e:
    print('step', e)

# hash of a readonly slice; hex and comparisons on slices.
print(hash(mv[0:16]) == hash(b[0:16]), mv[0:4].hex(), mv[4:8] == b[4:8], mv[4:8] == b[4:9])

