# tier: 6
# features: contextlib
# expect: stdout
from contextlib import nullcontext
value = []
with nullcontext(value) as x:
    print(x is value)
with nullcontext() as x: print(x)
try:
    with nullcontext(): raise LookupError()
except Exception as e: print(type(e).__name__)
