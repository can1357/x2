# tier: 6
# features: operator
# expect: stdout
from operator import itemgetter
print(itemgetter(1)(['a', 'b']))
print(itemgetter(2, 0, 2)('abcd'))
print(itemgetter(slice(1, 4))('abcde'))
try: itemgetter('x')({})
except Exception as e: print(type(e).__name__)
