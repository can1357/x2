# tier: 6
# features: builtin_functions, builtins, super, print
# expect: stdout
class A:
    def f(self):
        return "A"
class B(A):
    def f(self):
        return super().f() + "B"
print(B().f(), super(B, B()).f())
