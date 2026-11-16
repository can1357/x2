# tier: 6
# features: bisect
# expect: stdout
from bisect import bisect_left, bisect_right
a = ['a', 'bb', 'cc', 'dddd']
print(bisect_left(a, 2, key=len), bisect_right(a, 2, key=len))
try: bisect_left(a, 'xx', key=len)
except Exception as e: print(type(e).__name__)
