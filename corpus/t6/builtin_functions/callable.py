# tier: 6
# features: builtin_functions, builtins, callable, print
# expect: stdout
class C:
    def __call__(self):
        return 3
print(callable(C), callable(C()), callable(1), callable(None))
