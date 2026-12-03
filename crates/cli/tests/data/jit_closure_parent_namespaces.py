# RUN: %tiers %s
# A closure takes its globals from the function that makes it. Two functions sharing one
# code object run the same trace, each with its own globals.
import types


def make(n):
    out = []
    for i in range(n):
        out.append(lambda: G)
    return out[-1]


def make1(n, k):
    out = []
    for i in range(n):
        out.append(lambda: (G, k))
    return out[-1]


G = 1
other = {"G": 2, "__builtins__": __builtins__}
g = types.FunctionType(make.__code__, other)
g1 = types.FunctionType(make1.__code__, other)
for _ in range(3):
    print(make(2000)(), g(2000)(), make(2000)())
    print(make1(2000, 7)(), g1(2000, 8)(), make1(2000, 9)())
    print(g(2000).__globals__ is other, make(2000).__globals__ is globals())
# STDOUT: 1 2 1
# STDOUT: (1, 7) (2, 8) (1, 9)
# STDOUT: True True
# STDOUT: 1 2 1
# STDOUT: (1, 7) (2, 8) (1, 9)
# STDOUT: True True
# STDOUT: 1 2 1
# STDOUT: (1, 7) (2, 8) (1, 9)
# STDOUT: True True
