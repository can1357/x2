# tier: 6
# features: types
# expect: stdout
from types import FunctionType
def f(a, b=2): return a + b + offset
g = FunctionType(f.__code__, {'offset': 10}, 'g', (4,))
print(isinstance(f, FunctionType), g.__name__, g(3), g(3, 5))
