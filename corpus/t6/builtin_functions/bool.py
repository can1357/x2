# tier: 6
# features: builtin_functions, builtins, bool, print, float, type
# expect: stdout
class Truth:
    def __len__(self):
        return 0
print(bool(Truth()), bool([]), bool([0]), bool(float("nan")))
class Bad:
    def __bool__(self):
        return 1
try:
    bool(Bad())
except TypeError as e:
    print(type(e).__name__)
