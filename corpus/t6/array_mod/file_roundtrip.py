# tier: 6
# features: array, io
# expect: stdout
import io
from array import array
data = array("d", [0.5, -1.25, 1e300])
buffer = io.BytesIO()
data.tofile(buffer)
loaded = array("d")
loaded.fromfile(io.BytesIO(buffer.getvalue()), 3)
print(loaded == data, loaded)
short = array("d")
try:
    short.fromfile(io.BytesIO(buffer.getvalue()[:8]), 2)
except EOFError as error:
    print("EOFError:", error, short)
try:
    array("i").fromfile(io.BytesIO(b"\x00" * 6), 2)
except ValueError as error:
    print("ValueError:", error)
fresh = array("i", range(5))
fresh.fromlist([5, 6])
print(fresh, fresh.buffer_info()[1])
try:
    fresh.fromlist((7,))
except TypeError as error:
    print("TypeError:", error)
