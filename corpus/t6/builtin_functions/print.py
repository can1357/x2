# tier: 6
# features: builtin_functions, builtins, print, type
# expect: stdout
import sys
print("a", "b", sep="|", end="!")
print("猫", file=sys.stdout, flush=True)
print(sep=None, end=None)
try:
    print(1, sep=2)
except TypeError as e:
    print(type(e).__name__)
