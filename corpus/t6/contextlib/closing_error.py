# tier: 6
# features: contextlib
# expect: stdout
from contextlib import closing
class Resource:
    def close(self): print('closed')
r = Resource()
try:
    with closing(r) as value:
        print(value is r)
        raise ValueError()
except Exception as e: print(type(e).__name__)
