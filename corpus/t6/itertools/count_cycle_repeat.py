# tier: 6
# features: itertools
# expect: stdout
from itertools import count, cycle, repeat, islice
print(list(islice(count(3, -2), 4)))
print(list(islice(cycle('ab'), 5)), list(cycle([])))
print(list(repeat('x', 0)), list(repeat('x', 3)))
print(list(islice(repeat(7), 2)))
