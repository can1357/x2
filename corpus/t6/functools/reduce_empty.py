# tier: 6
# features: functools
# expect: stdout
from functools import reduce
print(reduce(lambda a, b: a-b, [10, 2, 3]))
print(reduce(lambda a, b: a+b, [], 7))
try:
    reduce(lambda a, b: a+b, [])
except Exception as e:
    print(type(e).__name__)
