# tier: 6
# features: contextlib
# expect: stdout
from contextlib import suppress
with suppress(KeyError, ValueError): raise ValueError()
print('continued')
try:
    with suppress(KeyError): raise TypeError()
except Exception as e: print(type(e).__name__)
